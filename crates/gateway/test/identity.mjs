// Final usage must prove the model on the original hold, even when no output
// preceded it or the route has changed by the time evidence arrives.
import { isDeepStrictEqual as same } from 'node:util';
import { call, chat, system } from './runtime.mjs';
import { body, CHARGE, fund, HOLD, last, minus, MODEL, state, std, USAGE, X, ZERO } from './cases.mjs';

const OTHER = 'qwen3.8-27b';
const request = 'proof';
const attempt = request + '#1';
const usage = { tokens: USAGE };

export async function t6_model_proof(t) {
  const cases = [
    ['valid', { usage_twice: 'same' }, null],
    ['wrong', { model: OTHER }, 'substitution'],
    ['blind', { model: OTHER, usage_model: null }, 'stream_broken'],
    ['replacement', { model: OTHER }, 'substitution'],
    ['missing', { usage_model: null }, 'stream_broken'],
    ['partial', { chunks: 1, tool_call_at: 1, usage_model: OTHER }, 'substitution'],
    ['duplicate', { usage_twice: 'same', duplicate_model: OTHER }, 'substitution'],
    ['omitted', { usage_twice: 'same', duplicate_model: null }, 'stream_broken'],
    ['late', { usage_model: null, usage_twice: 'same' }, 'stream_broken'],
    ['truncated', { usage_twice: 'truncated' }, 'stream_broken'],
    // Separate trigger for reconciliation. The original stream cannot settle even on the old build.
    ['drift', { no_usage: true, model: OTHER }, 'missing_usage'],
  ];
  const from = t.provider.log.length;
  const account = (name) => t.acct(`model-${name}`);
  const status = async (name) => (await call(t.base(), '/v1/requests/' + request, account(name), null, 'GET')).json;
  const reconcile = async (name) => (await system(t.base(), 'reconcile', account(name))).json;
  const before = new Map();
  const outcomes = {};
  for (const [name, scenario, cause] of cases) {
    const acct = account(name);
    await fund(t, acct, 'monthly', X);
    const config = std({ chunks: 0, ...scenario });
    const replacement = name === 'replacement';
    if (replacement) config['syn-a'] = { reject: true };
    const r = await chat(t.base(), acct, body(request), { scenario: config });
    const s = await status(name);
    const { entries } = await state(t, acct);
    before.set(name, { s, entries });
    outcomes[name] = s.cause ?? s.state;
    const kinds = entries.map((e) => e.kind).join();
    t.check(`${name} only the admitted attempts for the requested model`, r.status === 200 && r.chunks === (scenario.chunks ?? 0)
      && s.attempts.length === (replacement ? 2 : 1) && s.attempts[0].attempt === attempt && s.attempts[0].route === 'syn-a'
      && (!replacement || (s.attempts[0].outcome === 'refused' && s.attempts[1].route === 'syn-b'))
      && s.receipts.every((p) => p.account === acct && p.request === request && p.item.model === MODEL));
    if (cause) {
      t.check(`${name} no charge for conflicting or unproven usage`, !last(r, 'receipt') && last(r, 'pending')?.cause === cause
        && s.state === 'pending' && s.cause === cause && s.debited === ZERO && s.disputed === HOLD
        && s.balance.held === HOLD && s.balance.wallet === ZERO && s.balance.spendable === minus(X, HOLD)
        && kinds === 'credit,hold,pending', { cause: s.cause, debit: s.debited, kinds });
    } else {
      const paid = last(r, 'receipt')?.receipt;
      t.check('usage alone with matching duplicate settles once', s.state === 'settled' && s.debited === CHARGE
        && paid?.charged.total === CHARGE && same(paid, s.receipts.at(-1)) && s.balance.held === ZERO
        && s.balance.spendable === minus(X, CHARGE) && kinds === 'credit,hold,settle'
        && last(r, 'duplicate_usage')?.sequence === paid.sequence, { debit: s.debited, kinds });
    }
  }

  // The old relay projected a usage event to token counts alone. These two
  // completed supplier records become indistinguishable under that projection.
  const record = (name) => t.provider.attempts.get(account(name) + '/' + attempt).evidence();
  const good = record('valid');
  const bad = record('wrong');
  const sameCounts = same(good.usage, bad.usage) && same(good.usage, USAGE);
  t.check('usage without identity cannot distinguish the substituted model from the paid control',
    sameCounts && good.state === 'completed' && bad.state === 'completed' && good.model === MODEL && bad.model === OTHER
    && before.get('valid').s.debited === CHARGE && before.get('wrong').s.debited === ZERO);

  for (const [model, code, error] of [[undefined, 400, 'invalid_json'], [OTHER, 409, 'model_mismatch']]) {
    const completion = { attempt, usage, model };
    const settle = await system(t.base(), 'settle', account('valid'), { request, epoch: 1, ...completion });
    const apply = await system(t.base(), 'reconcile/apply', account('wrong'), { request, evidence: { kind: 'completed', ...completion } });
    t.check(`identity required on settlement replay and reconciliation (${error})`,
      [settle, apply].every((r) => r.status === code && r.json?.error === error), [settle.status, apply.status]);
  }
  const foreign = { attempt: request + '#2', usage, model: MODEL };
  const replay = await system(t.base(), 'settle', account('valid'), { request, epoch: 1, ...foreign });
  const forged = await system(t.base(), 'reconcile/apply', account('wrong'), { request, evidence: { kind: 'completed', ...foreign } });
  t.check('the correct model on another attempt cannot authorize a receipt',
    [replay, forged].every((r) => r.status === 409 && r.json?.error === 'unknown_attempt'), [replay.status, forged.status]);
  for (const op of ['settle', 'release']) {
    const r = await system(t.base(), 'ledger/' + op, account('wrong'), { request, event: 'raw-' + op, usage });
    t.check(`ledger ${op} cannot bypass a pending chat`, r.status === 409 && r.json?.error === 'chat_request', r.status);
  }

  const vars = t.rt.vars;
  try {
    const routes = [['syn-a', OTHER], ['syn-b', MODEL]].map(([id, model]) => ({
      id, model, url: `http://127.0.0.1:${t.provider.port}/${id}`, terms: 'synthetic-v1', tools: 'openai-v1',
    }));
    t.rt.vars = { ...vars, ROUTES: JSON.stringify(routes) };
    await t.rt.restart();
    const evidence = record('drift');
    const [row] = await reconcile('drift');
    outcomes.reused = row.result?.state;
    t.check('reusing the route ID for the substituted model cannot authorize a charge',
      evidence.state === 'completed' && evidence.model === routes[0].model && evidence.model !== MODEL
      && same(evidence.usage, USAGE)
      && row.result?.state === 'pending' && row.result.applied === false && same(await status('drift'), before.get('drift').s));
  } finally {
    t.rt.vars = vars;
    await t.rt.restart();
  }

  for (const name of ['wrong', 'blind', 'replacement']) {
    const [wrong] = await reconcile(name);
    t.check(`${name} mismatched provider record keeps the full hold`, wrong.result?.state === 'pending' && wrong.result.applied === false);
  }
  // Withhold identity from the independent supplier record until the final reconciliation.
  const source = t.provider.attempts.get(account('missing') + '/' + attempt);
  const proof = source.evidence;
  source.evidence = () => ({ ...proof(), model: undefined });
  try {
    const [missing] = await reconcile('missing');
    outcomes.unproven = missing.result?.state;
    t.check('a completed record without model cannot settle', missing.result?.state === 'pending' && missing.result.applied === false);
  } finally {
    source.evidence = proof;
  }

  for (const [name, { s, entries }] of before) {
    const r = await chat(t.base(), account(name), body(request), { scenario: std() });
    t.check(`${name} retry after restart preserves all receipts, attempts and ledger rows`,
      r.status === 200 && r.body?.type === 'known' && r.body.state === s.state && same(r.body.receipts, s.receipts)
      && same(await status(name), s) && same((await state(t, account(name))).entries, entries));
  }
  const [resolved] = await reconcile('missing');
  const again = await reconcile('missing');
  const mismatch = await system(t.base(), 'reconcile/apply', account('missing'), {
    request, evidence: { kind: 'completed', attempt, usage, model: OTHER },
  });
  t.check('a mismatched replay cannot claim the reconciliation receipt',
    mismatch.status === 409 && mismatch.json?.error === 'model_mismatch');
  const retry = await chat(t.base(), account('missing'), body(request), { scenario: std() });
  const paid = await status('missing');
  const { entries } = await state(t, account('missing'));
  t.check('authoritative original identity settles the pending hold exactly once', resolved.result?.applied === true
    && again.length === 0 && same(resolved.result.receipt, paid.receipts.at(-1)) && same(retry.body?.receipts, paid.receipts)
    && paid.state === 'settled' && paid.receipts.at(-1).item.model === MODEL && paid.debited === CHARGE
    && paid.balance.held === ZERO && paid.balance.wallet === ZERO && paid.balance.spendable === minus(X, CHARGE)
    && entries.map((e) => e.kind).join() === 'credit,hold,pending,settle');
  const events = t.provider.since(from);
  const starts = events.filter((e) => e.ev === 'start');
  const expected = cases.flatMap(([name]) => (name === 'replacement' ? [1, 2] : [1])
    .map(n => [account(name) + '/' + request + '#' + n, MODEL]));
  t.check('no replay of any work or tool', same(starts.map((e) => [e.attempt, e.model]), expected)
    && events.filter((e) => e.ev === 'tool_call').length === 1);
  console.log('model-proof', JSON.stringify({ route: t.route, outcomes, starts: starts.length, sameCounts,
    valid: before.get('valid').s.debited, wrong: before.get('wrong').s.debited, drift: before.get('drift').s.debited,
    wrongDebit: before.get('wrong').s.debited, held: before.get('missing').s.disputed,
    reconciled: paid.debited, settlements: entries.filter((e) => e.kind === 'settle').length }));
}
