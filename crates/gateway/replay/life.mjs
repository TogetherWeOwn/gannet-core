// Lives one account of the trace against the real Worker. After each step the oracle says what the answer must be, and
// `differ` records anything else. Only the order of racing requests comes from Core, from the sequence on its receipts.
import { isDeepStrictEqual } from 'node:util';
import { call, chat, get, provision, sleep, steps, system } from '../test/runtime.mjs';
import { Account, MODELS, eventOf, priceLines, text, usd } from './oracle.mjs';
import { due } from './proof.mjs';

const ROUTES = { 'deepseek-v4.1-flash-1214': ['syn-a', 'syn-b'], 'qwen3.8-27b': ['syn-qa', 'syn-qb'] };
const START_LIMITS = [[60, 2, 3], [3_600, 8, 6], [86_400, 24, 6]]; // The $100 plan: seconds, starts, and how far a paid burst goes.
const CAUSES = { silent: 'missing_usage', died: 'stream_broken', over: 'stream_broken', error: 'upstream_uncertain', dropped: 'upstream_uncertain',
  wrong_model: 'substitution', gone: 'client_gone', cancel: 'cancelled' };
const HANG = 3_600_000;
const FIRST_BYTE_MS = 10_000; // How long Core waits for a supplier's first byte.
/// What a difference says when the driver itself gave up on an account.
export const STOPPED = 'the driver stopped';

const JSON_TYPE = 'application/json';
const STREAM_TYPE = 'application/x-ndjson';
/// Endings where the supplier's answer never became a stream, and the reason that Core gives in synthetic mode.
const UNCLEAR = { error: 'upstream_status', dropped: 'fetch_error' };
const otherModel = (model) => Object.keys(MODELS).find((m) => m !== model);

/// The stream ended, but the account object was gone when Core wanted to store that.
const lostStatus = (answer) => answer.lines?.at(-1)?.type === 'pending' && answer.lines.at(-1).status === null;
/// A reply that says the lease is over, in any form and with any status. `lateReply` then checks all of it.
const saysLost = ({ lines }) => lines.at(-1)?.error === 'stale_lease' || lines.at(-1)?.reason === 'lease_lost' || lines.at(-1)?.status?.cause === 'lease_expired';
const crashed = (answer) => answer.status === 500 && JSON.stringify(answer.json ?? answer.lines ?? answer.text).includes('crash ');
const ended = (answer) => answer.lines?.find((l) => l.type === 'receipt')?.receipt;
const machine = (item) => item.kind === 'machine';
const units = (item, usage) => (machine(item) ? { machine_seconds: usage[0] } : { tokens: { input: usage[0], output: usage[1], cached: usage[2] } });

export class Life {
  constructor(shard, trace) {
    Object.assign(this, { shard, trace, name: trace.name, provider: shard.provider, asks: new Map(), keys: new Map(), fired: new Set(), step: 0 });
    const money = (value) => (value == null ? null : usd(value));
    this.book = new Account(trace.name, { ...trace.plan, burst: money(trace.plan.burst), cap: money(trace.plan.cap) });
  }

  get base() {
    return this.shard.rt.base('direct');
  }

  // ---- comparisons

  /// Every receipt also names when it was written. That must be a time during this run.
  strip(value) {
    if (Array.isArray(value)) return value.map((v) => this.strip(v));
    if (value === null || typeof value !== 'object') return value;
    const { recorded_at_ms: at, ...rest } = value;
    if (value.contract && !(Number.isSafeInteger(at) && at >= this.shard.began && at <= Date.now())) this.differ('recorded_at_ms', 'a time in this run', at);
    return Object.fromEntries(Object.entries(rest).map(([k, v]) => [k, this.strip(v)]));
  }

  same(what, expected, got) {
    this.shard.count.comparisons += 1;
    const plain = this.strip(got);
    if (!isDeepStrictEqual(plain, expected)) this.differ(what, expected, plain);
  }

  differ(what, expected, got) {
    this.shard.differ({ account: this.name, profile: this.trace.profile, step: this.step, op: this.trace.steps[this.step]?.op, what, differences: leaves(expected, got) });
  }

  tally(kind, name, n = 1) {
    const group = (this.shard.count[kind] ??= {});
    group[name] = (group[name] ?? 0) + n;
  }

  // ---- the account's life

  async open() {
    if (this.shard.drops) await system(this.base, 'leases/recover/none', this.name);
    const { plan } = this.trace;
    await provision(this.base, this.name);
    const { tier, seats } = plan;
    const burst = this.trace.profile === 'computer' ? '1000000.000000000000' : plan.burst;
    const set = await system(this.base, 'plan', this.name, { seat_price: text(usd(String(tier))), members: seats, purchased: seats, burst_enabled: burst != null, burst_cap: burst ?? text(0n) });
    const [calls, tokens, streams] = [this.book.calls, this.book.tokens, this.book.streams].map(Number);
    this.same('plan', [200, { calls_per_minute: calls, tokens_per_minute: tokens, streams }], [set.status, set.json]);
    if (plan.cap) this.same('cap', 200, (await system(this.base, 'caps/account', this.name, { by: `o-${this.name}`, cap: plan.cap })).status);
    if (plan.pot) {
      const [requests, most] = plan.pot;
      const room = { ai_requests_per_minute: requests, ai_tokens_per_minute: most };
      const sized = await system(this.base, 'capacity/headroom', this.pot, { version: 1, burst_headroom: room, pause: [] });
      const proven = await system(this.base, 'capacity/proof', this.pot, { id: 'replay', basis: 'synthetic', ...room, issued_at_ms: 0, expires_at_ms: 4e12 });
      this.same('pot', [200, 200], [sized.status, proven.status]);
    }
  }

  get pot() {
    return `pot-${this.name}`;
  }

  /// Runs one step. A failed reply that nobody has read when its step ends was dropped. `--first` stops in the middle of steps,
  /// and a step that it cut short never ends.
  async whole(work) {
    const step = { over: false };
    await steps.run(step, work);
    step.over = !this.shard.sent;
  }

  async live() {
    await this.whole(() => this.open());
    for (const step of this.trace.steps) {
      const began = performance.now();
      await this.whole(() => this[step.op](step));
      this.shard.time(step.op, performance.now() - began);
      this.step += 1;
    }
    await this.whole(async () => this.same('final balance', this.book.balance(), (await call(this.base, '/v1/balance', this.name, null, 'GET')).json));
  }

  async credit({ event, source, amount, crash, copies, changed }) {
    const name = crash ? `${event}!${crash}` : event;
    const send = (value = amount) => system(this.base, 'ledger/credit', this.name, { event: name, credit: { source, amount: value } });
    const balance = this.book.credit(name, source, usd(amount));
    const answers = await Promise.all(Array.from({ length: copies }, () => send()));
    if (crash) {
      this.expectCrash(crash, answers.some(crashed));
      answers.push(await send());
    }
    for (const a of answers.filter((a) => !crash || !crashed(a))) this.same('credit', [200, balance], [a.status, a.json]);
    if (changed) {
      const other = await send(text(usd(amount) + 1n));
      this.same('changed credit', [409, 'conflict'], [other.status, other.json?.error]);
    }
  }

  expectCrash(crash, happened) {
    this.tally('crashes', crash);
    if (!happened) this.differ('crash', crash, 'no crash');
  }

  // ---- chat

  ask({ key, crash, model, words, input, output, clock }) {
    const request = crash ? `${key}!${crash}` : key;
    const form = words ? { messages: [{ role: 'user', content: words }] } : { input_tokens: input };
    const body = { request, model, ...form, max_output_tokens: output };
    return { key: request, body: JSON.stringify(body), item: { kind: 'model', model }, input, output, clock };
  }

  remember(step) {
    const ask = this.ask(step);
    this.asks.set(step.key, step);
    this.keys.set(step.key, ask.key);
    return ask;
  }

  async send(ask, { scenario = {}, ...options } = {}) {
    this.shard.count.chat_calls += 1;
    const headers = { 'x-replay-account': this.name, ...(this.trace.plan.pot && { 'x-synthetic-pot': this.pot }) };
    const began = performance.now();
    try {
      const answer = await chat(this.base, this.name, JSON.parse(ask.body), { clock: ask.clock, headers, scenario, ...options });
      Object.assign(answer, { ms: performance.now() - began });
      // Asked at once, because a power cut forgets it.
      if (saysLost(answer) || crashed(answer) || lostStatus(answer)) answer.late = await this.lateOf(ask).catch(() => null);
      return answer;
    } catch (error) {
      return { status: String(error), lines: [] };
    }
  }

  /// Sends a request that Core may know already. A crash that its key still carries happens first.
  async again(ask) {
    const answer = await this.send(ask, { scenario: { '*': { chunks: 1, usage: { input: 1, output: 1, cached: 0 } } } });
    return crashed(answer) ? this.send(ask) : answer;
  }

  scenario(step) {
    const { ending, usage, input, output, model } = step;
    const [i, o, c] = ending === 'over' ? [input, output + 1 + (output % 7), 0] : usage;
    const record = { chunks: 1, usage: { input: i, output: o, cached: c } };
    // One half starts after the lease ended, and may show no output. The other half shows it in time, and settles too late.
    const stalled = output % 2 ? 'usage_ms' : 'hang_ms';
    const extra = {
      reroute: {}, refuse: { reject: true }, silent: { no_usage: true }, died: { chunks: 2, gaps: { 2: 30 }, die_after: 2 }, error: { status: 500 }, dropped: { drop_before_start: true },
      twice_same: { usage_twice: 'same' }, twice_different: { usage_twice: 'different', usage: { input: i, output: o + 1, cached: c } },
      wrong_model: { model: otherModel(model) }, gone: { chunks: 2, gaps: { 2: 6_000 } }, cancel: { chunks: 2, gaps: { 2: 9_000 } },
      stall: { [stalled]: this.shard.lease + 700 }, streaming: { chunks: 2, gaps: { 2: HANG } },
    }[ending];
    if (step.crash?.startsWith('renew.')) Object.assign(record, { chunks: 2, gaps: { 2: this.shard.lease + 2_000 } });
    const all = { '*': { ...record, ...extra } };
    if (ending === 'reroute') all[ROUTES[model][0]] = { reject: true };
    return all;
  }

  /// Plays one request to its end. Copies that arrive at the same time must get the same story and start nothing.
  async chat(step) {
    const others = [];
    await this.play(step, others);
    const { answer: kind, known, reason } = this.book.decide(this.ask(step));
    for (const answer of others.filter((o) => !step.crash || !crashed(o))) {
      const got = answer.body && bodyOf(answer);
      this.tally('races', `copy: ${got?.reason ?? got?.outcome ?? got?.state ?? got?.type ?? got?.error}`);
      if (kind === 'refused' || kind === 'open') this.same('copy refused', [reason, true], [got?.reason ?? got?.error, answer.status === 429 || answer.status === 403]);
      else if (kind === 'denied') this.same('copy denied', [402, known.receipts[0]], [answer.status, got?.receipt]);
      else {
        const seen = known.receipts.slice(0, got?.receipts?.length ?? 1);
        const state = { held: 'active' }[seen.at(-1).status] ?? seen.at(-1).status;
        this.same('copy', [state === 'active' ? 409 : 200, { type: 'known', state, receipts: seen }], [answer.status, got]);
      }
    }
  }

  /// Sends copies of a request at once. The main answer is from the copy that ran it, else from the one that crashed.
  async crowd(ask, options, copies, others) {
    const answers = await Promise.all(Array.from({ length: copies }, () => this.send(ask, options)));
    const ran = (a) => !crashed(a) && a.body?.type !== 'known';
    const first = answers.find((a) => a.lines[0]?.type === 'accepted') ?? answers.find(ran) ?? answers.find(crashed) ?? answers[0];
    others.push(...answers.filter((a) => a !== first));
    return first;
  }

  async play(step, others) {
    this.tally('endings', step.ending);
    const ask = this.remember(step);
    const [crash, second] = (step.crash ?? '').split('!');
    const at = this.fired.has(ask.key) || crash.includes('.slow') ? '' : crash; // A slow Worker is no excuse.
    const [op, point] = at.split('.');
    const { book } = this;
    const verdict = book.decide(ask);
    const options = { scenario: this.scenario(step) };
    if (step.ending === 'gone') options.dropAfter = 1;
    if (step.ending === 'stall' || at.startsWith('settle.late')) options.fault = 'stall-renewal';
    if (step.ending === 'cancel') options.onLine = (line) => { if (line.type === 'chunk') options.cancelled = call(this.base, '/v1/cancel', this.name, { request: ask.key }); };
    let answer = await this.crowd(ask, options, step.copies ?? 1, others);
    if (op === 'reserve') {
      this.fired.add(ask.key);
      this.expectCrash(at, crashed(answer) || others.some(crashed));
      // Nothing was stored, or only an answer that holds nothing was lost.
      if (crashed(answer) && (point !== 'post' || verdict.answer === 'refused')) answer = await this.send(ask, options);
    }
    if (verdict.answer === 'refused') return this.refused(verdict, answer);
    this.tally('bands', verdict.band);
    const hold = book.open(ask, verdict);
    const request = book.requests.get(ask.key);
    if (request.state === 'denied') {
      this.tally('answers', 'denied');
      if (crashed(answer)) answer = await this.send(ask, options);
      return this.same('denied', [402, { outcome: 'denied', receipt: hold }], [answer.status, answer.body && bodyOf(answer)]);
    }
    if (op === 'reserve' && point === 'post') return this.orphan(ask, step);
    const lent = verdict.band === '1.00' || book.lend(request);
    const record = await this.lapsed(ask, step, answer);
    if (record) {
      if (crashed(answer) || lostStatus(answer)) {
        this.fired.add(ask.key);
        this.expectCrash(at, true);
      }
      if (!lent) this.same('attempts without capacity', [], this.book.requests.get(ask.key).attempts);
      return this.orphan(ask, { ...step, record }, second, answer);
    }
    // Core still takes an `abandon` that comes before the alarm, so this one goes on as if it was in time.
    const taken = at === 'abandon.late';
    if (taken) await this.held(ask, step, (await this.status(ask.key)).json.attempts);
    else if (point?.startsWith('late')) this.differ('late operation', 'a lost lease', answer.lines.at(-1));
    if (!lent) {
      this.tally('answers', 'burst_no_capacity');
      return this.released(ask, step, op === 'release' ? point : null, answer, (receipt) => {
        const got = answer.body && bodyOf(answer);
        this.same('no capacity', [429, 'burst_no_capacity', verdict.band, receipt], [answer.status, got?.reason, got?.band, got?.receipt]);
      });
    }

    const [first, other] = ROUTES[step.model];
    const attempt = (n, outcome) => request.attempts.push({ attempt: `${ask.key}#${n}`, n, route: n === 1 ? first : other, outcome });
    if (op === 'attempt') {
      this.fired.add(ask.key);
      this.expectCrash(at, crashed(answer));
      if (point === 'post') attempt(1, 'dispatched');
      return this.orphan(ask, { ...step, record: 'not_started' }, second);
    }
    attempt(1, step.ending === 'reroute' || step.ending === 'refuse' ? 'refused' : 'dispatched');
    if (op === 'attempt/refused') {
      this.fired.add(ask.key);
      this.expectCrash(at, crashed(answer));
      if (point !== 'post') request.attempts[0].outcome = 'dispatched';
      return this.orphan(ask, { ...step, record: 'not_started' });
    }
    if (step.ending === 'refuse') {
      attempt(2, 'refused');
      return this.released(ask, step, op === 'release' ? point : null, answer, (receipt) => {
        this.same('no supply', [503, { type: 'no_supply', retry_after_ms: 30_000, receipt }], [answer.status, answer.body && bodyOf(answer)]);
      });
    }
    if (step.ending === 'reroute') attempt(2, 'dispatched');
    const last = request.attempts.at(-1);
    if (!UNCLEAR[step.ending]) this.same('accepted', [200, this.accepted(ask)], [answer.status, reply(answer).lines[0]]);
    if (['ok', 'reroute', 'twice_same', 'twice_different'].includes(step.ending)) {
      const usage = step.ending === 'twice_different' ? [step.usage[0], step.usage[1] + 1, step.usage[2]] : step.usage;
      const event = eventOf('settle', ask.key);
      const lost = op === 'settle';
      if (lost) {
        this.fired.add(ask.key);
        this.expectCrash(at, answer.lines.at(-1)?.type === 'pending');
        if (point !== 'post') return this.orphan(ask, step);
      }
      const receipt = book.settle(ask.key, event, usage);
      last.outcome = 'completed';
      if (lost) return this.check(ask);
      this.same('receipt', receipt, ended(answer));
      if (step.ending.startsWith('twice')) {
        const { type, result, status } = answer.lines.at(-1);
        // Core also says `rejected`, with status 504, if the account object gave no answer in time. Only 409 is its refusal.
        this.same('second usage', ['duplicate_usage', ...(step.ending === 'twice_same' ? ['original_receipt', undefined] : ['rejected', 409])], [type, result, status]);
      }
      return this.tally('answers', 'settled');
    }
    if (step.ending === 'stall') return this.orphan(ask, step, null, answer);
    if (op === 'abandon' && !taken) {
      this.fired.add(ask.key);
      const { status } = answer.lines.at(-1) ?? {};
      this.expectCrash(at, crashed(answer) || status === null);
      if (point !== 'post') return this.orphan(ask, step);
    }
    if (options.cancelled) this.same('cancel', 200, (await options.cancelled).status);
    return this.unresolved(ask, step, answer, op === 'abandon' && !taken);
  }

  /// The first line of a stream.
  accepted({ key }) {
    const { attempts, band, receipts } = this.book.requests.get(key);
    return { type: 'accepted', request: key, attempt: attempts.at(-1)?.attempt, route: attempts.at(-1)?.route, band, hold: receipts[0] };
  }

  /// The whole reply to a request that Core could not settle: a `502` if the supplier's answer was unclear, else the end of its stream.
  pendingReply(ask, step, { failure = UNCLEAR[step.ending], cause = CAUSES[step.ending], status = this.statusOf(this.book.requests.get(ask.key)) } = {}) {
    if (failure) return { status: 502, content: JSON_TYPE, failure, lines: [{ type: 'pending', status }] };
    const wrong = step.ending === 'wrong_model' ? [{ type: 'stopped', reason: 'substitution', expected: step.model, got: otherModel(step.model) }] : [];
    return { status: 200, content: STREAM_TYPE, failure: null, lines: [this.accepted(ask), ...wrong, { type: 'pending', cause, status }] };
  }

  refused({ reason, band }, answer) {
    this.tally('answers', reason);
    const got = answer.body && bodyOf(answer);
    if (reason === 'account_cap_reached') return this.same('capped', [403, reason], [answer.status, got?.error]);
    return this.same('refused', [429, 'refused', reason, band], [answer.status, got?.outcome, got?.reason, got?.band]);
  }

  /// The hold goes back because no supplier did any work.
  async released(ask, step, crash, answer, compare) {
    if (crash) {
      this.fired.add(ask.key);
      this.expectCrash(`release.${crash}`, crashed(answer));
      if (crash !== 'post') return this.orphan(ask, step);
    }
    const receipt = this.book.release(ask.key, eventOf('release', ask.key), 'not_dispatched');
    if (crash) return this.check(ask);
    this.tally('answers', 'released');
    return compare(receipt);
  }

  /// Work may have started and nobody knows its usage. The hold stays.
  async unresolved(ask, step, answer, lost = false) {
    const request = this.book.requests.get(ask.key);
    request.attempts.at(-1).outcome = 'uncertain';
    this.book.pending(ask.key, eventOf('pending', ask.key), CAUSES[step.ending]);
    this.tally('answers', 'pending');
    this.record(request, step);
    if (step.ending !== 'gone' && !lost) this.same('pending', this.pendingReply(ask, step), reply(answer));
    return this.check(ask);
  }

  /// A machine that stands still for as long as a lease ends the lease of a healthy request. From then on Core refuses each
  /// operation of its writer, because an alarm may already have ended the request. Returns null if that did not happen, and then
  /// the request must end as on any other machine. Else returns what the last supplier will say. Only Core knows which operation
  /// came too late, as only Core knows the order of a race. Its stored attempts show it, and the suppliers' own log must agree.
  async lapsed(ask, step, answer) {
    const told = saysLost(answer);
    const left = answer.dropped_ts && !told;
    if (left) for (let i = 0; i < 30 && (await this.status(ask.key)).json?.state === 'active'; i++) await sleep(200);
    else if (!(told || crashed(answer) || lostStatus(answer))) return null;
    const { state, cause, attempts } = (await this.status(ask.key)).json;
    if (!told && state !== 'active' && state !== 'released' && cause !== 'lease_expired') return null;
    if (left) for (let i = 0; i < 30 && !(answer.late = await this.lateOf(ask)); i++) await sleep(200);
    if (!this.excused(ask, step, answer)) return null;
    const request = this.book.requests.get(ask.key);
    const seen = [1, 2].map((n) => this.seen(`${ask.key}#${n}`));
    const asked = seen.filter((events) => events.length).length;
    // A crash right after an attempt was stored leaves one that no supplier saw.
    const fits = (attempts.length === asked || (crashed(answer) && attempts.length === asked + 1))
      && attempts.every((a, i) => (a.outcome === 'refused' ? seen[i].includes('reject') : i === attempts.length - 1));
    if (!fits) this.differ('attempts of a lost lease', seen, attempts);
    await this.held(ask, step, attempts);
    request.attempts = attempts.map((a, i) => ({ attempt: `${ask.key}#${i + 1}`, n: i + 1, route: ROUTES[step.model][i], outcome: a.outcome === 'refused' ? 'refused' : 'dispatched' }));
    if (step.ending !== 'stall') this.tally('answers', 'lease lost on a slow machine');
    const end = seen[attempts.length - 1] ?? [];
    return end.includes('start') && !end.includes('reject') ? step.record : 'not_started';
  }

  /// The first operation of a request that came after its lease had ended, by the account object's own report. A client that left
  /// can't say that its lease was lost. Core must hear of it from the writer: an `abandon`, or a renewal that it refuses first. If
  /// none comes, the Worker forgot the request, and the lease ended for that reason.
  async lateOf({ key }) {
    return JSON.parse((await get(`${this.base}/late`, 60_000)).text).find((l) => l.account === this.name && l.request === key);
  }

  /// Whether a correct Worker would have lost this lease as well, by `proof.mjs`. A slow Worker is no excuse, and neither is a stop
  /// that a correct one would have survived.
  excused({ key }, step, { late }) {
    if (!late) return false;
    const { hang_ms, usage_ms } = this.scenario(step)['*'];
    const { op, ends, over, attempts, renewed, gone, held } = late;
    const from = ends - this.shard.lease;
    const all = [1, 2].map((n) => this.provider.log.filter((e) => e.attempt === `${this.name}/${key}#${n}` && e.ev !== 'close'));
    const said = all[attempts - 1] ?? [];
    const correct = due(this.shard.beats, { op, from, renewed, attempts, supplier: said.at(-1)?.t, timers: all.flatMap((events) => events.slice(0, 2).map((e) => e.t)), gone, held: held?.to, pot: !!this.trace.plan.pot, stalls: hang_ms ?? usage_ms });
    if (correct < ends) this.differ('lost lease', `${op} within ${Math.round(correct - from)} ms, as from a correct Worker`, `${op} after ${over - from} ms`);
    return correct >= ends;
  }

  /// What the supplier logged about one attempt.
  seen(attempt) {
    return this.provider.log.filter((e) => e.attempt === `${this.name}/${attempt}`).map((e) => e.ev);
  }

  /// What `--late` asked for must be what the account object held: this operation on this attempt, with the lease over and the
  /// alarm not yet or already done. The attempts and refusals before it must be stored, and nothing of it.
  async held({ key }, step, attempts) {
    const [, op, order, n] = /!(attempt\/refused|\w+)\.(late|later)(\d?)$/.exec(key) ?? [];
    if (!op) return;
    const holds = JSON.parse((await get(`${this.base}/held`, 60_000)).text).filter((h) => h.account === this.name && h.request === key);
    // The machine stood still before the request came that far.
    if (!holds.length) return this.tally('lost before its hold', this.name);
    // An attempt is one write when it starts, and a refusal that Core still accepted is one more.
    const writes = { attempt: 2 * n - 2, 'attempt/refused': 2 * n - 1, release: step.ending === 'refuse' ? 4 : 0 }[op] ?? 1;
    const attempt = op === 'settle' ? 1 : n ? Number(n) : null;
    const state = order === 'late' ? 'active' : writes % 2 ? 'pending' : 'released';
    this.same('held operation', [{ account: this.name, request: key, op, attempt, state, expired: true, alarm: order === 'later' }], holds);
    this.same('writes before the held operation', writes, attempts.reduce((sum, a) => sum + (a.outcome === 'refused' ? 2 : 1), 0));
    for (const h of holds) this.tally('held', `${h.account}: ${h.op}${h.attempt ? ` ${h.attempt}` : ''} ${h.alarm ? 'after' : 'before'} the alarm`);
  }

  /// Nobody runs this request any more. Its lease ends, and Core decides alone.
  async orphan(ask, step, crash, answer) {
    if (crash) this.tally('crashes', crash);
    this.expire(ask, step);
    if (answer) this.lateReply(ask, step, answer);
    await this.recover(ask);
    return this.check(ask);
  }

  /// What Core must store when the lease ends: the hold goes back if every stored attempt is also stored as refused. A supplier's
  /// refusal that came too late to be stored does not count, so that request stays pending.
  expire({ key }, step) {
    const request = this.book.requests.get(key);
    this.tally('answers', 'recovered');
    if (request.attempts.every((a) => a.outcome === 'refused')) return this.book.release(key, eventOf('release', key), 'not_dispatched');
    request.attempts.at(-1).outcome = 'uncertain';
    this.record(request, step);
    return this.book.pending(key, eventOf('pending', key), 'lease_expired');
  }

  /// The whole reply to a request that lost its lease. What the last supplier did decides which one is right. If it refused, or
  /// none was asked, only `409 stale_lease`. If its answer was unclear, only a `502`. If it sent a stream, only that stream, and it
  /// ends with `stopped`, or with `pending` if it had to end in that way without the lost lease too. Nothing of the supplier's
  /// output may come after the lease ended, so a lease lost before the stream leaves only that end.
  lateReply(ask, step, answer) {
    if (step.crash && crashed(answer)) return;
    const got = reply(answer);
    const output = answer.lines.filter((l) => ['accepted', 'chunk', 'tool_call'].includes(l.type));
    this.same('output after a lost lease', [], output.filter((l) => l.g_ts > answer.late?.ends).map((l) => l.type));
    const { attempts } = this.book.requests.get(ask.key);
    const last = attempts.at(-1);
    const expected = () => {
      if (got.failure === 'timeout' && last && answer.ms >= FIRST_BYTE_MS) return this.pendingReply(ask, step, { failure: 'timeout' });
      if (!last || this.seen(last.attempt).includes('reject')) return { status: 409, content: JSON_TYPE, failure: null, lines: [{ error: 'stale_lease', detail: '' }] };
      if (UNCLEAR[step.ending]) return this.pendingReply(ask, step);
      const accepted = { status: 200, content: STREAM_TYPE, failure: null, lines: [this.accepted(ask)] };
      if (step.ending === 'gone' && answer.dropped_ts) return accepted; // The client left and saw no end.
      // A crash while it settles looks to Core like a broken stream.
      const cause = /^settle\.(pre|mid|post)/.test(step.crash) ? 'stream_broken' : step.ending === 'gone' ? null : CAUSES[step.ending];
      if (cause && got.lines.at(-1)?.type === 'pending') return this.pendingReply(ask, step, { cause, ...(step.crash && lostStatus(answer) && { status: null }) });
      return { ...accepted, lines: [...(output.length ? accepted.lines : []), { type: 'stopped', reason: 'lease_lost' }] };
    };
    this.same('reply after a lost lease', expected(), got);
  }

  async recover({ key }) {
    for (let i = 0; i < 6; i++) {
      await sleep(i ? 500 : this.shard.lease + 150);
      const { status } = await system(this.base, 'leases/recover', this.name);
      // A planted crash in the recovery answers 500, and the next round tries again.
      if (![200, 500].includes(status)) this.differ('recovery', '200, or 500 after a crash', status);
      if ((await this.status(key)).json?.state !== 'active') break;
    }
  }

  /// What each supplier will say about the attempts of a pending request.
  record(request, { record, usage, model, input, output, ending }) {
    const other = otherModel(model);
    const report = ([i, o, c], name = model) => ({ state: 'completed', model: name, usage: { input: i, output: o, cached: c } });
    request.record = { kind: record, usage };
    const evidence = {
      completed: () => report(ending === 'twice_different' ? [usage[0], usage[1] + 1, usage[2]] : usage), over: () => report([input, output + 1 + (output % 7), 0]), other_model: () => report(usage, other),
      not_started: () => ({ state: 'not_started' }), stopped: () => ({ state: 'stopped', model, chunks: 1 }), partial: () => ({ state: 'partial', model, chunks: 1 }),
    }[record];
    if (ending === 'twice_different') request.record.usage = [usage[0], usage[1] + 1, usage[2]];
    for (const a of request.attempts.filter((a) => a.outcome !== 'refused')) this.provider.attempts.set(`${this.name}/${a.attempt}`, { evidence });
  }

  // ---- reads and retries

  status(key) {
    return call(this.base, `/v1/requests/${encodeURIComponent(key).replaceAll('%2F', '/')}`, this.name, null, 'GET');
  }

  statusOf(r) {
    const debited = r.state === 'settled' ? r.receipts.at(-1).charged.total : text(0n);
    const disputed = r.state === 'pending' ? text(r.monthly + r.wallet) : null;
    return { request: r.key, state: r.state, cause: r.cause, band: r.band, attempts: r.attempts, receipts: r.receipts, balance: this.book.balance(), disputed, debited };
  }

  /// After anything unusual: the stored state, and a repeat of the request that must not run it again.
  async check(ask) {
    const request = this.book.requests.get(ask.key);
    this.same('status', [200, this.statusOf(request)], await this.status(ask.key).then((r) => [r.status, view(r.json)]));
    await this.repeat(ask);
  }

  async repeat(ask) {
    const { answer: kind, known } = this.book.decide(ask);
    const answer = await this.again(ask);
    const got = answer.body && bodyOf(answer);
    this.tally('retries', kind);
    if (kind === 'conflict') this.same('changed retry', [409, 'conflict'], [answer.status, got?.error]);
    else if (kind === 'denied') this.same('denied retry', [402, { outcome: 'denied', receipt: known.receipts[0] }], [answer.status, got]);
    else this.same('retry', [200, { type: 'known', state: known.state, receipts: known.receipts }], [answer.status, got]);
  }

  async retry({ key, changed, clock }) {
    const step = this.asks.get(key);
    const ask = { ...this.ask(step), clock };
    // A refusal stores nothing, so the same key asks for the first time now.
    if (!this.book.requests.has(ask.key)) return this.chat({ ...step, clock });
    if (changed) ask.body = this.ask({ ...step, output: step.output + 1 }).body;
    return this.repeat(ask);
  }

  async read({ key, what }) {
    const request = this.book.requests.get(this.keys.get(key));
    if (what === 'balance') return this.same('balance', this.book.balance(), (await call(this.base, '/v1/balance', this.name, null, 'GET')).json);
    if (!request) return undefined;
    if (what === 'receipts') {
      const r = await call(this.base, `/v1/receipts/${encodeURIComponent(request.key)}`, this.name, null, 'GET');
      return this.same('receipts', [200, request.receipts], [r.status, r.json]);
    }
    if (!request.chat || request.state === 'denied') return undefined;
    const r = await this.status(request.key);
    return this.same('status', [200, this.statusOf(request)], [r.status, view(r.json)]);
  }

  // ---- races

  async race({ mode, chats }) {
    this.tally('races', mode);
    const { book } = this;
    const asks = chats.map((c) => this.ask(c));
    for (const c of [...chats].reverse()) this.remember(c);
    const answers = await Promise.all(asks.map((ask, i) => this.send(ask, { scenario: this.scenario(chats[i]) })));
    const events = [];
    const waiting = [];
    const late = answers.map((a, i) => saysLost(a) && this.excused(asks[i], chats[i], a));
    if (late.includes(true)) await this.recover(asks[0]);
    const stored = await Promise.all(asks.map((ask, i) => late[i] && this.status(ask.key).then((r) => r.json.receipts)));
    answers.forEach((answer, i) => {
      const [ask, step] = [asks[i], chats[i]];
      const got = answer.body && bodyOf(answer);
      if (late[i]) {
        const [hold, end] = stored[i];
        events.push({ at: hold.sequence, ask, got: answer.lines[0].hold ?? hold }, { at: end.sequence, ask, got: end, lost: { step, answer } });
      } else if (answer.lines[0]?.type === 'accepted') {
        const { hold } = answer.lines[0];
        events.push({ at: hold.sequence, ask, got: hold });
        const receipt = ended(answer);
        if (receipt) events.push({ at: receipt.sequence, ask, got: receipt, usage: step.usage, answer });
        else this.differ('race', 'a receipt', answer.lines.at(-1));
      } else if (got?.outcome === 'denied' && !events.some((e) => e.at === got.receipt.sequence)) events.push({ at: got.receipt.sequence, ask, got: got.receipt });
      else waiting.push({ ask, answer, got });
    });
    // Each refusal must have been right at some moment of the race.
    const justified = () => {
      for (const w of waiting) {
        const v = book.decide(w.ask);
        if (v.answer === 'refused' && w.got?.reason === v.reason) w.fair = true;
      }
    };
    justified();
    for (const { ask, got, usage, answer, lost } of events.sort((a, b) => a.at - b.at)) {
      if (lost) {
        const record = await this.lapsed(ask, lost.step, lost.answer);
        this.same('race', this.expire(ask, { ...lost.step, record }), got);
        this.lateReply(ask, lost.step, lost.answer);
        justified();
        continue;
      }
      const verdict = usage ? null : book.decide(ask);
      if (verdict && verdict.answer !== 'open') this.differ('race', verdict, got);
      else {
        const expected = usage ? book.settle(ask.key, eventOf('settle', ask.key), usage) : book.open(ask, verdict);
        const request = book.requests.get(ask.key);
        if (usage) request.attempts.push({ attempt: `${ask.key}#1`, n: 1, route: ROUTES[ask.item.model][0], outcome: 'completed' });
        this.same('race', expected, got);
        if (usage) this.same('accepted', [200, this.accepted(ask)], [answer.status, reply(answer).lines[0]]);
        this.tally('answers', request.state);
      }
      justified();
    }
    for (const { ask, answer, got, fair } of waiting) {
      const { answer: kind, known } = book.decide(ask);
      this.tally('races', `${mode}: ${got?.outcome ?? got?.type ?? got?.error}`);
      if (kind === 'conflict') this.same('racing change', [409, 'conflict'], [answer.status, got?.error]);
      else if (kind === 'denied') this.same('racing denial', [402, known.receipts[0]], [answer.status, got?.receipt]);
      else if (kind === 'known') {
        const seen = known.receipts.slice(0, got?.receipts?.length ?? 1);
        const state = { held: 'active' }[seen.at(-1).status] ?? seen.at(-1).status;
        this.same('racing copy', [state === 'active' ? 409 : 200, { type: 'known', state, receipts: seen }], [answer.status, got]);
      } else if (!fair) this.differ('race', 'a refusal that was right at some moment', [answer.status, got]);
    }
  }

  // ---- reconciliation

  async reconcile({ copies }) {
    const { book } = this;
    const open = [...book.requests.values()].filter((r) => r.chat && r.state === 'pending').sort((a, b) => (a.key < b.key ? -1 : 1));
    const answers = await Promise.all(Array.from({ length: copies }, () => system(this.base, 'reconcile', this.name)));
    const cut = (a) => a.json?.some?.((r) => r.error === 500);
    for (let i = 0; i < 8 && (cut(answers.at(-1)) || (!i && answers.some(cut))); i++) answers.push(await system(this.base, 'reconcile', this.name));
    const results = answers.flatMap((a) => a.json ?? []);
    for (const r of open) {
      const mine = results.filter((x) => x.request === r.key);
      this.tally('reconciled', r.record.kind);
      const crash = /!(reconcile\/apply\.\w+)/.exec(r.key)?.[1];
      const fires = crash && !this.fired.has(r.key);
      if (fires) {
        this.fired.add(r.key);
        this.expectCrash(crash, mine.some((x) => x.error === 500));
      }
      const event = eventOf('reconcile', r.key);
      let receipt = null;
      let applied = false;
      if (r.record.kind === 'completed' || r.record.kind === 'over') {
        receipt = r.record.kind === 'over' ? null : book.settle(r.key, event, r.record.usage);
        if (!receipt) {
          this.same('reconcile past the hold', 422, mine.find((x) => x.error !== 500)?.error);
          continue;
        }
        r.attempts.at(-1).outcome = 'completed';
        applied = true;
      } else if (r.record.kind === 'not_started') {
        receipt = book.release(r.key, event, 'reconciled_no_charge');
        applied = true;
      } else if (r.record.kind === 'stopped') {
        applied = !r.ended;
        r.ended = true;
      }
      const did = mine.filter((x) => x.result?.applied);
      const lost = fires && crash.endsWith('post');
      this.same('reconcile', applied && !lost ? [{ state: r.state, receipt, applied: true }] : [], did.map((x) => x.result));
      for (const { result } of mine.filter((x) => x.result && !x.result.applied)) this.same('reconcile again', { state: r.state, receipt, applied: false }, result);
      if (!mine.length) this.differ('reconcile', r.key, 'not listed');
    }
  }

  // ---- metered holds and computers

  async meter({ key, item, bound, ends, usage, crash, copies }) {
    const { book } = this;
    const request = crash ? `${key}!${crash}` : key;
    this.keys.set(key, request);
    const cost = (used) => priceLines(item, used).reduce((n, l) => n + usd(l.amount), 0n);
    const send = async (op, work) => {
      const answers = await Promise.all(Array.from({ length: copies }, work));
      if (crash?.startsWith(op)) {
        this.expectCrash(crash, answers.some(crashed));
        answers.push(await work());
      }
      return answers.filter((a) => !crash?.startsWith(op) || !crashed(a));
    };
    const all = (what, status, receipt, answers) => answers.forEach((a) => this.same(what, [status, receipt], [a.status, a.json]));
    const held = await send('ledger/hold', () => call(this.base, '/v1/ledger/hold', this.name, { request, item, max: text(cost(bound)) }));
    const record = { key: request, item, percent: 100n, chat: false, attempts: [], band: '1.00' };
    const hold = book.hold(record, cost(bound), 0n);
    const denied = record.state === 'denied';
    this.tally('meter', denied ? 'denied' : ends);
    all('hold', denied ? 402 : 200, hold, held);
    const settle = (used, event = `${key}/end`) => system(this.base, 'ledger/settle', this.name, { request, event, usage: units(item, used) });
    if (ends === 'over' && !denied) {
      const past = await settle(bound.map((n) => n * 2 + 7), `${key}/over`);
      this.same('past the hold', [422, 'usage_exceeds_hold'], [past.status, past.json?.error]);
    }
    if (ends === 'release') {
      const answers = await send('ledger/release', () => system(this.base, 'ledger/release', this.name, { request, event: `${key}/end` }));
      return all('release', 200, denied ? hold : book.release(request, `${key}/end`, 'not_dispatched'), answers);
    }
    if (machine(item) && (BigInt(usage[0]) * usd('0.05')) % 3600n) this.tally('meter', 'rounded down');
    const answers = await send('ledger/settle', () => settle(usage));
    return all('settle', 200, denied ? hold : book.settle(request, `${key}/end`, usage), answers);
  }

  async computer({ key, size, seconds, runs, idle, copies }) {
    const { book } = this;
    this.starts ??= [];
    this.at = (this.at ?? 1_000_000) + idle;
    const control = async (at) => this.same('clock', 200, (await system(this.base, 'computers/control', this.name, { at, spare: true })).status);
    const post = (request, action) => call(this.base, '/v1/computers', this.name, { request, action });
    await control(this.at);
    let fee = 0n;
    let blocked = false;
    for (const [window, limit, reach] of START_LIMITS) {
      const n = this.starts.filter((s) => s > this.at - window).length + 1;
      if (n > limit * reach) blocked = true;
      const cents = n <= limit ? 0n : 2 * n <= 3 * limit ? 12n : n <= 2 * limit ? 15n : 20n;
      if (cents * 10n ** 10n > fee) fee = cents * 10n ** 10n;
    }
    const item = { kind: 'machine', size };
    const base = priceLines(item, [seconds]).reduce((n, l) => n + usd(l.amount), 0n);
    const answers = await Promise.all(Array.from({ length: copies }, () => post(key, { op: 'create', size, seconds, max_fee: '0.200000000000' })));
    const short = book.monthly < base ? base - book.monthly + fee : fee;
    const refusal = blocked ? [429, 'start_limit'] : fee > book.wallet ? [429, 'burst_needs_wallet'] : short > book.wallet ? [402, 'insufficient_funds'] : null;
    if (refusal) {
      this.tally('computers', refusal[1]);
      return answers.forEach((a) => this.same('start', refusal, [a.status, a.json?.error]));
    }
    this.starts.push(this.at);
    const record = { key, item, percent: 100n, chat: false, attempts: [], band: '1.00' };
    const hold = book.hold(record, base, fee);
    const history = (a) => a.json?.runs?.find((r) => r.id === key)?.receipts;
    for (const a of answers) this.same('start', [200, [hold]], [a.status, history(a)]);
    const used = Math.min(runs, seconds);
    this.at += runs;
    await control(this.at);
    const stopped = runs < seconds ? await post(`stop-${key}`, { op: 'stop', source: key }) : await call(this.base, '/v1/computers', this.name, null, 'GET');
    const receipt = book.settle(key, eventOf('vm-settle', key), [used], fee);
    if (fee) receipt.computer_fee = { start: text(fee) };
    this.tally('computers', fee ? `start fee ${text(fee).slice(0, 4)}` : 'free start');
    this.same('computer', [200, [hold, receipt]], [stopped.status, history(stopped)]);
    return this.same('computer balance', book.balance(), stopped.json?.balance);
  }

  // ---- power loss

  /// Waits until every account is here. Then the whole runtime dies with some requests in the middle.
  async cut({ chat: step }) {
    if (!step) {
      await this.shard.powerCut(this);
      return this.fired.clear();
    }
    const { book } = this;
    const commit = step.ending === 'commit';
    const plain = { ...step, ending: commit ? 'ok' : step.ending };
    if (commit) plain.crash = `reserve.hang${this.shard.rt.starts}`;
    const ask = this.remember(plain);
    let reached;
    const there = new Promise((r) => (reached = r));
    if (step.ending === 'sent') this.provider.beforeResponse.set(`${this.name}/${ask.key}#1`, () => { reached(); return new Promise(() => {}); });
    const verdict = book.decide(ask);
    const options = { scenario: this.scenario(plain), onLine: (line) => line.type === 'chunk' && reached() };
    let sent;
    await this.shard.powerCut(this, commit ? { last: () => { sent = this.send(ask, options); } } : { first: () => { sent = this.send(ask, options); return Promise.race([there, sent]); } });
    const answer = await sent;
    this.tally('power cuts', step.ending);
    // The new runtime does not know which crashes happened before.
    this.fired.clear();
    this.fired.add(ask.key);
    this.provider.beforeResponse.delete(`${this.name}/${ask.key}#1`);
    if (commit || verdict.answer !== 'open') return this.chat({ ...plain, ending: 'ok' });
    const request = (book.open(ask, verdict), book.requests.get(ask.key));
    if (request.state === 'denied') return this.repeat(ask);
    if (answer.lines.at(-1)?.type === 'receipt') this.differ('power cut', 'no ending', answer.lines.at(-1));
    const record = await this.lapsed(ask, plain, answer);
    if (!record) request.attempts.push({ attempt: `${ask.key}#1`, n: 1, route: ROUTES[step.model][0], outcome: 'dispatched' });
    return this.orphan(ask, { ...plain, record: record ?? 'completed' }, null, record && answer);
  }
}

/// The first values that differ, each with its path.
function leaves(expected, got, path = '$') {
  if (isDeepStrictEqual(expected, got)) return [];
  const deep = [expected, got].every((v) => v !== null && typeof v === 'object');
  if (!deep) return [{ path, expected: brief(expected), got: brief(got) }];
  return [...new Set([...Object.keys(expected), ...Object.keys(got)])].flatMap((k) => leaves(expected[k], got[k], `${path}.${k}`)).slice(0, 6);
}
const brief = (v) => (v === undefined ? 'nothing' : JSON.stringify(v, (_, x) => (typeof x === 'bigint' ? String(x) : x)).slice(0, 160));

/// All that the client saw except times and lines that carry only content or keep the connection open.
const reply = ({ status, headers, lines }) => ({
  status, content: headers?.['content-type'] ?? null, failure: headers?.['x-synthetic-failure'] ?? null,
  lines: lines.filter((l) => l.type !== 'chunk' && l.type !== 'keepalive').map(({ recv_ts: _, g_ts: __, ...line }) => ('status' in line ? { ...line, status: view(line.status) } : line)),
});
const bodyOf = (answer) => {
  const { recv_ts: _, ...body } = answer.body ?? {};
  return body;
};
const view = (status) => {
  if (!status) return status;
  const { forwarded: _, signal_aborted: __, remedy: ___, ...rest } = status;
  return rest;
};
