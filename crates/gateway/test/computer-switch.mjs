// Switches to the previous Core and back. Use just one local workerd process group at a time.
//
// A Stop that waits behind overdue jobs settles after them. A previous Core settles by ID, so it writes the receipt of
// a job that ended later first, and Web can't verify the account any more. The procedure in COMPUTERS.md stops new
// jobs, lets this Core finish, removes kept machines, asks the online guard of every account, stops the Worker and
// scans every closed object. Only then may the previous Core start. Only the guards say when, never a wait or a count.
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import { earlier } from './earlier.mjs';
import { guard, scan } from './guard.mjs';
import { adoptAll, migrate } from './migration.mjs';
import { Runtime, SYSTEM_KEY, WEB_KEY, provision, sleep, system, user } from './runtime.mjs';

const previous = earlier('01eedd5d383cca43dbb04fd3a28e44da8adfaf90');
const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'gannet-switch-'));
const persist = path.join(dir, 'working');
const accounts = ['acct_switch_a', 'acct_switch_b'];
const inventory = { accounts, pots: [] };
const rt = new Runtime({ name: 'switch', config: 'wrangler.toml', persist, port: 18837, vars: { CLOCK: 'controlled', SYSTEM_KEY, WEB_KEY }, logDir: dir });
const ZERO = '0.000000000000', WALLET = 100n * 10n ** 12n;
const usd = units => `${units / 10n ** 12n}.${String(units % 10n ** 12n).padStart(12, '0')}`;
const base = () => rt.base('direct');
const halt = async () => { rt.kill(); await sleep(450); };
const start = async (config, where = persist) => { Object.assign(rt, { config, persist: where }); await rt.start(); };
const signed = async (account, op, body = {}) => {
  const r = await system(base(), op, account, body);
  assert.equal(r.status, 200, `${account} ${op}: ${r.text}`);
  return r.json;
};
// Starts this Core as the next deployment. It serves nobody before its stores are compared again.
let term = 1;
const renumber = async () => { rt.vars.WRITER_TERM = String(++term); await start('wrangler.toml'); };
const registry = async (op, body) => { const r = await system(base(), op, 'term', body); return { status: r.status, body: r.json }; };
const tokens = {}, clock = {}, mine = {};
const ask = async (account, who, query, request, action, status = 200) => {
  const r = await user(base(), '/v1/computers' + query, tokens[account][who], request ? { request, action } : null, request ? 'POST' : 'GET');
  assert.equal(r.status, status, `${account} ${who} ${request ?? 'read'}: ${r.text}`);
  return r.json;
};
const create = seconds => ({ op: 'create', size: 'default', seconds, max_fee: ZERO });
const stop = source => ({ op: 'stop', source });
const run = (view, id) => view.runs.find(r => r.id === id);
const sequence = (view, id) => run(view, id).receipts.at(-1).sequence;
const limit = (account, jobs) => Promise.all(['ana', 'ben'].map(who => signed(account, 'members/jobs', { by: 'ana', user: who, jobs })));
const control = (account, at) => signed(account, 'computers/control', { at: clock[account] = at });

// Each account file in `where`, as the runtime left it.
const each = (where, work) => {
  const root = path.join(where, 'v3', 'do');
  for (const f of fs.readdirSync(root, { recursive: true }).filter(f => f.endsWith('.sqlite') && !f.endsWith('metadata.sqlite'))) {
    const db = new DatabaseSync(path.join(root, f));
    try {
      const account = db.prepare("SELECT 1 FROM sqlite_master WHERE name = 'access_account'").get() && db.prepare('SELECT account FROM access_account').get()?.account;
      if (accounts.includes(account)) work(account, db);
    } finally {
      db.close();
    }
  }
};
// Time passes while the Worker is down. Each command set an alarm one second later, so let that one run first.
const later = async (account, at, where = persist) => {
  await sleep(1500);
  await halt();
  let moved = 0;
  each(where, (name, db) => {
    if (name === account) moved += db.prepare("UPDATE gateway_meta SET v = json_set(v, '$.at', CAST(? AS INTEGER)) WHERE k = 'vm1/control'").run(at).changes;
  });
  assert.equal(moved, 1);
  if (where === persist) clock[account] = at;
};
const settledTwice = () => {
  const twice = [];
  each(persist, (account, db) => twice.push(...db.prepare(`SELECT h.event_key AS id FROM entry e JOIN entry h ON h.seq = e.hold_seq
    WHERE e.kind = 'settle' GROUP BY e.hold_seq HAVING COUNT(*) > 1`).all().map(r => account + '/' + r.id)));
  return twice;
};

// What Web checks of these receipts: one clock that never runs backwards fits them in ledger order. A job opens at its
// start. A Stop settles at its stop, an expired job at its end or later. Core settles an overdue job before it obeys
// any later command, so no command comes after the end of a job that it settles later.
const fits = (view) => {
  const events = view.runs.flatMap(r => r.receipts.map((x, i) => {
    const commanded = i === 0 || r.stop < r.expires, at = i === 0 ? r.start : r.stop;
    return { sequence: x.sequence, earliest: at, latest: commanded ? at : view.as_of, commanded, obey: i === 1 ? r.expires - 1 : Infinity };
  })).sort((a, b) => a.sequence - b.sequence);
  let obey = Infinity, time = 0;
  for (let i = events.length - 1; i >= 0; i--) [events[i].before, obey] = [obey, Math.min(obey, events[i].obey)];
  return events.every(e => (time = Math.max(time, e.earliest)) <= Math.min(e.latest, e.commanded ? e.before : Infinity));
};
// Every job settled once, for its seconds at $0.10 an hour rounded down, and the wallet paid exactly that.
const charged = (view) => {
  let total = 0n;
  for (const r of view.runs) {
    const end = r.receipts.at(-1), due = BigInt(r.stop - r.start) * 100_000_000_000n / 3600n;
    assert.deepEqual([r.receipts.map(x => x.status), end.lines[0].quantity, end.charged.total], [['held', 'settled'], r.stop - r.start, usd(due)], r.id);
    total += due;
  }
  assert.deepEqual([view.balance.wallet, view.balance.held], [usd(WALLET - total), ZERO]);
  return total;
};

const open = async (account) => {
  tokens[account] = { ana: await provision(base(), account, { kind: 'team', owner: 'ana' }) };
  await signed(account, 'ledger/credit', { event: 'wallet', credit: { source: 'wallet', amount: usd(WALLET) } });
  await signed(account, 'plan', { seat_price: '2000.000000000000', members: 500, purchased: 500, burst_enabled: false, burst_cap: ZERO });
  await signed(account, 'members/add', { by: 'ana', user: 'ben', role: 'member' });
  tokens[account].ben = (await signed(account, 'keys/issue', { by: 'ben', scope: 'machines' })).token;
  await limit(account, 1000);
  await control(account, 0);
  mine[account] = [];
};

// Lets this Core finish and removes kept machines until the online guard accepts every account. A pass does what one
// alarm does, reads once and removes what it can. How many passes depends on the backlog, so only the guard decides.
const finish = async () => {
  for (let pass = 1; ; pass++) {
    const { ready, asked } = await guard(base(), inventory);
    if (ready) return pass;
    assert.ok(pass < 50, 'no progress: ' + JSON.stringify(asked));
    for (const { name } of asked.filter(a => a.kind === 'account' && a.status !== 200)) {
      await signed(name, 'leases/recover');
      const view = await ask(name, 'ana', '?max_bytes=4194304');
      if (view.contract !== 'gannet.computers.v1') continue;
      const kept = view.runs.filter(r => r.state === 'kept');
      for (let i = 0; i < kept.length; i += 25) {
        await Promise.all(kept.slice(i, i + 25).map(r => ask(name, 'ana', '?max_bytes=1', 'remove-' + r.id, { op: 'remove', source: r.id })));
      }
    }
  }
};

// One rollback and return. `account` gets the waiting Stop. The other account stays calm until a start races the scan.
const cycle = async (account, k) => {
  const other = accounts.find(a => a !== account), at = clock[account], id = name => `c${k}-${name}`;
  const ended = Array.from({ length: 305 }, (_, i) => id('a' + String(i).padStart(3, '0')));
  for (let i = 0; i < ended.length; i += 25) await Promise.all(ended.slice(i, i + 25).map(r => ask(account, 'ana', '?max_bytes=1', r, create(100))));
  await ask(account, 'ben', '?max_bytes=1', id('zzmine'), create(90000));
  // Its ID comes before the member's, and it ends three seconds after the member's Stop.
  await ask(account, 'ana', '?max_bytes=1', id('tail'), create(5003));
  mine[account].push(id('zzmine'));
  await later(account, at + 5000);
  await start('wrangler.toml');
  // The member stops while 305 older jobs are overdue, so the Stop waits for them.
  const waits = (await ask(account, 'ben', '?max_bytes=1', id('end-mine'), stop(id('zzmine')))).runs;
  assert.deepEqual(waits.map(r => [r.id, r.state, r.stop, r.receipts.map(x => x.status)]), [[id('zzmine'), 'running', at + 5000, ['held']]]);

  // The prescribed guard refuses, online and on the closed files. It names only the account with the waiting Stop.
  const online = await guard(base(), inventory);
  assert.equal(online.ready, false);
  assert.deepEqual(online.asked.filter(a => a.kind === 'account').map(a => [a.name, a.status, a.body.error ?? a.body.guarded]),
    accounts.map(a => a === account ? [a, 409, 'computers_require_recovery'] : [a, 200, true]));
  await later(account, at + 5010);
  let stored;
  each(persist, (name, db) => { if (name === account) stored = JSON.parse(db.prepare('SELECT v FROM gateway_meta WHERE k = ?').get('vm1/run/' + id('zzmine')).v); });
  assert.deepEqual([stored.state, stored.stop], ['running', at + 5000]);
  const closed = scan(persist, inventory);
  assert.deepEqual([closed.ready, closed.unsafe.map(o => [o.name, o.problems])], [false, [[account, ['computers still require recovery']]]]);

  // Switching anyway, in a copy: the triggers refuse the previous Core. Opened by hand, it settles by ID and records
  // the later end first.
  const copy = path.join(dir, 'unsafe');
  fs.cpSync(persist, copy, { recursive: true });
  await start(previous, copy);
  await ask(account, 'ana', '', id('closed'), create(60), 500);
  await halt();
  each(copy, (_, db) => db.exec('UPDATE tenure SET open = 2'));
  await start(previous, copy);
  const unsafe = await ask(account, 'ana', '');
  assert.deepEqual([run(unsafe, id('zzmine')).stop, run(unsafe, id('tail')).stop], [at + 5000, at + 5003]);
  const swapped = [sequence(unsafe, id('tail')), sequence(unsafe, id('zzmine'))];
  assert.ok(swapped[0] < swapped[1]);
  assert.equal(fits(unsafe), false);
  await halt();
  fs.rmSync(copy, { recursive: true, force: true });

  // The procedure. No new jobs, while a Stop and its replay still work.
  await start('wrangler.toml');
  for (const a of accounts) await limit(a, 0);
  for (const who of ['ana', 'ben']) assert.equal((await ask(other, who, '?max_bytes=1', id('refused-' + who), create(60), 429)).error, 'jobs');
  assert.equal((await ask(account, 'ben', '?max_bytes=1', id('end-mine'), stop(id('zzmine')))).runs[0].id, id('zzmine'));
  const passes = await finish();
  for (const a of accounts) for (const who of ['ana', 'ben']) assert.equal((await ask(a, who, '?max_bytes=1', id('late-' + who), create(60), 429)).error, 'jobs');
  // A start that slips past the online guard, here through a raised limit, can't reach the previous Core.
  await signed(other, 'members/jobs', { by: 'ana', user: 'ben', jobs: 1 });
  await ask(other, 'ben', '?max_bytes=1', id('racer'), create(600));
  mine[other].push(id('racer'));
  await halt();
  const raced = scan(persist, inventory);
  assert.deepEqual([raced.ready, raced.unsafe.map(o => [o.name, o.problems])], [false, [[other, ['computers still require recovery']]]]);
  await start('wrangler.toml');
  await limit(other, 0);
  await control(other, clock[other] + 60);
  await ask(other, 'ben', '?max_bytes=1', id('end-racer'), stop(id('racer')));
  const again = await finish();
  const safe = await ask(account, 'ana', '');
  const ordered = [sequence(safe, id('zzmine')), sequence(safe, id('tail'))];
  assert.ok(ordered[0] < ordered[1] && fits(safe));
  await signed('billing', 'capacity/pause', { paused: true });
  await halt();
  await renumber();
  await adoptAll(path.join(persist, 'v3', 'do'), registry);
  assert.deepEqual(await registry('term/release', {}), { status: 200, body: { phase: 'released', left: 0, refused: [] } });
  await halt();
  assert.equal(scan(persist, inventory).ready, true);

  // The previous Core takes over the scanned files with every receipt. Jobs whose IDs run against their ends.
  await start(previous);
  assert.deepEqual((await ask(account, 'ana', '')).runs, safe.runs);
  for (const a of accounts) await limit(a, 1000);
  const t = clock[account];
  await ask(account, 'ana', '', id('n1'), create(300));
  await ask(account, 'ben', '', id('n0'), create(600));
  await ask(account, 'ana', '', id('p0'), create(200));
  await ask(account, 'ana', '', id('p1'), create(100));
  mine[account].push(id('n0'));
  await control(account, t + 250);
  await control(account, t + 400);
  await ask(account, 'ben', '', id('end-n0'), stop(id('n0')));
  await ask(account, 'ana', '', id('q0'), create(1000));
  await later(account, t + 450);

  // Back to this Core with a job still running. Every receipt fits one clock for both roles, and each charge is exact.
  await renumber();
  await migrate(path.join(persist, 'v3', 'do'), registry);
  await ask(account, 'ana', '?max_bytes=1', id('end-q0'), stop(id('q0')));
  const owner = await ask(account, 'ana', '?max_bytes=4194304'), member = await ask(account, 'ben', '?max_bytes=4194304');
  assert.deepEqual([owner.contract, member.contract], ['gannet.computers.v1', 'gannet.computers.v1']);
  assert.deepEqual(['p0', 'p1', 'n1', 'n0', 'q0'].map(n => run(owner, id(n)).stop), [t + 200, t + 100, t + 300, t + 400, t + 450]);
  assert.ok(sequence(owner, id('p0')) < sequence(owner, id('p1')) && sequence(owner, id('n1')) < sequence(owner, id('n0')));
  assert.deepEqual([fits(owner), fits(member)], [true, true]);
  assert.deepEqual(member.runs.map(r => r.id).sort(), [...mine[account]].sort());
  for (const r of member.runs) assert.deepEqual(r, run(owner, r.id));
  const paid = charged(owner);
  charged(await ask(other, 'ana', ''));
  assert.deepEqual(settledTwice(), []);
  // The next cycle starts with nothing open.
  for (const a of accounts) await limit(a, 0);
  await finish();
  for (const a of accounts) await limit(a, 1000);
  console.log(`cycle ${k} in ${account}: guard refused online and closed, previous Core put tail before zzmine ${JSON.stringify(swapped)}, `
    + `ready after ${passes} passes, raced start refused by the scan then ready after ${again}, zzmine before tail ${JSON.stringify(ordered)}, `
    + `${owner.runs.length} jobs and ${member.runs.length} of the member fit one clock, wallet ${owner.balance.wallet} after ${usd(paid)}`);
};

try {
  await start('wrangler.toml');
  for (const a of accounts) await open(a);
  await cycle(accounts[0], 1);
  await cycle(accounts[1], 2);
  await cycle(accounts[0], 3);
  console.log('T9 switch: a waiting Stop in either account blocks the switch online and closed, a raced start is refused, and three drained switches keep every receipt in order with exact charges');
} finally {
  await halt();
  fs.rmSync(dir, { recursive: true, force: true });
}
