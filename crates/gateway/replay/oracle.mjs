// One account's money, worked out again from the approved rate card and the published contract. It shares no code, no
// price table and no arithmetic with Core: whole picodollars in BigInt, and every balance is a sum over the rows.
import crypto from 'node:crypto';

export const usd = (text) => {
  const [whole, part = ''] = text.split('.');
  return BigInt(whole + part.padEnd(12, '0'));
};
export const text = (pico) => `${pico / 10n ** 12n}.${String(pico % 10n ** 12n).padStart(12, '0')}`;

export const PRICE_VERSION = '2026-12-18';
/// USD for a million input, output and cached tokens, and USD for an hour.
export const MODELS = { 'deepseek-v4.1-flash-1214': ['0.095', '0.38', '0.0048'], 'qwen3.8-27b': ['0.063', '1.97', '0.016'] };
export const MACHINES = { small: '0.05', default: '0.10', large: '0.20', extra_large: '0.40' };
/// Calls a minute, tokens a minute and streams for one seat. Above $1,000 each seat adds a full share.
export const TIERS = { 20: [5, 500_000, 2], 100: [15, 1_500_000, 5], 500: [50, 5_000_000, 16], 2000: [100, 10_000_000, 32] };
/// A burst band applies up to this percentage of a limit and costs this percentage of the price.
const BANDS = [['1.00', 100n, 100n], ['1.10', 150n, 110n], ['1.25', 200n, 125n], ['1.50', 300n, 150n]];
const METERS = ['input_tokens', 'output_tokens', 'cached_tokens'];
const MINUTE = 60_000;

const min = (a, b) => (a < b ? a : b);
const sum = (list) => list.reduce((a, b) => a + b, 0n);
const split = (monthly, wallet) => ({ monthly: text(monthly), wallet: text(wallet), total: text(monthly + wallet) });
const hash = (request) => crypto.createHash('sha256').update(request).digest('hex').slice(0, 32);
export const eventOf = (kind, request) => `${kind}:${hash(request)}`;

/// `usage` is [input, output, cached] tokens for a model and [seconds] for a machine.
export function priceLines(item, usage, percent = 100n) {
  const line = (meter, quantity, unit, per, count) => ({ meter, quantity, unit_price: text(unit), per, amount: text((BigInt(quantity) * unit) / count) });
  const lines = item.kind === 'machine'
    ? [line('machine_seconds', usage[0], usd(MACHINES[item.size]), 'hour', 3600n)]
    : METERS.map((meter, i) => line(meter, usage[i], (usd(MODELS[item.model][i]) * percent) / 100n, 'million_tokens', 10n ** 6n));
  return lines.filter((l) => l.quantity > 0);
}
const total = (lines) => sum(lines.map((l) => usd(l.amount)));

export class Account {
  constructor(name, { tier = 20, seats = 1, burst = null, pot = [0, 0], cap = null } = {}) {
    const [calls, tokens, streams] = TIERS[tier].map((n) => BigInt(n * seats));
    Object.assign(this, { name, calls, tokens, streams, burst, pot, cap, monthly: 0n, wallet: 0n, held: 0n, charged: 0n, credited: 0n });
    this.rows = [];
    this.events = new Map();
    this.requests = new Map();
    this.lent = [];
  }

  // ---- what Core should store

  balance() {
    return { monthly: text(this.monthly), wallet: text(this.wallet), held: text(this.held), spendable: text(this.monthly + this.wallet) };
  }

  add(kind, event, [monthly, monthlyHeld, wallet, walletHeld], request, status) {
    this.monthly += monthly;
    this.wallet += wallet;
    this.held += monthlyHeld + walletHeld;
    const row = { seq: this.rows.length + 1, kind, event, hold: null, deltas: [monthly, monthlyHeld, wallet, walletHeld], receipt: null };
    if (request) {
      if (kind !== 'hold' && kind !== 'deny') row.hold = request.receipts[0].sequence;
      row.receipt = {
        contract: 'gannet.receipt.v1', account: this.name, request: request.key, event, sequence: row.seq,
        price_version: PRICE_VERSION, item: request.item, ...status, balance: this.balance(),
      };
      request.receipts.push(row.receipt);
    }
    this.rows.push(row);
    this.events.set(event, row);
    return row.receipt;
  }

  credit(event, source, amount) {
    const known = this.events.get(event);
    const deltas = source === 'monthly' ? [amount, 0n, 0n, 0n] : [0n, 0n, amount, 0n];
    if (known) return known.kind === 'credit' && known.deltas.every((d, i) => d === deltas[i]) ? this.balance() : null;
    this.credited += amount;
    this.add('credit', event, deltas);
    return this.balance();
  }

  // ---- admission

  live() {
    return [...this.requests.values()].filter((r) => r.chat && (r.state === 'active' || (r.state === 'pending' && !r.ended)));
  }

  window(clock) {
    return [...this.requests.values()].filter((r) => r.chat && r.state !== 'released' && r.state !== 'denied' && r.clock > clock - MINUTE);
  }

  /// What Core must answer to a new chat request, without changing anything.
  decide({ key, body, item, input, output, clock }) {
    const known = this.requests.get(key);
    if (known) {
      if (known.body !== body) return { answer: 'conflict' };
      return known.state === 'denied' ? { answer: 'denied', known } : { answer: 'known', known };
    }
    if (BigInt(this.live().length) >= this.streams) return { answer: 'refused', reason: 'streams', band: null };
    const recent = this.window(clock);
    const use = [[BigInt(recent.length + 1), this.calls], [sum(recent.map((r) => r.tokens)) + BigInt(input + output), this.tokens]];
    const band = Math.max(...use.map(([used, limit]) => {
      const i = BANDS.findIndex(([, upTo]) => used * 100n <= limit * upTo);
      return i < 0 ? Infinity : i;
    }));
    if (band === Infinity) return { answer: 'refused', reason: 'rate', band: null };
    const [name, , percent] = BANDS[band];
    const base = total(priceLines(item, [input, output, 0]));
    const max = total(priceLines(item, [input, output, 0], percent));
    const refuse = (reason) => ({ answer: 'refused', reason, band: name });
    if (band > 0) {
      if (this.burst === null) return refuse('burst_disabled');
      if (max - base > this.wallet) return refuse('burst_needs_wallet');
      if (this.premium() + max - base > this.burst) return refuse('burst_cap');
    }
    if (this.cap !== null && this.charged + this.held + max > this.cap) return { answer: 'refused', reason: 'account_cap_reached', band: name };
    return { answer: 'open', band: name, percent, base, max };
  }

  /// The premium that settled bursts paid and that open ones may still pay.
  premium() {
    return sum([...this.requests.values()].filter((r) => r.state !== 'released' && r.state !== 'denied').map((r) => r.premium));
  }

  /// Takes the hold that `decide` allowed, or records the denial.
  open({ key, body, item, input, output, clock }, { band, percent, base, max }) {
    const request = { key, body, item, clock, tokens: BigInt(input + output), chat: true, band, percent, cause: null, attempts: [], ended: false };
    return this.hold(request, base, max - base);
  }

  hold(request, base, premium) {
    Object.assign(request, { receipts: [], premium });
    this.requests.set(request.key, request);
    const max = base + premium;
    const monthly = min(base, this.monthly);
    const wallet = max - monthly;
    if (wallet > this.wallet) {
      request.state = 'denied';
      const status = { status: 'denied', reason: 'insufficient_funds', required: text(max), spendable: text(this.monthly + this.wallet) };
      return this.add('deny', request.key, [0n, 0n, 0n, 0n], request, status);
    }
    Object.assign(request, { state: 'active', monthly, wallet });
    return this.add('hold', request.key, [-monthly, monthly, -wallet, wallet], request, { status: 'held', held: split(monthly, wallet) });
  }

  /// Whether the shared pot lends this burst one call. A grant stays even if the request is released later.
  lend(request) {
    const recent = this.lent.filter((l) => l.clock > request.clock - MINUTE);
    const fits = recent.length < this.pot[0] && sum(recent.map((l) => l.tokens)) + request.tokens <= BigInt(this.pot[1]);
    if (fits) this.lent.push({ clock: request.clock, tokens: request.tokens });
    return fits;
  }

  // ---- endings

  /// The charge for `usage`, or null when the hold does not cover it.
  settle(key, event, usage, fee = 0n) {
    const r = this.requests.get(key);
    const lines = priceLines(r.item, usage, r.percent);
    const base = total(priceLines(r.item, usage));
    const all = total(lines) + fee;
    const monthly = min(base, r.monthly);
    const wallet = all - monthly;
    if (wallet > r.wallet) return null;
    r.state = 'settled';
    r.premium = all - base;
    this.charged += all;
    const status = { status: 'settled', lines, charged: split(monthly, wallet), released: split(r.monthly - monthly, r.wallet - wallet) };
    return this.add('settle', event, [r.monthly - monthly, -r.monthly, r.wallet - wallet, -r.wallet], r, status);
  }

  release(key, event, reason) {
    const r = this.requests.get(key);
    r.state = 'released';
    return this.add('release', event, [r.monthly, -r.monthly, r.wallet, -r.wallet], r, { status: 'released', reason, released: split(r.monthly, r.wallet) });
  }

  pending(key, event, cause) {
    const r = this.requests.get(key);
    Object.assign(r, { state: 'pending', cause, ended: cause === 'missing_usage' });
    return this.add('pending', event, [0n, 0n, 0n, 0n], r, { status: 'pending', reason: 'usage_unknown', disputed: split(r.monthly, r.wallet) });
  }

  // ---- the books must balance on their own

  /// Every dollar credited is spendable, held or charged, and `held` is exactly the open requests.
  balanced() {
    const open = [...this.requests.values()].filter((r) => r.state === 'active' || r.state === 'pending');
    return this.credited === this.monthly + this.wallet + this.held + this.charged && this.held === sum(open.map((r) => r.monthly + r.wallet));
  }
}
