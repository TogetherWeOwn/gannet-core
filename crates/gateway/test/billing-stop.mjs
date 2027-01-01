// Drill for an account that billing stops. A refund that comes before its payment stops it, and that payment ends the stop.
// In between nothing new may start. What was there before keeps its answer and is charged at most once. A request that
// already has its hold may still go to a supplier, and to a second one if the first says that it did not start. After
// an unclear outcome nobody may do the work again.
//
//   node test/billing-stop.mjs [BUILD [ERROR [PORT]]]     ERROR is a number from replay/planted.mjs, for its build
import assert from 'node:assert/strict';
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { body, CHARGE, HOLD, minus, std, until, ZERO } from './cases.mjs';
import { startProvider } from './provider.mjs';
import { BILLING_OWNER_KEY, call, chat, provision, ROOT, Runtime, SUPPLIER_KEYS, SUPPLIER_VARS, SYSTEM_KEY, system } from './runtime.mjs';

const [build = path.join(ROOT, 'build'), planted = '0', port = '18857'] = process.argv.slice(2);
const supplier = Number(port) + 2000;
const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'gannet-billing-stop-'));
const [config, worker] = ['wrangler.toml', 'worker.js'].map((f) => path.join(dir, f));
fs.writeFileSync(worker, fs.readFileSync(path.join(import.meta.dirname, 'paused.js'), 'utf8').replaceAll('../build/index.js', path.resolve(build, 'index.js')));
fs.writeFileSync(config, fs.readFileSync(path.join(ROOT, 'wrangler.toml'), 'utf8').replace('build/index.js', worker).replaceAll('18788', String(supplier)));
/// The requests whose first attempt waits, and what each of them waits for. `paused` has those that arrived.
const pauses = new Map();
const paused = new Set();
const pause = http.createServer(async (req, res) => {
  const request = decodeURIComponent(req.url.slice(1));
  paused.add(request);
  await pauses.get(request);
  res.end();
});
await new Promise((resolve) => pause.listen(0, '127.0.0.1', resolve));
const account = 'acct_stop';
const vars = { CLOCK: 'controlled', PAUSE: `http://127.0.0.1:${pause.address().port}`, SYSTEM_KEY, BILLING_OWNER_KEY, PLANTED: planted, ...SUPPLIER_VARS };
const rt = new Runtime({ name: 'billing-stop', config, persist: path.join(dir, 'state'), port: Number(port), vars, logDir: dir });
const provider = await startProvider(supplier, undefined, SUPPLIER_KEYS);
const base = () => rt.base('direct');

const ok = (r) => {
  assert.equal(r.status, 200, r.text);
  return r.json;
};
const sys = async (op, input = {}, opts) => ok(await system(base(), op, account, input, opts));
const owner = (action) => sys('billing/owner', { by: `o-${account}`, generation: '0', action }, { key: BILLING_OWNER_KEY });
const bill = (event) => sys('billing/event', { account, currency: 'USD', price_version: '2026-12-18', delivery: event.op, event });
const get = async (pathname) => ok(await call(base(), pathname, account, null, 'GET'));
/// The status of an answer, and its receipt or its error.
const ask = async (request, extra, scenario = std(), fault) => {
  const r = await chat(base(), account, body(request, extra), { scenario, fault });
  const { receipt, receipts, error, type } = r.body ?? r.lines.at(-1);
  return [r.status, receipt ?? receipts?.at(-1) ?? error ?? type];
};
const hold = async (request, max) => {
  const r = await call(base(), '/v1/ledger/hold', account, { request, item: { kind: 'machine', size: 'default' }, max });
  return [r.status, r.json.error ?? r.json];
};
const settle = () => sys('ledger/settle', { request: 'job', event: 'job-end', usage: { machine_seconds: 3600 } });
const release = () => sys('ledger/release', { request: 'unused', event: 'unused-end' });
const calls = () => provider.log.filter((e) => e.ev === 'start').length;
/// Every call for one request, and the supplier that got it.
const sent = (request) => provider.log.filter((e) => e.ev === 'start' && e.attempt.startsWith(`${account}/${request}#`)).map((e) => [e.attempt, e.route]);
/// Everything in `work` may store no ledger row and reach no supplier.
const changesNothing = async (work) => {
  const look = async () => {
    const { entries, requests, attempts } = await sys('ledger/state');
    return { entries, requests, attempts, calls: calls() };
  };
  const before = await look();
  await work();
  assert.deepEqual(await look(), before);
};
const step = (text) => console.log(`ok  ${text}`);

const CREDIT = '0.500000000000';
/// What an hour of the default machine costs.
const HOUR = '0.100000000000';
/// Costs more than the credit. Only the $2000 plan takes so many tokens in one minute.
const DEAR = { input_tokens: 8_000_000 };
/// Requests that end in a way that leaves open what the supplier did.
const UNSURE = ['unsure', 'cut', 'unclear', 'late'];
const first = {};

try {
  await rt.start();
  await provision(base(), account);
  await sys('plan', { seat_price: '2000.000000000000', members: 1, purchased: 1, burst_enabled: false, burst_cap: ZERO });
  await sys('ledger/credit', { event: 'grant', credit: { source: 'monthly', amount: CREDIT } });
  const purchase = { kind: 'topup', amount: '15.000000000000' };
  const { quote } = await owner({ op: 'quote', purchase });
  await owner({ op: 'checkout', key: 'top-up', purchase, expected_due: quote.due, expected_offset: quote.offset, expected_grant: quote.grant, expected_reclaim: quote.reclaim });
  first.settled = await ask('settled');
  assert.deepEqual([first.settled[0], first.settled[1].charged?.total], [200, CHARGE]);
  first.denied = await ask('denied', DEAR);
  first.deniedHold = await hold('denied-hold', '9.000000000000');
  for (const denied of [first.denied, first.deniedHold]) assert.deepEqual([denied[0], denied[1].status], [402, 'denied']);
  await ask('unsure', {}, std({ no_usage: true }));
  assert.equal((await get('/v1/requests/unsure')).state, 'pending');
  for (const request of ['job', 'unused']) assert.equal((await hold(request, HOUR))[0], 200);

  // The supplier answers `fine` and `cut` after the stop, and `late` after its lease. The Worker keeps a lease while a
  // supplier owes its first byte, so the Worker of `late` stops renewing, as one that dies would.
  const stopped = Promise.withResolvers();
  const expired = Promise.withResolvers();
  for (const [request, { promise }] of Object.entries({ fine: stopped, cut: stopped, late: expired })) provider.beforeResponse.set(`${account}/${request}#1`, () => promise);
  const before = calls();
  const running = { fine: ask('fine'), cut: ask('cut', {}, std({ no_usage: true })), late: ask('late', {}, std(), 'stall-renewal') };
  assert(await until(() => calls() === before + 3), 'the supplier has three requests');
  // `accepted` and `unclear` have their hold and wait before their first attempt. The supplier then refuses `accepted` and says that it did not
  // start. It refuses `unclear` without saying so, and its records show that it did the work.
  for (const request of ['accepted', 'unclear']) pauses.set(request, stopped.promise);
  running.accepted = ask('accepted', {}, { ...std(), 'syn-a': { reject: true } });
  running.unclear = ask('unclear', {}, { ...std(), 'syn-a': { status: 503, on_close: 'finish' } });
  assert(await until(() => ['accepted', 'unclear'].every((request) => paused.has(request))), 'two requests wait before their first attempt');
  const reserved = {};
  for (const request of ['accepted', 'unclear']) {
    const { attempts, receipts } = await get(`/v1/requests/${request}`);
    assert.deepEqual([attempts, receipts.map((r) => [r.status, r.held?.total])], [[], [['held', HOLD]]]);
    [reserved[request]] = receipts;
  }
  assert.equal((await bill({ op: 'refund', key: 'top-up', payment: 'p_1', refund: 'r_1', amount: quote.due })).review, true);
  assert.equal((await get('/v1/balance')).spendable, ZERO);
  step('billing stops the account while three requests run and two have only their hold');

  await changesNothing(async () => {
    for (const request of Object.keys(running)) {
      const [status, receipt] = await ask(request);
      assert.deepEqual([status, receipt.status], [409, 'held'], `${request} still runs`);
    }
    assert.deepEqual(await ask('new'), [409, 'billing_reconciliation']);
  });
  step('meanwhile a repeat of them starts nothing, and a new request is refused');

  stopped.resolve();
  first.fine = await running.fine;
  assert.deepEqual([first.fine[0], first.fine[1].charged?.total], [200, CHARGE]);
  step('the one that ends well is charged');

  await running.cut;
  const cut = await get('/v1/requests/cut');
  assert.deepEqual([cut.state, cut.balance.spendable], ['pending', ZERO]);
  step('the one without usage is pending, and its answer calls nothing spendable');

  first.accepted = await running.accepted;
  assert.deepEqual(sent('accepted'), [[`${account}/accepted#1`, 'syn-a'], [`${account}/accepted#2`, 'syn-b']]);
  const { charged, released } = first.accepted[1];
  assert.deepEqual([first.accepted[0], charged?.total, released?.total], [200, CHARGE, minus(HOLD, CHARGE)]);
  const accepted = await get('/v1/requests/accepted');
  assert.deepEqual(accepted.attempts.map((a) => [a.attempt, a.route, a.outcome]), [['accepted#1', 'syn-a', 'refused'], ['accepted#2', 'syn-b', 'completed']]);
  assert.deepEqual([accepted.state, accepted.receipts, accepted.debited], ['settled', [reserved.accepted, first.accepted[1]], CHARGE]);
  step('the one that had only its hold makes its first attempt, is refused, and ends at the second supplier with one receipt');

  first.unclear = await running.unclear;
  assert.deepEqual(sent('unclear'), [[`${account}/unclear#1`, 'syn-a']]);
  assert.deepEqual(first.unclear, [502, 'pending']);
  const unclear = await get('/v1/requests/unclear');
  assert.deepEqual([unclear.state, unclear.cause, unclear.disputed, unclear.receipts[0]], ['pending', 'upstream_uncertain', HOLD, reserved.unclear]);
  step('the one with an unclear refusal is pending, and no other supplier gets it');

  await until(async () => (await get('/v1/requests/late')).state !== 'active');
  const late = await get('/v1/requests/late');
  assert.deepEqual([late.state, late.cause], ['pending', 'lease_expired']);
  expired.resolve();
  await running.late;
  step('the one that lost its lease is pending');

  await changesNothing(async () => {
    const refused = [409, 'billing_reconciliation'];
    for (const extra of [{}, {}, DEAR]) assert.deepEqual(await ask('new', extra), refused);
    for (const max of [HOUR, '9.000000000000']) assert.deepEqual(await hold('new-hold', max), refused);
  });
  step('nothing new is accepted, denied or stored, and no supplier hears of it');

  await changesNothing(async () => {
    for (const request of ['settled', 'fine', 'accepted']) assert.deepEqual(await ask(request), first[request]);
    for (const request of UNSURE) {
      const [status, receipt] = await ask(request);
      assert.deepEqual([status, receipt.status], [200, 'pending'], request);
    }
    assert.deepEqual(await ask('denied', DEAR), first.denied);
    assert.deepEqual(await hold('denied-hold', '9.000000000000'), first.deniedHold);
    assert.deepEqual(await ask('denied'), [409, 'conflict']);
  });
  for (const request of UNSURE) assert.deepEqual(sent(request), [[`${account}/${request}#1`, 'syn-a']], `${request} is sent once`);
  step('every repeat gets its first answer, and no unsure work is sent again');

  const ends = [await settle(), await release()];
  assert.deepEqual([ends[0].charged.total, ends[1].status], [HOUR, 'released']);
  await sys('reconcile');
  for (const request of UNSURE) assert.equal((await get(`/v1/requests/${request}`)).debited, CHARGE);
  await changesNothing(async () => {
    assert.deepEqual([await settle(), await release()], ends);
    await sys('reconcile');
  });
  step('every open hold ends once');

  assert.equal((await bill({ op: 'paid', key: 'top-up', payment: 'p_1', amount: quote.due, fee: '0.740000000000', settled: true })).review, false);
  first.new = await ask('new');
  assert.deepEqual([first.new[0], first.new[1].charged?.total], [200, CHARGE]);
  await changesNothing(async () => {
    assert.deepEqual(await ask('new'), first.new);
    assert.deepEqual(await ask('denied', DEAR), first.denied);
  });
  const { held, spendable } = await get('/v1/balance');
  assert.deepEqual([held, spendable], [ZERO, minus(CREDIT, HOUR, ...Array(8).fill(CHARGE))]);
  step('the payment ends the stop: the refused request starts, and eight questions and one hour are paid once');
} finally {
  rt.kill();
  await provider.close();
  pause.closeAllConnections();
  pause.close();
  fs.rmSync(dir, { recursive: true, force: true });
}
