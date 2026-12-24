// Rollback drill for denied requests. An earlier Worker stores a denial without the question it answered. Its receipt
// and its old answers must survive every change of Worker, whoever asks first afterwards.
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { body, ZERO } from './cases.mjs';
import { earlier } from './earlier.mjs';
import { startProvider } from './provider.mjs';
import { PROMPT_KEY, Runtime, SUPPLIER_KEYS, SUPPLIER_VARS, SYSTEM_KEY, chat, provision, sleep, system } from './runtime.mjs';

const previous = earlier('0d4dce4c29ba80c5d961220e3b0674fa7fcb8834');
const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'gannet-denied-'));
const account = 'acct_denied';
const rt = new Runtime({ name: 'denied', persist: path.join(dir, 'state'), port: 18817, logDir: dir });
const provider = await startProvider(18788, undefined, SUPPLIER_KEYS);
const start = async (old) => {
  rt.kill();
  await sleep(450);
  rt.config = old ? previous : 'wrangler.toml';
  rt.vars = old ? { SYSTEM_KEY } : { SYSTEM_KEY, PROMPT_KEY, ...SUPPLIER_VARS };
  await rt.start();
};
/// Two different requests at one price: an output token costs as much as four input tokens.
const SAME_PRICE = { a: { input_tokens: 100, max_output_tokens: 200 }, b: { input_tokens: 500, max_output_tokens: 100 } };
const ask = async (request, which) => {
  const r = await chat(rt.base('direct'), account, body(request, SAME_PRICE[which]));
  return [r.status, r.body?.receipt ?? r.body?.error];
};
const ledger = async () => (await system(rt.base('direct'), 'ledger/state', account, {})).json;
const credit = (event, amount) => system(rt.base('direct'), 'ledger/credit', account, { event, credit: { source: 'monthly', amount } });
const first = {};
/// Asks for each ID in the given order. Every answer must be the first one, and nothing may be written or held.
const same = async (orders) => {
  const before = await ledger();
  for (const [request, order] of Object.entries(orders)) {
    for (const which of order) assert.deepEqual(await ask(request, which), first[request], `${request} asked as ${which} in ${order}`);
  }
  assert.deepEqual(await ledger(), before);
};
const step = (text) => console.log(`ok  ${text}`);

try {
  await start(true);
  await provision(rt.base('direct'), account);
  await system(rt.base('direct'), 'plan', account, { seat_price: '2000.000000000000', members: 1, purchased: 1, burst_enabled: false, burst_cap: ZERO });
  await credit('grant', '0.000050000000');
  // Only the $2000 plan takes this many tokens a minute without a burst. Every smaller plan refuses with 429, before it looks
  // at the balance.
  const large = await chat(rt.base('direct'), account, body('large', { input_tokens: 8_000_000 }));
  assert.deepEqual([large.status, large.body?.receipt?.spendable], [402, '0.000050000000'], 'the plan and the grant took effect');
  for (const request of ['old-ba', 'old-ab', 'old-late']) {
    first[request] = await ask(request, 'a');
    assert.deepEqual([first[request][0], first[request][1].status], [402, 'denied']);
  }
  await same({ 'old-ba': 'ba', 'old-ab': 'ab' });
  step('previous Worker: three denials, and it returns each to any request at the same price');

  await start(false);
  await same({ 'old-ba': 'baba', 'old-ab': 'abab' });
  first.new = await ask('new', 'a');
  assert.equal(first.new[0], 402);
  await same({ new: 'aa' });
  assert.deepEqual(await ask('new', 'b'), [409, 'conflict']);
  await same({ new: 'a' });
  step('this build: no repeat claims an earlier denial, and a new denial keeps its own request');

  await start(true);
  await same({ 'old-ba': 'ba', 'old-ab': 'ab', new: 'ba' });
  step('previous Worker again: the same answers for all of them');

  await start(false);
  await credit('top-up', '1.000000000000');
  await same({ 'old-ba': 'ba', 'old-ab': 'ab', 'old-late': 'ba', new: 'a' });
  assert.deepEqual(await ask('new', 'b'), [409, 'conflict']);
  // No repeat changed the ledger, so this was the balance before the first of them.
  assert.equal((await ledger()).balance.spendable, '1.000050000000', 'the top-up took effect');
  assert.equal(provider.log.filter((e) => e.ev === 'start').length, 0);
  step('this build again, after a top-up: every denial keeps its first answer, and no supplier was called');
} finally {
  rt.kill();
  await provider.close();
  fs.rmSync(dir, { recursive: true, force: true });
}
