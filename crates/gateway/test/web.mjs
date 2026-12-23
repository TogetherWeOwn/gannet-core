// The same receipt through the private web surface and the rc.4 client.
import { randomUUID } from 'node:crypto';
import { isDeepStrictEqual as equal } from 'node:util';
import { ApiError, createClient } from '../../../packages/contract/index.js';
import { body, CHARGE, fund, last, MODEL, setPlan, std, usd, X, ZERO } from './cases.mjs';
import { chat, metered, provision, sleep, system, user, web, SYSTEM_KEY, WEB_KEY } from './runtime.mjs';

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
  const hidden = await hold(owner, 'alice-only');
  t.check('another member has a denial to hide', hidden.json?.status === 'denied', hidden.status);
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

/// The whole ledger grouped by request: what the dashboard must find without reading all of it.
const LATEST = `WITH visible AS (
    SELECT h.seq AS opening, h.event_key AS request, max(e.seq) AS latest
    FROM entry e JOIN entry h ON h.seq = coalesce(e.hold_seq, e.seq) LEFT JOIN spend s ON s.request = h.event_key
    WHERE h.kind IN ('hold', 'deny') AND (?1 IS NULL OR s.user = ?1) AND (?2 IS NULL OR h.event_key = ?2)
    GROUP BY h.seq ORDER BY latest DESC LIMIT 20)
  SELECT v.request, e.seq AS sequence, e.event_key AS event
  FROM visible v JOIN entry e ON e.seq = v.opening OR e.hold_seq = v.opening ORDER BY v.latest DESC, e.seq`;
const SUM = 'SELECT SUM(monthly_available) AS monthly, SUM(wallet_available) AS wallet, SUM(monthly_held) + SUM(wallet_held) AS held FROM entry';

/// Web asks for the dashboard of every account that a person belongs to, before each page and each Stop.
export const t5_web_work = (t) => metered(t, 'web-work', async (t) => {
  const account = t.acct('web_work');
  const alice = await provision(t.base(), account, { owner: 'alice', kind: 'team', name: 'Acme Robotics' });
  const control = async (op, payload) => {
    const r = await system(t.base(), op, account, payload);
    if (r.status !== 200) throw new Error(`${op}: ${r.status} ${r.text}`);
    return r.json;
  };
  await control('members/add', { by: 'alice', user: 'bob', role: 'member' });
  const bob = (await control('keys/issue', { by: 'bob', scope: 'all' })).token;
  await fund(t, account, 'wallet', X);
  const hold = (key, request, max = '0.010000000000') => user(t.base(), '/v1/ledger/hold', key, { request, item: { kind: 'model', model: MODEL }, max });
  const settle = (request) => control('ledger/settle', { request, event: 'end-' + request, usage: { tokens: { input: 100, output: 1, cached: 0 } } });
  const release = (request) => control('ledger/release', { request, event: 'free-' + request });
  const several = (n, work) => Promise.all(Array.from({ length: n }, (_, i) => work(i)));

  // Bob has three requests. Alice has more than one dashboard lists.
  for (const request of ['bob-open', 'bob-settled']) await hold(bob, request);
  const denied = await hold(bob, 'bob-denied', '999999.000000000000');
  t.check('one of them is a denial', denied.json?.status === 'denied', denied.status);
  await settle('bob-settled');
  await several(25, (i) => hold(alice, 'early-' + i));

  const readers = {
    owner: { by: 'alice', generation: '0' }, member: { by: 'bob', generation: '0' },
    'older request': { by: 'alice', generation: '0', request: 'early-0' }, 'hidden request': { by: 'bob', generation: '0', request: 'early-0' },
  };
  const read = async (reader) => (await web(t.base(), 'dashboard', account, reader)).json;
  const measure = async () => {
    const all = {};
    for (const [name, reader] of Object.entries(readers)) {
      const [cost, view] = await t.used(() => read(reader));
      all[name] = { ...cost, view };
    }
    return all;
  };
  // Every answer against the ledger itself, grouped and added up from the start.
  const exact = (label, all) => {
    const [sum] = t.rt.persisted(SUM);
    for (const [name, { view }] of Object.entries(all)) {
      const { by, request } = readers[name];
      const requests = [];
      for (const { request: id, ...event } of t.rt.persisted(LATEST, by === 'alice' ? null : by, request ?? null)) {
        if (requests.at(-1)?.request !== id) requests.push({ request: id, events: [] });
        requests.at(-1).events.push({ sequence: Number(event.sequence), event: event.event });
      }
      const balance = { monthly: usd(sum.monthly), wallet: usd(sum.wallet), held: usd(sum.held), spendable: usd(sum.monthly + sum.wallet) };
      t.check(`${label}: ${name} gets the latest requests and the balance of the whole ledger`,
        equal(view?.requests, requests) && equal(view?.balance, balance), { got: view, requests, balance });
    }
  };
  await measure();
  const before = await measure();
  exact('at first', before);

  // Older requests end between newer ones, so the order of their latest entries differs from the order they began in.
  // Then come credits, which belong to no request, and keys that no longer work.
  await several(100, async (i) => {
    await hold(alice, 'late-' + i);
    if (i % 4 === 0) await release('late-' + i);
    else if (i % 4 === 1) await settle('late-' + i);
    if (i % 5 === 0) await settle('early-' + i / 5);
  });
  for (let i = 0; i < 200; i++) await fund(t, account, 'wallet', '0.000000000001', 'top-up-' + i);
  await several(120, async () => control('keys/revoke', { by: 'bob', key: (await control('keys/issue', { by: 'bob', scope: 'models' })).id }));
  const credited = await measure();
  exact('after many credits', credited);
  // The next receipt holds the balance, so no credit is added up again.
  await settle('bob-open');
  const after = await measure();
  exact('after growth', after);
  console.log('T5 dashboard rows before and after unrelated growth', JSON.stringify([before, credited, after].map((all) => Object.values(all).map(({ read, loaded }) => [read, loaded]))));
  // The newest 20 histories have a few more entries by now.
  for (const [label, all, more] of [['up to 100 credits are added up again', credited, 300], ['unrelated history costs nothing', after, 60]]) {
    for (const [name, was] of Object.entries(before)) {
      const is = all[name];
      t.check(`${name}: ${label}`, is.read <= was.read + more && is.loaded <= was.loaded + 20, [was.read, was.loaded, is.read, is.loaded]);
    }
  }

  // An account that an earlier Core wrote has none of this. The first dashboard makes it, and gives the same answers.
  await sleep(500);
  t.rt.kill();
  await sleep(450);
  t.rt.edit((db) => {
    for (const { type, name } of db.prepare("SELECT type, name FROM sqlite_master WHERE name LIKE 'web_%' AND type <> 'index' ORDER BY type DESC").all()) db.exec(`DROP ${type} ${name}`);
    for (const { name } of db.prepare("SELECT name FROM sqlite_master WHERE name LIKE 'web_%'").all()) db.exec(`DROP INDEX ${name}`);
    db.exec("DELETE FROM gateway_meta WHERE k = 'ledger/balance'");
  });
  await t.rt.start();
  const again = await measure();
  t.check('an account from an earlier Core gets the same answers', Object.keys(readers).every((name) => equal(again[name].view, after[name].view)));
  await hold(bob, 'bob-new');
  await settle('late-2');
  const last = await measure();
  exact('after an upgrade', last);
  t.check('a new request comes first for its member', last.member.view.requests[0].request === 'bob-new', last.member.view.requests[0]);
  t.check('the older request still ends once', last['older request'].view.requests[0].events.length === 2, last['older request'].view.requests);
});
