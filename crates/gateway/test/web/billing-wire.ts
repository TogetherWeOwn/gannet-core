import type { Amount, Catalog, TierId } from '../contract.ts';
import type { Action, invoiceKind as kinds, invoiceState as states } from '../billing.ts';

// This boundary has no runtime imports. The hosted gateway check uses the same
// signer and decoder as the owner page, with the pinned catalog and labels.
export function invalid(): never {
	throw new Error('Invalid billing data');
}

export function parseAmount(value: unknown, pattern: RegExp): Amount {
	return typeof value === 'string' && pattern.test(value) ? value : invalid();
}

export function parseTier(value: unknown, catalog: Pick<Catalog, 'plans'>): TierId {
	return catalog.plans?.find((p) => p.id === value)?.id ?? invalid();
}

function count(value: unknown): number {
	return typeof value === 'number' && Number.isSafeInteger(value) && value >= 0 ? value : invalid();
}

function timestamp(value: unknown): number {
	const ms = count(value);
	return count(new Date(ms).getTime());
}

function flag(value: unknown): boolean {
	return typeof value === 'boolean' ? value : invalid();
}

function label<T extends object>(labels: T, value: unknown): keyof T {
	if (typeof value !== 'string' || !Object.hasOwn(labels, value)) invalid();
	return value as keyof T;
}

function record(value: unknown): Record<string, unknown> {
	if (!value || typeof value !== 'object' || Array.isArray(value)) invalid();
	return value as Record<string, unknown>;
}

// The private owner route is separate from the published receipt contract. Return only owner fields.
export function createBillingReader(
	catalog: Pick<Catalog, 'price_version' | 'plans'>,
	amountPattern: string | RegExp,
	invoiceKind: typeof kinds,
	invoiceState: typeof states
) {
	const pattern = new RegExp(amountPattern);
	const money = (value: unknown) => parseAmount(value, pattern);
	const tier = (value: unknown) => parseTier(value, catalog);
	return function readBilling(value: unknown, account: string, action: Action) {
		const v = record(value);
		if (v.contract !== 'gannet.billing.v1' || v.price_version !== catalog.price_version || v.account !== account) invalid();
		const r = record(v.reload);
		const q = v.quote === null ? null : record(v.quote);
		if ((action.op === 'quote') !== (q !== null) || !Array.isArray(v.invoices)) invalid();
		const seen = new Set<string>();
		const invoices = v.invoices.map((item: unknown) => {
			const i = record(item);
			if (typeof i.key !== 'string' || !/^[a-zA-Z0-9_-]{1,96}$/.test(i.key) || seen.has(i.key)) invalid();
			seen.add(i.key);
			return {
				key: i.key, kind: label(invoiceKind, i.kind), state: label(invoiceState, i.state),
				due: money(i.due), grant: money(i.grant), refund: money(i.refund), settled: flag(i.settled),
				// Only an invoice under review has an amount here, and an earlier gateway sends none.
				disputed: i.disputed === undefined ? null : money(i.disputed)
			};
		});
		return {
			account, revision: count(record(v.stock).revision), as_of_ms: timestamp(v.as_of_ms), price_version: v.price_version,
			monthly: money(v.monthly), wallet: money(v.wallet), held: money(v.held),
			tier: v.tier === null ? null : tier(v.tier), seats: count(v.seats), members: count(v.members),
			renew_at_ms: v.renew_at_ms === null ? null : timestamp(v.renew_at_ms),
			cancel_at_end: flag(v.cancel_at_end), downgrade: v.downgrade === null ? null : tier(v.downgrade),
			burst_enabled: flag(v.burst_enabled), review: flag(v.review),
			invoice_credit: money(v.invoice_credit), liability: money(v.liability),
			reload: {
				amount: money(r.amount), cap: money(r.cap), spent: money(r.spent),
				declines: count(r.declines), enabled: flag(r.enabled), pending: flag(r.pending)
			},
			quote: q && {
				bill: money(q.bill), offset: money(q.offset), due: money(q.due),
				grant: money(q.grant), reclaim: money(q.reclaim)
			},
			invoices
		};
	};
}

type Binding = { fetch(request: Request): Promise<Response> };
export type BillingBindings = { GANNET_BILLING?: Binding; GANNET_BILLING_KEY?: string; GANNET_ACCESS?: string };

const hex = (buffer: ArrayBuffer) => Array.from(new Uint8Array(buffer), (b) => b.toString(16).padStart(2, '0')).join('');

// Read the grant from the same private ticket that established the active session.
// Rust checks its generation again inside the owner transaction after any pool round trip.
async function generationFor(directory: string, session: string, account: string, by: string) {
	const [ticket] = session.split('.');
	if (!/^[a-f0-9]{64}$/.test(ticket) || session !== ticket + '.' + account) invalid();
	const digest = hex(await crypto.subtle.digest('SHA-256', new TextEncoder().encode(ticket)));
	const entry = record(record(JSON.parse(directory))[digest]);
	if (entry.user !== by || timestamp(entry.expires) <= Date.now() || !Array.isArray(entry.accounts)) invalid();
	const grants = entry.accounts.map(record).filter(g => g.id === account);
	const generation = grants[0]?.generation;
	if (grants.length !== 1 || typeof generation !== 'string' || !/^(0|[1-9]\d{0,18})$/.test(generation)) invalid();
	return generation;
}

async function signedRequest(account: string, by: string, generation: string, action: Action, secret: string, expected_revision?: number): Promise<Request> {
	const encoder = new TextEncoder();
	const raw = encoder.encode(secret);
	if (raw.length < 32) invalid();
	const body = JSON.stringify({ by, generation, action, expected_revision });
	const path = '/system/billing/owner';
	const at = String(Date.now());
	const nonce = crypto.randomUUID();
	const digest = hex(await crypto.subtle.digest('SHA-256', encoder.encode(body)));
	const message = ['gannet-system-v1', 'POST', path, account, at, nonce, digest].join('\n');
	const key = await crypto.subtle.importKey('raw', raw, { name: 'HMAC', hash: 'SHA-256' }, false, ['sign']);
	const signature = hex(await crypto.subtle.sign('HMAC', key, encoder.encode(message)));
	return new Request('https://billing.internal' + path, {
		method: 'POST', body, redirect: 'manual',
		headers: {
			'content-type': 'application/json', 'x-gannet-account': account, 'x-gannet-time': at,
			'x-gannet-nonce': nonce, 'x-gannet-signature': signature
		}
	});
}

export function createBillingClient(env: BillingBindings, session: string | undefined) {
	const { GANNET_BILLING: service, GANNET_BILLING_KEY: key, GANNET_ACCESS: directory } = env;
	return async (account: string, by: string, action: Action, expected?: number) => {
		if (!service || !key || !directory || !session) invalid();
		const generation = await generationFor(directory, session, account, by);
		return service.fetch(await signedRequest(account, by, generation, action, key, expected));
	};
}
