// Rollback drill: the previous Worker and this build take turns on one account's storage
// while a prompt is still pending.
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { body, last, std, usd, pico } from './cases.mjs';
import { earlier } from './earlier.mjs';
import { guard, scan } from './guard.mjs';
import { adoptAll, migrate } from './migration.mjs';
import { ask, streamed } from './prompt.mjs';
import { reply, startProvider } from './provider.mjs';
import { CANARY, PROMPT_KEY, Runtime, SUPPLIER_KEYS, SUPPLIER_VARS, SYSTEM_KEY, chat, provision, sleep, system, user } from './runtime.mjs';

const previous = earlier('0d4dce4c29ba80c5d961220e3b0674fa7fcb8834');
const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'gannet-prompt-'));
const persist = path.join(dir, 'state');
const account = 'acct_rollback';
const inventory = { accounts: [account], pots: [] };
const question = `What is the capital of France? ${CANARY}`;
const rt = new Runtime({ name: 'rollback', persist, port: 18817, logDir: dir });
const provider = await startProvider(18788, undefined, SUPPLIER_KEYS);
let token, term = 0;
const base = () => rt.base('direct');
const halt = async () => { rt.kill(); await sleep(450); };
/// The previous Worker knows no supplier key, so it gets the open supplier it was built for.
const start = async (old, vars) => {
  rt.config = old ? previous : 'wrangler.toml';
  rt.vars = old ? { SYSTEM_KEY } : { SYSTEM_KEY, WRITER_TERM: String(term), PROMPT_KEY, ...SUPPLIER_VARS, ...vars };
  provider.auth.keys = old ? null : SUPPLIER_KEYS;
  await rt.start();
};
/// The previous Worker writes no store that this build has closed, and this build none that the other one may have changed.
const registry = async (op, input) => { const r = await system(base(), op, 'term', input); return { status: r.status, body: r.json }; };
const adopt = async (all = migrate) => {
  term += 1;
  await start(false);
  assert.equal((await user(base(), '/v1/balance', token, null, 'GET')).status, 503);
  await all(path.join(persist, 'v3', 'do'), registry);
};
const release = async () => {
  assert.equal((await system(base(), 'capacity/pause', 'billing', { paused: true })).status, 200);
  await halt();
  await adopt(adoptAll);
  assert.deepEqual(await registry('term/release', {}), { status: 200, body: { phase: 'released', left: 0, refused: [] } });
};
const get = async (target) => {
  const r = await user(base(), target, token, null, 'GET');
  assert.equal(r.status, 200, `${target}: ${r.status}`);
  return r.json;
};
/// One request's receipts, by the route that every earlier Worker also serves.
const receipts = async (request) => (await get(`/v1/requests/${request}`)).receipts;
const balance = () => get('/v1/balance');
const send = (request, scenario, opts) => chat(base(), account, ask(request, question), { token, scenario: { '*': scenario }, ...opts });
const reconcile = async () => (await system(base(), 'reconcile', account, {})).json;
const starts = (request) => provider.log.filter((e) => e.ev === 'start' && e.attempt.startsWith(`${account}/${request}#`)).length;
const step = (text) => console.log(`ok  ${text}`);

try {
  await start(true);
  token = await provision(base(), account);
  await system(base(), 'ledger/credit', account, { event: 'grant', credit: { source: 'monthly', amount: '1.000000000000' } });
  await system(base(), 'plan', account, { seat_price: '2000.000000000000', members: 1, purchased: 1, burst_enabled: false, burst_cap: '0.000000000000' });
  assert.ok(last(await chat(base(), account, body('counted'), { token, scenario: std() }), 'receipt'));
  const counted = await receipts('counted');
  const before = await balance();
  await halt();
  step('previous Worker: a count-only request settled');

  await adopt();
  assert.deepEqual(await balance(), before);
  assert.deepEqual(await receipts('counted'), counted);
  const replay = await chat(base(), account, body('counted'), { token });
  assert.deepEqual([replay.status, replay.body.type, replay.body.receipts], [200, 'known', counted]);
  assert.equal((await send('counted', {})).status, 409);
  step('this build: same balance and receipt, and the old request keeps its identity');

  const settled = await send('settled', {});
  assert.equal(streamed(settled), reply([{ content: question }]));
  await send('cut', { chunks: 8, pause_ms: 200, on_close: 'finish' }, { dropAfter: 2 });
  await send('claim', { usage: { input: 5000, output: 1, cached: 0 } });
  await sleep(2500);
  const history = { settled: await receipts('settled'), cut: await receipts('cut'), claim: await receipts('claim') };
  assert.deepEqual(Object.values(history).map((h) => h.at(-1).status), ['settled', 'pending', 'pending']);
  const held = await balance();
  assert.equal((await guard(base(), inventory)).ready, true);
  await release();
  await halt();
  assert.equal(scan(persist, inventory).ready, true);
  step('this build: one prompt settled, one interrupted, one over-claimed; the downgrade guard passes');

  await start(true);
  assert.deepEqual(await balance(), held);
  for (const [request, rows] of Object.entries(history)) assert.deepEqual(await receipts(request), rows);
  const refused = await send('new-question', {});
  assert.equal(refused.status, 400);
  assert.equal(starts('new-question'), 0);
  provider.auth.keys = SUPPLIER_KEYS;
  assert.ok((await reconcile()).every((r) => r.result?.applied === false && r.result.state === 'pending'));
  assert.deepEqual(await balance(), held);
  provider.auth.keys = null;
  assert.ok(last(await chat(base(), account, body('counted-again'), { token, scenario: std() }), 'receipt'));
  const again = await receipts('counted-again');
  const spent = pico(again.at(-1).charged.total);
  assert.equal((await balance()).spendable, usd(pico(held.spendable) - spent));
  await halt();
  step('previous Worker again: same receipts, a prompt is refused with no hold, pending money stays held, count-only still works');

  await adopt();
  const first = await reconcile();
  assert.deepEqual(first.map((r) => [r.request, r.result?.applied ?? r.error]).sort(), [['claim', 422], ['cut', true]]);
  assert.deepEqual((await reconcile()).map((r) => r.request), ['claim']);
  assert.deepEqual(await receipts('counted-again'), again);
  assert.deepEqual(await receipts('claim'), history.claim);
  const cut = await receipts('cut');
  assert.deepEqual(cut.map((r) => r.status), ['held', 'pending', 'settled']);
  assert.deepEqual(['settled', 'cut', 'claim'].map(starts), [1, 1, 1]);
  const end = await balance();
  const charges = [counted, history.settled, again, cut].map((h) => pico(h.at(-1).charged.total));
  assert.equal(end.spendable, usd(10n ** 12n - charges.reduce((a, b) => a + b) - pico(end.held)));
  assert.equal(end.held, history.claim[0].held.total);
  await halt();
  step('this build again: the interrupted prompt settled once, the over-claim still charges nothing');

  const rotated = PROMPT_KEY.split('').reverse().join('');
  await start(false, { PROMPT_KEY: rotated });
  assert.equal((await send('settled', {})).status, 409);
  assert.deepEqual(await receipts('settled'), history.settled);
  assert.equal(starts('settled'), 1);
  await halt();
  step('a rotated prompt key: a repeat conflicts, reaches no supplier, and the receipt stays readable');

  const secrets = [CANARY, PROMPT_KEY, rotated, SYSTEM_KEY, token, ...Object.values(SUPPLIER_KEYS)];
  const files = fs.readdirSync(dir, { recursive: true }).map((f) => path.join(dir, f)).filter((f) => fs.statSync(f).isFile());
  const found = (text) => files.filter((f) => fs.readFileSync(f).includes(text)).length;
  assert.ok(found('counted-again') > 0, 'the scan must be able to see stored rows');
  assert.deepEqual(secrets.map(found), secrets.map(() => 0));
  step(`no prompt and no key in ${files.length} stored and logged files`);
} finally {
  rt.kill();
  await provider.close();
  fs.rmSync(dir, { recursive: true, force: true });
}
