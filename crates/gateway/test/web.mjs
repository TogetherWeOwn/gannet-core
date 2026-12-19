// The same receipt through the private web surface and the rc.4 client.
import { randomUUID } from 'node:crypto';
import { isDeepStrictEqual as equal } from 'node:util';
import { ApiError, createClient } from '../../../packages/contract/index.js';
import { body, CHARGE, fund, last, MODEL, setPlan, std, X, ZERO } from './cases.mjs';
import { chat, provision, system, user, web, SYSTEM_KEY, WEB_KEY } from './runtime.mjs';

export async function t5_web(t) {
  const base = t.base();
  const account = t.acct('web');
  const owner = await provision(base, account, { owner: 'alice', kind: 'team', name: 'Acme Robotics' });
  const control = (op, payload, opts) => system(base, op, account, payload, opts);
  const grant = { by: 'alice', user: 'bob', role: 'member' };
  const alice = { by: 'alice', generation: '0' };
  const bob = { by: 'bob', generation: '0' };
  const call = (op, payload = bob, opts) => web(base, op, account, payload, opts);
  const reader = (token) => createClient({
    baseUrl: base,
    fetch: (url) => fetch(url, { headers: { authorization: `Bearer ${token}` } }),
  });
  const refused = async (label, pending, status) => {
    const r = await pending;
    t.check(label, r.status === status && !/(token|balance|receipts|requests)"/.test(r.text), r.status);
  };

  await control('members/add', grant);
  await refused('system credentials cannot sign for web', call('dashboard', bob, { key: SYSTEM_KEY }), 401);
  await refused('web credentials cannot sign for system', control('recover', { user: 'bob' }, { key: WEB_KEY }), 401);
  await refused('web never offers reconciliation', call('reconcile'), 404);
  await refused('a caller cannot choose scope', call('keys/issue', { ...bob, scope: 'all' }), 400);
  await refused('generations must match exactly', call('dashboard', { ...bob, generation: '00' }), 401);
  await refused('a signed time outside the window fails', call('dashboard', bob, { at: 1 }), 401);

  const nonce = randomUUID();
  const issued = await call('keys/issue', bob, { nonce });
  t.check('models key shown once', issued.status === 200 && issued.json?.scope === 'models'
    && issued.headers['cache-control'] === 'no-store', issued.status);
  await refused('replayed issue fails', call('keys/issue', bob, { nonce }), 401);
  await refused('web cannot rotate an all key', call('keys/rotate', { ...alice, key: owner.split('.')[2] }), 404);
  await refused('even an owner cannot revoke another member’s key through web',
    call('keys/revoke', { ...alice, key: issued.json.id }), 404);
  const rotated = await call('keys/rotate', { ...bob, key: issued.json.id });
  t.check('rotation replaces exactly one restricted key', rotated.status === 200
    && rotated.json.scope === 'models' && rotated.json.id !== issued.json.id, rotated.status);
  const token = rotated.json.token;
  const api = reader(token);
  const hold = (key, request) => user(base, '/v1/ledger/hold', key, {
    request, item: { kind: 'model', model: MODEL }, max: '0.010000000000',
  });
  await refused('rotated key cannot read', user(base, '/v1/receipts/absent', issued.json.token, null, 'GET'), 401);
  await refused('malformed key target', user(base, '/v1/receipts?request=.&extra=x', token, null, 'GET'), 400);

  for (const request of ['.', '..', '%2e', 'a/b#3', ...Array.from({ length: 17 }, (_, i) => `empty-${i}`)]) {
    const denied = await hold(token, request);
    const history = await api.listReceipts(request);
    t.check(`rc.4 reads denial for ${request}`, denied.status === 402
      && denied.json?.spendable === ZERO && equal(history, [denied.json]), denied.status);
  }
  await hold(owner, 'alice-only');
  const missing = await api.listReceipts('alice-only').catch((e) => e);
  t.check('rc.4 gets an ordinary 404 for another member’s receipt',
    missing instanceof ApiError && missing.status === 404 && missing.code === 'unknown_request', missing.status);
  await refused('web hides another member’s receipt', call('receipts', { ...bob, request: 'alice-only' }), 404);
  const lookup = (request) => call('dashboard', { ...bob, request }).then((r) => r.json.requests);
  t.check('web hides another member’s manifest', equal(await lookup('alice-only'), []));
  const recent = (await call('dashboard')).json;
  t.check('visibility before page limit, newest first', recent.requests.length === 20
    && recent.requests[0].request === 'empty-16' && recent.requests.at(-1).request === '..');
  t.check('older manifest available by key', equal(await lookup('.'), [{ request: '.', events: [{ sequence: 1, event: '.' }] }]));
  t.check('only the current public ID, no token', equal(recent.keys, [rotated.json.id])
    && !JSON.stringify(recent).includes(token));
  await fund(t, account, 'monthly', X);
  await setPlan(t, account, {});
  const stream = await chat(base, null, body('settled'), { token, scenario: std() });
  const receipt = last(stream, 'receipt')?.receipt;
  const rows = await api.listReceipts('settled');
  const view = (await call('receipts', { ...alice, request: 'settled' })).json;
  const dashboard = (await call('dashboard', alice)).json;
  t.check('owner web, member API and stream agree on both events and large balance', rows.length === 2
    && receipt?.charged?.total === CHARGE && equal(rows.at(-1), receipt) && equal(rows, view)
    && dashboard.balance.spendable === '9007.198494740995' && equal(dashboard.balance, receipt.balance)
    && equal(dashboard.requests[0], { request: 'settled', events: rows.map(({ sequence, event }) => ({ sequence, event })) }));
  const revoked = await call('keys/revoke', { ...bob, key: rotated.json.id });
  t.check('revoke succeeds', revoked.status === 200, revoked.status);
  await refused('revoked key cannot read', user(base, '/v1/receipts/settled', token, null, 'GET'), 401);
  await control('members/remove', grant);
  await refused('removed member cannot view', call('dashboard'), 401);
  await control('members/add', grant);
  await refused('re-added member cannot issue with old session', call('keys/issue'), 401);
  const again = { ...bob, generation: '1' };
  t.check('new grant works', (await call('dashboard', again)).status === 200);
  await control('recover', { user: 'bob' });
  await refused('recovered account drops old session', call('receipts', { ...again, request: 'settled' }), 401);
}
