// Real questions through the Worker: what the supplier receives, what the developer reads
// and what the account pays. The supplier, its keys and its replies are simulated.
//
// Never pass a prompt, a reply or a key to `t.check`: every observed value is written to
// disk. Prompts carry CANARY, so the runner's scan fails if one reaches a file.
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { isDeepStrictEqual as same } from 'node:util';
import { fund, last, MODEL, pico, setPlan, settleRows, state, std, until, usd, X, ZERO } from './cases.mjs';
import { reply } from './provider.mjs';
import { call, CANARY, chat, ownerToken, sleep, SUPPLIER_KEYS, system, user } from './runtime.mjs';

const MAX_OUTPUT = 200;
const MAX_BYTES = 65_536;
const ASK = [
  `What is the capital of France? ${CANARY}`,
  `Translate “it's late” into Japanese:\nもう遅い? ${CANARY}`,
];

const says = (content, role = 'user') => ({ role, content });
export const ask = (request, content, extra = {}) =>
  ({ request, model: MODEL, messages: [says(content)], max_output_tokens: MAX_OUTPUT, ...extra });
export const streamed = (r) => r.lines.filter((l) => l.type === 'chunk').map((l) => l.data).join('');

export function assertPendingReconciliation({ status, json }, requests) {
  assert.equal(status, 200, 'rollback reconciliation must succeed');
  assert.ok(Array.isArray(json), 'rollback reconciliation must return a list of results');
  for (const row of json) {
    assert.equal(row?.error, undefined, 'rollback reconciliation row must not include an error');
  }
  assert.deepEqual(
    json.map((row) => [row?.request, row?.result?.applied, row?.result?.state]).sort(),
    [...requests].sort().map((request) => [request, false, 'pending']),
    'each expected request must remain pending exactly once',
  );
}

/// Written from the published rule, not from the Worker: 64 tokens for the request, 16 for
/// each message and one for each byte of text. Prices are picodollars per token.
const bound = (messages) => messages.reduce((n, m) => n + 16 + Buffer.byteLength(m.content), 64);
const cost = (input, output) => usd(BigInt(input) * 95_000n + BigInt(output) * 380_000n);
const holdFor = (body) => cost(bound(body.messages), body.max_output_tokens);

const roomy = { seat_price: '2000.000000000000', members: 1, purchased: 1 };
async function funded(t, name, amount = X) {
  const acct = t.acct(`prompt-${name}`);
  await fund(t, acct, 'monthly', amount);
  await setPlan(t, acct, roomy);
  return acct;
}
const read = async (t, acct, request) => (await call(t.base(), `/v1/requests/${request}`, acct, null, 'GET')).json;
const reconcile = async (t, acct, request) =>
  (await system(t.base(), 'reconcile', acct, {})).json.find((r) => r.request === request);
const events = (t, from, acct, kind) =>
  t.provider.since(from).filter((e) => e.ev === kind && e.attempt?.startsWith(`${acct}/`));
const got = (t, acct, attempt) => t.provider.received.get(`${acct}/${attempt}`);
const paid = (t, acct, attempt) => {
  const { usage } = t.provider.attempts.get(`${acct}/${attempt}`).evidence();
  return cost(usage.input, usage.output);
};
const spent = (s) => usd(pico(X) - pico(s.balance.spendable));

export async function prompt_two_questions(t) {
  const acct = await funded(t, 'two');
  const token = await ownerToken(t.base(), acct);
  let total = 0n;
  for (const [i, question] of ASK.entries()) {
    const body = ask(`two-${i}`, question);
    const r = await chat(t.base(), acct, body, { scenario: std({ usage: undefined, chunks: 6 }) });
    const sent = got(t, acct, `two-${i}#1`);
    const receipt = last(r, 'receipt')?.receipt;
    t.check(`question ${i + 1} streams its own answer`, r.status === 200 && r.chunks === 6 && streamed(r) === reply(body.messages), [r.status, r.chunks]);
    t.check('the supplier received exactly those messages and no caller count',
      same(sent?.input.messages, body.messages) && sent.input.max_output_tokens === MAX_OUTPUT && !('input_tokens' in sent.input));
    t.check('the supplier saw its own key and never the developer’s',
      sent?.headers.authorization === `Bearer ${SUPPLIER_KEYS['syn-a']}` && !JSON.stringify([sent.headers, sent.input]).includes(token));
    t.check('the hold is Gannet’s own bound', last(r, 'accepted')?.hold.held.total === holdFor(body), last(r, 'accepted')?.hold.held.total);
    const charge = sent && paid(t, acct, `two-${i}#1`);
    t.check('one debit at the supplier’s reported usage, within the hold',
      receipt?.charged.total === charge && pico(charge) < pico(holdFor(body)), receipt?.charged.total);
    const history = await user(t.base(), `/v1/receipts/two-${i}`, token, null, 'GET');
    t.check('the stored receipt is the streamed one', same(history.json?.at(-1), receipt), history.status);
    total += pico(receipt?.charged.total ?? ZERO);
  }
  t.check('two questions, two different answers', reply([says(ASK[0])]) !== reply([says(ASK[1])]));
  const s = await state(t, acct);
  t.check('two debits and an exact balance', settleRows(s) === 2 && s.balance.held === ZERO && total > 0n && pico(spent(s)) === total, s.balance);

  const body = ask('talk', '', { messages: [says(`Be brief. ${CANARY}`, 'system'), says(ASK[0]), says(`Paris. ${CANARY}`, 'assistant'), says(ASK[1])] });
  const r = await chat(t.base(), acct, body, { scenario: { '*': {} } });
  t.check('a conversation arrives whole and in order', same(got(t, acct, 'talk#1')?.input.messages, body.messages) && streamed(r) === reply(body.messages), r.status);
  t.check('its hold covers every message', last(r, 'accepted')?.hold.held.total === holdFor(body), last(r, 'accepted')?.hold.held.total);
}

export async function prompt_refused_before_hold(t) {
  const acct = await funded(t, 'refused');
  const from = t.provider.log.length;
  const q = ASK[0];
  const long = (n, char = 'a') => char.repeat(n);
  const bad = [
    ['no messages', { messages: [] }, 400, 'invalid_prompt'],
    ['null messages', { messages: null, input_tokens: 10 }, 400, 'invalid_prompt'],
    ['a string for messages', { messages: q }, 400, 'invalid_prompt'],
    ['empty text', { messages: [says('')] }, 400, 'invalid_prompt'],
    ['blank text', { messages: [says(' \n\t')] }, 400, 'invalid_prompt'],
    ['text that is not a string', { messages: [{ role: 'user', content: [q] }] }, 400, 'invalid_prompt'],
    ['an unknown role', { messages: [says(q, CANARY)] }, 400, 'invalid_prompt'],
    ['an unknown message field', { messages: [{ ...says(q), name: CANARY }] }, 400, 'invalid_prompt'],
    ['an answer as the last message', { messages: [says(q), says(q, 'assistant')] }, 400, 'invalid_prompt'],
    ['an unknown field', { [CANARY]: q }, 400, 'invalid_prompt'],
    ['a low caller count', { input_tokens: 1 }, 400, 'invalid_prompt'],
    ['a high caller count', { input_tokens: 1_000_000_000 }, 400, 'invalid_prompt'],
    ['no output limit', { max_output_tokens: undefined }, 400, 'invalid_prompt'],
    ['a zero output limit', { max_output_tokens: 0 }, 400, 'invalid_prompt'],
    ['a negative output limit', { max_output_tokens: -1 }, 400, 'invalid_prompt'],
    ['an unknown model', { model: 'deepseek-unknown' }, 400, 'unknown_model'],
    ['one message too many', { messages: Array.from({ length: 65 }, () => says(q)) }, 413, 'prompt_too_large'],
    ['one byte too many', { messages: [says(long(MAX_BYTES + 1))] }, 413, 'prompt_too_large'],
    ['one byte too many across messages', { messages: [says(long(MAX_BYTES)), says('a')] }, 413, 'prompt_too_large'],
    ['few characters but too many bytes', { messages: [says(long(22_000, '遅'))] }, 413, 'prompt_too_large'],
    ['a body past the read limit', { messages: [says(long(2_000_000))] }, 413, 'prompt_too_large'],
  ];
  for (const [i, [label, change, status, code]] of bad.entries()) {
    const r = await chat(t.base(), acct, ask(`bad-${i}`, q, change), { scenario: std() });
    t.check(`${label}: ${status} ${code}`, r.status === status && r.body?.error === code, [r.status, r.body?.error]);
    t.check(`${label}: the refusal repeats nothing`, !JSON.stringify(r.lines).includes(CANARY));
  }
  const broken = await user(t.base(), '/v1/chat', await ownerToken(t.base(), acct), `{"request":"bad-json","messages":[{"content":"${CANARY}`);
  t.check('broken JSON: 400, with nothing repeated', broken.status === 400 && broken.json?.error === 'invalid_json' && !broken.text.includes(CANARY), broken.status);
  const s = await state(t, acct);
  t.check('nothing was held, charged or recorded', s.balance.spendable === X && s.entries.length === 1, s.entries.length);
  t.check('no supplier was asked', t.provider.since(from).every((e) => !e.attempt?.startsWith(`${acct}/`)));

  const edge = ask('edge', long(MAX_BYTES));
  const r = await chat(t.base(), acct, edge, { scenario: { '*': { chunks: 1 } } });
  t.check('exactly 65,536 bytes is accepted and held in full', r.status === 200 && last(r, 'accepted')?.hold.held.total === holdFor(edge) && last(r, 'receipt'), r.status);
}

export async function prompt_plan_and_funds(t) {
  const small = t.acct('prompt-small');
  await fund(t, small, 'monthly', X);
  const from = t.provider.log.length;
  const over = await chat(t.base(), small, ask('over', ASK[0], { max_output_tokens: 5_000_000 }), { scenario: std() });
  t.check('a question past the plan’s tokens per minute is refused', over.status === 429 && over.body?.reason === 'rate', [over.status, over.body?.reason]);
  // One picodollar short of Gannet's own bound. The caller sends no number to argue with.
  const body = ask('poor', ASK[0]);
  const poor = await funded(t, 'poor', usd(pico(holdFor(body)) - 1n));
  const denied = await chat(t.base(), poor, body, { scenario: std() });
  t.check('one picodollar short of the bound is denied', denied.status === 402, denied.status);
  await fund(t, poor, 'monthly', '0.000000000001', 'top-up');
  const again = await chat(t.base(), poor, ask('enough', ASK[0].replace('France', 'Norway')), { scenario: { '*': {} } });
  t.check('the exact bound is enough', again.status === 200 && last(again, 'receipt'), again.status);
  t.check('neither refusal reached a supplier', events(t, from, small, 'start').length === 0 && events(t, from, poor, 'start').length === 1);

  // A denial is this request's final answer. The $20 plan makes the sixth call of the minute a burst, which needs a
  // wallet. Neither the price nor the limits of a later moment may change the answer.
  const busy = t.acct('prompt-denied');
  await fund(t, busy, 'monthly', '0.000060000000');
  const clock = 140_000_000;
  const call = (name, at, more) => chat(t.base(), busy, { ...ask(name, ASK[0]), ...more }, { scenario: { '*': { chunks: 1 } }, clock: clock + at });
  const original = await call('denied', 0);
  t.check('a question past the balance is denied', original.status === 402 && original.body?.receipt.status === 'denied', original.status);
  const fills = [];
  for (let i = 1; i <= 5; i++) fills.push(await call(`small-${i}`, i, { max_output_tokens: 1 }));
  t.check('five small calls fill the minute', fills.every((r) => r.status === 200 && last(r, 'receipt')), fills.map((r) => r.status));
  const answers = [];
  answers.push(await call('denied', 6));
  await setPlan(t, busy, { burst_enabled: true, burst_cap: X });
  answers.push(await call('denied', 6));
  await fund(t, busy, 'wallet', '0.000010000000');
  answers.push(await call('denied', 6));
  // The denied ID gets this 402 in a quiet minute too. Only a new ID shows that its repeats came in a full minute, with a
  // burst that was allowed and funded.
  const fresh = await call('fresh', 6);
  const burst = usd(pico(holdFor(body)) * 11n / 10n);
  t.check('a new call at that moment needs the burst price', fresh.status === 402 && fresh.body?.receipt.required === burst, [fresh.status, fresh.body?.reason ?? fresh.body?.receipt?.required]);
  t.check('its repeat in a burst gets the recorded denial', answers.every((r) => r.status === 402 && same(r.body?.receipt, original.body.receipt)), answers.map((r) => [r.status, r.body?.reason ?? r.body?.error]));
  const changed = await call('denied', 6, { messages: [says(ASK[1])] });
  t.check('the denied ID with a changed question conflicts', changed.status === 409, changed.status);
}

/// The money never follows a number the caller or the supplier merely claims.
export async function prompt_false_usage(t) {
  const acct = await funded(t, 'false');
  const limit = bound([says(ASK[0])]);
  const claims = [
    ['input', { input: limit + 1, output: 1, cached: 0 }],
    ['cached', { input: 1, output: 1, cached: limit }],
    ['output', { input: 1, output: MAX_OUTPUT + 1, cached: 0 }],
    ['huge', { input: Number.MAX_SAFE_INTEGER, output: 1, cached: Number.MAX_SAFE_INTEGER }],
  ];
  for (const [name, usage] of claims) {
    const request = `claim-${name}`;
    const body = ask(request, ASK[0]);
    const before = await state(t, acct);
    const r = await chat(t.base(), acct, body, { scenario: { '*': { usage } } });
    const s = await read(t, acct, request);
    t.check(`${name} past Gannet’s bound is not charged`, !last(r, 'receipt') && s?.state === 'pending' && s.debited === ZERO, [s?.state, s?.debited]);
    t.check(`${name}: only the original hold stays reserved`, s?.disputed === holdFor(body)
      && pico(s.balance.spendable) === pico(before.balance.spendable) - pico(holdFor(body)), s?.disputed);
    const rec = await reconcile(t, acct, request);
    const after = await read(t, acct, request);
    t.check(`${name}: reconciliation refuses the same claim`, rec && !rec.result?.applied && after?.state === 'pending' && after.debited === ZERO, rec?.error ?? null);
  }
  const top = ask('claim-top', ASK[0]);
  const r = await chat(t.base(), acct, top, { scenario: { '*': { usage: { input: limit, output: MAX_OUTPUT, cached: 0 } } } });
  t.check('usage equal to the bound settles at the full hold', last(r, 'receipt')?.receipt.charged.total === holdFor(top), r.status);

  // The older count-only form still exists for synthetic runs. A low count buys nothing.
  const low = await chat(t.base(), acct, { request: 'low', model: MODEL, input_tokens: 1, max_output_tokens: 1 }, { scenario: std() });
  const s = await read(t, acct, 'low');
  t.check('a count-only request that understates its input is not charged', !last(low, 'receipt') && s?.state === 'pending' && s.debited === ZERO, s?.state);
}

export async function prompt_same_id(t) {
  const acct = await funded(t, 'same');
  const body = ask('same', ASK[0]);
  const first = await chat(t.base(), acct, body, { scenario: { '*': {} } });
  const receipt = last(first, 'receipt')?.receipt;
  const from = t.provider.log.length;
  const changes = [
    ['question', { messages: [says(ASK[1])] }],
    ['one character', { messages: [says(`${ASK[0]} `)] }],
    ['role order', { messages: [says(ASK[0], 'system'), says(ASK[0])] }],
    ['output limit', { max_output_tokens: MAX_OUTPUT + 1 }],
    ['model', { model: 'qwen3.8-27b' }],
  ];
  for (const [label, change] of changes) {
    const r = await chat(t.base(), acct, { ...body, ...change }, { scenario: std() });
    t.check(`the same ID with a changed ${label} conflicts`, r.status === 409 && !JSON.stringify(r.lines).includes(CANARY), r.status);
  }
  const counts = await chat(t.base(), acct, { request: 'same', model: MODEL, input_tokens: bound(body.messages), max_output_tokens: MAX_OUTPUT }, { scenario: std() });
  t.check('the same ID as a bare count conflicts', counts.status === 409, counts.status);
  const again = await chat(t.base(), acct, body, { scenario: std() });
  t.check('the identical request returns the original receipt', receipt && again.status === 200 && again.body?.type === 'known' && same(again.body.receipts.at(-1), receipt), again.status);
  t.check('no repeat reached a supplier', events(t, from, acct, 'start').length === 0);
  const twins = await Promise.all([1, 2].map(() => chat(t.base(), acct, ask('twin', ASK[1]), { scenario: { '*': { chunks: 3, pause_ms: 100 } } })));
  t.check('two identical requests at once start one job', events(t, from, acct, 'start').length === 1 && twins.filter((r) => last(r, 'receipt')).length === 1, twins.map((r) => r.status));
  t.check('one debit for each ID', settleRows(await state(t, acct)) === 2);

  // A short question can be guessed. What is stored must not confirm the guess.
  const stored = t.rt.persisted('SELECT fingerprint FROM request WHERE request = ?', 'same').map((r) => r.fingerprint);
  const guesses = [body, body.messages, body.messages[0], ASK[0]].map((v) =>
    createHash('sha256').update(typeof v === 'string' ? v : JSON.stringify(v)).digest('hex'));
  t.check('no stored fingerprint is a plain hash of the question', stored.length > 0 && !stored.some((f) => guesses.includes(f)), stored.length);
}

export async function prompt_wrong_credentials(t) {
  const acct = await funded(t, 'mine');
  const other = await funded(t, 'other');
  const token = await ownerToken(t.base(), acct);
  const theirs = await ownerToken(t.base(), other);
  const from = t.provider.log.length;
  const parts = token.split('.');
  const wrong = [
    ['no key', null],
    ['a wrong secret', [...parts.slice(0, 3), '0'.repeat(64)].join('.')],
    ['another account’s name on this key', [parts[0], other, ...parts.slice(2)].join('.')],
    ['a supplier key', SUPPLIER_KEYS['syn-a']],
  ];
  for (const [label, key] of wrong) {
    const r = await chat(t.base(), null, ask('door', ASK[0]), { token: key, scenario: std() });
    t.check(`${label}: 401`, r.status === 401 && !JSON.stringify(r.lines).includes(CANARY), r.status);
  }
  t.check('no supplier was asked', events(t, from, acct, 'start').length + events(t, from, other, 'start').length === 0);

  const mine = await chat(t.base(), acct, ask('shared', ASK[0]), { scenario: { '*': {} } });
  const peek = await user(t.base(), '/v1/receipts/shared', theirs, null, 'GET');
  const status = await user(t.base(), '/v1/requests/shared', theirs, null, 'GET');
  t.check('another tenant cannot read the request or its receipt', last(mine, 'receipt') && peek.status === 404 && status.status === 404, [peek.status, status.status]);
  const own = await chat(t.base(), other, ask('shared', ASK[1]), { scenario: { '*': {} } });
  t.check('the same ID in another tenant is its own request and answer', streamed(own) === reply([says(ASK[1])]) && streamed(mine) === reply([says(ASK[0])]), own.status);
  const [a, b] = [await state(t, acct), await state(t, other)];
  t.check('each tenant paid once, for its own', settleRows(a) === 1 && settleRows(b) === 1
    && spent(a) === paid(t, acct, 'shared#1') && spent(b) === paid(t, other, 'shared#1'), [spent(a), spent(b)]);
}

export async function prompt_failover(t) {
  const acct = await funded(t, 'over');
  const only = async (request, scenario) => {
    const from = t.provider.log.length;
    const r = await chat(t.base(), acct, ask(request, ASK[0]), { scenario });
    return { r, from, s: await read(t, acct, request) };
  };
  const refused = await only('fo-refused', { 'syn-a': { reject: true }, '*': { chunks: 6 } });
  const b = got(t, acct, 'fo-refused#2');
  t.check('a refusal before work moves the same question to the next supplier', streamed(refused.r) === reply([says(ASK[0])])
    && b?.route === 'syn-b' && same(b.input.messages, [says(ASK[0])]), refused.r.status);
  t.check('the next supplier gets its own key', b?.headers.authorization === `Bearer ${SUPPLIER_KEYS['syn-b']}`);
  t.check('one debit after failover', refused.s?.debited === paid(t, acct, 'fo-refused#2'), refused.s?.debited);

  const { keys } = t.provider.auth;
  try {
    t.provider.auth.keys = { ...keys, 'syn-a': 'rotated-at-the-supplier' };
    const rotated = await only('fo-key', { '*': { chunks: 6 } });
    t.check('a supplier that rejects Gannet’s key before work is replaced once', streamed(rotated.r) === reply([says(ASK[0])])
      && rotated.s?.attempts.map((a) => `${a.route}:${a.outcome}`).join() === 'syn-a:refused,syn-b:completed', rotated.s?.attempts?.map((a) => a.outcome));
    // The refusing supplier never records the attempt, so it has no evidence to give later.
    const cut = await chat(t.base(), acct, ask('fo-cut', ASK[0]), { dropAfter: 1, scenario: { '*': { chunks: 4, pause_ms: 200, on_close: 'finish' } } });
    await until(() => t.provider.attempts.get(`${acct}/fo-cut#2`)?.evidence().state === 'completed', 5000);
    t.provider.auth.keys = keys;
    const rec = await reconcile(t, acct, 'fo-cut');
    const settled = await read(t, acct, 'fo-cut');
    t.check('an answer cut after such a replacement is charged once, by reconciliation', cut.chunks === 1 && rec?.result?.applied === true
      && settled?.state === 'settled' && settled.debited === paid(t, acct, 'fo-cut#2'), [cut.chunks, settled?.state, settled?.debited]);
    t.provider.auth.keys = {};
    const before = await state(t, acct);
    const none = await only('fo-none', std());
    const after = await state(t, acct);
    t.check('no accepted key: the hold is released and nothing is charged', none.r.status === 503 && none.r.body?.type === 'no_supply'
      && none.s?.state === 'released' && after.balance.spendable === before.balance.spendable, [none.r.status, none.s?.state]);
  } finally {
    t.provider.auth.keys = keys;
  }

  for (const [request, scenario] of [['fo-500', { status: 500 }], ['fo-503', { status: 503 }], ['fo-slow', { hang_ms: 2500 }], ['fo-moved', { redirect: 'syn-b' }]]) {
    const held = await state(t, acct);
    const { r, s, from } = await only(request, { 'syn-a': scenario, '*': {} });
    const asked = t.provider.since(from).filter((e) => e.ev === 'start' || e.ev === 'unauthorized');
    t.check(`${request}: work may have started, so nobody else is asked`, r.status === 502 && asked.length === 1 && asked[0].route === 'syn-a', asked.map((e) => e.route));
    t.check(`${request}: pending, reserved and not charged`, s?.state === 'pending' && s.debited === ZERO
      && pico(s.balance.held) === pico(held.balance.held) + pico(holdFor(ask(request, ASK[0]))), s?.state);
  }
}

export async function prompt_interrupted(t) {
  const acct = await funded(t, 'cut');
  const whole = reply([says(ASK[0])]);
  const from = t.provider.log.length;
  const cut = await chat(t.base(), acct, ask('cut', ASK[0]), { dropAfter: 2, scenario: { '*': { chunks: 8, pause_ms: 200, on_close: 'finish' } } });
  let s;
  for (let i = 0; i < 60 && s?.state !== 'pending'; i++) {
    await sleep(100);
    s = await read(t, acct, 'cut');
  }
  t.check('the developer keeps the start of that answer', cut.chunks === 2 && whole.startsWith(streamed(cut)) && streamed(cut).length > 0, cut.chunks);
  t.check('a dropped stream is pending, reserved and not charged', s?.state === 'pending' && s.debited === ZERO && s.disputed === holdFor(ask('cut', ASK[0])), s?.state);
  const again = await chat(t.base(), acct, ask('cut', ASK[0]), { scenario: std() });
  t.check('asking again returns the pending request', again.status === 200 && again.body?.state === 'pending', again.body?.state);
  await sleep(2000);
  t.check('the supplier was asked once: no silent retry', events(t, from, acct, 'start').length === 1, events(t, from, acct, 'start').length);
  const rec = await reconcile(t, acct, 'cut');
  const done = await read(t, acct, 'cut');
  t.check('reconciliation charges the supplier’s record once', rec?.result?.applied === true
    && rec.result.receipt.charged.total === paid(t, acct, 'cut#1') && same(done?.receipts.at(-1), rec.result.receipt), rec?.result?.state);
  t.check('a second reconciliation finds nothing', (await reconcile(t, acct, 'cut')) === undefined);
  const replay = await chat(t.base(), acct, ask('cut', ASK[0]), { scenario: std() });
  t.check('asking again now returns that receipt', same(replay.body?.receipts?.at(-1), rec?.result?.receipt), replay.body?.state);

  const died = await chat(t.base(), acct, ask('died', ASK[1]), { scenario: { '*': { chunks: 6, pause_ms: 50, die_after: 3 } } });
  const d = await read(t, acct, 'died');
  t.check('a supplier that dies midway leaves its part and no charge', reply([says(ASK[1])]).startsWith(streamed(died)) && died.chunks > 0 && died.chunks === d?.forwarded
    && last(died, 'pending')?.cause === 'stream_broken' && d?.debited === ZERO, [died.chunks, d?.state]);
  const partial = await reconcile(t, acct, 'died');
  t.check('partial evidence charges nothing', partial?.result?.applied === false && partial.result.state === 'pending', partial?.result?.state);
  const end = await state(t, acct);
  t.check('one debit in all, and only the broken request still held', settleRows(end) === 1
    && end.balance.held === holdFor(ask('died', ASK[1])) && pico(spent(end)) === pico(paid(t, acct, 'cut#1')) + pico(end.balance.held), end.balance);
}

/// Run without the prompt key, then without supplier keys: a prompt must stop before any hold.
export async function prompt_unconfigured(t) {
  const acct = await funded(t, `bare-${t.route}`);
  const from = t.provider.log.length;
  const r = await chat(t.base(), acct, ask('bare', ASK[0]), { scenario: std() });
  const s = await state(t, acct);
  t.check('a deployment without its keys refuses prompts', r.status === 503 && !JSON.stringify(r.lines).includes(CANARY), r.status);
  t.check('nothing was held and no supplier was asked', s.entries.length === 1 && s.balance.spendable === X && events(t, from, acct, 'start').length === 0, s.entries.length);
}

/// Run outside synthetic mode: a caller's own count never authorizes spend there.
export async function prompt_outside_synthetic_mode(t) {
  const acct = await funded(t, 'outside');
  const from = t.provider.log.length;
  const counted = await chat(t.base(), acct, { request: 'count', model: MODEL, input_tokens: 10, max_output_tokens: 10 });
  t.check('a count without a prompt is refused', counted.status === 400 && counted.body?.error === 'prompt_required', [counted.status, counted.body?.error]);
  t.check('and no supplier was asked', events(t, from, acct, 'start').length === 0);
  const r = await chat(t.base(), acct, ask('real', ASK[0]));
  t.check('a prompt is metered, answered and charged once', streamed(r) === reply([says(ASK[0])])
    && last(r, 'receipt')?.receipt.charged.total === paid(t, acct, 'real#1'), r.status);
}
