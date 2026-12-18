// T7 member permission on the Worker. A paid burst needs the authenticated member's own
// permission before the account's consent, wallet, cap and the shared pot's proven spare
// capacity, in M4's order (716dc04 src/access/policy.rs). Owners always may; a member only
// with an owner's grant, which removal drops and recovery keeps. Base calls never ask.
import { MODEL, X, ZERO, last, pico, setPlan, fund } from './cases.mjs';
import { brief, chargedOnce, forProof, ledgerCount, lent, persisted, prove, refusedForPot, setPot, sizePot, supplierEvents, walletLeft, HEADROOM } from './burst.mjs';
import { chat, provision, system } from './runtime.mjs';

const QWEN = 'qwen3.8-27b';
const TINY = { chunks: 1, usage: { input: 10, output: 10, cached: 0 } };
const BURSTY = { burst_enabled: true, burst_cap: '1.000000000000' };

async function ok(p, what) {
  const r = await p;
  if (r.status !== 200) throw new Error(`${what}: ${r.status} ${r.text}`);
  return r.json;
}

/// A team with owner olivia and members mia and max, each with a key. One $20 seat's
/// limits: the account's first 5 calls a minute are base, the next ones bursts.
export async function crew(t, label, { plan = BURSTY, wallet = '1.000000000000' } = {}) {
  const base = t.base();
  const acct = t.acct(`t7m-${label}`);
  const keys = { olivia: await provision(base, acct, { kind: 'team', owner: 'olivia', name: `Crew ${label}` }) };
  for (const m of ['mia', 'max']) {
    await ok(system(base, 'members/add', acct, { by: 'olivia', user: m, role: 'member' }), `add ${m}`);
    keys[m] = await issue(t, acct, m);
  }
  await fund(t, acct, 'monthly', X);
  if (wallet) await fund(t, acct, 'wallet', wallet);
  await setPlan(t, acct, plan);
  return { acct, keys };
}

export const issue = async (t, acct, who) => (await ok(system(t.base(), 'keys/issue', acct, { by: who, scope: 'all' }), `issue ${who}`)).token;
export const grant = (t, c, by, user, granted) => system(t.base(), 'members/burst', c.acct, { by, user, granted });
/// M4's wire: the reason and M4's own refusal object, `{refusal: "burst_not_permitted"}`.
export const notPermitted = (c) => c.status === 429 && c.body?.reason === 'burst_not_permitted' && c.body?.refusal?.refusal === 'burst_not_permitted';

export async function ask(t, c, who, request, clock, { pot, token, model = MODEL, scenario = { '*': TINY } } = {}) {
  const r = await chat(t.base(), c.acct, { request, model, input_tokens: 10, max_output_tokens: 10 }, { token: token ?? c.keys[who], scenario, clock, headers: pot ? { 'x-synthetic-pot': pot } : {} });
  const receipt = last(r, 'receipt')?.receipt;
  const ok = r.status === 200 && receipt?.status === 'settled';
  return { acct: c.acct, who, request, model, status: r.status, band: r.lines[0]?.band ?? null, receipt, body: r.body, ok, extra: ok && r.lines[0]?.band !== '1.00' };
}

/// Five base calls by `who` from `clock`: the account's whole base for that minute.
export async function fill(t, c, who, prefix, clock, pot) {
  const out = [];
  for (let i = 0; i < 5; i++) out.push(await ask(t, c, who, `${prefix}-${i}`, clock + i, { pot, model: i % 2 ? QWEN : MODEL }));
  return out;
}

/// Grant and revocation per authenticated member on the real burst path.
export async function t7_member_burst_grant(t) {
  const pot = t.acct('pot-t7m-grant');
  await sizePot(t, pot);
  const c = await crew(t, 'grant');
  const T = 100_000_000;
  const from = t.provider.log.length;
  const calls = [];
  const go = async (who, request, at, opts) => {
    const r = await ask(t, c, who, request, at, { pot, ...opts });
    calls.push(r);
    return r;
  };
  calls.push(...(await fill(t, c, 'olivia', 'w1', T, pot)));
  const maxNo = await go('max', 'max-ungranted', T + 5);
  const miaNo = await go('mia', 'mia-ungranted', T + 6, { model: QWEN });
  const owner = await go('olivia', 'owner-burst', T + 7);

  const self = await grant(t, c, 'max', 'max', true);
  const byMember = await grant(t, c, 'mia', 'max', true);
  const ghost = await grant(t, c, 'olivia', 'ghost', true);
  const g1 = await grant(t, c, 'olivia', 'mia', true);
  const g1again = await grant(t, c, 'olivia', 'mia', true);
  const miaYes = await go('mia', 'mia-granted', T + 8, { model: QWEN });
  const maxStill = await go('max', 'max-still', T + 9);
  const mia2 = await issue(t, c.acct, 'mia');
  const miaKey2 = await go('mia', 'mia-second-key', T + 10, { token: mia2 });

  const revoke = await grant(t, c, 'olivia', 'mia', false);
  const miaRevoked = await go('mia', 'mia-revoked', T + 11);
  const miaRevokedKey2 = await go('mia', 'mia-revoked-second-key', T + 12, { token: mia2 });

  await grant(t, c, 'olivia', 'mia', true);
  await ok(system(t.base(), 'members/remove', c.acct, { by: 'olivia', user: 'mia' }), 'remove mia');
  const toRemoved = await grant(t, c, 'olivia', 'mia', true);
  await ok(system(t.base(), 'members/add', c.acct, { by: 'olivia', user: 'mia', role: 'member' }), 're-add mia');
  const mia3 = await issue(t, c.acct, 'mia');
  const readded = await go('mia', 'mia-readded', T + 13, { token: mia3 });
  await grant(t, c, 'olivia', 'mia', true);
  await ok(system(t.base(), 'recover', c.acct, { user: 'mia' }), 'recover mia');
  const mia4 = await issue(t, c.acct, 'mia');
  const recovered = await go('mia', 'mia-recovered', T + 14, { token: mia4 });

  const maxBase = await fill(t, c, 'max', 'w2', T + 120_000, pot);
  calls.push(...maxBase);

  const refused = [maxNo, miaNo, maxStill, miaRevoked, miaRevokedKey2, readded];
  const granted = [owner, miaYes, miaKey2, recovered];
  const events = supplierEvents(t, from, c.acct, refused.map((r) => r.request));
  const { s } = await walletLeft(t, c.acct);
  const summary = {
    refused: refused.map(brief), granted: granted.map(brief),
    ops: { self: self.status, by_member: byMember.status, ghost: ghost.status, grant: [g1.status, g1again.status], revoke: revoke.status, to_removed: toRemoved.status },
    pot_rows: persisted(t, [c.acct]).length, supplier_events_for_refused: events.length,
    ledger_entries_for_refused: refused.map((r) => ['hold', 'release', 'settle'].reduce((n, k) => n + ledgerCount(s, k, r.request), 0)),
    max_base: maxBase.map((r) => r.band),
  };
  t.note(summary);
  t.check('account consent alone does not let an ungranted member burst: max and mia are refused', notPermitted(maxNo) && notPermitted(miaNo) && maxNo.body?.band === '1.10', [brief(maxNo), brief(miaNo)]);
  t.check('the owner may burst without a grant', owner.extra, brief(owner));
  t.check('only an owner grants: a member granting itself or another is forbidden, an unknown user is not found', self.status === 403 && byMember.status === 403 && ghost.status === 404, summary.ops);
  t.check('an owner\'s grant applies, and again', g1.status === 200 && g1again.status === 200, summary.ops);
  t.check('the grant lets mia burst and leaves max refused', miaYes.extra && notPermitted(maxStill), [brief(miaYes), brief(maxStill)]);
  t.check('the grant follows the member, not the key: mia\'s second key bursts', miaKey2.extra, brief(miaKey2));
  t.check('revocation refuses mia on both keys', revoke.status === 200 && notPermitted(miaRevoked) && notPermitted(miaRevokedKey2), [brief(miaRevoked), brief(miaRevokedKey2)]);
  t.check('removal drops the grant: a removed member cannot be granted, and re-added mia is refused', toRemoved.status === 404 && notPermitted(readded), [toRemoved.status, brief(readded)]);
  t.check('recovery keeps the grant: mia\'s new key after recovery bursts', recovered.extra, brief(recovered));
  t.check('refusals hold nothing, lend nothing and ask no supplier', summary.ledger_entries_for_refused.every((n) => n === 0) && events.length === 0, summary);
  t.check('the pot lent exactly the 4 granted bursts', summary.pot_rows === 4 && (await lent(t, pot)) === 4, summary.pot_rows);
  t.check('base calls need no grant: ungranted max runs 5 at 1.00 in the next minute', maxBase.every((r) => r.ok && r.band === '1.00'), summary.max_base);
  await chargedOnce(t, [c.acct], calls, 'grant');
  return summary;
}

/// With mia granted, each later precondition refuses alone, before any supplier, in M4's
/// order. An ungranted member is refused for permission whatever else is missing.
export async function t7_member_burst_preconditions(t) {
  const T = 110_000_000;
  const proven = t.acct('pot-t7m-pre');
  await sizePot(t, proven);
  const unproven = t.acct('pot-t7m-unproven');
  await setPot(t, unproven, 1, HEADROOM);
  const nospare = t.acct('pot-t7m-nospare');
  await setPot(t, nospare, 1, HEADROOM);
  await ok(prove(t, nospare, { id: 'syn-proof-zero', rpm: 0 }), 'zero proof');
  const variants = [
    ['allowed', {}, proven, 'mia'],
    ['disabled', { plan: { burst_enabled: false, burst_cap: '1.000000000000' } }, proven, 'mia'],
    ['wallet', { wallet: null }, proven, 'mia'],
    ['cap', { plan: { burst_enabled: true, burst_cap: '0.000000000001' } }, proven, 'mia'],
    ['unproven', {}, unproven, 'mia'],
    ['nospare', {}, nospare, 'mia'],
    ['order', { plan: { burst_enabled: false, burst_cap: ZERO }, wallet: null }, unproven, 'max'],
  ];
  const out = {};
  const all = [];
  for (const [name, opts, pot, who] of variants) {
    const c = await crew(t, `pre-${name}`, opts);
    await grant(t, c, 'olivia', 'mia', true);
    const base = await fill(t, c, 'olivia', 'base', T, pot);
    const from = t.provider.log.length;
    const before = (await walletLeft(t, c.acct)).wallet;
    const b = await ask(t, c, who, 'burst', T + 5, { pot });
    const { s, wallet } = await walletLeft(t, c.acct);
    out[name] = {
      ...brief(b), base: base.every((r) => r.ok && r.band === '1.00'), supplier_events: supplierEvents(t, from, c.acct, ['burst']).length,
      pot_rows: persisted(t, [c.acct]).length, settles: ledgerCount(s, 'settle', 'burst'), wallet_paid: String(before - wallet),
    };
    if (opts.wallet !== null) all.push({ acct: c.acct, calls: [...base, b] });
  }
  t.note(out);
  const refusedClean = (o) => o.supplier_events === 0 && o.pot_rows === 0 && o.settles === 0 && o.wallet_paid === '0';
  t.check('every account ran its 5 base calls at 1.00', Object.values(out).every((o) => o.base), out);
  t.check('allowed: granted, enabled, within wallet and cap, with proven spare capacity, the burst runs and pays its surcharge', out.allowed.status === 200 && out.allowed.receipt === 'settled' && out.allowed.band === '1.10' && out.allowed.pot_rows === 1 && out.allowed.wallet_paid !== '0', out.allowed);
  t.check('account disabled with a grant: burst_disabled', out.disabled.reason === 'burst_disabled' && refusedClean(out.disabled), out.disabled);
  t.check('granted with no wallet: burst_needs_wallet', out.wallet.reason === 'burst_needs_wallet' && refusedClean(out.wallet), out.wallet);
  t.check('granted with the cap exhausted: burst_cap', out.cap.reason === 'burst_cap' && refusedClean(out.cap), out.cap);
  t.check('granted without verified spare capacity: no proof refuses, hold released', out.unproven.reason === 'burst_no_capacity' && out.unproven.resource === 'capacity_proof' && out.unproven.receipt === 'released' && refusedClean(out.unproven), out.unproven);
  t.check('granted with a proof of no spare capacity: refused on the shared rpm', out.nospare.reason === 'burst_no_capacity' && out.nospare.resource === 'ai_requests_per_minute' && refusedClean(out.nospare), out.nospare);
  t.check('permission is checked first: ungranted max on a disabled, walletless, unproven account gets burst_not_permitted', out.order.reason === 'burst_not_permitted' && refusedClean(out.order), out.order);
  for (const { acct, calls } of all) await chargedOnce(t, [acct], calls, `pre ${acct.split('pre-')[1]}`);
  return out;
}

/// A granted burst that fails over to another route pays the same as one that does not,
/// and a retry of either settles nothing twice.
export async function t7_member_burst_failover_retry(t) {
  const T = 120_000_000;
  const pot = t.acct('pot-t7m-fo');
  await sizePot(t, pot);
  const plain = await crew(t, 'fo-plain');
  const failing = await crew(t, 'fo-fail');
  for (const c of [plain, failing]) await grant(t, c, 'olivia', 'mia', true);
  const calls = [];
  for (const c of [plain, failing]) calls.push(...(await fill(t, c, 'olivia', 'base', T, pot)));
  const from = t.provider.log.length;
  const a = await ask(t, plain, 'mia', 'burst', T + 5, { pot });
  const b = await ask(t, failing, 'mia', 'burst', T + 5, { pot, scenario: { '*': TINY, 'syn-a': { reject: true } } });
  const aAgain = await ask(t, plain, 'mia', 'burst', T + 6, { pot });
  const bAgain = await ask(t, failing, 'mia', 'burst', T + 6, { pot, scenario: { '*': TINY, 'syn-a': { reject: true } } });
  calls.push(a, b);
  const rejected = t.provider.since(from).filter((e) => e.ev === 'reject' && e.attempt?.startsWith(`${failing.acct}/burst#`)).length;
  const routes = t.provider.since(from).filter((e) => e.ev === 'start' && e.attempt?.startsWith(`${failing.acct}/burst#`)).map((e) => e.route);
  const sa = (await walletLeft(t, plain.acct)).s;
  const sb = (await walletLeft(t, failing.acct)).s;
  const summary = {
    plain: { ...brief(a), charged: a.receipt?.charged ?? null }, failover: { ...brief(b), charged: b.receipt?.charged ?? null, rejected, routes },
    retries: [aAgain.status, aAgain.body?.type, bAgain.status, bAgain.body?.type],
    settles: [ledgerCount(sa, 'settle', 'burst'), ledgerCount(sb, 'settle', 'burst')], pot_rows: persisted(t, [plain.acct, failing.acct]).length,
  };
  t.note(summary);
  t.check('both granted bursts settle at band 1.10', a.extra && b.extra && a.band === '1.10' && b.band === '1.10', summary);
  t.check('the failing one was refused by syn-a and served by another route of the same model', rejected === 1 && routes.length === 2 && routes[1] !== 'syn-a', summary.failover);
  t.check('failover adds no surcharge: both receipts charge the same', JSON.stringify(a.receipt?.charged) === JSON.stringify(b.receipt?.charged), [summary.plain.charged, summary.failover.charged]);
  t.check('a retry of either returns the known request', aAgain.status === 200 && aAgain.body?.type === 'known' && bAgain.status === 200 && bAgain.body?.type === 'known', summary.retries);
  t.check('each burst settled once and lent one pot row', summary.settles.every((n) => n === 1) && summary.pot_rows === 2, summary);
  await chargedOnce(t, [plain.acct, failing.acct], calls, 'failover');
  return summary;
}
