// Acceptance cases for M5 against the real local Worker, Durable Object and SQLite.
// Each case gets `t`: { rt, route, base(), acct(), provider, check(), note() }.
import { createHash } from 'node:crypto';
import { isDeepStrictEqual } from 'node:util';
import { call, chat, sleep, request } from './runtime.mjs';
import { now, startProvider } from './provider.mjs';

export const MODEL = 'deepseek-v4.1-flash-1214';
export const FIXTURES = [
  ['9007.199254740995', '9007.199254736195'],
  ['12500.000000000000', '12499.999999995200'],
  ['12500.000000000001', '12499.999999995201'],
];
export const X = FIXTURES[0][0];
export const USAGE = { input: 4000, output: 1000, cached: 0 };
export const HOLD = '0.001140000000';
export const CHARGE = '0.000760000000';
export const ZERO = '0.000000000000';

export const pico = (s) => {
  const [w, f] = s.split('.');
  return BigInt(w) * 10n ** 12n + BigInt(f);
};
export const usd = (p) => `${p / 10n ** 12n}.${String(p % 10n ** 12n).padStart(12, '0')}`;
export const minus = (a, ...b) => usd(b.reduce((s, x) => s - pico(x), pico(a)));
export const body = (request, extra = {}) => ({ request, model: MODEL, input_tokens: 4000, max_output_tokens: 2000, ...extra });
export const std = (extra = {}) => ({ '*': { usage: USAGE, ...extra } });
export const last = (r, type) => [...r.lines].reverse().find((l) => l.type === type);
/// The gateway's ledger event key for a request: `kind:` and the first 16 bytes of SHA-256.
export const eventKey = (kind, req) => `${kind}:${createHash('sha256').update(req).digest('hex').slice(0, 32)}`;
const median = (xs) => [...xs].sort((a, b) => a - b)[Math.floor(xs.length / 2)];

export async function fund(t, acct, source, amount, event = `grant-${source}`) {
  const r = await call(t.base(), '/system/ledger/credit', acct, { event, credit: { source, amount } });
  if (r.status !== 200) throw new Error(`credit ${acct}: ${r.status} ${r.text}`);
  return r.json;
}
export async function setPlan(t, acct, plan) {
  const r = await call(t.base(), '/system/plan', acct, {
    seat_price: '20.000000000000', members: 1, purchased: 1, burst_enabled: false, burst_cap: ZERO, ...plan,
  });
  if (r.status !== 200) throw new Error(`plan ${acct}: ${r.status} ${r.text}`);
  return r.json;
}
export const state = async (t, acct) => (await call(t.base(), '/system/ledger/state', acct, {})).json;
const status = async (t, acct, req) => (await call(t.base(), `/v1/requests/${req}`, acct, null, 'GET')).json;
export async function until(fn, ms = 8000, every = 100) {
  const end = now() + ms;
  for (;;) {
    const v = await fn();
    if (v || now() > end) return v;
    await sleep(every);
  }
}
/// A supplier-side attempt id without its account prefix.
export const att = (e) => e.attempt.slice(e.attempt.indexOf('/') + 1);
const starts = (t, from, req) => t.provider.since(from).filter((e) => e.ev === 'start' && att(e).startsWith(`${req}#`));
export const settleRows = (s) => s.entries.filter((e) => e.kind === 'settle').length;

function pendingChecks(t, s, cause, funded) {
  t.check(`pending with cause ${cause}`, s?.state === 'pending' && s.cause === cause, { state: s?.state, cause: s?.cause });
  t.check('no debit while pending', s?.debited === ZERO && !s.receipts.some((r) => r.status === 'settled'), s?.debited);
  t.check('disputed amount stays reserved', s?.disputed === HOLD && s.balance.held === HOLD, { disputed: s?.disputed, held: s?.balance.held });
  t.check('spendable excludes the reserved hold', s?.balance.spendable === minus(funded, HOLD), s?.balance.spendable);
  t.check('remedy shown with the disputed amount', s?.remedy?.includes(HOLD), s?.remedy);
}

// ---------- the binding and the M1 ledger ----------

export async function probe_int(t) {
  const r = await call(t.base(), '/system/probe/int', t.acct('probe'), { value: '9007199254740995' });
  const by = Object.fromEntries(r.json.stored.map((s) => [s.path, s]));
  t.check('raw workers-rs Integer binding stores 9007199254740995 as 9007199254740996', by.workers_rs_integer.text === '9007199254740996', by.workers_rs_integer);
  t.check('exact text binding stores 9007199254740995 as an integer', by.exact_text.text === '9007199254740995' && by.exact_text.type === 'integer', by.exact_text);
  t.check('an uncast read of that row returns a rounded JS float', r.json.exact_row_read_as_js_value.includes('Float(9007199254740996'), r.json.exact_row_read_as_js_value);
}

/// Runs the three M1 vectors. Returns per-fixture pass/fail so the lossy control can
/// assert the opposite pattern.
export async function m1_fixtures(t) {
  const accts = FIXTURES.map((_, i) => t.acct(`fx${i + 1}`));
  const per = FIXTURES.map(([credit, remaining]) => ({ credit, remaining, checks: [] }));
  const ck = (i, name, ok, observed) => per[i].checks.push({ name, pass: !!ok, observed });
  for (const [i, [credit]] of FIXTURES.entries()) await fund(t, accts[i], 'monthly', credit, 'grant');
  await t.rt.restart();
  for (const [i, [credit]] of FIXTURES.entries()) {
    const s = await state(t, accts[i]);
    ck(i, 'balance after reopen equals the credit', s.balance.monthly === credit && s.balance.spendable === credit, s.balance);
    const [row] = t.rt.persisted("SELECT e.monthly_available AS v, typeof(e.monthly_available) AS ty FROM entry e, account a WHERE e.event_key = 'grant' AND a.account = ?", accts[i]);
    ck(i, 'persisted credit row is the exact integer', row?.v === pico(credit) && row?.ty === 'integer', row && { v: String(row.v), type: row.ty });
  }
  const first = [];
  for (const [i, [, remaining]] of FIXTURES.entries()) {
    const h = await call(t.base(), '/v1/ledger/hold', accts[i], { request: 'cached', item: { kind: 'model', model: MODEL }, max: '0.000000004800' });
    ck(i, 'hold 0.000000004800 accepted', h.status === 200 && h.json.status === 'held', h.json?.status);
    const r = await call(t.base(), '/system/ledger/settle', accts[i], { request: 'cached', event: 'cached-done', usage: { tokens: { input: 0, output: 0, cached: 1 } } });
    first.push(r.text);
    ck(i, 'receipt charged.total is "0.000000004800"', r.json?.charged?.total === '0.000000004800', r.json?.charged?.total);
    ck(i, `receipt balance.monthly is "${remaining}"`, r.json?.balance?.monthly === remaining, r.json?.balance?.monthly);
    ck(i, `receipt balance.spendable is "${remaining}"`, r.json?.balance?.spendable === remaining, r.json?.balance?.spendable);
    const [p] = t.rt.persisted('SELECT SUM(e.monthly_available) AS v FROM entry e, account a WHERE a.account = ? GROUP BY a.account', accts[i]);
    ck(i, `persisted balance sums to ${remaining}`, p && usd(p.v) === remaining, p && usd(p.v));
  }
  await t.rt.restart();
  for (const [i, [, remaining]] of FIXTURES.entries()) {
    const r = await call(t.base(), '/system/ledger/settle', accts[i], { request: 'cached', event: 'cached-done', usage: { tokens: { input: 0, output: 0, cached: 1 } } });
    ck(i, 'replay after restart returns the byte-identical receipt', r.text === first[i], r.text === first[i] ? 'identical' : r.text);
    const stored = await call(t.base(), '/system/ledger/receipt', accts[i], { event: 'cached-done' });
    ck(i, 'stored receipt JSON is the same bytes', stored.text === first[i], stored.text.length);
    const s = await state(t, accts[i]);
    ck(i, 'balance unchanged by the replay', s.balance.monthly === remaining && s.balance.spendable === remaining && s.balance.held === ZERO, s.balance);
    ck(i, 'one stored settlement', settleRows(s) === 1, settleRows(s));
  }
  for (const f of per) f.pass = f.checks.every((c) => c.pass);
  return per;
}

/// #7: the last JavaScript-safe sequence, 2^53 - 1, is issued; the next receipt would pass
/// it, so every later write is refused with unsafe_integer and nothing is stored. Receipts
/// are read as raw text, because JSON.parse in the client would round a larger one.
export async function sequence_past_2_53(t) {
  const acct = t.acct('seq');
  const seqOf = (text) => text.match(/"sequence":(\d+)/)?.[1];
  await call(t.base(), '/system/probe/sequence', acct, { start: '9007199254740989' });
  await fund(t, acct, 'monthly', X, 'grant');
  const hold = (request, max) => call(t.base(), '/v1/ledger/hold', acct, { request, item: { kind: 'model', model: MODEL }, max });
  const h = await hold('seq-last', '0.000000004800');
  const before = await state(t, acct);
  const refused = [
    await hold('seq-next', '0.000000004800'),
    await call(t.base(), '/system/ledger/settle', acct, { request: 'seq-last', event: 'seq-last-done', usage: { tokens: { input: 0, output: 0, cached: 1 } } }),
  ];
  const replay = await hold('seq-last', '0.000000004800');
  const after = await state(t, acct);
  t.check('the hold gets sequence 9007199254740991, the last safe one', h.status === 200 && seqOf(h.text) === '9007199254740991', seqOf(h.text) ?? h.text);
  t.check('the next hold and the settlement are refused with unsafe_integer', refused.every((r) => r.status === 422 && r.json?.error === 'unsafe_integer'), refused.map((r) => `${r.status} ${r.text}`));
  t.check('replaying the last hold returns its receipt', replay.status === 200 && replay.text === h.text, replay.text);
  t.check('nothing was stored and the balance is unchanged', JSON.stringify(after) === JSON.stringify(before), [before.entries.length, after.entries.length]);
}

export async function numeric_wire_rejected(t) {
  const acct = t.acct('wire');
  const credit = await call(t.base(), '/system/ledger/credit', acct, '{"event":"g","credit":{"source":"monthly","amount":9007.199254740995}}');
  t.check('credit with a JSON number amount is rejected', credit.status === 400, credit.text);
  const hold = await call(t.base(), '/v1/ledger/hold', acct, `{"request":"r","item":{"kind":"model","model":"${MODEL}"},"max":0.0000000048}`);
  t.check('hold with a JSON number max is rejected', hold.status === 400, hold.text);
  const short = await call(t.base(), '/system/ledger/credit', acct, '{"event":"g","credit":{"source":"monthly","amount":"1.5"}}');
  t.check('a string without 12 decimals is rejected', short.status === 400, short.text);
  const s = await state(t, acct);
  t.check('nothing was written', s.entries.length === 0, s.entries.length);
}

/// T1 with each M1 vector: two holds race for the whole balance, then restart and replay.
export async function last_credit_race(t) {
  const per = [];
  const first = [];
  for (const [i, [credit, remaining]] of FIXTURES.entries()) {
    const acct = t.acct(`race${i + 1}`);
    await fund(t, acct, 'monthly', credit, 'grant');
    const hold = (req) => call(t.base(), '/v1/ledger/hold', acct, { request: req, item: { kind: 'model', model: MODEL }, max: credit });
    const [a, b] = await Promise.all([hold('race-a'), hold('race-b')]);
    const winner = a.json.status === 'held' ? 'race-a' : 'race-b';
    const loser = winner === 'race-a' ? b : a;
    const checks = [];
    const ck = (name, ok, observed) => checks.push({ name, pass: !!ok, observed });
    ck('exactly one hold wins', [a, b].filter((r) => r.json.status === 'held').length === 1, [a.json.status, b.json.status]);
    ck('the other is denied with spendable "0.000000000000"', loser.status === 402 && loser.json.spendable === ZERO, loser.json?.spendable);
    const r = await call(t.base(), '/system/ledger/settle', acct, { request: winner, event: `${winner}-done`, usage: { tokens: { input: 0, output: 0, cached: 1 } } });
    ck(`winner settles to ${remaining}`, r.json?.balance?.monthly === remaining && r.json.charged.total === '0.000000004800', r.json?.balance?.monthly);
    first.push({ acct, winner, receipt: r.text, loser: loser.text, loserReq: winner === 'race-a' ? 'race-b' : 'race-a' });
    per.push({ credit, remaining, checks });
  }
  await t.rt.restart();
  for (const [i, f] of first.entries()) {
    const ck = (name, ok, observed) => per[i].checks.push({ name, pass: !!ok, observed });
    const r = await call(t.base(), '/system/ledger/settle', f.acct, { request: f.winner, event: `${f.winner}-done`, usage: { tokens: { input: 0, output: 0, cached: 1 } } });
    ck('settle replay after restart is byte-identical', r.text === f.receipt, r.text === f.receipt ? 'identical' : r.text);
    // A used event key answers for itself, whatever the request it now names has become.
    const used = { event: `${f.winner}-done`, usage: { tokens: { input: 0, output: 0, cached: 1 } } };
    const reused = await Promise.all([
      call(t.base(), '/system/ledger/settle', f.acct, { ...used, request: f.loserReq }),
      call(t.base(), '/system/ledger/release', f.acct, { request: f.loserReq, event: used.event }),
      call(t.base(), '/system/ledger/settle', f.acct, { ...used, request: f.winner, usage: { tokens: { input: 0, output: 0, cached: 10 ** 13 } } }),
    ]);
    ck('its settle key conflicts on the denied request and on usage over the hold', reused.every((x) => x.status === 409 && x.json?.error === 'conflict'), reused.map((x) => [x.status, x.json?.error ?? x.json?.status]));
    const again = await call(t.base(), '/v1/ledger/hold', f.acct, { request: f.loserReq, item: { kind: 'model', model: MODEL }, max: per[i].credit });
    ck('the losing hold replays as the same denial', again.status === 402 && again.text === f.loser, again.status);
    const s = await state(t, f.acct);
    ck('totals unchanged after restart', s.balance.monthly === per[i].remaining && s.balance.held === ZERO, s.balance);
    ck('one stored settlement', settleRows(s) === 1, settleRows(s));
  }
  for (const f of per) f.pass = f.checks.every((c) => c.pass);
  return per;
}

export async function gateway_last_credit_race(t) {
  const acct = t.acct('grace');
  await fund(t, acct, 'monthly', '0.001140000000');
  const from = t.provider.log.length;
  const sc = { scenario: std({ chunks: 3, pause_ms: 100 }) };
  const [a, b] = await Promise.all([chat(t.base(), acct, body('g-a'), sc), chat(t.base(), acct, body('g-b'), sc)]);
  const ok = [a, b].filter((r) => r.status === 200);
  const denied = [a, b].find((r) => r.status === 402);
  t.check('one request streams, the other is denied before any supplier call', ok.length === 1 && denied?.body?.receipt?.status === 'denied', [a.status, b.status]);
  t.check('the winner settles 0.000760 and leaves 0.000380', last(ok[0], 'receipt')?.receipt.balance.spendable === '0.000380000000', last(ok[0], 'receipt')?.receipt.balance);
  const loserReq = a.status === 402 ? 'g-a' : 'g-b';
  t.check('no supplier attempt for the denied request', starts(t, from, loserReq).length === 0, loserReq);
}

// ---------- T3 replayed on the M5 gateway ----------

/// One streamed request per M1 vector through the gateway, then a restart and a retry of
/// each. Returns per-vector results like `m1_fixtures`.
export async function gateway_vectors(t) {
  const per = FIXTURES.map(([credit]) => ({ credit, remaining: minus(credit, CHARGE), checks: [] }));
  const first = [];
  for (const [i, f] of per.entries()) {
    const ck = (name, ok, observed) => f.checks.push({ name, pass: !!ok, observed });
    const acct = t.acct(`vec${i + 1}`);
    await fund(t, acct, 'monthly', f.credit);
    const r = await chat(t.base(), acct, body('vec-1'), { scenario: std({ chunks: 3, pause_ms: 50 }) });
    const receipt = last(r, 'receipt')?.receipt;
    ck('hold leaves the exact spendable amount', last(r, 'accepted')?.hold?.balance?.spendable === minus(f.credit, HOLD), last(r, 'accepted')?.hold?.balance?.spendable);
    ck(`receipt balance.spendable is "${f.remaining}"`, receipt?.balance.spendable === f.remaining, receipt?.balance.spendable);
    const [p] = t.rt.persisted('SELECT SUM(e.monthly_available) AS v FROM entry e, account a WHERE a.account = ? GROUP BY a.account', acct);
    ck(`persisted balance sums to ${f.remaining}`, p && usd(p.v) === f.remaining, p && usd(p.v));
    first.push({ acct, receipts: (await status(t, acct, 'vec-1'))?.receipts });
  }
  await t.rt.restart();
  for (const [i, f] of per.entries()) {
    const ck = (name, ok, observed) => f.checks.push({ name, pass: !!ok, observed });
    const from = t.provider.log.length;
    const again = await chat(t.base(), first[i].acct, body('vec-1'), { scenario: std() });
    ck('retry after restart returns the same receipts', again.status === 200 && JSON.stringify(again.body?.receipts) === JSON.stringify(first[i].receipts), again.status);
    ck('retry starts no supplier work', starts(t, from, 'vec-1').length === 0, null);
    const st = await state(t, first[i].acct);
    ck('totals unchanged and one settlement', st.balance.spendable === f.remaining && settleRows(st) === 1, st.balance);
  }
  for (const f of per) f.pass = f.checks.every((c) => c.pass);
  return per;
}

export async function t3_incremental(t) {
  const acct = t.acct('inc');
  await fund(t, acct, 'monthly', X);
  const from = t.provider.log.length;
  const r = await chat(t.base(), acct, body('inc-1'), { scenario: std({ chunks: 8, pause_ms: 250 }) });
  const produced = t.provider.since(from).filter((e) => e.ev === 'chunk' && att(e) === 'inc-1#1');
  const chunks = r.lines.filter((l) => l.type === 'chunk');
  const lastProduced = Math.max(...produced.map((e) => e.p_ts));
  t.check('first chunk reaches the client before the supplier produces the last', chunks[0]?.recv_ts < lastProduced, { lead_ms: lastProduced - chunks[0]?.recv_ts });
  t.check('all 8 chunks in order', chunks.map((c) => c.seq).join() === '1,2,3,4,5,6,7,8', chunks.length);
  const receipt = last(r, 'receipt')?.receipt;
  t.check('one receipt of 0.000760000000', receipt?.charged.total === CHARGE, receipt?.charged);
  t.check('balance exact through the gateway', receipt?.balance.spendable === minus(X, CHARGE), receipt?.balance.spendable);
  t.note({ ttfb_ms: chunks[0].recv_ts - r.sent_ts, relay_p50_ms: median(chunks.map((c) => c.recv_ts - c.p_ts)) });
}

export async function t3_slow_reader(t) {
  const acct = t.acct('slow');
  await fund(t, acct, 'monthly', X);
  const from = t.provider.log.length;
  // Proxy runs have had up to 28 MiB in flight. A single buffer refill can skew a
  // 16 MiB sample. Bound the backlog and measure 96 MiB after the 32 MiB warm-up.
  const mib = 1024 * 1024;
  const bytes = 65536;
  const chunks = 2048;
  const warmup = 512;
  const rate = 8 * mib;
  const r = await chat(t.base(), acct, body('slow-1'), { scenario: std({ chunks, bytes }), readRate: rate });
  const produced = t.provider.since(from).filter((e) => e.ev === 'chunk' && att(e) === 'slow-1#1');
  const received = r.lines.filter((l) => l.type === 'chunk');
  const ordered = (events) => events.length === chunks && events.every((e, i) => e.seq === i + 1);
  t.check('all chunks produced and delivered in order', r.status === 200 && ordered(produced) && ordered(received) && r.chunks === chunks,
    { status: r.status, produced: produced.length, delivered: r.chunks });
  const rates = (end) => {
    const span = (end - 1 - warmup) * bytes / mib;
    const providerMs = produced[end - 1]?.p_ts - produced[warmup]?.p_ts;
    const clientMs = received[end - 1]?.recv_ts - received[warmup]?.recv_ts;
    return { provider_mib_s: span * 1000 / providerMs, client_mib_s: span * 1000 / clientMs };
  };
  const throttled = ({ provider_mib_s: supplier, client_mib_s: client }) =>
    supplier > 0 && client > 0 && supplier <= 1.2 * client && client <= 1.1 * rate / mib;
  const prior = { provider_mib_s: 10.042531536364256, client_mib_s: 6.153224914792257 };
  t.check('the rate gate rejects the recorded proxy overrun', !throttled(prior), prior);
  const steady = rates(chunks);
  t.check('a slow client throttles the supplier to its own rate', throttled(steady), steady);
  let j = 0;
  let inflight = 0;
  const backlog = {};
  for (const [k, p] of produced.entries()) {
    while (j < received.length && received[j].recv_ts <= p.p_ts) j += 1;
    inflight = Math.max(inflight, k + 1 - j);
    if (k === warmup || k === 767 || k === chunks - 1) backlog[p.seq] = (k + 1 - j) * bytes / mib;
  }
  const peak = inflight * bytes / mib;
  t.check('the supplier never gets more than 32 MiB ahead', inflight <= warmup, peak);
  const receipts = r.lines.filter((l) => l.type === 'receipt');
  const charged = receipts[0]?.receipt?.charged?.total;
  t.check('one receipt', receipts.length === 1 && charged === CHARGE, { count: receipts.length, charged });
  const saved = await status(t, acct, 'slow-1');
  const starts = t.provider.since(from).filter((e) => e.ev === 'start' && e.attempt === `${acct}/slow-1#1`);
  t.check('one base attempt and the stored settlement match the stream',
    starts.length === 1 && starts[0].model === MODEL && saved.state === 'settled' && saved.band === '1.00'
    && saved.attempts.length === 1 && saved.attempts[0].outcome === 'completed'
    && saved.receipts.length === 2 && isDeepStrictEqual(saved.receipts[1], receipts[0]?.receipt));
  const metrics = {
    http: r.status, starts: starts.length, chunks: r.chunks, charged, band: saved.band,
    attempts: saved.attempts.map((a) => [a.n, a.route, a.outcome]),
    ledger: saved.receipts.map((s) => [s.sequence, s.status]), debited: saved.debited, held: saved.balance.held,
    reader_target_mib_s: rate / mib, first_16_mib_after_warmup: rates(768), steady_96_mib: steady,
    in_flight_mib_at_chunk: backlog, max_in_flight_mib: peak,
  };
  t.note(metrics);
  console.log(`slow-reader ${t.route} ${JSON.stringify(metrics)}`);
}

async function disconnect(t, acct, req, scenario, dropAfter, fault) {
  const from = t.provider.log.length;
  const r = await chat(t.base(), acct, body(req), { scenario, dropAfter, fault });
  const close = await until(() => t.provider.since(from).find((e) => e.ev === 'close' && att(e) === `${req}#1`), 12000);
  const s = await until(async () => {
    const s = await status(t, acct, req);
    return s?.state === 'pending' ? s : null;
  }, 12000);
  return { r, close, s, produced: t.provider.since(from).filter((e) => e.ev === 'chunk' && att(e) === `${req}#1`).length };
}

export async function t3_disconnect(t) {
  const acct = t.acct('disc');
  await fund(t, acct, 'monthly', X);
  const { r, close, s, produced } = await disconnect(t, acct, 'disc-1', std({ chunks: 20, pause_ms: 200 }), 3);
  t.check('supplier stops after the client leaves', close && produced < 20, { produced, after: close?.after });
  t.check('gateway forwarded more chunks than the client received', s?.forwarded > r.chunks, { forwarded: s?.forwarded, delivered: r.chunks });
  t.check('request.signal had not fired when the gateway found the client gone', s?.signal_aborted === false, s?.signal_aborted);
  pendingChecks(t, s, 'client_gone', X);
  t.note({ detect_ms: close ? close.t - r.dropped_ts : null });
}

/// Ten disconnects per path. Across both paths this is the 20 events of GN02-M2 finding 1.
export async function abort_signals(t) {
  const acct = t.acct('abort');
  await fund(t, acct, 'monthly', X);
  await setPlan(t, acct, { seat_price: '250.000000000000' });
  const events = [];
  for (let i = 1; i <= 10; i++) {
    const { r, s } = await disconnect(t, acct, `abort-${i}`, std({ chunks: 20, pause_ms: 100 }), 2);
    events.push({ signal_aborted: s?.signal_aborted, forwarded: s?.forwarded, delivered: r.chunks, state: s?.state });
  }
  t.check('every disconnect ends pending with no debit', events.every((e) => e.state === 'pending'), events.map((e) => e.state));
  t.check('request.signal fired ahead of the gateway in 0 of 10', events.filter((e) => e.signal_aborted !== false).length === 0, events.map((e) => e.signal_aborted));
  t.check('forwarded exceeds delivered in every event', events.every((e) => e.forwarded > e.delivered), events.map((e) => `${e.forwarded}>${e.delivered}`));
  t.note({ events });
}

/// The client leaves after chunk 1 and the supplier is silent for 6 s. The keepalive alone decides which comes first: that
/// the gateway notices, or that the supplier completes.
export async function t3_silence_keepalive(t) {
  const acct = t.acct('kal');
  await fund(t, acct, 'monthly', X);
  const on = await disconnect(t, acct, 'kal-on', std({ chunks: 4, gaps: { 2: 6000 }, on_close: 'finish' }), 1);
  const onMs = on.close ? on.close.t - on.r.dropped_ts : null;
  t.check('with timer keepalive the supplier stops within 3.5 s of the drop', onMs != null && onMs < 3500 && on.produced === 1, { supplier_stop_after_drop_ms: onMs, produced: on.produced });
  pendingChecks(t, on.s, 'client_gone', X);

  // Only the usage follows the silence. The gateway writes nothing to the client for it, so it settles before any write can
  // fail. Another chunk here would race its own failed write against the settlement.
  const off = await chat(t.base(), acct, body('kal-off'), { scenario: std({ chunks: 1, usage_ms: 6000 }), dropAfter: 1, fault: 'no-keepalive' });
  const left = await status(t, acct, 'kal-off');
  t.check('without writes the request stays active and keeps its hold', left?.state === 'active' && left.debited === ZERO
    && left.balance.held === usd(2n * pico(HOLD)) && left.balance.spendable === minus(X, HOLD, HOLD), { state: left?.state, balance: left?.balance });
  const s = await until(async () => {
    const s = await status(t, acct, 'kal-off');
    return s && s.state !== 'active' ? s : null;
  }, 14000);
  const offMs = s ? now() - off.dropped_ts : null;
  t.check('without writes nothing notices for 6 s', offMs != null && offMs >= 5500, { ended_after_drop_ms: offMs });
  t.check('without writes the undelivered output is charged in full', s?.state === 'settled' && s.debited === CHARGE, { state: s?.state, cause: s?.cause, debited: s?.debited });
  const one = await state(t, acct);
  t.check('that is one charge, and the other request keeps its hold', settleRows(one) === 1 && one.balance.held === HOLD
    && one.balance.spendable === minus(X, HOLD, CHARGE), { settled: settleRows(one), balance: one.balance });

  // The supplier completed the first request although nobody listened.
  await until(() => t.provider.attempts.get(`${acct}/kal-on#1`)?.evidence().state === 'completed');
  const runs = [];
  for (let i = 0; i < 2; i++) runs.push((await call(t.base(), '/system/reconcile', acct, {})).json);
  t.check('reconciliation charges the first request once and leaves the settled one alone', runs[0]?.length === 1 && runs[0][0].request === 'kal-on'
    && runs[0][0].result?.applied === true && runs[0][0].result.receipt.charged.total === CHARGE && runs[1]?.length === 0, runs);
  const both = await state(t, acct);
  t.check('each request is charged once and no hold remains', settleRows(both) === 2 && both.balance.held === ZERO
    && both.balance.spendable === minus(X, CHARGE, CHARGE), { settled: settleRows(both), balance: both.balance });
  t.note({ supplier_stop_after_drop_ms: onMs, settled_after_drop_ms: offMs });
}

export async function t3_cancel(t) {
  const acct = t.acct('cancel');
  await fund(t, acct, 'monthly', X);
  const from = t.provider.log.length;
  let cancel_ts;
  const r = await chat(t.base(), acct, body('cancel-1'), {
    scenario: std({ chunks: 20, pause_ms: 200 }),
    onLine: (l, out) => {
      if (l.type === 'chunk' && out.chunks === 3) {
        cancel_ts = now();
        call(t.base(), '/v1/cancel', acct, { request: 'cancel-1' });
      }
    },
  });
  const end = last(r, 'pending');
  t.check('stream ends with cause cancelled', end?.cause === 'cancelled', end?.cause);
  t.check('stream ends within one renewal interval of the cancel', r.end_ts - cancel_ts < 1600, { ms: r.end_ts - cancel_ts });
  const close = await until(() => t.provider.since(from).find((e) => e.ev === 'close' && att(e) === 'cancel-1#1'), 3000);
  t.check('supplier stopped', !!close && close.after < 20, close);
  pendingChecks(t, await status(t, acct, 'cancel-1'), 'cancelled', X);
}

export async function t3_reload_after_settlement(t) {
  const acct = t.acct('reload');
  await fund(t, acct, 'monthly', X);
  const r = await chat(t.base(), acct, body('reload-1'), {
    scenario: std({ chunks: 3, pause_ms: 50 }),
    onLine: (l) => l.type === 'receipt' && t.rt.kill(),
  });
  const streamed = last(r, 'receipt')?.receipt;
  await sleep(300);
  await t.rt.start();
  const s = await status(t, acct, 'reload-1');
  const stored = s?.receipts.find((x) => x.status === 'settled');
  t.check('settled receipt survives SIGKILL right after the receipt line', JSON.stringify(stored) === JSON.stringify(streamed), { stored, streamed });
  t.check('balance survives', s?.balance.spendable === minus(X, CHARGE), s?.balance.spendable);
  const from = t.provider.log.length;
  const again = await chat(t.base(), acct, body('reload-1'), { scenario: std() });
  t.check('a retry of the same request returns its recorded receipts', again.status === 200 && JSON.stringify(again.body?.receipts) === JSON.stringify(s.receipts), { status: again.status, body: again.body, receipts: s.receipts });
  t.check('the retry starts no supplier work', starts(t, from, 'reload-1').length === 0, starts(t, from, 'reload-1').length);
  const changed = await chat(t.base(), acct, body('reload-1', { input_tokens: 4001 }), { scenario: std() });
  t.check('a changed payload under the same key conflicts', changed.status === 409, changed.status);
}

export async function t3_crash_mid_stream(t) {
  const acct = t.acct('crash');
  await fund(t, acct, 'monthly', X);
  const from = t.provider.log.length;
  await chat(t.base(), acct, body('crash-1'), {
    scenario: std({ chunks: 20, pause_ms: 200 }),
    onLine: (l, out) => l.type === 'chunk' && out.chunks === 3 && t.rt.kill(),
  }).catch(() => null);
  const killed = t.rt.killed_at;
  await sleep(300);
  await t.rt.start();
  const firstRead = await status(t, acct, 'crash-1');
  const s = await until(async () => {
    const s = await status(t, acct, 'crash-1');
    return s?.state === 'pending' ? s : null;
  }, 10000);
  t.check('the lease alarm recovers the orphan after restart', s?.cause === 'lease_expired', { first_read: firstRead?.state, recovered_after_kill_ms: s ? now() - killed : null });
  t.check('supplier stopped when the runtime died', t.provider.since(from).some((e) => e.ev === 'close' && att(e) === 'crash-1#1'), null);
  pendingChecks(t, s, 'lease_expired', X);
}

// ---------- T6 routing and interruption ----------

export async function t6_reroute(t) {
  const acct = t.acct('reroute');
  await fund(t, acct, 'monthly', X);
  const from = t.provider.log.length;
  const r = await chat(t.base(), acct, body('rr-1'), { scenario: { 'syn-a': { reject: true }, '*': { usage: USAGE, chunks: 3 } } });
  const s = await status(t, acct, 'rr-1');
  const a = s.attempts.map((x) => `${x.attempt}:${x.route}:${x.outcome}`);
  t.check('two attempt IDs for one customer request', a.join() === 'rr-1#1:syn-a:refused,rr-1#2:syn-b:completed', a);
  t.check('the stream comes from the replacement route', r.lines[0]?.attempt === 'rr-1#2' && r.chunks === 3, r.lines[0]?.attempt);
  t.check('one debit', s.receipts.filter((x) => x.status === 'settled').length === 1 && s.debited === CHARGE, s.debited);
  t.check('balance exact', s.balance.spendable === minus(X, CHARGE), s.balance.spendable);
  const routes = t.provider.since(from).filter((e) => e.ev === 'start').map((e) => e.route);
  t.check('a route with different tool behavior is never used', !routes.includes('syn-x'), routes);
  t.check('a supplier refusal adds no burst band', r.lines[0]?.band === '1.00', r.lines[0]?.band);
}

export async function t6_all_refuse(t) {
  const acct = t.acct('norefuse');
  await fund(t, acct, 'monthly', X);
  const r = await chat(t.base(), acct, body('nr-1'), { scenario: { '*': { reject: true } } });
  t.check('supply error with a retry time', r.status === 503 && r.body?.type === 'no_supply' && r.body.retry_after_ms > 0, r.body);
  t.check('hold released as not_dispatched', r.body?.receipt?.status === 'released' && r.body.receipt.reason === 'not_dispatched', r.body?.receipt?.status);
  const s = await status(t, acct, 'nr-1');
  t.check('full hold returned exactly', s.balance.spendable === X && s.balance.held === ZERO && s.debited === ZERO, s.balance);
}

/// Roadmap §9 permits one compatible replacement. Each route has a separate
/// supplier and evidence store. X has incompatible tools and must not use a turn.
export async function t6_one_replacement(t) {
  const suppliers = new Map();
  const vars = t.rt.vars;
  const configure = async (ids) => {
    const routes = ids.map((id) => ({
      id, model: MODEL, terms: 'synthetic-v1', tools: id === 'syn-x' ? 'no-tools' : 'openai-v1',
      url: `http://127.0.0.1:${suppliers.get(id).port}/${id}`,
    }));
    t.rt.vars = { ...vars, ROUTES: JSON.stringify(routes) };
    await t.rt.restart();
  };
  try {
    for (const id of ['syn-a', 'syn-x', 'syn-b', 'syn-c']) suppliers.set(id, await startProvider(0));

    // A previous configuration sent work to C. Its final usage is available only through evidence.
    const prior = t.acct('prior-c');
    await configure(['syn-c']);
    await fund(t, prior, 'monthly', X);
    await chat(t.base(), prior, body('prior'), { scenario: std({ no_usage: true }) });
    t.check('C completed the earlier request without returning usage', (await status(t, prior, 'prior')).cause === 'missing_usage');
    await configure([...suppliers.keys()]);
    const rec = await call(t.base(), '/system/reconcile', prior, {});
    const evidence = suppliers.get('syn-c').log.filter((e) => e.ev === 'evidence').map((e) => e.attempt);
    t.check('reconciliation still reaches C outside the dispatch limit',
      evidence.join() === `${prior}/prior#1` && rec.json[0]?.result?.receipt?.charged.total === CHARGE, evidence);

    const acct = t.acct('two-refusals');
    const req = body('limit');
    await fund(t, acct, 'monthly', X);
    const scenario = { 'syn-a': { reject: true }, 'syn-b': { reject: true } };
    const r = await chat(t.base(), acct, req, { scenario });
    const first = await status(t, acct, req.request);
    const { entries } = await state(t, acct);
    const kinds = entries.map((e) => e.kind);
    t.check('two refusals return a supply error and retry time',
      r.status === 503 && r.body?.type === 'no_supply' && r.body.retry_after_ms === 30_000, [r.status, r.body?.retry_after_ms]);
    t.check('only the two qualified refusals were recorded',
      first.attempts.map((a) => `${a.attempt}:${a.route}:${a.outcome}`).join() === 'limit#1:syn-a:refused,limit#2:syn-b:refused', first.attempts);
    t.check('one release and no settlement', kinds.join() === 'credit,hold,release' && first.state === 'released'
      && r.body?.receipt?.reason === 'not_dispatched' && isDeepStrictEqual(r.body.receipt, first.receipts[1]), kinds);
    t.check('the entire hold returned without a debit or premium', first.debited === ZERO && first.balance.spendable === X
      && first.balance.monthly === X && first.balance.wallet === ZERO && first.balance.held === ZERO, first.balance);

    for (const phase of ['retry', 'restart']) {
      if (phase === 'restart') await t.rt.restart();
      const retry = await chat(t.base(), acct, req, { scenario: std() });
      const current = await status(t, acct, req.request);
      const { state: saved, debited, balance } = current;
      t.check(`${phase} returns the same release without new work`,
        retry.status === 200 && retry.body?.type === 'known' && retry.body.state === 'released'
          && isDeepStrictEqual(retry.body.receipts, first.receipts) && isDeepStrictEqual(current, first)
          && isDeepStrictEqual((await state(t, acct)).entries, entries),
        { state: saved, debited, spendable: balance.spendable });
    }
    const received = [...suppliers].flatMap(([id, supplier]) => supplier.log
      .filter((e) => e.ev === 'start').map((e) => [id, e.attempt]));
    t.check('only A and B received the request, once each', isDeepStrictEqual(received, [
      ['syn-a', `${acct}/limit#1`], ['syn-b', `${acct}/limit#2`], ['syn-c', `${prior}/prior#1`],
    ]), received);
    t.note({ received, http: r.status, retry_ms: r.body?.retry_after_ms, debited: first.debited, kinds, balance: first.balance });
  } finally {
    t.rt.vars = vars;
    await Promise.all([...suppliers.values()].map((p) => p.close()));
    await t.rt.restart();
  }
}

async function uncertain(t, name, scenario, expectStatus) {
  // `name` doubles as the request prefix; a case may call this more than once.
  const acct = t.acct(name);
  await fund(t, acct, 'monthly', X);
  const from = t.provider.log.length;
  const r = await chat(t.base(), acct, body(`${name}-1`), { scenario });
  const s = await until(async () => {
    const s = await status(t, acct, `${name}-1`);
    return s?.state === 'pending' ? s : null;
  }, 8000);
  const routes = t.provider.since(from).filter((e) => e.ev === 'start').map((e) => e.route);
  t.check('never rerouted after uncertain work', routes.length === 1 && routes[0] === 'syn-a', routes);
  if (expectStatus) t.check(`client gets ${expectStatus} with the pending status`, r.status === expectStatus && r.body?.type === 'pending', r.status);
  return { acct, r, s };
}

export async function t6_timeout_then_reconcile(t) {
  const { acct, s } = await uncertain(t, 'tmo', { 'syn-a': { hang_ms: 2500, on_close: 'finish', chunks: 2, usage: USAGE } }, 502);
  pendingChecks(t, s, 'upstream_uncertain', X);
  await until(() => t.provider.attempts.get(`${acct}/tmo-1#1`)?.evidence().state === 'completed', 4000);
  const rec = await call(t.base(), '/system/reconcile', acct, {});
  const mine = rec.json.find((x) => x.request === 'tmo-1');
  t.check('reconciliation settles from the supplier record', mine?.result?.applied === true && mine.result.receipt.charged.total === CHARGE, mine);
  const again = await call(t.base(), '/system/reconcile/apply', acct, { request: 'tmo-1', evidence: { kind: 'completed', attempt: 'tmo-1#1', model: MODEL, usage: { tokens: USAGE } } });
  t.check('a second reconciliation changes nothing', again.json?.applied === false && JSON.stringify(again.json.receipt) === JSON.stringify(mine?.result?.receipt), again.json?.applied);
  const after = await status(t, acct, 'tmo-1');
  t.check('one debit after reconciliation', after.state === 'settled' && after.debited === CHARGE && after.balance.spendable === minus(X, CHARGE), after.balance);
  t.check('one stored settlement', settleRows(await state(t, acct)) === 1, null);
}

/// A supplier that takes the evidence question and never answers must not keep the money of requests at other suppliers.
export async function t6_silent_evidence(t) {
  const acct = t.acct('silentev');
  await fund(t, acct, 'monthly', X);
  await setPlan(t, acct, { seat_price: '100.000000000000' });
  const all = [1, 2, 3, 4, 5, 6, 7, 8].map((n) => `ev-${n}`);
  const lost = std({ chunks: 2, no_usage: true });
  for (const request of all.slice(0, 7)) await chat(t.base(), acct, body(request), { scenario: lost });
  await chat(t.base(), acct, body('ev-8'), { scenario: { ...lost, 'syn-a': { reject: true } } });
  const states = async () => (await Promise.all(all.map(async (request) => (await status(t, acct, request)).state))).join();
  const seven = Array(7).fill('pending').join();
  t.check('eight requests wait for evidence, the last one at another supplier', await states() === `${seven},pending`, await states());

  const from = t.provider.log.length;
  const answers = Promise.withResolvers();
  const silent = all.slice(0, 7).map((request) => `${acct}/${request}#1`);
  for (const id of silent) t.provider.beforeResponse.set(id, () => answers.promise);
  try {
    const rec = await call(t.base(), '/system/reconcile', acct, {}).catch((e) => ({ error: String(e) }));
    t.check('reconciliation ends although one supplier is silent', rec.status === 200, rec.error ?? rec.text);
    const asked = t.provider.since(from).filter((e) => e.ev === 'evidence').map(att);
    t.check('after six questions without an answer, the other supplier comes first', asked.slice(6).join() === 'ev-8#2,ev-7#1', asked);
    t.check('the request at the other supplier is settled, the others stay pending', await states() === `${seven},settled`, await states());
    const { balance } = await state(t, acct);
    t.check('one charge, and only the holds without evidence remain', balance.held === usd(7n * pico(HOLD)) && balance.spendable === minus(X, ...Array(7).fill(HOLD), CHARGE), balance);
  } finally {
    for (const id of silent) t.provider.beforeResponse.delete(id);
    answers.resolve();
  }
  await call(t.base(), '/system/reconcile', acct, {});
  const after = await state(t, acct);
  t.check('once the supplier answers again, the others settle too', settleRows(after) === 8 && after.balance.held === ZERO && after.balance.spendable === minus(X, ...Array(8).fill(CHARGE)), after.balance);
}

/// A stuck question must not keep the money of the requests after it at the same supplier. Every run starts with the same
/// request, so a run that gives up on the supplier there would never reach the others.
export async function t6_stuck_evidence(t) {
  const acct = t.acct('stuckev');
  await fund(t, acct, 'monthly', X);
  await setPlan(t, acct, { seat_price: '100.000000000000' });
  const all = [1, 2, 3, 4, 5, 6, 7, 8].map((n) => `sq-${n}`);
  for (const request of all) await chat(t.base(), acct, body(request), { scenario: std({ chunks: 2, no_usage: true }) });
  const states = async () => (await Promise.all(all.map(async (request) => (await status(t, acct, request)).state))).join();
  const six = Array(6).fill('pending').join();
  t.check('eight requests wait for evidence of one supplier', await states() === `${six},pending,pending`, await states());

  // As many stuck questions as a Worker can have open. The answer for the seventh comes later than a stream's first byte may.
  const from = t.provider.log.length;
  const answers = Promise.withResolvers();
  const ids = all.map((request) => `${acct}/${request}#1`);
  for (const id of ids.slice(0, 6)) t.provider.beforeResponse.set(id, () => answers.promise);
  t.provider.beforeResponse.set(ids[6], () => sleep(2200));
  try {
    const rec = await call(t.base(), '/system/reconcile', acct, {}).catch((e) => ({ error: String(e) }));
    t.check('reconciliation ends and reports each request in order', rec.status === 200 && rec.json.map((x) => x.request).join() === all.join(), rec.error ?? rec.text);
    const asked = t.provider.since(from).filter((e) => e.ev === 'evidence').map((e) => e.attempt).sort();
    t.check('one run asks about every request once', asked.join() === ids.join(), asked);
    t.check('the requests behind the stuck ones settle in that run', await states() === `${six},settled,settled`, await states());
    const { balance } = await state(t, acct);
    t.check('two charges, and only the stuck holds remain', balance.held === usd(6n * pico(HOLD)) && balance.spendable === minus(X, ...Array(6).fill(HOLD), CHARGE, CHARGE), balance);
  } finally {
    for (const id of ids) t.provider.beforeResponse.delete(id);
    answers.resolve();
  }
  await call(t.base(), '/system/reconcile', acct, {});
  const after = await state(t, acct);
  t.check('once the supplier answers, the stuck ones settle too', settleRows(after) === 8 && after.balance.held === ZERO && after.balance.spendable === minus(X, ...Array(8).fill(CHARGE)), after.balance);
}

export async function t6_uncertain_status(t) {
  const a = await uncertain(t, 'u500', { 'syn-a': { status: 500 } }, 502);
  pendingChecks(t, a.s, 'upstream_uncertain', X);
  // A 503 that does not say work never started is not a definitive refusal.
  const b = await uncertain(t, 'u503', { 'syn-a': { status: 503 } }, 502);
  pendingChecks(t, b.s, 'upstream_uncertain', X);
}

export async function t6_partial_stream(t) {
  const { acct, s, r } = await uncertain(t, 'part', { 'syn-a': { chunks: 8, pause_ms: 50, die_after: 3, usage: USAGE } });
  t.check('client keeps every forwarded chunk and the request ID', r.chunks > 0 && r.chunks === s?.forwarded && last(r, 'pending')?.status?.request === 'part-1', { delivered: r.chunks, forwarded: s?.forwarded });
  pendingChecks(t, s, 'stream_broken', X);
  const rec = await call(t.base(), '/system/reconcile', acct, {});
  const mine = rec.json.find((x) => x.request === 'part-1');
  t.check('partial evidence stays pending: the partial-charge formula is reserved', mine?.result?.applied === false && mine.result.state === 'pending', mine?.result);
}

/// A supplier that stops in the middle of an answer and keeps the connection open. The shipped limit is 120 s, here it is 1.5 s.
export async function t6_silent_mid_answer(t) {
  const { vars } = t.rt;
  const limit = 1500;
  t.rt.vars = { ...vars, STREAM_SILENCE_TIMEOUT_MS: String(limit) };
  await t.rt.restart();
  try {
    const from = t.provider.log.length;
    const moving = t.acct('moving');
    await fund(t, moving, 'monthly', X);
    const [{ acct, r, s }, slow] = await Promise.all([
      uncertain(t, 'midmute', { 'syn-a': { chunks: 4, gaps: { 3: 8000 }, on_close: 'finish', usage: USAGE } }),
      chat(t.base(), moving, body('moving-1'), { scenario: std({ chunks: 6, pause_ms: 700 }) }),
    ]);
    const silence = r.end_ts - r.lines.findLast((l) => l.type === 'chunk').recv_ts;
    t.check('the stream ends at the limit', silence >= limit - 100 && silence < limit + 2000, silence);
    t.check('the client keeps both pieces and gets pending as the last line', r.chunks === 2 && r.lines.at(-1)?.type === 'pending' && r.lines.at(-1).cause === 'upstream_uncertain'
      && r.lines.at(-1).status?.state === 'pending', r.lines.at(-1));
    pendingChecks(t, s, 'upstream_uncertain', X);
    const closed = await until(() => t.provider.since(from).find((e) => e.ev === 'close' && att(e) === 'midmute-1#1'), 2000);
    t.check('the supplier call is aborted', closed?.after === 2, closed);

    await until(() => t.provider.attempts.get(`${acct}/midmute-1#1`)?.evidence().state === 'completed', 12000);
    for (let i = 0; i < 2; i++) await call(t.base(), '/system/reconcile', acct, {});
    const after = await state(t, acct);
    t.check('reconciliation leaves one debit and no hold', settleRows(after) === 1 && after.balance.held === ZERO && after.balance.spendable === minus(X, CHARGE), after.balance);
    t.check('no second supplier is asked', starts(t, from, 'midmute-1').map((e) => e.route).join() === 'syn-a', starts(t, from, 'midmute-1'));

    const pieces = slow.lines.filter((l) => l.type === 'chunk');
    const took = pieces.at(-1)?.recv_ts - pieces[0]?.recv_ts;
    t.check('an answer that pauses for less than the limit completes, although it takes longer in all', pieces.length === 6 && took > 2 * limit && slow.lines.at(-1)?.type === 'receipt', [pieces.length, took, slow.lines.at(-1)?.type]);
    const paid = await state(t, moving);
    t.check('it is charged once', settleRows(paid) === 1 && paid.balance.held === ZERO && paid.balance.spendable === minus(X, CHARGE), paid.balance);
  } finally {
    t.rt.vars = vars;
    await t.rt.restart();
  }
}

export async function t6_tool_call_failure(t) {
  const from = t.provider.log.length;
  const { r, s, acct } = await uncertain(t, 'tool', { 'syn-a': { chunks: 6, pause_ms: 50, tool_call_at: 2, die_after: 3, usage: USAGE } });
  const calls = r.lines.filter((l) => l.type === 'tool_call');
  t.check('the tool call reaches the client once with its supplier ID', calls.length === 1 && calls[0].id === `call-${acct}/tool-1#1-1`, calls.map((c) => c.id));
  t.check('the supplier ran the tool once', t.provider.since(from).filter((e) => e.ev === 'tool_call').length === 1, null);
  pendingChecks(t, s, 'stream_broken', X);
}

export async function t6_missing_usage(t) {
  const { s } = await uncertain(t, 'nousage', { 'syn-a': { chunks: 3, no_usage: true } });
  pendingChecks(t, s, 'missing_usage', X);
}

/// The ledger names the entries that end a request `pending:`, `settle:`, `release:` or `reconcile:` and a hash of its key.
/// If another request had such a name, nothing could end the first one: its hold and its stream slot would stay for ever.
export async function t6_ledger_names(t) {
  const acct = t.acct('names');
  await fund(t, acct, 'monthly', X);
  await setPlan(t, acct, { seat_price: '100.000000000000' });
  const from = t.provider.log.length;
  for (const kind of ['pending', 'settle', 'release', 'reconcile']) {
    const r = await chat(t.base(), acct, body(eventKey(kind, 'cut-1')), { scenario: std({ chunks: 1 }) });
    t.check(`a request can't take the name of the ledger's ${kind} entry`, r.status === 400 && r.body?.error === 'invalid_request', [r.status, r.body]);
  }
  const { entries } = await state(t, acct);
  t.check('such a request is not stored and no supplier hears of it', entries.length === 1 && t.provider.since(from).length === 0, entries.map((e) => e.event_key));

  await chat(t.base(), acct, body('cut-1'), { scenario: { 'syn-a': { chunks: 8, pause_ms: 50, die_after: 3, usage: USAGE } } });
  const s = await until(async () => {
    const s = await status(t, acct, 'cut-1');
    return s?.state === 'pending' ? s : null;
  });
  pendingChecks(t, s, 'stream_broken', X);
  const recovered = await call(t.base(), '/system/leases/recover', acct, {});
  t.check('the recovery of the account works', recovered.status === 200, recovered.text);
  const alike = await chat(t.base(), acct, body('pending:order-7'), { scenario: std({ chunks: 1 }) });
  t.check('a key that only starts like one still works', last(alike, 'receipt')?.receipt.charged.total === CHARGE, [alike.status, alike.body]);
}

export async function t6_duplicate_usage(t) {
  const acct = t.acct('dup');
  await fund(t, acct, 'monthly', X);
  const same = await chat(t.base(), acct, body('dup-same'), { scenario: std({ chunks: 2, usage_twice: 'same' }) });
  const diff = await chat(t.base(), acct, body('dup-diff'), { scenario: std({ chunks: 2, usage_twice: 'different' }) });
  t.check('an identical second usage returns the original receipt', last(same, 'duplicate_usage')?.result === 'original_receipt', last(same, 'duplicate_usage'));
  t.check('a different second usage is rejected', last(diff, 'duplicate_usage')?.result === 'rejected' && last(diff, 'duplicate_usage').status === 409, last(diff, 'duplicate_usage'));
  const s = await state(t, acct);
  t.check('one settlement per request', settleRows(s) === 2, settleRows(s));
  t.check('two debits of 0.000760 in total', s.balance.spendable === minus(X, CHARGE, CHARGE), s.balance.spendable);
}

export async function t6_substitution(t) {
  const { r, s } = await uncertain(t, 'subst', { 'syn-a': { chunks: 4, model: 'deepseek-flash-1017', usage: USAGE } });
  t.check('substituted output never reaches the client', r.chunks === 0 && last(r, 'stopped')?.reason === 'substitution', last(r, 'stopped'));
  pendingChecks(t, s, 'substitution', X);
}

export async function t6_client_retry(t) {
  const acct = t.acct('retry');
  await fund(t, acct, 'monthly', X);
  const first = await chat(t.base(), acct, body('retry-1'), { scenario: std({ chunks: 2 }) });
  const from = t.provider.log.length;
  const again = await chat(t.base(), acct, body('retry-1'), { scenario: std({ chunks: 2 }) });
  t.check('retry returns the recorded receipt', again.status === 200 && again.body?.receipts?.at(-1)?.sequence === last(first, 'receipt')?.receipt.sequence, again.body?.state);
  t.check('retry starts no supplier attempt', starts(t, from, 'retry-1').length === 0, null);
  const conflict = await chat(t.base(), acct, body('retry-1', { max_output_tokens: 1999 }), { scenario: std() });
  t.check('changed payload conflicts', conflict.status === 409, conflict.status);
}

/// A client puts the key into the path with `encodeURIComponent`, as for `/v1/receipts/`. After a broken stream this is how it
/// learns that its money is held. "Unknown request" would tell it to ask, and pay, again under a new key.
export async function t6_status_encoded_key(t) {
  const acct = t.acct('enckey');
  await fund(t, acct, 'monthly', X);
  const read = async (path) => {
    const { status, json } = await call(t.base(), `/v1/requests/${path}`, acct, null, 'GET');
    return { status, json };
  };
  const cut = { 'syn-a': { chunks: 8, pause_ms: 50, die_after: 3, usage: USAGE } };
  const keys = ['chat:2026-12-25/7', '50%25+#1?'];
  for (const key of keys) {
    const r = await chat(t.base(), acct, body(key), { scenario: cut });
    t.check(`${key} broke off and is pending`, last(r, 'pending')?.status?.request === key, last(r, 'pending'));
    const s = await read(encodeURIComponent(key));
    t.check(`its status is found under the encoded key`, s.status === 200 && s.json.request === key && s.json.state === 'pending' && s.json.disputed === HOLD, [s.status, s.json?.error]);
  }
  const raw = await read(keys[0]);
  t.check('a key with a bare slash and colon is still found', raw.status === 200 && raw.json.request === keys[0], raw.status);
  const bad = await read('50%');
  t.check('a path that is not encoded correctly is refused', bad.status === 400 && bad.json.error === 'invalid_request_key', bad);
}

// ---------- leases ----------

async function gap(t, name, gaps, fault) {
  const acct = t.acct(name);
  await fund(t, acct, 'monthly', X);
  const r = await chat(t.base(), acct, body(`${name}-1`), { scenario: std({ chunks: 4, gaps }), fault });
  const s = await until(async () => {
    const s = await status(t, acct, `${name}-1`);
    return s?.state !== 'active' ? s : null;
  });
  return { acct, r, s };
}

/// When the last lease of a request ends, as the account object stored it.
export const leaseEnd = (t, acct, req) => Number(t.rt.persisted('SELECT r.lease_expires_ms AS ends FROM request r, account a WHERE a.account = ? AND r.request = ?', acct, req)[0]?.ends);
const output = (r) => r.lines.filter((l) => ['accepted', 'chunk', 'tool_call'].includes(l.type));

export async function lease_timer_renewal(t) {
  for (const ms of [4500, 10000]) {
    const { r, s } = await gap(t, `gap${ms}`, { 3: ms });
    t.check(`healthy ${ms} ms gap settles with a 3 s lease`, s?.state === 'settled' && last(r, 'receipt')?.receipt.charged.total === CHARGE, s?.state);
    t.check(`all chunks delivered across the ${ms} ms gap`, r.chunks === 4, r.chunks);
  }
}

/// The shipped 10 s for a first byte is longer than the 3 s lease. The other cases allow only 1.5 s.
export async function lease_slow_first_byte(t) {
  const { vars } = t.rt;
  t.rt.vars = { ...vars, FIRST_BYTE_TIMEOUT_MS: '10000' };
  await t.rt.restart();
  const from = t.provider.log.length;
  const run = async (name, scenario, { fault, after = 0, meanwhile } = {}) => {
    const acct = t.acct(name);
    const request = `${name}-1`;
    await fund(t, acct, 'monthly', X);
    const running = chat(t.base(), acct, body(request), { scenario, fault });
    const during = meanwhile && await sleep(after).then(() => meanwhile(acct, request));
    const r = await running;
    const { entries } = await state(t, acct);
    return { acct, r, during, s: await status(t, acct, request), kinds: entries.map((e) => e.kind).join() };
  };
  const cancel = { after: 1000, meanwhile: (acct, request) => call(t.base(), '/v1/cancel', acct, { request }) };
  const repeat = { after: 4000, meanwhile: (acct, request) => chat(t.base(), acct, body(request), { scenario: std() }) };
  const slow = { reject: true, hang_ms: 4500 };
  const freeze = { after: 500, meanwhile: async (acct, request) => {
    const first = leaseEnd(t, acct, request);
    const renewed = await until(() => leaseEnd(t, acct, request) > first, 2000, 20);
    await t.rt.freeze(3500);
    return renewed;
  } };
  const outcomes = (x) => x.s.attempts.map((a) => a.outcome).join();
  try {
    const [answers, refuses, reroutes, dead, silent, body4, body12, stopped, unsent, late, unpaid] = await Promise.all([
      run('slowok', std({ hang_ms: 4500 }), repeat),
      run('slowno', { 'syn-a': slow, 'syn-b': slow }),
      run('slowre', { ...std(), 'syn-a': slow }),
      run('slowdead', { 'syn-a': slow, 'syn-b': slow }, { fault: 'stall-renewal' }),
      run('slowmute', { 'syn-a': { hang_ms: 11000, on_close: 'finish', chunks: 2, usage: USAGE } }),
      run('slowbody', { ...std(), 'syn-a': { reject: true, body_ms: 4500 } }),
      run('slowbody12', { ...std(), 'syn-a': { reject: true, body_ms: 12000 } }),
      run('slowstop', std({ hang_ms: 4500, chunks: 20, pause_ms: 300 }), cancel),
      run('slowunsent', { ...std(), 'syn-a': slow }, cancel),
      run('slowlate', std({ hang_ms: 4500 }), { fault: 'stall-renewal' }),
      run('slowusage', std({ usage_ms: 4500 }), { fault: 'stall-renewal' }),
    ]);
    // This one alone, because it stops the whole runtime. The supplier answers during the stop.
    const frozen = await run('slowfrozen', std({ hang_ms: 2000 }), freeze);
    const calls = [answers, refuses, reroutes, dead, silent, body4, body12, stopped, unsent, late, unpaid, frozen]
      .map(({ s }) => [s.request, starts(t, from, s.request).map((e) => att(e)).join(), s.attempts.map((a) => a.attempt).join()]);
    t.check('each stored attempt was sent to its supplier once, and nothing else was sent', calls.every(([, sent, stored]) => sent && sent === stored), calls);
    t.check('a first byte after 4.5 s settles once', answers.kinds === 'credit,hold,settle' && last(answers.r, 'receipt')?.receipt.charged.total === CHARGE, [answers.kinds, answers.r.lines.at(-1)]);
    t.check('a repeat after 4 s finds the request active and starts no work', answers.during.status === 409 && answers.during.body?.state === 'active'
      && starts(t, from, 'slowok-1').length === 1, [answers.during.status, answers.during.body]);
    t.check('two refusals after 4.5 s each return no_supply and the whole hold', refuses.r.status === 503 && refuses.r.body?.type === 'no_supply'
      && refuses.kinds === 'credit,hold,release' && refuses.s.balance.spendable === X, [refuses.r.status, refuses.r.body, refuses.kinds]);
    t.check('a refusal after 4.5 s is replaced once', reroutes.kinds === 'credit,hold,settle' && outcomes(reroutes) === 'refused,completed', [reroutes.kinds, reroutes.s.attempts]);
    t.check('without renewal the late refusal is a stale writer', dead.r.status === 409 && dead.r.body?.error === 'stale_lease', [dead.r.status, dead.r.body]);
    pendingChecks(t, dead.s, 'lease_expired', X);

    t.check('a supplier that is silent for 10 s is never replaced', silent.r.status === 502 && silent.kinds === 'credit,hold,pending' && outcomes(silent) === 'uncertain', [silent.r.status, silent.kinds, silent.s.attempts]);
    pendingChecks(t, silent.s, 'upstream_uncertain', X);
    await until(() => t.provider.attempts.get(`${silent.acct}/slowmute-1#1`)?.evidence().state === 'completed');
    for (let i = 0; i < 2; i++) await call(t.base(), '/system/reconcile', silent.acct, {});
    const settled = await status(t, silent.acct, 'slowmute-1');
    t.check('its record then settles the hold once', settled.debited === CHARGE && settled.balance.held === ZERO && settleRows(await state(t, silent.acct)) === 1, settled.balance);

    t.check('a refusal whose body comes 4.5 s after its head is replaced once', body4.kinds === 'credit,hold,settle' && outcomes(body4) === 'refused,completed', [body4.r.status, body4.kinds, body4.s.attempts]);
    t.check('a refusal without its body after 10 s proves nothing', body12.r.status === 502 && outcomes(body12) === 'uncertain' && body12.r.end_ts - body12.r.sent_ts < 11900, [body12.r.status, body12.s.attempts, body12.r.end_ts - body12.r.sent_ts]);
    pendingChecks(t, body12.s, 'upstream_uncertain', X);

    t.check('a cancel during the wait stops the stream that follows', stopped.during.json?.state === 'active' && last(stopped.r, 'pending')?.cause === 'cancelled' && stopped.r.chunks < 20, [stopped.during.status, stopped.r.lines.at(-1)]);
    pendingChecks(t, stopped.s, 'cancelled', X);
    t.check('a cancel before a late refusal returns the whole hold and asks nobody else', unsent.r.status === 409 && unsent.r.body?.type === 'cancelled'
      && unsent.kinds === 'credit,hold,release' && outcomes(unsent) === 'refused' && unsent.s.balance.spendable === X, [unsent.r.status, unsent.kinds, unsent.s.attempts]);

    t.check('the stop came after a renewal', frozen.during === true, frozen.during);
    for (const [when, x] of [['without a renewal', late], ['after a renewal', frozen]]) {
      t.check(`a 200 after a lease lost ${when} shows the client no output`, output(x.r).length === 0 && x.r.lines.at(-1)?.reason === 'lease_lost', x.r.lines);
      t.check('its hold stays and nothing is charged', x.kinds === 'credit,hold,pending', x.kinds);
      pendingChecks(t, x.s, 'lease_expired', X);
    }
    t.check('a completion after the lease ended is rejected, although its output came in time', unpaid.r.chunks === 4 && unpaid.r.lines.at(-1)?.reason === 'lease_lost'
      && !last(unpaid.r, 'receipt') && unpaid.kinds === 'credit,hold,pending', [unpaid.kinds, unpaid.r.lines.at(-1)]);
    pendingChecks(t, unpaid.s, 'lease_expired', X);
  } finally {
    t.rt.vars = vars;
    await t.rt.restart();
  }
}

export async function lease_chunk_renewal_control(t) {
  const { r, s } = await gap(t, 'gapctl', { 3: 4500 }, 'renew-on-chunks');
  t.check('chunk-driven renewal loses a healthy stream at a 4.5 s gap', last(r, 'stopped')?.reason === 'lease_lost', last(r, 'stopped'));
  t.check('its settlement is refused', !r.lines.some((l) => l.type === 'receipt'), null);
  pendingChecks(t, s, 'lease_expired', X);
}

export async function stale_completion(t) {
  const acct = t.acct('stale');
  const acctTc = t.acct('staletc');
  await Promise.all([fund(t, acct, 'monthly', X), fund(t, acctTc, 'monthly', X)]);
  const [r, rTc] = await Promise.all([
    chat(t.base(), acct, body('stale-1'), { scenario: std({ chunks: 6, pause_ms: 1000, on_close: 'finish' }), fault: 'stall-renewal' }),
    chat(t.base(), acctTc, body('staletc-1'), { scenario: std({ chunks: 4, pause_ms: 200, tool_call_at: 1, tool_call_delay_ms: 4_200, on_close: 'finish' }), fault: 'stall-renewal' }),
  ]);
  t.check('the stalled writer ends with lease_lost and no receipt', last(r, 'stopped')?.reason === 'lease_lost' && !r.lines.some((l) => l.type === 'receipt'), last(r, 'stopped'));
  const ends = leaseEnd(t, acct, 'stale-1');
  t.check('the client gets output while the lease holds, and none after it', r.chunks > 0 && output(r).every((l) => l.g_ts <= ends), output(r).map((l) => [l.type, l.g_ts - ends]));
  const endsTc = leaseEnd(t, acctTc, 'staletc-1');
  t.check('a tool call after the lease ended is never forwarded', last(rTc, 'stopped')?.reason === 'lease_lost'
    && rTc.lines.filter((l) => l.type === 'tool_call').length === 0 && rTc.chunks === 1
    && output(rTc).every((l) => l.g_ts <= endsTc), [rTc.lines.map((l) => [l.type, l.g_ts - endsTc])]);
  const [s, sTc] = await Promise.all([status(t, acct, 'stale-1'), status(t, acctTc, 'staletc-1')]);
  pendingChecks(t, s, 'lease_expired', X);
  pendingChecks(t, sTc, 'lease_expired', X);
  await until(() => t.provider.attempts.get(`${acct}/stale-1#1`)?.evidence().state === 'completed', 5000);
  const rec = await call(t.base(), '/system/reconcile', acct, {});
  const mine = rec.json.find((x) => x.request === 'stale-1');
  t.check('reconciled once from the supplier record', mine?.result?.applied === true && mine.result.receipt.charged.total === CHARGE, mine?.result?.applied);
  const rec2 = await call(t.base(), '/system/reconcile', acct, {});
  t.check('a second reconciler run finds nothing to do', !rec2.json.some((x) => x.request === 'stale-1'), rec2.json);
  t.check('one stored settlement', settleRows(await state(t, acct)) === 1, null);
}

export async function kill_writer_recover(t) {
  const acct = t.acct('killw');
  await fund(t, acct, 'monthly', X);
  await chat(t.base(), acct, body('killw-1'), {
    scenario: std({ chunks: 10, pause_ms: 300, on_close: 'finish' }),
    onLine: (l, out) => l.type === 'chunk' && out.chunks === 3 && t.rt.kill(),
  }).catch(() => null);
  const killed = t.rt.killed_at;
  await sleep(300);
  await t.rt.start();
  const s = await until(async () => {
    const s = await status(t, acct, 'killw-1');
    return s?.state === 'pending' ? s : null;
  }, 10000);
  t.check('stale lease recovered after the writer died', s?.cause === 'lease_expired', { recovered_after_kill_ms: s ? now() - killed : null });
  pendingChecks(t, s, 'lease_expired', X);
  await until(() => t.provider.attempts.get(`${acct}/killw-1#1`)?.evidence().state === 'completed', 5000);
  const late = await call(t.base(), '/system/settle', acct, { request: 'killw-1', epoch: 1, attempt: 'killw-1#1', model: MODEL, usage: { tokens: USAGE } });
  t.check('a completion under the dead writer’s lease is rejected', late.status === 409 && late.json?.error === 'stale_lease', late.text);
  const rec = await call(t.base(), '/system/reconcile', acct, {});
  const rec2 = await call(t.base(), '/system/reconcile', acct, {});
  const mine = rec.json.find((x) => x.request === 'killw-1');
  t.check('reconciled once', mine?.result?.applied === true && !rec2.json.some((x) => x.request === 'killw-1'), mine?.result?.applied);
  const st = await state(t, acct);
  t.check('one stored settlement and one debit', settleRows(st) === 1 && st.balance.spendable === minus(X, CHARGE), st.balance.spendable);
}

// ---------- concurrency limits ----------

export async function streams_third_refused(t) {
  const acct = t.acct('streams');
  await fund(t, acct, 'monthly', X);
  await fund(t, acct, 'wallet', '1.000000000000');
  const long = { scenario: std({ chunks: 6, pause_ms: 400 }) };
  const a = chat(t.base(), acct, body('st-a'), long);
  const b = chat(t.base(), acct, body('st-b'), long);
  await sleep(600);
  const c = await chat(t.base(), acct, body('st-c'), long);
  await setPlan(t, acct, { burst_enabled: true, burst_cap: '1.000000000000' });
  const d = await chat(t.base(), acct, body('st-d'), long);
  t.check('a third simultaneous stream is refused on $20', c.status === 429 && c.body?.reason === 'streams' && c.body.limits.streams === 2, c.body);
  t.check('still refused with paid bursts enabled', d.status === 429 && d.body?.reason === 'streams', d.body?.reason);
  const [ra, rb] = await Promise.all([a, b]);
  t.check('both open streams settle', last(ra, 'receipt') && last(rb, 'receipt'), [ra.status, rb.status]);
  const s = await state(t, acct);
  t.check('refusals wrote nothing to the ledger', !s.entries.some((e) => e.event_key === 'st-c' || e.event_key === 'st-d'), s.entries.length);
  t.check('the balance paid for the two open streams only', s.balance.monthly === minus(X, CHARGE, CHARGE) && s.balance.wallet === '1.000000000000' && s.balance.held === ZERO, s.balance);
  const known = [];
  for (const id of ['st-a', 'st-b', 'st-c', 'st-d']) known.push(await status(t, acct, id));
  t.check('only the two open streams are on record', known.map((k) => k.state ?? k.error).join() === 'settled,settled,unknown_request,unknown_request', known.map((k) => k.state ?? k.error));
  const e = await chat(t.base(), acct, body('st-e'), { scenario: std({ chunks: 1 }) });
  t.check('a new stream starts once one finishes', e.status === 200 && last(e, 'receipt'), e.status);
}

// ---------- T7 windows, bands and tiers (controlled clock) ----------

const BAND_INPUT = { '1.00': '0.095000000000', '1.10': '0.104500000000', '1.25': '0.118750000000', '1.50': '0.142500000000' };
const tiny = (request) => ({ request, model: MODEL, input_tokens: 10, max_output_tokens: 10 });
const tinyScenario = { '*': { chunks: 1, usage: { input: 10, output: 10, cached: 0 } } };

export function expectedBand(n, limit) {
  const [u, l] = [BigInt(n), BigInt(limit)];
  if (u <= l) return '1.00';
  if (2n * u <= 3n * l) return '1.10';
  if (u <= 2n * l) return '1.25';
  if (u <= 3n * l) return '1.50';
  return null;
}

async function tinyCall(t, acct, req, clock, extra = {}) {
  const r = await chat(t.base(), acct, { ...tiny(req), ...extra.body }, { scenario: extra.scenario ?? tinyScenario, clock });
  const receipt = last(r, 'receipt')?.receipt;
  return { r, status: r.status, band: r.lines[0]?.band ?? null, receipt, refused: r.body };
}

async function burstAccount(t, name, plan = {}) {
  const acct = t.acct(name);
  await fund(t, acct, 'monthly', X);
  await fund(t, acct, 'wallet', '1.000000000000');
  const limits = await setPlan(t, acct, { burst_enabled: true, burst_cap: '1.000000000000', ...plan });
  return { acct, limits };
}

export async function t7_twenty_bands(t) {
  const { acct } = await burstAccount(t, 'bands');
  const T = 1_000_000;
  const seen = [];
  for (let i = 1; i <= 16; i++) {
    const c = await tinyCall(t, acct, `b-${i}`, T + i - 1);
    const input = c.receipt?.lines.find((l) => l.meter === 'input_tokens');
    seen.push({ call: i, status: c.status, band: c.band, unit: input?.unit_price, wallet: c.receipt?.charged.wallet, total: c.receipt?.charged.total, refused: c.refused?.reason });
  }
  const want = (i) => (i <= 5 ? '1.00' : i <= 7 ? '1.10' : i <= 10 ? '1.25' : i <= 15 ? '1.50' : null);
  t.check('calls 1-5 normal, 6-7 1.10x, 8-10 1.25x, 11-15 1.50x, 16 refused', seen.every((s) => s.band === want(s.call) || (s.call === 16 && s.status === 429 && s.refused === 'rate')), seen.map((s) => s.band ?? s.refused));
  t.check('receipt unit prices carry the band exactly', seen.slice(0, 15).every((s) => s.unit === BAND_INPUT[want(s.call)]), seen.map((s) => s.unit));
  const base = 4_750_000n;
  t.check('only the surcharge comes from the wallet', seen.slice(0, 15).every((s) => pico(s.wallet) === pico(s.total) - base), seen.map((s) => s.wallet));
  t.note({ calls: seen });
}

export async function t7_clock_boundaries(t) {
  const T = 2_000_000;
  const probes = [[59_999, '1.50'], [60_000, '1.25'], [60_001, '1.25']];
  const out = [];
  for (const [dt, want] of probes) {
    const { acct } = await burstAccount(t, `clk${dt}`);
    for (let i = 0; i < 10; i++) await tinyCall(t, acct, `c-${i}`, T + i);
    const c = await tinyCall(t, acct, 'probe', T + dt);
    out.push({ dt, band: c.band, want });
  }
  t.check('the first call counts at +59,999 ms and has expired at +60,000 and +60,001', out.every((o) => o.band === o.want), out);
  const { acct } = await burstAccount(t, 'clkbase', { burst_enabled: false });
  for (let i = 0; i < 5; i++) await tinyCall(t, acct, `d-${i}`, T + i);
  const before = await tinyCall(t, acct, 'd-59999', T + 59_999);
  const at = await tinyCall(t, acct, 'd-60000', T + 60_000);
  t.check('with bursts off the sixth call waits until exactly +60,000 ms', before.status === 429 && before.refused?.reason === 'burst_disabled' && at.band === '1.00', [before.refused?.reason, at.band]);
  t.check('the wait carries the exact retry time', before.refused?.retry_after_ms === 1, before.refused?.retry_after_ms);
}

export async function t7_tokens(t) {
  const T = 3_000_000;
  const { acct } = await burstAccount(t, 'tpm');
  const big = (req, input, out, clock) => tinyCall(t, acct, req, clock, { body: { input_tokens: input, max_output_tokens: out }, scenario: { '*': { chunks: 1, usage: { input, output: 1, cached: 0 } } } });
  const seq = [];
  seq.push((await big('tpm-1', 400_000, 100_000, T)).band);
  seq.push((await big('tpm-2', 200_000, 100_000, T + 1)).band);
  seq.push((await big('tpm-3', 600_000, 100_000, T + 2)).band);
  const over = await big('tpm-4', 1, 1, T + 3);
  t.check('TPM alone sets the band with three calls: 1.00, 1.25, 1.50, then wait', seq.join() === '1.00,1.25,1.50' && over.status === 429 && over.refused?.reason === 'rate', [...seq, over.refused?.reason]);
  const { acct: both } = await burstAccount(t, 'both');
  for (let i = 1; i <= 6; i++) await tinyCall(t, both, `both-${i}`, T + i);
  const c = await chat(t.base(), both, { ...tiny('both-7'), input_tokens: 999_860, max_output_tokens: 10 }, { scenario: tinyScenario, clock: T + 7 });
  const input = last(c, 'receipt')?.receipt.lines.find((l) => l.meter === 'input_tokens');
  t.check('calls at 1.4x and tokens at 2.0x charge the higher band once', c.lines[0]?.band === '1.25' && input?.unit_price === BAND_INPUT['1.25'], { band: c.lines[0]?.band, unit: input?.unit_price });
}

export async function t7_wallet_and_disabled(t) {
  const T = 4_000_000;
  const acct = t.acct('nowallet');
  await fund(t, acct, 'monthly', X);
  await setPlan(t, acct, { burst_enabled: true, burst_cap: '1.000000000000' });
  for (let i = 0; i < 5; i++) await tinyCall(t, acct, `nw-${i}`, T + i);
  const paid = await state(t, acct);
  const c = await tinyCall(t, acct, 'nw-5', T + 5);
  t.check('an empty wallet cannot pay a premium', c.status === 429 && c.refused?.reason === 'burst_needs_wallet', c.refused);
  const s = await state(t, acct);
  t.check('monthly credit was available but untouched by the refusal', pico(s.balance.monthly) > 0n && !s.entries.some((e) => e.event_key === 'nw-5'), s.balance.monthly);
  t.check('the refusal changed no balance', isDeepStrictEqual(s.balance, paid.balance), s.balance);
  const [before, refused] = [await status(t, acct, 'nw-4'), await status(t, acct, 'nw-5')];
  t.check('only the calls that were paid for are on record', before.state === 'settled' && refused.error === 'unknown_request', [before.state, refused.error]);
  const off = t.acct('burstoff');
  await fund(t, off, 'monthly', X);
  await fund(t, off, 'wallet', '1.000000000000');
  for (let i = 0; i < 5; i++) await tinyCall(t, off, `bo-${i}`, T + i);
  const d = await tinyCall(t, off, 'bo-5', T + 5);
  t.check('bursts start disabled', d.status === 429 && d.refused?.reason === 'burst_disabled', d.refused?.reason);
}

export async function t7_plan_change(t) {
  const T = 5_000_000;
  const { acct } = await burstAccount(t, 'planchg');
  for (let i = 0; i < 6; i++) await tinyCall(t, acct, `pc-${i}`, T + i);
  const keys = ['pc-0', 'pc-5'].map((r) => eventKey('settle', r));
  const before = await Promise.all(keys.map((event) => call(t.base(), '/system/ledger/receipt', acct, { event })));
  const limits = await setPlan(t, acct, { seat_price: '100.000000000000', burst_enabled: true, burst_cap: '1.000000000000' });
  const after = await Promise.all(keys.map((event) => call(t.base(), '/system/ledger/receipt', acct, { event })));
  t.check('earlier receipts are byte-identical after the plan change', before.every((b, i) => b.text === after[i].text && b.status === 200), before.map((b) => b.status));
  const next = await tinyCall(t, acct, 'pc-6', T + 6);
  t.check('the next call uses the $100 limit of 15 per minute', limits.calls_per_minute === 15 && next.band === '1.00', { limits, band: next.band });
}

/// Workbook "Seats": MIN(next tier, INT(base * (seats + 4) / 5)), full limits per seat at the top.
export function workbookLimits(tiers, i, seats) {
  const t = tiers[i];
  const next = tiers[i + 1];
  const f = (base, cap) => (cap == null ? base * seats : Math.min(cap, Math.floor((base * (seats + 4)) / 5)));
  return { calls_per_minute: f(t.rpm, next?.rpm), tokens_per_minute: f(t.tpm, next?.tpm), streams: f(t.streams, next?.streams) };
}

export const TIERS = [
  { price: '20.000000000000', rpm: 5, tpm: 500000, streams: 2 },
  { price: '100.000000000000', rpm: 15, tpm: 1500000, streams: 5 },
  { price: '250.000000000000', rpm: 30, tpm: 3000000, streams: 10 },
  { price: '500.000000000000', rpm: 50, tpm: 5000000, streams: 16 },
  { price: '1000.000000000000', rpm: 75, tpm: 7500000, streams: 24 },
  { price: '2000.000000000000', rpm: 100, tpm: 10000000, streams: 32 },
];

export async function t7_all_tiers(t) {
  const plans = [
    ...TIERS.map((_, i) => ({ i, seats: 1, name: `tier${i}` })),
    { i: 0, seats: 5, name: 'five20', members: 5 },
    { i: 5, seats: 2, name: 'top2', purchased: 2 },
  ];
  const rows = [];
  let T = 10_000_000;
  for (const p of plans) {
    const want = workbookLimits(TIERS, p.i, p.seats);
    const { acct, limits } = await burstAccount(t, p.name, {
      seat_price: TIERS[p.i].price, members: p.members ?? 1, purchased: p.purchased ?? 1, burst_cap: '10.000000000000',
    });
    const L = limits.calls_per_minute;
    const wrong = [];
    for (let n = 1; n <= 3 * L + 1; n++) {
      const c = await tinyCall(t, acct, `${p.name}-${n}`, T + n);
      const e = expectedBand(n, L);
      const got = c.status === 429 ? null : c.band;
      if (got !== e || (e && c.receipt?.lines.find((l) => l.meter === 'input_tokens')?.unit_price !== BAND_INPUT[e])) wrong.push({ n, e, got, status: c.status });
    }
    rows.push({ plan: `${TIERS[p.i].price} x${p.seats}`, limits, workbook: want, calls: 3 * L + 1, wrong });
    T += 100_000;
  }
  t.check('limits match the workbook for all six tiers, five $20 seats and two $2,000 seats', rows.every((r) => JSON.stringify(r.limits) === JSON.stringify(r.workbook)), rows.map((r) => [r.plan, r.limits]));
  t.check('every call from 1 to 3L+1 gets its band and price, and 3L+1 waits', rows.every((r) => r.wrong.length === 0), rows.map((r) => ({ plan: r.plan, calls: r.calls, wrong: r.wrong.slice(0, 3) })));
  t.note({ rows: rows.map(({ wrong, ...r }) => r) });
}

// ---------- rollback of the storage change ----------

/// Putting back a copy of the storage takes back a release that changed it. Every balance, receipt and request must then
/// read as it did when the copy was made, also for an account that has done nothing since.
export async function storage_rollback(t, fs) {
  const acct = t.acct('rollback'), idle = t.acct('rollback_idle');
  await fund(t, acct, 'monthly', X);
  await chat(t.base(), acct, body('rb-1'), { scenario: std({ chunks: 2 }) });
  await fund(t, idle, 'monthly', '7.000000000000');
  await fund(t, idle, 'wallet', '3.000000000000');
  const settled = await chat(t.base(), idle, body('idle-settled'), { scenario: std({ chunks: 2 }) });
  const pending = await chat(t.base(), idle, body('idle-pending'), { scenario: std({ chunks: 2, no_usage: true }) });
  const released = await chat(t.base(), idle, body('idle-released'), { scenario: { '*': { reject: true } } });
  const denied = await call(t.base(), '/v1/ledger/hold', idle, { request: 'idle-denied', item: { kind: 'model', model: MODEL }, max: '10.000000000000' });
  t.check('the idle account has a settled, a pending, a released and a denied request',
    last(settled, 'receipt')?.receipt?.charged?.total === CHARGE && last(pending, 'pending')?.cause === 'missing_usage'
      && released.body?.receipt?.status === 'released' && denied.status === 402, [settled.status, last(pending, 'pending')?.cause, released.status, denied.status]);

  const view = async (id, account) => {
    const { status, json } = await call(t.base(), `/v1/requests/${id}`, account, null, 'GET');
    return { status, json };
  };
  const read = async () => {
    const { database_size, ...mine } = await state(t, acct);
    const { database_size: _, ...theirs } = await state(t, idle);
    const requests = {};
    for (const id of ['rb-1', 'rb-2']) requests[id] = await view(id, acct);
    for (const id of ['idle-settled', 'idle-pending', 'idle-released']) requests[id] = await view(id, idle);
    return { mine, theirs, requests };
  };
  const copy = (from, to) => {
    fs.rmSync(to, { recursive: true, force: true });
    fs.cpSync(from, to, { recursive: true });
  };
  const restartAfter = async (change) => {
    t.rt.kill();
    await sleep(300);
    change();
    await t.rt.start();
  };
  const live = t.rt.persist, restore = `${live}.restore-point`, refused = `${live}.refused`;

  const before = await read();
  await restartAfter(() => copy(live, restore));
  await chat(t.base(), acct, body('rb-2'), { scenario: std({ chunks: 2 }) });
  await fund(t, acct, 'wallet', '5.000000000000');
  const changed = await read();
  t.check('the change is a second charge and a wallet credit', changed.mine.balance.monthly === minus(X, CHARGE, CHARGE)
    && changed.mine.balance.wallet === '5.000000000000' && changed.requests['rb-2'].json?.debited === CHARGE, changed.mine.balance);

  await restartAfter(() => copy(restore, live));
  const restored = await read();
  t.check('everything reads as it did before the change', isDeepStrictEqual(restored, before), restored);
  t.check('the account that changed has its first charge only', restored.mine.balance?.spendable === minus(X, CHARGE) && restored.mine.balance?.wallet === ZERO
    && restored.requests['rb-1'].json?.debited === CHARGE && restored.requests['rb-2'].status === 404, restored.mine.balance);
  t.check('the idle account has its credits, one charge and one reserved hold', restored.theirs.balance?.spendable === minus('10.000000000000', CHARGE, HOLD)
    && restored.theirs.balance?.held === HOLD, restored.theirs.balance);

  // A build that finds the number of a newer schema.
  await restartAfter(() => t.rt.edit((db) => db.exec("UPDATE gateway_meta SET v = v || '0' WHERE k = 'schema'")));
  const replies = [
    await call(t.base(), '/system/ledger/state', acct, {}),
    await call(t.base(), '/system/ledger/credit', acct, { event: 'refused', credit: { source: 'wallet', amount: '1.000000000000' } }),
    await chat(t.base(), acct, body('rb-3'), { scenario: std() }),
  ];
  t.check('a build meeting a newer schema refuses reads, credits and chats', replies.every((r) => r.status === 503)
    && replies.slice(0, 2).every((r) => r.json?.error === 'schema_mismatch'), replies.map((r) => r.status));
  await restartAfter(() => {
    copy(live, refused);
    copy(restore, live);
  });
  t.check('putting the copy back again recovers service', isDeepStrictEqual(await read(), before), null);

  // The same storage as the refusing build left it, with its own number again.
  await restartAfter(() => {
    copy(refused, live);
    t.rt.edit((db) => db.exec("UPDATE gateway_meta SET v = substr(v, 1, length(v) - 1) WHERE k = 'schema'"));
  });
  t.check('the refusing build wrote nothing', isDeepStrictEqual(await read(), before), null);
  const again = await chat(t.base(), acct, body('rb-2'), { scenario: std({ chunks: 2 }) });
  const s = await state(t, acct);
  t.check('a request from after the copy runs again and is charged once', last(again, 'receipt')?.receipt?.charged?.total === CHARGE
    && s.balance.spendable === minus(X, CHARGE, CHARGE), s.balance);
}

export { request };
