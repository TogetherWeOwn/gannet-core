// T5 on the Worker: M4 access inside the account object, proven against local workerd,
// the persisted SQLite rows and the synthetic supplier's own log.
import crypto from 'node:crypto';
import { DatabaseSync } from 'node:sqlite';
import { CHARGE, HOLD, MODEL, X, att, body, eventKey, fund, last, minus, pico, setPlan, settleRows, state, std, until, usd } from './cases.mjs';
import { now } from './provider.mjs';
import { chat, provision, request, sleep, system, user } from './runtime.mjs';

const PLAN = { seat_price: '2000.000000000000', members: 8, purchased: 8 };
const big = (_, v) => (typeof v === 'bigint' ? String(v) : v);
const hex = (n) => crypto.randomBytes(n).toString('hex');

async function ok(p, what) {
  const r = await p;
  if (r.status !== 200) throw new Error(`${what}: ${r.status} ${r.text}`);
  return r.json;
}

/// A team (or personal) account with an owner, members, credit and a roomy plan.
async function team(t, label, { name = 'Acme Robotics', owner = 'alice', members = [], kind = 'team', credit = X } = {}) {
  const base = t.base();
  const acct = t.acct(label);
  const keys = { [owner]: await provision(base, acct, { kind, owner, name }) };
  for (const m of members) {
    await ok(system(base, 'members/add', acct, { by: owner, user: m, role: 'member' }), `add ${m}`);
    keys[m] = (await ok(system(base, 'keys/issue', acct, { by: m, scope: 'all' }), `issue ${m}`)).token;
  }
  await fund(t, acct, 'monthly', credit);
  await setPlan(t, acct, PLAN);
  return { acct, owner, keys };
}

const issue = async (t, acct, by, scope = 'all') => ok(system(t.base(), 'keys/issue', acct, { by, scope }), `issue ${by}`);

/// The account object's own SQLite file, found by the ledger's account row.
const files = new Map();
function fileOf(t, acct) {
  const key = `${t.rt.persist}|${acct}`;
  if (!files.has(key)) {
    for (const f of t.rt.sqliteFiles()) {
      const db = new DatabaseSync(f, { readOnly: true });
      try {
        if (db.prepare('SELECT account FROM account').get()?.account === acct) files.set(key, f);
      } catch {} finally {
        db.close();
      }
      if (files.has(key)) break;
    }
  }
  return files.get(key);
}

/// Rows of `acct`'s own file, read outside the runtime with exact integers.
function q(t, acct, sql, ...params) {
  const f = fileOf(t, acct);
  if (!f) return [];
  const db = new DatabaseSync(f, { readOnly: true, readBigInts: true });
  try {
    return db.prepare(sql).all(...params);
  } finally {
    db.close();
  }
}

/// Every persisted row of `acct` a credential could change, except `victim`'s own.
function rows(t, acct, victim = '') {
  const own = [victim, ...['settle', 'pending', 'release', 'reconcile'].map((k) => eventKey(k, victim))];
  return JSON.stringify({
    entries: q(t, acct, `SELECT seq, event_key, kind FROM entry WHERE event_key NOT IN (${own.map(() => '?').join(',')}) ORDER BY seq`, ...own),
    spend: q(t, acct, 'SELECT request, user, state, exposure FROM spend WHERE request != ? ORDER BY request', victim),
    requests: q(t, acct, 'SELECT request, state FROM request WHERE request != ? ORDER BY request', victim),
    attempts: q(t, acct, 'SELECT attempt, outcome FROM attempt WHERE request != ? ORDER BY attempt', victim),
    journal: q(t, acct, 'SELECT seq, action, subject FROM journal WHERE subject != ? ORDER BY seq', victim),
    keys: q(t, acct, 'SELECT id, generation, revoked_seq FROM key ORDER BY id'),
    members: q(t, acct, 'SELECT user, role, active, generation, cap FROM member ORDER BY user'),
    nonces: q(t, acct, 'SELECT COUNT(*) AS n FROM system_nonce'),
  }, big);
}

const cancelFlag = (t, acct, request) => q(t, acct, 'SELECT cancel_requested AS c FROM request WHERE request = ?', request)[0]?.c;
const spendRow = (t, acct, request) => q(t, acct, 'SELECT user, state, exposure FROM spend WHERE request = ?', request)[0];
const accountRows = (t, account) => [
  ...t.rt.persisted('SELECT account FROM account WHERE account = ?', account),
  ...t.rt.persisted('SELECT account FROM access_account WHERE account = ?', account),
];

const UNAUTH = { balance: 401, receipts: 401, cancel: 401, chat: 401, hold: 401 };
const unauthenticatedBodies = new Set();

/// Tries every door a credential could use against `acct`, while `victim` streams:
/// balance, receipts and cancel of the victim, a chat, and a direct hold.
async function battery(t, label, token, { acct, victim, expect = UNAUTH, headers = {} }) {
  const base = t.base();
  const before = rows(t, acct, victim);
  const from = t.provider.log.length;
  const req = `${label.replace(/[^a-z0-9]+/gi, '-').toLowerCase()}-try`;
  const r = {
    balance: await user(base, '/v1/balance', token, null, 'GET', headers),
    receipts: await user(base, `/v1/requests/${victim}`, token, null, 'GET', headers),
    cancel: await user(base, '/v1/cancel', token, { request: victim }, 'POST', headers),
    chat: await chat(base, null, body(req), { token, headers, scenario: std() }),
    hold: await user(base, '/v1/ledger/hold', token, { request: `${req}-h`, item: { kind: 'model', model: MODEL }, max: '0.000000004800' }, 'POST', headers),
  };
  const text = (k) => (k === 'chat' ? JSON.stringify(r.chat.lines.map(({ recv_ts, ...l }) => l)) : r[k].text);
  const got = Object.fromEntries(Object.keys(r).map((k) => [k, r[k].status]));
  t.check(`${label}: answers ${JSON.stringify(expect)}`, Object.entries(expect).every(([k, s]) => got[k] === s), got);
  const refused = Object.keys(r).filter((k) => expect[k] !== 200);
  const leaks = refused.filter((k) => /"(balance|receipts?|spendable|monthly|wallet|held)"/.test(text(k)));
  t.check(`${label}: no balance or receipt in any refusal`, leaks.length === 0, leaks.map((k) => [k, text(k).slice(0, 160)]));
  for (const k of refused) if (got[k] === 401) unauthenticatedBodies.add(text(k).replace(/^\[|\]$/g, ''));
  const contacted = t.provider.since(from).filter((e) => e.ev === 'start');
  t.check(`${label}: the supplier saw no request`, contacted.length === 0, contacted.map((e) => e.attempt));
  t.check(`${label}: no persisted row changed`, rows(t, acct, victim) === before, 'rows differ');
  if (victim) t.check(`${label}: the victim was not cancelled`, cancelFlag(t, acct, victim) === 0n, String(cancelFlag(t, acct, victim)));
  return r;
}

/// A long stream the batteries try to read and cancel. Resolves `started` on its first chunk.
function victimStream(t, acct, token, request) {
  let started;
  const ready = new Promise((r) => (started = r));
  const done = chat(t.base(), null, body(request), {
    token,
    scenario: std({ chunks: 100, pause_ms: 100 }),
    onLine: (l, out) => l.type === 'chunk' && out.chunks === 1 && started(),
  });
  return { ready, done };
}

// ---------- every dead or wrong credential, against a live victim ----------

export async function t5_credentials(t) {
  const base = t.base();
  unauthenticatedBodies.clear();
  const A = await team(t, 't5cred', { members: ['bob', 'carol', 'dave', 'erin', 'frank'] });
  const B = await team(t, 't5credb', { credit: '12500.000000000000' });
  const ownerA = A.keys.alice;
  const parts = (token) => token.split('.');

  const revoked = await issue(t, A.acct, 'carol');
  await ok(system(base, 'keys/revoke', A.acct, { by: 'alice', key: revoked.id }), 'revoke');
  const rotatedOld = await issue(t, A.acct, 'carol');
  const rotatedNew = await ok(system(base, 'keys/rotate', A.acct, { by: 'carol', key: rotatedOld.id }), 'rotate');
  await ok(system(base, 'recover', A.acct, { user: 'dave' }), 'recover');
  await ok(system(base, 'members/remove', A.acct, { by: 'alice', user: 'erin' }), 'remove');
  await ok(system(base, 'members/remove', A.acct, { by: 'alice', user: 'frank' }), 'remove frank');
  await ok(system(base, 'members/add', A.acct, { by: 'alice', user: 'frank', role: 'member' }), 're-add frank');
  const machines = await issue(t, A.acct, 'bob', 'machines');
  const [, , ownerId, ownerSecret] = parts(ownerA);
  const flipped = ownerSecret.slice(0, -1) + (ownerSecret.endsWith('0') ? '1' : '0');

  const victimB = await chat(base, null, body('b-victim'), { token: B.keys.alice, scenario: std() });
  t.check('team B settles its own request', last(victimB, 'receipt')?.receipt?.status === 'settled', victimB.status);
  const v = victimStream(t, A.acct, ownerA, 'a-victim');
  await v.ready;

  const on = { acct: A.acct, victim: 'a-victim' };
  await battery(t, 'no key, old account header', null, { ...on, headers: { 'x-gannet-account': A.acct } });
  await battery(t, 'malformed key', 'gnt.not-a-key', on);
  await battery(t, 'stale: wrong secret for a live key id', `gnt.${A.acct}.${ownerId}.${flipped}`, on);
  await battery(t, 'stale: unknown key id', `gnt.${A.acct}.${hex(12)}.${hex(32)}`, on);
  await battery(t, 'stale: removed then re-added member, old key', A.keys.frank, on);
  await battery(t, 'revoked', revoked.token, on);
  await battery(t, 'rotated (old key)', rotatedOld.token, on);
  await battery(t, 'recovered (key from before recovery)', A.keys.dave, on);
  await battery(t, 'removed member', A.keys.erin, on);
  // M4 scopes govern holds only; an active member's key still reads the balance.
  await battery(t, 'insufficient scope (machines key, model chat)', machines.token, {
    ...on, expect: { balance: 200, receipts: 404, cancel: 404, chat: 403, hold: 403 },
  });
  await battery(t, "wrong team: A's id and secret under B's account", `gnt.${B.acct}.${ownerId}.${ownerSecret}`, { acct: B.acct, victim: 'b-victim' });
  await battery(t, 'wrong team: unknown account', `gnt.acct_nobody_${t.route}.${hex(12)}.${hex(32)}`, { acct: B.acct, victim: 'b-victim' });
  t.check('an unknown account leaves no account row anywhere', accountRows(t, `acct_nobody_${t.route}`).length === 0, accountRows(t, `acct_nobody_${t.route}`));

  // A's live owner key asks for B's request: answered from A's own object, so B is untouched.
  const beforeB = rows(t, B.acct, 'b-victim');
  const peek = await user(base, '/v1/requests/b-victim', ownerA, null, 'GET');
  const poke = await user(base, '/v1/cancel', ownerA, { request: 'b-victim' });
  const balA = await user(base, '/v1/balance', ownerA, null, 'GET');
  t.check("wrong team: A's key cannot read or cancel B's request", peek.status === 404 && poke.status === 404 && !/receipt/.test(peek.text + poke.text), [peek.status, poke.status]);
  t.check("wrong team: A's key sees A's balance, never B's", balA.status === 200 && balA.json.monthly !== '12500.000000000000' && pico(balA.json.monthly) <= pico(X), balA.json?.monthly);
  t.check("wrong team: B's rows unchanged", rows(t, B.acct, 'b-victim') === beforeB, 'rows differ');

  t.check('every 401 body is the same bytes', unauthenticatedBodies.size === 1, [...unauthenticatedBodies]);
  const live = await user(base, '/v1/balance', rotatedNew.token, null, 'GET');
  t.check('the rotated replacement key works', live.status === 200 && rotatedNew.scope === 'all', [live.status, rotatedNew.scope]);

  const end = await v.done;
  t.check('the victim stream settled, not cancelled', last(end, 'receipt')?.receipt?.status === 'settled' && !last(end, 'pending'), last(end, 'pending')?.cause ?? 'settled');
  const settled = settleRows(await state(t, A.acct));
  t.check('the account has exactly the victim settlement', settled === 1, settled);
}

// ---------- the controls that must still work ----------

export async function t5_valid_controls(t) {
  const base = t.base();
  const A = await team(t, 't5ok', { members: ['bob', 'carol'] });
  const P = await team(t, 't5okp', { kind: 'personal', owner: 'solo', name: 'Solo' });
  const k = A.keys;

  const done = await chat(base, null, body('bob-1'), { token: k.bob, scenario: std() });
  t.check('a member chats and settles', last(done, 'receipt')?.receipt?.charged?.total === CHARGE, done.status);
  const own = await user(base, '/v1/requests/bob-1', k.bob, null, 'GET');
  const byOwner = await user(base, '/v1/requests/bob-1', k.alice, null, 'GET');
  const byPeer = await user(base, '/v1/requests/bob-1', k.carol, null, 'GET');
  const missing = await user(base, '/v1/requests/no-such-request', k.carol, null, 'GET');
  t.check('the member reads its own request', own.status === 200 && own.json.receipts.length === 2, own.status);
  t.check('the owner reads any request', byOwner.status === 200 && byOwner.json.state === 'settled', byOwner.status);
  t.check("a peer gets the same 404 for bob's request as for no request", byPeer.status === 404 && byPeer.text === missing.text, [byPeer.text, missing.text]);

  let cancelled;
  const active = chat(base, null, body('bob-2'), {
    token: k.bob,
    scenario: std({ chunks: 30, pause_ms: 100 }),
    onLine: (l, out) => {
      if (l.type === 'chunk' && out.chunks === 2) {
        cancelled = (async () => {
          const peer = await user(base, '/v1/cancel', k.carol, { request: 'bob-2' });
          const flag = cancelFlag(t, A.acct, 'bob-2');
          const owner = await user(base, '/v1/cancel', k.alice, { request: 'bob-2' });
          return { peer, flag, owner };
        })();
      }
    },
  });
  const ended = await active;
  const c = await cancelled;
  t.check("a peer cannot cancel bob's work", c.peer.status === 404 && c.flag === 0n, [c.peer.status, String(c.flag)]);
  t.check("the owner cancels bob's work", c.owner.status === 200 && last(ended, 'pending')?.cause === 'cancelled', [c.owner.status, last(ended, 'pending')?.cause]);

  const report = await system(base, 'spend', A.acct, { by: 'alice' });
  const bob = report.json?.members?.find((m) => m.user === 'bob');
  t.check('the owner sees spend per member', report.status === 200 && bob?.spent === usd(pico(CHARGE) + pico(HOLD)), report.json);
  const notOwner = await system(base, 'spend', A.acct, { by: 'bob' });
  t.check('a member cannot read the billing view', notOwner.status === 403 && notOwner.json?.error === 'forbidden', notOwner.status);

  const personalAdd = await system(base, 'members/add', P.acct, { by: 'solo', user: 'guest', role: 'member' });
  t.check('a personal account takes no members', personalAdd.status === 403, personalAdd.status);
  const lastOwner = await system(base, 'members/remove', A.acct, { by: 'alice', user: 'alice' });
  t.check('the last owner cannot leave', lastOwner.status === 409 && lastOwner.json?.error === 'last_owner', lastOwner.status);
  const memberRevokesOwner = await system(base, 'keys/revoke', A.acct, { by: 'bob', key: k.alice.split('.')[2] });
  t.check("a member cannot revoke the owner's key", memberRevokesOwner.status === 404, memberRevokesOwner.status);
  const stranger = await system(base, 'keys/issue', A.acct, { by: 'mallory', scope: 'all' });
  t.check('no key for a non-member', stranger.status === 404, stranger.status);
  const ownerStill = await user(base, '/v1/balance', k.alice, null, 'GET');
  t.check('the owner key still works', ownerStill.status === 200, ownerStill.status);
  const leave = await system(base, 'members/remove', A.acct, { by: 'carol', user: 'carol' });
  const carolAfter = await user(base, '/v1/balance', k.carol, null, 'GET');
  t.check('a member may leave, and its key dies with it', leave.status === 200 && carolAfter.status === 401, [leave.status, carolAfter.status]);
  const personal = await chat(base, null, body('solo-1'), { token: P.keys.solo, scenario: std() });
  t.check('a personal account chats with its owner key', last(personal, 'receipt')?.receipt?.status === 'settled', personal.status);
}

// ---------- two teams with one name ----------

export async function t5_same_name_teams(t) {
  const base = t.base();
  const A = await team(t, 't5acme1', { members: ['bob'] });
  const B = await team(t, 't5acme2', { members: ['bob'], credit: '12500.000000000000' });
  const ids = [1, 2, 3, 4].map((i) => `shared-${i}`);
  const from = t.provider.log.length;
  const runs = await Promise.all([
    ...ids.map((id) => chat(base, null, body(id), { token: A.keys.bob, scenario: std({ chunks: 6, pause_ms: 50 }) })),
    ...ids.map((id) => chat(base, null, body(id), { token: B.keys.bob, scenario: std({ chunks: 6, pause_ms: 50 }) })),
  ]);
  const receipts = runs.map((r) => last(r, 'receipt')?.receipt);
  t.check('all eight settle', receipts.every((r) => r?.status === 'settled'), runs.map((r) => r.status));
  t.check("each receipt names its own team's account", receipts.slice(0, 4).every((r) => r.account === A.acct) && receipts.slice(4).every((r) => r.account === B.acct), receipts.map((r) => r?.account));
  const seen = t.provider.since(from).filter((e) => e.ev === 'start').map((e) => e.attempt);
  t.check('the supplier saw eight distinct attempt ids', seen.length === 8 && new Set(seen).size === 8, seen);
  const names = [...q(t, A.acct, 'SELECT account, name FROM access_account'), ...q(t, B.acct, 'SELECT account, name FROM access_account')];
  t.check('both teams are named Acme Robotics with distinct accounts', names.length === 2 && names.every((n) => n.name === 'Acme Robotics'), names);
  for (const [T, credit] of [[A, X], [B, '12500.000000000000']]) {
    const spend = q(t, T.acct, 'SELECT request, user, state, exposure FROM spend ORDER BY request');
    t.check(`${T.acct}: four closed spend rows, all bob's, each the charge`, spend.length === 4 && spend.every((s) => s.user === 'bob' && s.state === 'closed' && s.exposure === pico(CHARGE)), JSON.parse(JSON.stringify(spend, big)));
    const bal = await user(base, '/v1/balance', T.keys.alice, null, 'GET');
    t.check(`${T.acct}: balance is its own credit less four charges`, bal.json?.spendable === minus(credit, CHARGE, CHARGE, CHARGE, CHARGE), bal.json?.spendable);
  }
  const [, , id, secret] = A.keys.bob.split('.');
  const cross = await user(base, '/v1/requests/shared-1', `gnt.${B.acct}.${id}.${secret}`, null, 'GET');
  t.check("A's bob key under B's name is unauthenticated", cross.status === 401, cross.status);
}

// ---------- caps under concurrency ----------

export async function t5_concurrent_caps(t) {
  const base = t.base();
  const A = await team(t, 't5caps', { members: ['bob', 'carol'] });
  const memberCap = usd(3n * pico(HOLD));
  const accountCap = usd(5n * pico(HOLD));
  for (const m of ['bob', 'carol']) await ok(system(base, 'caps/member', A.acct, { by: 'alice', user: m, cap: memberCap }), 'member cap');
  await ok(system(base, 'caps/account', A.acct, { by: 'alice', cap: accountCap }), 'account cap');
  const from = t.provider.log.length;
  const asks = ['bob', 'carol'].flatMap((m) => [1, 2, 3, 4, 5, 6].map((i) => ({ m, id: `${m}-cap-${i}` })));
  const runs = await Promise.all(asks.map(({ m, id }) => chat(base, null, body(id), { token: A.keys[m], scenario: std({ chunks: 10, pause_ms: 100 }) })));
  const held = asks.filter((_, i) => runs[i].status === 200);
  const by = (m) => held.filter((a) => a.m === m).length;
  t.check('each member holds at most its cap of three', by('bob') <= 3 && by('carol') <= 3, { bob: by('bob'), carol: by('carol') });
  t.check('the account holds exactly its cap of five', held.length === 5, held.length);
  const refusals = runs.filter((r) => r.status !== 200).map((r) => r.body);
  t.check('every refusal is a 403 cap refusal', runs.every((r) => r.status === 200 || (r.status === 403 && ['member_cap_reached', 'account_cap_reached'].includes(r.body?.error))), runs.map((r) => `${r.status}:${r.body?.error ?? ''}`));
  const member = refusals.filter((b) => b.error === 'member_cap_reached');
  const account = refusals.filter((b) => b.error === 'account_cap_reached');
  t.check('a member refusal shows the member its own cap and spend', member.every((b) => b.cap === memberCap && b.required === HOLD && pico(b.spent) + pico(HOLD) > pico(memberCap)), member);
  t.check('an account refusal shows no amounts', account.length > 0 && account.every((b) => !('spent' in b) && !('cap' in b)), account);
  const starts = t.provider.since(from).filter((e) => e.ev === 'start').map((e) => att(e).split('#')[0]).sort();
  t.check('only the five held requests reached the supplier', JSON.stringify(starts) === JSON.stringify(held.map((a) => a.id).sort()), starts);
  const spend = q(t, A.acct, 'SELECT user, state, exposure FROM spend');
  const sum = (rs) => rs.reduce((s, r) => s + r.exposure, 0n);
  t.check('persisted spend: five closed rows of one charge each', spend.length === 5 && spend.every((s) => s.state === 'closed' && s.exposure === pico(CHARGE)), JSON.parse(JSON.stringify(spend, big)));
  t.check('persisted spend stays within every cap', sum(spend) <= pico(accountCap) && ['bob', 'carol'].every((m) => sum(spend.filter((s) => s.user === m)) <= pico(memberCap)), usd(sum(spend)));
  const bal = await user(base, '/v1/balance', A.keys.alice, null, 'GET');
  t.check('the ledger charged exactly the five', bal.json?.spendable === minus(X, ...Array(5).fill(CHARGE)), bal.json?.spendable);
}

// ---------- prior work across revocation, retries and restart ----------

export async function t5_revoked_in_flight_settles_once(t) {
  const base = t.base();
  const A = await team(t, 't5rev', { members: ['bob'] });
  const bobKey = A.keys.bob;
  const bobId = bobKey.split('.')[2];
  const from = t.provider.log.length;
  let revokedAt = null;
  const tries = [];
  const stream = chat(base, null, body('inflight-1'), {
    token: bobKey,
    scenario: std({ chunks: 12, pause_ms: 150 }),
    onLine: (l, out) => {
      if (l.type === 'chunk' && out.chunks === 2) {
        const hold = async (i) => {
          const sent = now();
          const r = await chat(base, null, body(`race-${i}`), { token: bobKey, scenario: std({ chunks: 1 }) });
          return { i, sent, status: r.status };
        };
        for (let i = 0; i < 6; i++) tries.push(sleep(i * 40).then(() => hold(i)));
        tries.push((async () => {
          await sleep(90);
          await ok(system(base, 'keys/revoke', A.acct, { by: 'alice', key: bobId }), 'revoke');
          revokedAt = now();
          // All six timers can fire before revocation completes.
          return hold(6);
        })());
      }
    },
  });
  const end = await stream;
  const raced = await Promise.all(tries);
  const receipt = last(end, 'receipt')?.receipt;
  t.check('the in-flight request settles after its key was revoked', receipt?.status === 'settled' && receipt.charged.total === CHARGE, last(end, 'pending') ?? receipt?.status);
  const after = raced.filter((r) => r.i === 6 || r.sent > revokedAt);
  t.check('no hold sent after the revoke returned got through', after.some((r) => r.i === 6) && after.every((r) => r.status === 401), raced);
  const passed = raced.filter((r) => r.status === 200).map((r) => `race-${r.i}`);
  const spend = q(t, A.acct, 'SELECT request FROM spend ORDER BY request').map((s) => s.request);
  t.check('spend rows exist for exactly the holds that passed', JSON.stringify(spend) === JSON.stringify(['inflight-1', ...passed].sort()), { spend, passed });

  const beforeRetry = rows(t, A.acct);
  const retryRevoked = await chat(base, null, body('inflight-1'), { token: bobKey, scenario: std() });
  t.check('a retry with the revoked key is refused and writes nothing', retryRevoked.status === 401 && rows(t, A.acct) === beforeRetry, retryRevoked.status);
  const fresh = await issue(t, A.acct, 'bob');
  const retry = await chat(base, null, body('inflight-1'), { token: fresh.token, scenario: std() });
  t.check("bob's new key retries into the known, settled request", retry.status === 200 && retry.body?.type === 'known' && retry.body?.state === 'settled', retry.body);
  const st = await state(t, A.acct);
  const settles = st.entries.filter((e) => e.kind === 'settle' && e.event_key === eventKey('settle', 'inflight-1')).length;
  t.check('one settlement for the request', settles === 1, settles);
  t.check('the supplier saw the request once', t.provider.since(from).filter((e) => e.ev === 'start' && att(e).startsWith('inflight-1#')).length === 1, null);
  const row = spendRow(t, A.acct, 'inflight-1');
  t.check('its spend row is closed at the charge', row?.state === 'closed' && row.exposure === pico(CHARGE), row && JSON.parse(JSON.stringify(row, big)));
}

export async function t5_removed_restart_settles_once(t) {
  const base = () => t.base();
  const A = await team(t, 't5gone', { members: ['bob'] });
  const oldKey = A.keys.bob;
  await chat(base(), null, body('gone-1'), {
    token: oldKey,
    scenario: std({ chunks: 10, pause_ms: 300, on_close: 'finish' }),
    onLine: (l, out) => {
      if (l.type === 'chunk' && out.chunks === 3) {
        system(base(), 'members/remove', A.acct, { by: 'alice', user: 'bob' }).then(() => t.rt.kill());
      }
    },
  }).catch(() => null);
  await sleep(300);
  await t.rt.start();
  const removed = q(t, A.acct, 'SELECT active FROM member WHERE user = ?', 'bob')[0];
  t.check('bob was removed before the writer died', removed?.active === 0n, removed && String(removed.active));
  const pending = await until(async () => {
    const s = await user(base(), '/v1/requests/gone-1', A.keys.alice, null, 'GET');
    return s.json?.state === 'pending' ? s.json : null;
  }, 10000);
  t.check('the dead lease goes pending, still reserved', pending?.cause === 'lease_expired' && pending.disputed === HOLD, pending?.cause);
  const reserved = spendRow(t, A.acct, 'gone-1');
  t.check('its spend row stays open at the hold while pending', reserved?.state === 'open' && reserved.exposure === pico(HOLD), reserved && JSON.parse(JSON.stringify(reserved, big)));
  await until(() => t.provider.attempts.get('gone-1#1')?.evidence().state === 'completed', 5000);
  const rec = await system(base(), 'reconcile', A.acct, {});
  const rec2 = await system(base(), 'reconcile', A.acct, {});
  t.check('reconciled once from supplier evidence', rec.json?.find((x) => x.request === 'gone-1')?.result?.applied === true && !rec2.json?.some((x) => x.request === 'gone-1'), rec.json);
  const st = await state(t, A.acct);
  t.check('one settlement, one debit', settleRows(st) === 1 && st.balance.spendable === minus(X, CHARGE), st.balance.spendable);
  const row = spendRow(t, A.acct, 'gone-1');
  t.check("bob's spend row is closed at the charge", row?.user === 'bob' && row.state === 'closed' && row.exposure === pico(CHARGE), row && JSON.parse(JSON.stringify(row, big)));
  const stale = await user(base(), '/v1/requests/gone-1', oldKey, null, 'GET');
  t.check("the removed member's key reads nothing", stale.status === 401, stale.status);
  await ok(system(base(), 'members/add', A.acct, { by: 'alice', user: 'bob', role: 'member' }), 're-add');
  const stillStale = await user(base(), '/v1/requests/gone-1', oldKey, null, 'GET');
  const fresh = await issue(t, A.acct, 'bob');
  const mine = await user(base(), '/v1/requests/gone-1', fresh.token, null, 'GET');
  t.check('re-added, the old key stays dead and a new key reads its own request', stillStale.status === 401 && mine.status === 200 && mine.json.state === 'settled', [stillStale.status, mine.status]);
}

// ---------- the system door ----------

export async function t5_system_path(t) {
  const base = t.base();
  const A = await team(t, 't5sys');
  const credits = () => q(t, A.acct, "SELECT event_key FROM entry WHERE kind = 'credit' ORDER BY seq").map((r) => r.event_key);
  const before = credits();
  const credit = (event) => ({ event, credit: { source: 'wallet', amount: '1.000000000000' } });
  const raw = await request('POST', `${base}/system/ledger/credit`, { 'content-type': 'application/json', 'x-gannet-account': A.acct }, JSON.stringify(credit('unsigned')));
  t.check('unsigned: 401', raw.status === 401, raw.status);
  const bearer = await user(base, '/system/ledger/credit', A.keys.alice, credit('bearer'));
  t.check('an API key is not a signature: 401', bearer.status === 401, bearer.status);
  const wrongKey = await system(base, 'ledger/credit', A.acct, credit('wrong-key'), { key: hex(32) });
  t.check('another key: 401', wrongKey.status === 401, wrongKey.status);
  const tampered = await system(base, 'ledger/credit', A.acct, credit('tampered'), { signedBody: JSON.stringify(credit('original')) });
  t.check('a changed body: 401', tampered.status === 401, tampered.status);
  const B = await team(t, 't5sysb');
  const moved = await system(base, 'ledger/credit', B.acct, credit('moved'), { signedAccount: A.acct });
  t.check("a signature for A sent to B: 401", moved.status === 401, moved.status);
  const old = await system(base, 'ledger/credit', A.acct, credit('old'), { at: Date.now() - 600_000 });
  const ahead = await system(base, 'ledger/credit', A.acct, credit('ahead'), { at: Date.now() + 600_000 });
  t.check('outside the five-minute window: 401 stale_signature', old.status === 401 && ahead.status === 401 && old.json?.error === 'stale_signature', [old.status, ahead.status]);
  const nonce = hex(16);
  const first = await system(base, 'ledger/credit', A.acct, credit('once'), { nonce });
  const again = await system(base, 'ledger/credit', A.acct, credit('once-again'), { nonce });
  const same = await system(base, 'ledger/credit', A.acct, credit('once'), { nonce });
  t.check('a nonce is accepted once', first.status === 200 && again.status === 401 && same.status === 401 && again.json?.error === 'replayed', [first.status, again.status, same.status]);
  const legacy = await request('POST', `${base}/admin/ledger/credit`, { 'content-type': 'application/json', 'x-gannet-account': A.acct }, JSON.stringify(credit('legacy')));
  t.check('the old admin door is closed', legacy.status === 401 || legacy.status === 404, legacy.status);
  const lease = await system(base, 'attempt', A.acct, { request: 'x', epoch: 1, n: 1, route: 'syn-a' });
  const leaseV1 = await user(base, '/v1/settle', A.keys.alice, { request: 'x', epoch: 1, attempt: 'x#1', usage: { tokens: { input: 1, output: 1, cached: 0 } } });
  t.check('lease operations are not reachable from outside', lease.status === 404 && leaseV1.status === 404, [lease.status, leaseV1.status]);
  const ghost = `acct_ghost_${t.route}`;
  const unknown = await system(base, 'ledger/credit', ghost, credit('ghost'));
  t.check('a system call to an uncreated account writes nothing', unknown.status === 404 && accountRows(t, ghost).length === 0, unknown.status);
  t.check('only the one signed, fresh credit landed', JSON.stringify(credits()) === JSON.stringify([...before, 'once']), credits());
}

/// One request key in two teams, both left uncertain, then reconciled: each team must
/// settle from its own supplier evidence and be charged its own usage.
export async function t5_same_request_key_reconcile(t) {
  const base = t.base();
  const A = await team(t, 't5dupa', { members: ['bob'] });
  const B = await team(t, 't5dupb', { members: ['bob'] });
  const usage = { A: { input: 4000, output: 1000, cached: 0 }, B: { input: 4000, output: 200, cached: 0 } };
  const from = t.provider.log.length;
  const [ra, rb] = await Promise.all([
    chat(base, null, body('dup-1'), { token: A.keys.bob, scenario: { '*': { usage: usage.A, hang_ms: 2500, on_close: 'finish', chunks: 2 } } }),
    sleep(200).then(() => chat(base, null, body('dup-1'), { token: B.keys.bob, scenario: { '*': { usage: usage.B, hang_ms: 2500, on_close: 'finish', chunks: 2 } } })),
  ]);
  t.check('both teams are left pending with the supplier uncertain', ra.status === 502 && rb.status === 502, [ra.status, rb.status]);
  const seen = t.provider.since(from).filter((e) => e.ev === 'start').map((e) => e.attempt);
  t.check('the supplier got two different attempt ids', seen.length === 2 && seen[0] !== seen[1], seen);
  const done = (T) => t.provider.attempts.get(`${T.acct}/dup-1#1`)?.evidence().state === 'completed';
  t.check('the supplier finished both attempts', await until(() => done(A) && done(B), 8000), null);
  const recA = await system(base, 'reconcile', A.acct, {});
  const recB = await system(base, 'reconcile', B.acct, {});
  const charged = async (T) => (await user(base, '/v1/requests/dup-1', T.keys.alice, null, 'GET')).json?.debited;
  const a = await charged(A);
  const b = await charged(B);
  t.check("team A is charged A's own usage (0.000760000000)", a === CHARGE, { a, rec: recA.json });
  t.check("team B is charged B's own usage (0.000456000000)", b === '0.000456000000', { b, rec: recB.json });
}
