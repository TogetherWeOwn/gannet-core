// T10 on the Worker: every paid burst spends one pot that all accounts and models share.
// The pot is #3's SupplyStatus.burst_headroom for ten $20 seats (a 50 rpm book) on two
// 100 rpm pools that both models use. After losing either pool, 63 rpm stays reserved
// for the base and 37 rpm is the extra that can be sold at all.
import { isDeepStrictEqual } from 'node:util';
import { call, chat, system } from './runtime.mjs';
import { MODEL, X, ZERO, eventKey, fund, last, pico, setPlan, state } from './cases.mjs';

const QWEN = 'qwen3.8-27b';
/// `SalesBook::status` at #3 dec1fa4 for that book: two 100 rpm pools, then pool b
/// downgraded to 90 rpm, then pool a lost (sales pause and every burst resource is zero).
export const HEADROOM = { ai_requests_per_minute: 37, ai_tokens_per_minute: 3_750_000, ai_streams: 25 };
const DOWNGRADED = { ...HEADROOM, ai_requests_per_minute: 27 };
const LOST = { ai_requests_per_minute: 0, ai_tokens_per_minute: 0, ai_streams: 0 };
const POOL_A = ['syn-a', 'syn-qa'];
const POOL_B = ['syn-b', 'syn-qb'];
const TINY = { chunks: 1, usage: { input: 10, output: 10, cached: 0 } };
const healthy = { '*': TINY };
/// Pool a is lost: its routes refuse before any work. Pool b accepts 100 calls a minute.
const lossOfA = (key) => ({
  '*': TINY,
  ...Object.fromEntries(POOL_A.map((r) => [r, { reject: true }])),
  ...Object.fromEntries(POOL_B.map((r) => [r, { pool: { key, rpm: 100 } }])),
});

export const setPot = (t, pot, version, burst_headroom, opts) =>
  system(t.base(), 'capacity/headroom', pot, { version, burst_headroom, pause: burst_headroom === LOST ? ['syn-up-a lost'] : [] }, opts);
export const potState = async (t, pot) => (await system(t.base(), 'capacity/state', pot, {})).json;
export const lent = async (t, pot) => (await potState(t, pot))?.allocations?.length ?? null;
/// The pot's rows as the runtime persisted them, read outside it.
export const persisted = (t, accts) =>
  t.rt.persisted('SELECT account, request, CAST(at_ms AS TEXT) AS at_ms, CAST(tokens AS TEXT) AS tokens FROM allocation').filter((r) => accts.includes(r.account));

async function seat(t, name, plan = {}, wallet = '1.000000000000') {
  const acct = t.acct(`t10-${name}`);
  await fund(t, acct, 'monthly', X);
  if (wallet) await fund(t, acct, 'wallet', wallet);
  await setPlan(t, acct, { burst_enabled: true, burst_cap: '1.000000000000', ...plan });
  return acct;
}

async function ask(t, acct, request, clock, { pot, model = MODEL, scenario = healthy, input = 10, output = 10, question, fault } = {}) {
  const headers = pot ? { 'x-synthetic-pot': pot } : {};
  const sent = question ? { messages: [{ role: 'user', content: question }] } : { input_tokens: input };
  const r = await chat(t.base(), acct, { request, model, ...sent, max_output_tokens: output }, { scenario, clock, headers, fault });
  const receipt = last(r, 'receipt')?.receipt;
  const ok = r.status === 200 && receipt?.status === 'settled';
  const failure = r.headers?.['x-synthetic-failure'];
  return { acct, request, model, status: r.status, failure, band: r.lines[0]?.band ?? null, receipt, body: r.body, ok, extra: ok && r.lines[0]?.band !== '1.00' };
}

/// `n` calls one after another, alternating the two models.
async function series(t, acct, prefix, n, clock, opts) {
  const out = [];
  for (let i = 0; i < n; i++) out.push(await ask(t, acct, `${prefix}-${i}`, clock + i, { model: i % 2 ? QWEN : MODEL, ...opts }));
  return out;
}

/// M4's wire for no spare capacity: the reason and M4's own refusal object.
export const refusedForPot = (c) => c.status === 429 && c.body?.reason === 'burst_no_capacity' && c.body?.refusal?.refusal === 'burst_no_capacity';
export const forProof = (c) => refusedForPot(c) && c.body?.resource === 'capacity_proof';
/// 2100-01-01: past any controlled or real clock a run uses.
const FAR = 4_102_444_800_000;
/// A capacity proof. Synthetic is the only basis this candidate accepts, in synthetic mode only.
export const proofBody = ({ id, rpm = 37, tpm = 3_750_000, from = 0, until = FAR, basis = 'synthetic' }) =>
  ({ id, basis, ai_requests_per_minute: rpm, ai_tokens_per_minute: tpm, issued_at_ms: from, expires_at_ms: until });
export const prove = (t, pot, p, opts) => system(t.base(), 'capacity/proof', pot, proofBody(p), opts);
export const revoke = (t, pot, id) => system(t.base(), 'capacity/revoke', pot, { id });
/// Sizes a pot at #3's headroom with a synthetic proof of the same 37 rpm behind it.
export async function sizePot(t, pot) {
  const set = await setPot(t, pot, 1, HEADROOM);
  const proof = await prove(t, pot, { id: 'syn-proof-t10' });
  if (set.status !== 200 || proof.status !== 200) throw new Error(`sizing ${pot}: ${set.status} ${proof.status} ${proof.text}`);
  return set;
}
/// Provider events for these requests. Any at all means a supplier was asked.
export const supplierEvents = (t, from, acct, requests) => t.provider.since(from).filter((e) => requests.some((r) => e.attempt?.startsWith(`${acct}/${r}#`)));
export const ledgerEntries = (s, req) => s.entries.filter((e) => e.receipt && JSON.parse(e.receipt).request === req);
export const ledgerCount = (s, kind, req) => ledgerEntries(s, req).filter((e) => e.kind === kind).length;
export const walletLeft = async (t, acct) => {
  const s = await state(t, acct);
  return { s, wallet: pico(s.balance.wallet) };
};

/// Every ask settled once or was released once, and the wallet paid only admitted surcharges.
export async function chargedOnce(t, accts, calls, label) {
  const bad = [];
  for (const acct of accts) {
    const mine = calls.filter((c) => c.acct === acct);
    const { s, wallet } = await walletLeft(t, acct);
    const paid = mine.filter((c) => c.ok).reduce((sum, c) => sum + pico(c.receipt.charged.wallet), 0n);
    if (wallet !== pico('1.000000000000') - paid) bad.push({ acct, wallet: String(wallet), paid: String(paid) });
    for (const c of mine) {
      const settles = ledgerCount(s, 'settle', c.request);
      if (settles !== (c.ok ? 1 : 0)) bad.push({ acct, request: c.request, settles });
    }
  }
  t.check(`${label}: each admitted call settled once and the wallet paid only admitted surcharges`, bad.length === 0, bad.slice(0, 5));
}

// The 1.10 reservation for 10 in + 10 out includes 475,000 pico of premium.
// At 2 in + 3 out the base is 1,330,000 and the premium is only 133,000.
export async function t7_actual_premium(t) {
  const T = 130_000_000;
  const pot = t.acct('pot-premium');
  await sizePot(t, pot);
  const plan = { burst_enabled: true, burst_cap: '0.000000608000' };
  const monthly = await seat(t, 'premium', plan);
  const cash = t.acct('premium-wallet');
  await fund(t, cash, 'wallet', '1.000000000000');
  await setPlan(t, cash, plan);
  for (const acct of [monthly, cash]) {
    const base = await series(t, acct, 'base', 5, T, { pot, model: MODEL });
    t.check('five base calls at catalog price', base.every(c => c.ok && c.band === '1.00' && c.receipt.charged.total === '0.000004750000'));
  }
  const small = { chunks: 1, usage: { input: 2, output: 3, cached: 0 } };
  const first = await ask(t, monthly, 'small', T + 5, { pot, scenario: { '*': small } });
  t.check('the first burst returns 342000 of its wallet reservation', first.extra && first.band === '1.10'
    && first.receipt.charged.wallet === '0.000000133000' && first.receipt.released.wallet === '0.000000342000');

  // Both contenders would fit separately, including the seventh call at 1.10.
  const race = await Promise.all(['left', 'right'].map(id => ask(t, cash, id, T + 5,
    { pot, scenario: { '*': { ...small, status: 503, on_close: 'finish' } } })));
  const capped = c => c.status === 429 && c.body?.reason === 'burst_cap';
  const pending = race.find(c => c.status === 502 && c.body?.type === 'pending');
  t.check('one pending hold takes the last premium slot', pending && race.filter(capped).length === 1, race.map(brief));
  if (!pending) return;
  await t.rt.restart();
  const blocked = await ask(t, cash, 'blocked', T + 6, { pot });
  const before = await state(t, cash);
  const spend = async acct => (await system(t.base(), 'spend', acct, { by: `o-${acct}` })).json;
  const open = await spend(cash);
  t.check('pending counts the entire hold for both account and member spend',
    open.account_spent === '0.000028975000' && open.members[0].spent === open.account_spent && open.members[0].running === 1);
  const denied = [race.find(capped)?.request, blocked.request];
  t.check('the full reservation survives restart and neither refusal reaches the ledger or supplier',
    capped(blocked) && denied.every(id => ledgerEntries(before, id).length === 0)
    && supplierEvents(t, 0, cash, denied).length === 0 && before.balance.held === '0.000005225000'
    && pico(before.balance.wallet) === 10n ** 12n - 23_750_000n - 5_225_000n
    && ledgerEntries(before, pending.request).map(r => r.kind).join() === 'hold,pending');
  const resolved = (await system(t.base(), 'reconcile', cash)).json;
  const completed = resolved[0]?.result;
  t.check('reconciliation charges the wallet for both the base and the premium once', resolved.length === 1
    && completed?.applied && completed.receipt?.charged?.wallet === '0.000001463000'
    && (await system(t.base(), 'reconcile', cash)).json.length === 0);
  await t.rt.restart();

  for (const [acct, id, receipt] of [[monthly, 'small', first.receipt], [cash, pending.request, completed?.receipt]]) {
    const saved = await state(t, acct);
    // Replay the old cap calculation read-only on the persisted rows.
    const [old] = t.rt.persisted(`SELECT SUM(r.surcharge_max) AS used FROM request r, account a
      WHERE a.account = ? AND r.state != 'released' GROUP BY a.account`, acct);
    t.check('old maximum would require 950000 for the pair', old?.used === 475_000n && old.used + 475_000n === 950_000n);
    t.check('saved settlement and spendable funds survive restart', receipt?.charged?.total === '0.000001463000'
      && isDeepStrictEqual(receipt, JSON.parse(ledgerEntries(saved, id).at(-1).receipt))
      && isDeepStrictEqual(receipt.balance, saved.balance) && saved.balance.held === ZERO);
    await setPlan(t, acct, { ...plan, burst_cap: '0.000000607999' });
    const over = await ask(t, acct, 'over', T + 7, { pot });
    await setPlan(t, acct, plan);
    const released = await ask(t, acct, 'no-spare', T + 8, { pot, fault: 'pot-down' });
    const exact = await ask(t, acct, 'exact', T + 9, { pot });
    const retry = await ask(t, acct, 'exact', T + 10, { pot });
    const after = await state(t, acct);
    const events = supplierEvents(t, 0, acct, [id, 'exact']);
    t.check('one pico over is refused and a released reservation uses zero premium', capped(over)
      && ledgerEntries(after, 'over').length === 0 && refusedForPot(released)
      && ledgerEntries(after, 'no-spare').map(r => r.kind).join() === 'hold,release'
      && supplierEvents(t, 0, acct, ['over', 'no-spare']).length === 0);
    t.check('133000 charged plus 475000 reserved fits 608000 exactly with no duplicate payment or work',
      exact.extra && exact.band === '1.10' && exact.receipt.charged.total === '0.000005225000'
      && retry.body?.type === 'known' && isDeepStrictEqual(retry.body.receipts.at(-1), exact.receipt)
      && [id, 'exact'].every(key => ledgerCount(after, 'settle', key) === 1)
      && events.filter(e => e.ev === 'start').length === 2);
    const basePaid = 23_750_000n + 1_330_000n + 4_750_000n;
    const closed = await spend(acct);
    t.check('account and member spend include only actual charges',
      pico(closed.account_spent) === basePaid + 608_000n && closed.members[0].spent === closed.account_spent
      && closed.members[0].running === 0);
    t.check('the wallet covers exactly the premium and any unfunded base',
      pico(after.balance.wallet) === 10n ** 12n - 608_000n - (acct === cash ? basePaid : 0n)
      && pico(after.balance.monthly) === (acct === cash ? 0n : pico(X) - basePaid) && after.balance.held === ZERO
      && pico(after.balance.spendable) === pico(after.balance.wallet) + pico(after.balance.monthly));
    console.log(`premium ${t.route} ${JSON.stringify({ wallet_only: acct === cash, old_used: String(old?.used),
      premium: first.receipt?.charged.wallet, returned: first.receipt?.released.wallet, cap: plan.burst_cap,
      race: race.map(c => c.status), held: before.balance.held, first: receipt?.charged?.total,
      over: over.body?.reason, exact: exact.status, wallet: after.balance.wallet, spent: closed.account_spent })}`);
  }
}

/// The headline T10 case. Pool a is lost, so pool b alone carries the 50 rpm base and every
/// burst. Eight seats each ask for their 5 base calls and 10 more on both models, then two
/// more seats ask for their base. Only 37 extra calls may run and no base call may fail.
export async function t10_burst_pot_loss(t) {
  const pot = t.acct('pot-loss');
  const set = await sizePot(t, pot);
  t.check('the pot takes #3 headroom of 37 rpm and 3,750,000 tpm, backed by a synthetic proof', set.status === 200, set.text);
  const accts = [];
  for (let i = 0; i < 10; i++) accts.push(await seat(t, `loss${i}`));
  const T = 10_000_000;
  const scenario = lossOfA(`${pot}/b`);
  const from = t.provider.log.length;
  const early = (await Promise.all(accts.slice(0, 8).map((a) => series(t, a, 'l', 15, T, { pot, scenario })))).flat();
  const late = (await Promise.all(accts.slice(8).map((a) => series(t, a, 'l', 5, T + 100, { pot, scenario })))).flat();
  const all = [...early, ...late];
  const isBase = (c) => Number(c.request.split('-')[1]) < 5;
  const base = all.filter(isBase);
  const asked = all.filter((c) => !isBase(c));
  const extra = asked.filter((c) => c.extra);
  const ev = t.provider.since(from).filter((e) => accts.some((a) => e.attempt?.startsWith(`${a}/`)));
  const startsB = ev.filter((e) => e.ev === 'start' && POOL_B.includes(e.route)).length;
  const fullB = ev.filter((e) => e.ev === 'pool_full').length;
  const servedA = ev.filter((e) => e.ev === 'start' && POOL_A.includes(e.route)).length - ev.filter((e) => e.ev === 'reject').length;
  const summary = { base_asked: base.length, base_served: base.filter((c) => c.ok && c.band === '1.00').length, extra_asked: asked.length, extra_admitted: extra.length, pool_b_served: startsB - fullB, pool_b_refused: fullB, pool_a_served: servedA };
  t.note(summary);
  t.check('all 50 base calls ran at the base price: no burst displaced one', summary.base_served === 50, summary);
  t.check('exactly 37 of 80 extra calls ran across both models and eight seats', extra.length === 37, summary);
  t.check('every other extra call was refused for burst capacity before dispatch', asked.filter((c) => !c.extra).every(refusedForPot), asked.filter((c) => !c.extra && !refusedForPot(c)).slice(0, 3).map((c) => [c.status, c.body?.reason]));
  t.check('pool b served 87 calls, within its 100 rpm, and refused none', summary.pool_b_served === 87 && fullB === 0, summary);
  t.check('the lost pool ran nothing', servedA === 0, servedA);
  const rows = persisted(t, accts);
  t.check('the persisted pot lent 37 calls, one row per admitted request', rows.length === 37 && new Set(rows.map((r) => `${r.account}/${r.request}`)).size === 37, rows.length);
  await chargedOnce(t, accts, all, 'loss');
  return summary;
}

/// Two seats race on two models for the pot's last call.
export async function t10_burst_pot_race(t) {
  const pot = t.acct('pot-race');
  await sizePot(t, pot);
  const T = 20_000_000;
  const fillers = [];
  for (let i = 0; i < 4; i++) fillers.push(await seat(t, `fill${i}`));
  const x = await seat(t, 'racer-x');
  const y = await seat(t, 'racer-y');
  const fill = (await Promise.all(fillers.map((a) => series(t, a, 'f', 14, T, { pot })))).flat();
  const base = [...(await series(t, x, 'b', 5, T + 20, { pot })), ...(await series(t, y, 'b', 5, T + 20, { pot }))];
  const before = await lent(t, pot);
  const race = await Promise.all(
    [[x, MODEL], [x, QWEN], [y, MODEL], [y, QWEN]].map(([a, model]) => ask(t, a, `race-${model === QWEN ? 'q' : 'd'}`, T + 30, { pot, model })),
  );
  const won = race.filter((c) => c.ok);
  const summary = { filled: fill.filter((c) => c.extra).length, lent_before_race: before, race: race.map((c) => ({ acct: c.acct.slice(-7), model: c.model, status: c.status, band: c.band, reason: c.body?.reason ?? null })) };
  t.note(summary);
  t.check('four seats filled 36 of 37', summary.filled === 36 && before === 36, summary);
  t.check('their base calls never touched the pot', base.every((c) => c.ok && c.band === '1.00'), base.map((c) => c.band));
  t.check('exactly one of four racers won the last call, as a burst', won.length === 1 && won[0].extra, summary.race);
  t.check('the other three were refused for burst capacity', race.filter((c) => !c.ok).every(refusedForPot), summary.race);
  t.check('the pot lent 37 and no more', (await lent(t, pot)) === 37 && persisted(t, [...fillers, x, y]).length === 37);
  await chargedOnce(t, [...fillers, x, y], [...fill, ...base, ...race], 'race');
  return summary;
}

/// Tokens are a second dimension of the same pot. Consent, wallet, cap and streams refuse
/// before the pot is asked, so none of them spends it.
export async function t10_burst_pot_limits(t) {
  const pot = t.acct('pot-lim');
  await sizePot(t, pot);
  const T = 30_000_000;
  const big = [];
  const tpm = [];
  for (let i = 0; i < 4; i++) {
    const a = await seat(t, `tpm${i}`);
    tpm.push(a);
    for (let j = 0; j < 2; j++) big.push(await ask(t, a, `big-${j}`, T + i * 2 + j, { pot, model: j ? QWEN : MODEL, input: 599_990, output: 10 }));
  }
  t.check('600,000-token calls past a $20 seat\'s 500,000 tpm are bursts', big.slice(0, 6).every((c) => c.extra), big.map((c) => c.band));
  t.check('six fit in 3,750,000 tpm and the seventh and eighth are refused on tokens', big.slice(6).every((c) => refusedForPot(c) && c.body?.resource === 'ai_tokens_per_minute'), big.slice(6).map((c) => c.body));
  const small = await ask(t, tpm[0], 'small', T + 10, { pot });
  t.check('a 20-token burst still fits beside them', small.extra, [small.status, small.band, small.body?.reason]);
  const lentAfterTokens = await lent(t, pot);
  t.check('the pot lent 7 calls and 3,600,020 tokens', lentAfterTokens === 7, lentAfterTokens);

  const off = await seat(t, 'consent', { burst_enabled: false });
  const empty = await seat(t, 'wallet', {}, null);
  const capped = await seat(t, 'cap', { burst_cap: '0.000000000001' });
  const refusals = {};
  for (const [name, acct] of Object.entries({ consent: off, wallet: empty, cap: capped })) {
    await series(t, acct, 'b', 5, T + 20, { pot });
    refusals[name] = (await ask(t, acct, 'extra', T + 25, { pot })).body?.reason;
  }
  t.check('consent, wallet and cap refuse as before', refusals.consent === 'burst_disabled' && refusals.wallet === 'burst_needs_wallet' && refusals.cap === 'burst_cap', refusals);

  const st = await seat(t, 'streams');
  await series(t, st, 'b', 5, T + 30, { pot });
  const long = { pot, scenario: { '*': { ...TINY, chunks: 6, pause_ms: 400 } } };
  const openA = ask(t, st, 'long-a', T + 35, long);
  const openB = ask(t, st, 'long-b', T + 35, long);
  await new Promise((r) => setTimeout(r, 600));
  const third = await ask(t, st, 'long-c', T + 35, long);
  const [a, b] = await Promise.all([openA, openB]);
  t.check('a third simultaneous stream is still refused, before the pot', third.status === 429 && third.body?.reason === 'streams', third.body);
  t.check('the two open bursts settle', a.extra && b.extra, [a.band, b.band]);
  t.check('refusals lent nothing: only the two open bursts were added', (await lent(t, pot)) === lentAfterTokens + 2);
  await chargedOnce(t, [...tpm, off, capped, st], [...big, small, a, b], 'limits');
  return { big: big.map((c) => [c.band, c.body?.resource ?? null]), refusals };
}

/// Retry, release, restart and the exact window edge.
export async function t10_burst_pot_retry_release_restart(t) {
  const pot = t.acct('pot-rrr');
  await sizePot(t, pot);
  const T = 40_000_000;
  const r = await seat(t, 'retry');
  await series(t, r, 'b', 5, T, { pot });
  const k1 = await ask(t, r, 'k1', T + 5, { pot });
  const k1again = await ask(t, r, 'k1', T + 6, { pot });
  t.check('a burst is admitted', k1.extra && k1.band === '1.10', [k1.status, k1.band]);
  t.check('retrying it returns the settled request and lends nothing more', k1again.status === 200 && k1again.body?.type === 'known' && (await lent(t, pot)) === 1, k1again.body?.type);
  const noSupply = await ask(t, r, 'k4', T + 7, { pot, scenario: { '*': { reject: true } } });
  t.check('when every route refuses, the burst is released and charged nothing', noSupply.status === 503 && noSupply.body?.receipt?.status === 'released', noSupply.body?.type);
  t.check('the pot keeps that call: suppliers were asked', (await lent(t, pot)) === 2);

  const fillers = [];
  for (let i = 0; i < 4; i++) fillers.push(await seat(t, `rfill${i}`));
  const fill = (await Promise.all(fillers.map((a, i) => series(t, a, 'f', i < 3 ? 15 : 10, T + 10, { pot })))).flat();
  t.check('fillers bring the pot to 37', (await lent(t, pot)) === 37, fill.filter((c) => c.extra).length);
  const k2 = await ask(t, r, 'k2', T + 30, { pot });
  const k2again = await ask(t, r, 'k2', T + 31, { pot });
  t.check('a burst past the pot is refused with its hold released', refusedForPot(k2) && k2.body?.receipt?.status === 'released', k2.body);
  t.check('retrying it returns the released request and lends nothing', k2again.status === 200 && k2again.body?.state === 'released' && (await lent(t, pot)) === 37, k2again.body?.state);
  const s = await state(t, r);
  t.check('k2 has one hold and one release in the ledger', ledgerCount(s, 'hold', 'k2') === 1 && ledgerCount(s, 'release', 'k2') === 1 && ledgerCount(s, 'settle', 'k2') === 0, ledgerEntries(s, 'k2').map((e) => e.kind));
  const k3 = await ask(t, r, 'k3', T + 32, { pot });
  t.check('released calls do not count in the seat\'s own window: the next ask is still band 1.10', refusedForPot(k3) && k3.body?.band === '1.10', k3.body?.band);

  const rowsBefore = persisted(t, [r, ...fillers]).length;
  await t.rt.restart();
  const afterRestart = await ask(t, fillers[3], 'after-restart', T + 33, { pot });
  t.check('after a restart the persisted pot still refuses the 38th', rowsBefore === 37 && refusedForPot(afterRestart), [rowsBefore, afterRestart.status, afterRestart.body?.reason]);
  const fresh = await seat(t, 'fresh');
  const freshBase = await ask(t, fresh, 'b-0', T + 33, { pot });
  t.check('a base call still runs with the pot full', freshBase.ok && freshBase.band === '1.00', freshBase.band);

  const late = await seat(t, 'late');
  await series(t, late, 'b', 5, T + 59_990, { pot });
  const edge = await ask(t, late, 'edge-59999', T + 5 + 59_999, { pot });
  const at = await ask(t, late, 'edge-60000', T + 5 + 60_000, { pot });
  const next = await ask(t, late, 'edge-60001', T + 5 + 60_001, { pot });
  t.check('k1\'s call still counts 59,999 ms later, with 1 ms to wait', refusedForPot(edge) && edge.body?.retry_after_ms === 1, edge.body);
  t.check('it frees at exactly 60,000 ms and one burst fits', at.extra, [at.status, at.band, at.body?.reason]);
  t.check('the next one waits for k4\'s call', refusedForPot(next) && next.body?.retry_after_ms === 1, next.body);
  await chargedOnce(t, [r, ...fillers, fresh, late], [k1, noSupply, ...fill, k2, k3, afterRestart, freshBase, edge, at, next], 'retry');
}

/// The pot moves only on verified, newer headroom events. A downgrade lends nothing past
/// the new size; a loss pauses every burst while the base keeps running at its price.
export async function t10_burst_pot_events(t) {
  const pot = t.acct('pot-ev');
  const T = 50_000_000;
  const a = await seat(t, 'ev-a');
  const baseA = await series(t, a, 'b', 5, T, { pot });
  const unset = await ask(t, a, 'unset', T + 5, { pot });
  t.check('an unconfigured pot lends nothing: bursts fail closed', refusedForPot(unset) && baseA.every((c) => c.ok), unset.body);
  t.check('v1 applies', (await setPot(t, pot, 1, HEADROOM)).status === 200);
  t.check('a synthetic proof backs it', (await prove(t, pot, { id: 'syn-proof-ev' })).status === 200);
  const from = t.provider.log.length;
  const unreachable = await ask(t, a, 'pot-down', T + 6, { pot, fault: 'pot-down' });
  const asked = t.provider.since(from).filter((e) => e.attempt?.startsWith(`${a}/pot-down#`)).length;
  t.check('an unreachable pot lends nothing: the hold is released and no supplier is asked', refusedForPot(unreachable) && unreachable.body?.resource === null && unreachable.body?.receipt?.status === 'released' && asked === 0, [unreachable.body?.resource, unreachable.body?.receipt?.status, asked]);
  const fillers = [];
  for (let i = 0; i < 3; i++) fillers.push(await seat(t, `efill${i}`));
  const fill = (await Promise.all(fillers.map((f) => series(t, f, 'f', 15, T + 10, { pot })))).flat();
  t.check('30 extra calls run', fill.filter((c) => c.extra).length === 30);

  const down = await setPot(t, pot, 2, DOWNGRADED);
  const afterDown = await ask(t, a, 'down', T + 40, { pot });
  t.check('after the downgrade to 27 rpm, 30 lent means no more bursts', down.status === 200 && refusedForPot(afterDown), [down.status, afterDown.body?.reason]);
  const stale = await setPot(t, pot, 1, HEADROOM);
  const conflict = await setPot(t, pot, 2, HEADROOM);
  const forged = await setPot(t, pot, 3, HEADROOM, { key: 'f'.repeat(64) });
  const replay = await setPot(t, pot, 2, DOWNGRADED);
  const ps = await potState(t, pot);
  t.check('an older version, a changed same version and a forged signature are refused', stale.status === 409 && conflict.status === 409 && forged.status === 401, [stale.status, conflict.status, forged.status]);
  t.check('the same event again changes nothing', replay.status === 200 && replay.json?.applied === false, replay.json);
  t.check('the pot holds v2 at 27 rpm', ps?.headroom?.version === 2 && ps.headroom.ai_requests_per_minute === 27, ps?.headroom);

  const lost = await setPot(t, pot, 3, LOST);
  const L = T + 70_000;
  const b = await seat(t, 'ev-b');
  const fromB = t.provider.log.length;
  const baseB = await series(t, b, 'b', 5, L, { pot, scenario: lossOfA(`${pot}/b`) });
  const burstB = await ask(t, b, 'burst', L + 5, { pot, scenario: lossOfA(`${pot}/b`) });
  const rerouted = t.provider.since(fromB).filter((e) => e.ev === 'reject' && e.attempt?.startsWith(`${b}/`)).length;
  t.check('after pool a is lost the pot is zero and the window has moved on: still no burst', lost.status === 200 && refusedForPot(burstB), burstB.body);
  t.check('base calls reroute to pool b at the base price with no wallet charge', rerouted === 5 && baseB.every((c) => c.ok && c.band === '1.00' && c.receipt.charged.wallet === ZERO), baseB.map((c) => [c.band, c.receipt?.charged.wallet]));
  await chargedOnce(t, [a, ...fillers, b], [...baseA, unset, unreachable, ...fill, afterDown, ...baseB, burstB], 'events');
}

export const brief = (c) => ({ request: c.request, status: c.status, band: c.band, reason: c.body?.reason ?? null, resource: c.body?.resource ?? null, receipt: c.receipt?.status ?? c.body?.receipt?.status ?? null });

// Keep log output independent of response bodies, account identifiers and credentials.
// Wallet deltas are signed picodollar strings. The last column is the change in held funds.
async function traceBurst(t, phase, c, allocations) {
  const { acct, request, model } = c;
  const s = await state(t, acct);
  const rows = ledgerEntries(s, request);
  const receipts = rows.map((r) => JSON.parse(r.receipt));
  const attempts = s.attempts.filter((a) => a.request === request);
  const events = supplierEvents(t, 0, acct, [request]);
  const loans = allocations.filter((a) => a.account === acct && a.request === request);
  const record = s.requests.find((r) => r.request === request);
  const trace = {
    phase, request, model, http: c.status, failure: c.failure, state: record?.state, cause: record?.reason,
    attempts: attempts.map((a) => [a.n, a.route, a.outcome]),
    supplier: events.map((e) => [e.ev, e.state ?? e.status ?? e.route]),
    allocation_tokens: loans.map((a) => String(a.tokens)),
    ledger: rows.map((r, i) => [r.seq, r.kind, receipts[i].status, r.wallet_available, r.wallet_held]),
    wallet: s.balance.wallet, held: s.balance.held,
  };
  console.log(`burst ${t.route} ${JSON.stringify(trace)}`);
  t.check(`${request} ${phase}: receipt identity and one allocation per dispatch`,
    receipts.length > 0 && receipts.every((r) => r.account === acct && r.request === request && r.item.model === model)
    && attempts.length <= 1 && loans.length === attempts.length && loans.every((a) => String(a.tokens) === '20')
    && events.every((e) => e.attempt === `${acct}/${request}#1` && !e.reused), trace);
  return { rows, receipts, attempts, events, balance: s.balance };
}

/// rr5 on the burst path. #3's `SalesBook::status` can report positive burst headroom from
/// supply the caller proposed alone. That vector is an estimate: signed and applied, it
/// still lends no burst, keeps no reservation, asks no supplier and charges nothing.
export async function t10_rr5_estimate_alone_is_not_permission(t) {
  const pot = t.acct('pot-rr5');
  const T = 60_000_000;
  const set = await setPot(t, pot, 1, HEADROOM);
  const a = await seat(t, 'rr5');
  const from = t.provider.log.length;
  const base = await series(t, a, 'b', 5, T, { pot });
  const burst = await ask(t, a, 'burst', T + 5, { pot });
  const larger = await setPot(t, pot, 2, { ...HEADROOM, ai_requests_per_minute: 1_000_000, ai_tokens_per_minute: 1_000_000_000_000 });
  const again = await ask(t, a, 'burst-larger', T + 6, { pot, model: QWEN });
  const bursts = [burst, again];
  const events = supplierEvents(t, from, a, bursts.map((c) => c.request));
  const { s, wallet } = await walletLeft(t, a);
  const summary = {
    estimates: [set.json?.headroom ?? set.status, larger.json?.headroom ?? larger.status],
    bursts: bursts.map(brief), pot_rows_live: await lent(t, pot), pot_rows_persisted: persisted(t, [a]).length,
    supplier_events: events.length, wallet_left: String(wallet),
    ledger: bursts.map((c) => ({ request: c.request, settle: ledgerCount(s, 'settle', c.request), release: ledgerCount(s, 'release', c.request) })),
  };
  t.note(summary);
  t.check('the pot applies the signed estimate of 37 rpm, then one of 1,000,000 rpm', set.status === 200 && larger.status === 200, [set.status, larger.status]);
  t.check('five base calls run at the base price', base.every((c) => c.ok && c.band === '1.00'), base.map((c) => c.band));
  t.check('neither ask past the base gains a burst', bursts.every((c) => !c.ok), summary.bursts);
  t.check('each is refused in band 1.10 for want of capacity proof', bursts.every((c) => forProof(c) && c.body?.band === '1.10'), summary.bursts);
  t.check('each hold is released', bursts.every((c) => c.body?.receipt?.status === 'released'), summary.bursts);
  t.check('the pot keeps no reservation for them, live or persisted', summary.pot_rows_live === 0 && summary.pot_rows_persisted === 0, [summary.pot_rows_live, summary.pot_rows_persisted]);
  t.check('no supplier was asked', events.length === 0, events.slice(0, 3));
  t.check('nothing settled and the wallet is untouched', wallet === pico('1.000000000000') && summary.ledger.every((l) => l.settle === 0 && l.release === 1), summary);
  return summary;
}

/// Only an independent capacity proof lets the pot lend, and only while it is current and
/// unrevoked. The pot lends the smaller of estimate and proof from its one window, so a
/// proof never adds a second limit. This candidate accepts synthetic proofs only.
export async function t10_rr5_capacity_proof(t) {
  const pot = t.acct('pot-proof');
  const T = 70_000_000;
  const R = T + 200_000;
  await setPot(t, pot, 1, HEADROOM);
  const a = await seat(t, 'proof-a');
  const b = await seat(t, 'proof-b');
  const from = t.provider.log.length;
  const calls = [];
  const go = async (acct, request, at, opts) => {
    const c = await ask(t, acct, request, at, { pot, ...opts });
    calls.push(c);
    return c;
  };
  const bases = async (at) => {
    for (const acct of [a, b]) calls.push(...(await series(t, acct, `base${at - T}`, 5, at, { pot })));
  };

  await bases(T);
  const missing = await go(a, 'missing', T + 5);

  const p1 = await prove(t, pot, { id: 'syn-proof-1', rpm: 3, from: T, until: T + 120_000 });
  const race = await Promise.all([[a, MODEL], [a, QWEN], [b, MODEL], [b, QWEN]].map(([acct, model], i) => go(acct, `race-${i}`, T + 6, { model })));
  const allocations = (await potState(t, pot)).allocations;
  const lentAfterRace = allocations.length;
  for (const c of race) {
    const { rows, receipts, events } = await traceBurst(t, 'race', c, allocations);
    const starts = events.filter((e) => e.ev === 'start');
    t.check(`${c.request}: one settlement or pre-dispatch release`,
      c.ok ? starts.length === 1 && starts[0].model === c.model && rows.map((r) => r.kind).join() === 'hold,settle'
          && isDeepStrictEqual(c.receipt, receipts.at(-1))
        : refusedForPot(c) && starts.length === 0 && rows.map((r) => r.kind).join() === 'hold,release'
          && isDeepStrictEqual(c.body.receipt, receipts.at(-1)));
  }

  await bases(T + 119_990);
  const edge = await go(a, 'edge-119999', T + 119_999);
  const expired = await go(b, 'expired-120000', T + 120_000);

  await bases(R);
  const p2 = await prove(t, pot, { id: 'syn-proof-2', from: R, until: R + 600_000 });
  const beforeRevoke = await go(a, 'before-revoke', R + 5);
  const rv = await revoke(t, pot, 'syn-proof-2');
  const rvAgain = await revoke(t, pot, 'syn-proof-2');
  const revoked = await go(b, 'revoked', R + 6);
  const regrant = await prove(t, pot, { id: 'syn-proof-2', from: R, until: R + 600_000 });
  const older = await prove(t, pot, { id: 'syn-proof-1', rpm: 3, from: T, until: T + 120_000 });
  const early = await revoke(t, pot, 'syn-proof-4');
  const lateGrant = await prove(t, pot, { id: 'syn-proof-4', from: R + 1, until: R + 600_000 });
  const live = await prove(t, pot, { id: 'syn-proof-3', from: R + 1, until: R + 600_000, basis: 'live' });
  const forged = await prove(t, pot, { id: 'syn-proof-3', from: R + 1, until: R + 600_000 }, { key: 'f'.repeat(64) });
  const unknown = await system(t.base(), 'capacity/proof', pot, { ...proofBody({ id: 'syn-proof-3', from: R + 1, until: R + 600_000 }), verified: true });
  const stillRevoked = await go(b, 'still-revoked', R + 7);

  const granted = calls.filter((c) => c.extra);
  const refused = calls.filter((c) => !c.ok);
  const events = [a, b].flatMap((acct) => supplierEvents(t, from, acct, refused.filter((c) => c.acct === acct).map((c) => c.request)));
  const ps = await potState(t, pot);
  const summary = {
    missing: brief(missing), race: race.map(brief), lent_after_race: lentAfterRace, edge: brief(edge), expired: brief(expired),
    before_revoke: brief(beforeRevoke), revoked: brief(revoked), still_revoked: brief(stillRevoked),
    intake: { p1: p1.status, p2: p2.status, revoke: [rv.status, rv.json?.applied], revoke_again: [rvAgain.status, rvAgain.json?.applied], regrant: [regrant.status, regrant.json?.error], older: [older.status, older.json?.error], revoke_first_then_grant: [early.status, lateGrant.status, lateGrant.json?.error], live: [live.status, live.json?.error], forged: forged.status, unknown_field: unknown.status },
    granted: granted.map((c) => c.request), pot_rows: persisted(t, [a, b]).length, supplier_events_for_refused: events.length, proof: ps?.proof ?? null, revoked_ids: ps?.revoked ?? null,
  };
  t.note(summary);
  const baseCalls = calls.filter((c) => c.request.startsWith('base'));
  t.check('all 30 base calls ran at the base price', baseCalls.length === 30 && baseCalls.every((c) => c.ok && c.band === '1.00'), baseCalls.filter((c) => !(c.ok && c.band === '1.00')).map(brief));
  t.check('missing proof: refused for capacity proof', forProof(missing), summary.missing);
  t.check('a synthetic proof of 3 rpm applies', p1.status === 200 && p1.json?.applied === true, p1.text);
  t.check('two seats on two models race for it: exactly 3 of 4 run as bursts', race.filter((c) => c.extra).length === 3 && lentAfterRace === 3, summary.race);
  t.check('the fourth is refused on the one shared rpm limit, not given a second one', race.filter((c) => !c.ok).every((c) => refusedForPot(c) && c.body?.resource === 'ai_requests_per_minute'), summary.race);
  t.check('stale proof: it lends at 119,999 ms and not at its expiry, 120,000 ms', edge.extra && forProof(expired), [summary.edge, summary.expired]);
  t.check('a newer proof applies and lends', p2.status === 200 && beforeRevoke.extra, [p2.status, summary.before_revoke]);
  t.check('revoked proof: the revocation applies once', rv.status === 200 && rv.json?.applied === true && rvAgain.status === 200 && rvAgain.json?.applied === false, summary.intake);
  t.check('revoked proof: the next burst is refused for capacity proof', forProof(revoked) && forProof(stillRevoked), [summary.revoked, summary.still_revoked]);
  t.check('a revoked proof never comes back and an older one never replaces a newer one', regrant.status === 409 && regrant.json?.error === 'revoked_proof' && older.status === 409 && older.json?.error === 'stale_proof', summary.intake);
  t.check('a revocation that arrives first still blocks the proof it names', early.status === 200 && lateGrant.status === 409 && lateGrant.json?.error === 'revoked_proof', summary.intake);
  t.check('a non-synthetic basis, a forged signature and an unknown field are refused', live.status === 400 && forged.status === 401 && unknown.status === 400, summary.intake);
  t.check('5 bursts ran in all and the pot kept exactly their 5 rows', granted.length === 5 && summary.pot_rows === 5 && (await lent(t, pot)) === 5, summary.granted);
  t.check('no refused ask reached a supplier', events.length === 0, events.slice(0, 3));
  await chargedOnce(t, [a, b], calls, 'proof');
  return summary;
}

// Four simultaneous dispatches with four places, so both Qwen faults fire regardless
// of admission order. The independent three-place race above still has to refuse one.
export async function t10_uncertain_burst(t) {
  const pot = t.acct('pot-uncertain');
  const T = 80_000_000;
  await setPot(t, pot, 1, HEADROOM);
  const proof = await prove(t, pot, { id: 'syn-uncertain', rpm: 4 });
  const a = await seat(t, 'no-start');
  const b = await seat(t, 'completed');
  // Two earlier windows and the concurrent sibling below pay three 475,000 pico
  // surcharges per seat, recreating the wallet comparison from the hosted failure.
  for (const acct of [a, b]) {
    for (const i of [0, 1, 2]) {
      const base = T + i * 61_000;
      const calls = await series(t, acct, `prime-${i}`, i === 2 ? 5 : 6, base, { pot, model: MODEL });
      t.check('prime each seat at the exact base and burst prices', calls.every((c, j) =>
        c.ok && c.receipt.charged.wallet === (j < 5 ? ZERO : '0.000000475000')));
    }
  }
  const send = (acct, i, opts = {}) => ask(t, acct, `race-${i}`, T + 122_006, { pot, ...opts });
  const [first, dropped, second, finished] = await Promise.all([
    send(a, 0), send(a, 1, { model: QWEN, scenario: { '*': { drop_before_start: true } } }),
    send(b, 2), send(b, 3, { model: QWEN, scenario: { '*': { ...TINY, status: 503, on_close: 'finish' } } }),
  ]);
  const allocations = (await potState(t, pot)).allocations;
  t.check('both sibling bursts settled and all four dispatches consumed one slot',
    proof.json?.applied && first.extra && second.extra && allocations.filter((r) => r.request.startsWith('race-')).length === 4);
  // Neither uncertain request is sent again. Read the stored holds after losing the writer.
  await t.rt.restart();
  const saved = persisted(t, [a, b]);
  t.check('each reservation survived the restart exactly once', allocations.length === saved.length
    && allocations.every((r) => saved.some((s) => s.account === r.account && s.request === r.request
      && s.tokens === String(r.tokens) && s.at_ms === String(r.at_ms))));

  const held = '0.000022363000';
  const premium = '0.000002033000';
  const paid = 1_425_000n;
  const reconcile = async (acct) => (await system(t.base(), 'reconcile', acct, {})).json;
  for (const c of [dropped, finished]) {
    const { acct, request } = c;
    const completed = c === finished;
    const id = `${acct}/${request}#1`;
    const before = await traceBurst(t, 'pending', c, saved);
    const pending = c.body?.status;
    const disputed = before.receipts.at(-1)?.disputed;
    t.check('502 exposes the disputed amount, remedy and exactly one uncertain attempt',
      c.status === 502 && c.failure === (completed ? 'upstream_status' : 'fetch_error')
      && c.body?.type === 'pending' && pending?.state === 'pending' && pending.cause === 'upstream_uncertain'
      && pending.disputed === held && pending.debited === ZERO && pending.remedy?.includes(held)
      && isDeepStrictEqual(pending.receipts, before.receipts) && before.attempts.length === 1
      && before.attempts[0].route === 'syn-qa' && before.attempts[0].outcome === 'uncertain');
    t.check('the entire wallet difference is held, with no pending debit',
      before.rows.map((r) => r.kind).join() === 'hold,pending' && disputed?.total === held
      && disputed.wallet === premium && before.balance.held === held
      && before.rows.reduce((sum, r) => sum + BigInt(r.wallet_held), 0n) === pico(premium)
      && pico(before.balance.wallet) + pico(premium) + paid === 10n ** 12n);
    if (!completed) {
      const unknown = await reconcile(acct);
      const still = await traceBurst(t, 'no-record', c, (await potState(t, pot)).allocations);
      t.check('absence of a supplier record cannot release a hold', unknown.length === 1
        && unknown[0].result?.state === 'pending' && unknown[0].result.applied === false
        && isDeepStrictEqual(still.balance, before.balance) && isDeepStrictEqual(still.rows, before.rows)
        && still.events.some((e) => e.ev === 'evidence' && e.state === 'not_received'));
      // Only the simulated supplier can confirm non-start, after the transport loss.
      t.provider.confirmNotStarted(id);
    }
    const resolved = await reconcile(acct);
    const again = await reconcile(acct);
    const after = await traceBurst(t, 'reconciled', c, (await potState(t, pot)).allocations);
    const receipt = after.receipts.at(-1);
    const result = resolved.find((r) => r.request === request)?.result;
    t.check('one authoritative resolution, no second reconciliation or extra work',
      resolved.length === 1 && result?.applied && isDeepStrictEqual(result.receipt, receipt)
      && again.length === 0 && after.attempts.length === 1
      && after.events.filter((e) => e.ev === 'start').length === Number(completed)
      && after.events.filter((e) => e.ev === 'drop_before_start').length === Number(!completed)
      && after.events.some((e) => e.ev === 'evidence' && e.state === (completed ? 'completed' : 'not_started')));
    t.check('wallet conserved through release or settlement at the original rate',
      after.rows.map((r) => r.kind).join() === (completed ? 'hold,pending,settle' : 'hold,pending,release')
      && after.balance.held === ZERO && pico(after.balance.wallet) + paid + (completed ? pico(premium) : 0n) === 10n ** 12n
      && pico(after.balance.spendable) === pico(before.balance.spendable) + (completed ? 0n : pico(held))
      && (completed ? receipt?.charged?.total === held && receipt.charged.wallet === premium
        : receipt?.released?.total === held && receipt.released.wallet === premium));
  }
}

/// Outside synthetic mode no proof can be made or read, the synthetic proof stored while
/// testing counts for nothing, and a signed estimate still lends nothing. Run on the same
/// build and storage with GANNET_MODE set to anything but "synthetic".
export async function t10_rr5_outside_synthetic_mode(t) {
  const T = 90_000_000;
  const ops = {
    proof: (await prove(t, 'burst', { id: 'syn-proof-outside' })).status,
    revoke: (await revoke(t, 'burst', 'syn-proof-deploy')).status,
    state: (await system(t.base(), 'capacity/state', 'burst', {})).status,
  };
  const stored = t.rt.persisted('SELECT id, basis FROM proof').map((r) => ({ id: r.id, basis: r.basis }));
  const estimate = await setPot(t, 'burst', 2, { ai_requests_per_minute: 1_000_000, ai_tokens_per_minute: 1_000_000_000_000 });
  const a = await seat(t, 'outside');
  const from = t.provider.log.length;
  // Only a prompt is accepted here: a bare count authorizes spend in synthetic mode alone.
  const question = 'Hello?';
  const base = await series(t, a, 'b', 5, T, { question });
  const burst = await ask(t, a, 'rr5-outside-burst', T + 5, { pot: t.acct('pot-proof'), question });
  const events = supplierEvents(t, from, a, [burst.request]);
  const settled = t.rt.persisted('SELECT kind FROM entry WHERE event_key = ?', eventKey('settle', burst.request)).length;
  const rows = persisted(t, [a]).length;
  const summary = { ops, stored, estimate: [estimate.status, estimate.json?.applied ?? estimate.json?.error], base: base.map((c) => c.band), burst: brief(burst), supplier_events: events.length, settled, pot_rows: rows };
  t.note(summary);
  t.check('capacity/proof, capacity/revoke and capacity/state are not served', ops.proof === 404 && ops.revoke === 404 && ops.state === 404, ops);
  t.check('the deployment pot\'s synthetic proof, made while testing, is still stored', stored.some((r) => r.id === 'syn-proof-deploy' && r.basis === 'synthetic'), stored);
  t.check('the signed estimate is still accepted', estimate.status === 200, summary.estimate);
  t.check('base calls run at the base price', base.every((c) => c.ok && c.band === '1.00'), summary.base);
  t.check('a burst is refused for capacity proof and its hold released', forProof(burst) && burst.body?.receipt?.status === 'released', summary.burst);
  t.check('no supplier was asked, nothing settled and the pot kept nothing', events.length === 0 && settled === 0 && rows === 0, summary);
  return summary;
}
