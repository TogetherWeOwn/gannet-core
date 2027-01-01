// Private in-process gateway. The only processor binding is a read-only record map.
import assert from 'node:assert/strict';
import { createHash, createHmac, randomBytes, randomUUID } from 'node:crypto';
import { cpSync, existsSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import { Miniflare, convertV4MiniflareOptions } from 'miniflare';
import { adoptAll, listing, migrate as migrateAll } from './migration.mjs';
import { movementsOf } from './stripe-fixtures.mjs';

const build = resolve(import.meta.dirname, '../build');
const hash = body => createHash('sha256').update(body).digest('hex');
const hmac = (key, body) => createHmac('sha256', key).update(body).digest('hex');
const random = () => randomBytes(32).toString('hex');
const base = 'https://billing.internal';
const path = '/webhooks/stripe/test/v1';
const events = [
  'checkout.session.completed', 'checkout.session.expired', 'checkout.session.async_payment_succeeded',
  'checkout.session.async_payment_failed', 'customer.subscription.created', 'customer.subscription.updated',
  'customer.subscription.deleted', 'invoice.finalized', 'invoice.paid', 'invoice.payment_failed',
  'invoice.voided', 'invoice.marked_uncollectible', 'payment_intent.processing', 'payment_intent.succeeded',
  'payment_intent.payment_failed', 'payment_intent.canceled', 'charge.updated', 'charge.refunded',
  'refund.created', 'refund.updated', 'refund.failed', 'charge.dispute.created', 'charge.dispute.closed',
  'balance.available',
];

// Stands between the Worker and its objects. It can lose a request or its reply, or hold one
// back, as a stopped Worker or an unreachable object does.
const relay = `import { DurableObject } from 'cloudflare:workers';
const relay = target => class extends DurableObject {
  async fetch(request) {
    const { name } = this.ctx.id;
    const pass = async when => {
      const r = await this.env.INTERRUPT.fetch('https://relay' + new URL(request.url).pathname, { headers: { name, when } });
      if (!r.ok) throw new Error('interrupted');
    };
    await pass('before');
    const reply = await this.env[target].getByName(name).fetch(request.url, { method: request.method, headers: request.headers, body: await request.text() });
    await pass('after');
    return reply;
  }
};
export const Account = relay('ACCOUNT'), Capacity = relay('CAPACITY');
export default {};`;

// `beside` is another runtime. This one is then a second live process on the same store, as a
// Worker that was replaced and still runs. Only the files and the processor are shared.
export function runtime(plans, accounts, { interrupt, seatCheck, beside } = {}) {
  const root = beside?.shared.root ?? mkdtempSync(join(tmpdir(), 'gannet-m7-'));
  const storage = join(root, 'storage');
  const backup = join(root, 'checkpoint');
  const shared = beside?.shared ?? { root, systemKey: random(), webKey: random(), ownerKey: random(), signing: 'whsec_' + random(), previous: 'whsec_' + random(), keys: new Map() };
  const { systemKey, webKey, ownerKey, signing, previous, keys } = shared;
  const config = {
    sandbox: 'acct_gannet_fixture', destination: 'we_test',
    customers: Object.fromEntries(accounts.map(account => ['cus_' + account, account])),
    prices: Object.fromEntries(plans.map(tier => [tier, 'price_' + tier])),
  };
  const records = beside?.records ?? new Map([
    ['account', { object: 'account', id: config.sandbox }],
    ['webhook_endpoints/we_test', {
      object: 'webhook_endpoint', id: 'we_test', api_version: '2025-02-24.acacia', status: 'enabled',
      livemode: false, url: base + path, enabled_events: events,
    }],
  ]);
  let reads = 0, egress = 0, mf, core, handoff, term;
  async function lookup(request) {
    reads++;
    const url = new URL(request.url), name = url.pathname.slice(4) + url.search;
    // The only question that has a query. It asks for the movements of one refund.
    const [, refund] = /^balance_transactions\?source=(re_\w+)$/.exec(name) ?? [];
    if (url.origin !== 'https://stripe-test.internal' || request.method !== 'GET' || (url.search && !refund) ||
        !url.pathname.startsWith('/v1/') || request.headers.has('authorization')) {
      egress++;
      return new Response(null, { status: 403 });
    }
    // A list of records answers in that order. The last one repeats. A text is a body that is no JSON.
    const record = records.get(name) ?? (refund && movementsOf(records, refund));
    if (typeof record === 'function') return record();
    const value = Array.isArray(record) && record.length > 1 ? record.shift() : [record].flat()[0];
    return typeof value === 'number' ? new Response(null, { status: value })
      : typeof value === 'string' ? new Response(value) : value ? Response.json(value) : new Response(null, { status: 404 });
  }
  // A class exists only in a Worker that binds its own copy.
  const objects = scriptName => Object.fromEntries(['Account', 'Capacity'].flatMap(className => [
    [className.toUpperCase(), { className, scriptName, useSQLite: true }],
    ...(scriptName ? [['OWN_' + className.toUpperCase(), { className, useSQLite: true }]] : []),
  ]));
  const relays = interrupt ? [{
    name: 'relay', compatibilityDate: '2026-12-01', modules: true, script: relay, durableObjects: objects('gannet-gateway'),
    serviceBindings: {
      INTERRUPT: async request => {
        const { name, when } = Object.fromEntries(request.headers);
        const lost = await interrupt({ op: new URL(request.url).pathname.slice(1), name, when });
        return new Response(null, { status: lost ? 503 : 200 });
      },
    },
  }] : [];
  async function start() {
    mf = new Miniflare(convertV4MiniflareOptions({
      host: '127.0.0.1', port: 0, cf: false, resourcePersistencePath: storage,
      workers: [{
        name: 'gannet-gateway', compatibilityDate: '2026-12-01',
        modulesRoot: build, modules: [
          { type: 'ESModule', path: join(build, 'index.js') },
          { type: 'CompiledWasm', path: join(build, 'index_bg.wasm') },
        ],
        durableObjects: objects(interrupt && 'relay'),
        bindings: {
          GANNET_MODE: 'synthetic', CLOCK: 'controlled', SYSTEM_KEY: systemKey, WEB_KEY: webKey, BILLING_OWNER_KEY: ownerKey, ROUTES: '[]',
          STRIPE_TEST_CONFIG: JSON.stringify(config), STRIPE_TEST_KEY: signing, STRIPE_TEST_PREVIOUS_KEY: previous,
          ...(seatCheck && { SEAT_CHECK_MS: String(seatCheck) }),
          ...(handoff !== undefined && { HANDOFF: handoff }),
          ...(term !== undefined && { WRITER_TERM: String(term) }),
        },
        serviceBindings: { STRIPE_TEST_API: lookup },
        outboundService: () => { egress++; throw new Error('Unexpected egress'); },
      }, ...relays],
    }));
    await mf.ready;
    core = await mf.getWorker('gannet-gateway');
  }
  async function stop() {
    await mf?.dispose();
    mf = core = undefined;
  }
  async function reopen(mode, target) {
    await stop();
    if (mode === 'save') cpSync(storage, backup, { recursive: true });
    if (mode === 'restore') {
      rmSync(storage, { recursive: true });
      cpSync(backup, storage, { recursive: true });
    }
    if (mode === 'damage' || mode === 'earlier') {
      let found = 0;
      for (const file of readdirSync(storage, { recursive: true }).filter(f => f.endsWith('.sqlite'))) {
        const db = new DatabaseSync(join(storage, file));
        const has = table => db.prepare('SELECT 1 FROM sqlite_master WHERE name = ?').get(table);
        try {
          if (mode === 'damage' && has('access_account') && db.prepare('SELECT account FROM access_account').get()?.account === target) {
            found += db.prepare("DELETE FROM gateway_meta WHERE k='stripe_links'").run().changes;
          }
          // The statements of an earlier Worker that resumes the pool and opens a seat checkout.
          if (mode === 'earlier' && has('seat_attempt')) {
            db.exec('DROP TRIGGER IF EXISTS seat_pause');
            assert.throws(() => db.exec("INSERT INTO seat_attempt (account, revision, units) VALUES ('old', 1, 1)"), /stale writer|view/);
            found++;
          }
        } finally { db.close(); }
      }
      assert.equal(found, 1);
    }
    await start();
  }
  // Starts the Worker again with this HANDOFF, or without one.
  async function hand(value) {
    await stop();
    handoff = value;
    await start();
  }
  // Starts the Worker as the deployment with this number.
  async function deploy(number) {
    await stop();
    term = number;
    await start();
  }
  // Takes away everything that this protocol stored with these accounts. So an earlier Worker would
  // have left them, and the registry never heard of them.
  async function forget(...names) {
    await stop();
    let found = 0;
    for (const file of readdirSync(storage, { recursive: true }).filter(f => f.endsWith('.sqlite'))) {
      const db = new DatabaseSync(join(storage, file));
      const has = table => db.prepare('SELECT 1 FROM sqlite_master WHERE name = ?').get(table);
      try {
        if (has('registry')) for (const name of names) db.prepare('DELETE FROM store WHERE name = ?').run(name);
        if (!has('access_account') || !names.includes(db.prepare('SELECT account FROM access_account').get()?.account)) continue;
        for (const { name } of db.prepare("SELECT name FROM sqlite_master WHERE type = 'trigger' AND name GLOB 'tenure_*'").all()) db.exec('DROP TRIGGER ' + name);
        db.exec('DROP TABLE tenure; DROP VIEW writer');
        found++;
      } finally { db.close(); }
    }
    assert.equal(found, names.length);
    await start();
  }
  // Changes the rows of one account outside of every Worker. With `loaded`, this Worker goes on meanwhile.
  async function forge(account, statements, { loaded } = {}) {
    if (!loaded) await stop();
    let found = 0;
    for (const file of readdirSync(storage, { recursive: true }).filter(f => f.endsWith('.sqlite'))) {
      const db = new DatabaseSync(join(storage, file), { timeout: 5000 });
      try {
        if (!db.prepare("SELECT 1 FROM sqlite_master WHERE name = 'access_account'").get() || db.prepare('SELECT account FROM access_account').get()?.account !== account) continue;
        const guards = db.prepare("SELECT name, sql FROM sqlite_master WHERE type = 'trigger' AND tbl_name IN ('entry', 'gateway_meta')").all();
        for (const { name } of guards) db.exec('DROP TRIGGER ' + name);
        for (const statement of statements) found += Number(db.prepare(statement).run().changes);
        for (const { sql } of guards) db.exec(sql);
      } finally { db.close(); }
    }
    assert.equal(found, statements.length);
    if (!loaded) await start();
  }
  // The whole stored object of one account, or of the seat pool with `billing`, as a copy. Given back, it
  // takes the place of the present one.
  async function copy(account, earlier) {
    await stop();
    let found;
    for (const file of readdirSync(storage, { recursive: true }).filter(f => f.endsWith('.sqlite')).map(f => join(storage, f))) {
      const db = new DatabaseSync(file);
      try {
        const has = table => db.prepare('SELECT 1 FROM sqlite_master WHERE name = ?').get(table);
        if (account === 'billing' ? !has('pool_limit') : !has('access_account') || db.prepare('SELECT account FROM access_account').get()?.account !== account) continue;
        db.exec('PRAGMA wal_checkpoint(TRUNCATE)');
      } finally { db.close(); }
      found = readFileSync(file);
      if (!earlier) continue;
      for (const rest of ['-wal', '-shm']) rmSync(file + rest, { force: true });
      writeFileSync(file, earlier);
    }
    assert(found, account);
    await start();
    return found;
  }
  // The stored objects that refuse everything an earlier Worker would write. It knows nothing of the claim.
  async function closed() {
    await stop();
    const names = [];
    for (const file of readdirSync(storage, { recursive: true }).filter(f => f.endsWith('.sqlite'))) {
      const db = new DatabaseSync(join(storage, file));
      try {
        const has = table => db.prepare('SELECT 1 FROM sqlite_master WHERE name = ?').get(table);
        const name = has('access_account') ? db.prepare('SELECT account FROM access_account').get()?.account : has('seat_limit') ? 'billing' : has('headroom') && 'burst';
        if (!name) continue;
        const late = {
          billing: ['INSERT INTO seat_limit DEFAULT VALUES', 'INSERT INTO seat_claim DEFAULT VALUES', "CREATE TRIGGER seat_pause BEFORE INSERT ON seat_attempt BEGIN SELECT RAISE(ABORT, 'paused'); END"],
          burst: ['headroom', 'allocation', 'proof', 'revocation'].map(table => 'INSERT INTO ' + table + ' DEFAULT VALUES'),
        }[name] ?? ["INSERT INTO gateway_meta VALUES ('billing', '{}')", ...['entry', 'journal', 'attempt', 'plan'].map(table => 'INSERT INTO ' + table + ' DEFAULT VALUES')];
        const refused = late.map(write => {
          db.exec('BEGIN');
          try { db.exec(write); } catch (e) { return /stale writer|view/.test(e.message); } finally { db.exec('ROLLBACK'); }
          return false;
        });
        // A released account still refuses its first billing record, and nothing else.
        assert.equal(new Set(refused.slice(1)).size, 1, name);
        if (refused.every(Boolean)) names.push(name);
      } finally { db.close(); }
    }
    await start();
    return names.sort();
  }
  // Every stored object with its rows. Only the nonces of signed calls and the claim of the
  // writer are left out.
  async function stored() {
    await stop();
    const objects = [];
    for (const file of readdirSync(storage, { recursive: true }).filter(f => f.endsWith('.sqlite'))) {
      const db = new DatabaseSync(join(storage, file), { readBigInts: true });
      try {
        const tables = db.prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name").all().map(t => t.name);
        const kind = tables.includes('access_account') ? 'account' : tables.includes('headroom') ? 'pot' : null;
        if (!kind) continue;
        // Only the seat pool sells seats. The other pot here is the one for bursts.
        const name = kind === 'account' ? db.prepare('SELECT account FROM access_account').get().account : tables.some(t => /^(seat|pool)_limit$/.test(t)) ? 'billing' : 'burst';
        const rows = tables.filter(t => !/^(_cf_|system_nonce|tenure$)/.test(t)).map(t => [t, db.prepare('SELECT * FROM ' + t).all()]);
        objects.push({ kind, name, rows });
      } finally { db.close(); }
    }
    await start();
    return objects;
  }
  // Every stored object with all of its rows, also the registry and the writers. Only the nonces of
  // signed calls are left out.
  async function everything() {
    await stop();
    const objects = {};
    for (const file of readdirSync(storage, { recursive: true }).filter(f => /[0-9a-f]{64}\.sqlite$/.test(f))) {
      const db = new DatabaseSync(join(storage, file), { readBigInts: true });
      try {
        const tables = db.prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name").all().map(t => t.name).filter(t => !/^(_cf_|system_nonce)/.test(t));
        if (tables.length) objects[file] = Object.fromEntries(tables.map(t => [t, db.prepare('SELECT * FROM ' + t).all()]));
      } finally { db.close(); }
    }
    await start();
    return objects;
  }
  // Writes `label` wherever a deployment left its own, as if that revision had the number. Gives the labels that were there.
  async function relabel(label) {
    await stop();
    const found = new Set();
    for (const file of readdirSync(storage, { recursive: true }).filter(f => f.endsWith('.sqlite'))) {
      const db = new DatabaseSync(join(storage, file));
      try {
        for (const table of ['registry', 'tenure'].filter(name => db.prepare('SELECT 1 FROM sqlite_master WHERE name = ?').get(name))) {
          for (const { build } of db.prepare(`SELECT build FROM ${table} WHERE build != ''`).all()) found.add(build);
          db.prepare(`UPDATE ${table} SET build = ? WHERE build != ''`).run(label);
        }
      } finally { db.close(); }
    }
    await start();
    return [...found];
  }
  // Puts the registry back to the last checkpoint, and with it a pool that held nothing then.
  async function rewind(pool) {
    const pools = await mf.getDurableObjectNamespace('CAPACITY', 'gannet-gateway');
    const [registry, undone] = ['term', pool].map(name => join('do', 'gannet-gateway-Capacity', pools.idFromName(name) + '.sqlite'));
    await stop();
    assert.deepEqual([backup, storage].map(at => [registry, undone].map(file => existsSync(join(at, file)))), [[true, false], [true, true]]);
    for (const file of [registry, undone]) for (const rest of ['', '-wal', '-shm']) rmSync(join(storage, file + rest), { force: true });
    for (const rest of ['', '-wal']) if (existsSync(join(backup, registry + rest))) cpSync(join(backup, registry + rest), join(storage, registry + rest));
    await start();
  }
  async function close() {
    try { await stop(); } finally { if (!beside) rmSync(root, { recursive: true, force: true }); }
    assert.equal(egress, 0);
    if (beside) return;
    console.log('M7 private cleanup removed temporary SQLite and checkpoints, external calls=0');
  }
  async function signed(target, key, account, data, status) {
    const at = String(Date.now()), nonce = randomUUID(), body = JSON.stringify(data);
    const signature = hmac(key, ['gannet-system-v1', 'POST', target, account, at, nonce, hash(body)].join('\n'));
    const r = await core.fetch(base + target, {
      method: 'POST', body,
      headers: { 'x-gannet-account': account, 'x-gannet-time': at, 'x-gannet-nonce': nonce, 'x-gannet-signature': signature },
    });
    if (status == null) return { status: r.status, body: await r.json() };
    assert.equal(r.status, status, target + ' expected ' + status + ' got ' + r.status);
    return r.json();
  }
  const system = (account, op, data = {}, status = 200) => signed('/system/' + op, systemKey, account, data, status);
  // The whole migration of what is stored, and only its adoptions.
  const registry = (op, data) => signed('/system/' + op, systemKey, 'term', data);
  const migrate = () => migrateAll(join(storage, 'do'), registry), adopt = () => adoptAll(join(storage, 'do'), registry);
  // The operator's listing of what is stored now.
  const inventory = (accounts, status) => {
    const stored = listing(join(storage, 'do')), ids = binding => stored.filter(o => o.binding === binding).map(o => o.id);
    return system('term', 'term/inventory', { earlier_stopped: true, accounts, objects: { ACCOUNT: ids('ACCOUNT'), CAPACITY: ids('CAPACITY') } }, status);
  };
  const web = (account, op, by = 'owner') => signed('/web/' + op, webKey, account, { by, generation: '0' }, 200);
  // A key of `by`, so a spend takes the same admission path as a user's.
  async function user(account, target, data, status = 200, by = 'owner') {
    const whose = account + ' ' + by;
    if (!keys.has(whose)) keys.set(whose, (await system(account, 'keys/issue', { by, scope: 'all' })).token);
    const r = await core.fetch(base + target, {
      method: data ? 'POST' : 'GET', body: data && JSON.stringify(data),
      headers: { authorization: 'Bearer ' + keys.get(whose), 'content-type': 'application/json' },
    });
    assert.equal(r.status, status, target + ' expected ' + status + ' got ' + r.status);
    return r.json();
  }
  function owner(account, makeOwner) {
    const by = 'owner', ticket = random();
    const env = {
      GANNET_ACCESS: JSON.stringify({ [hash(ticket)]: { user: by, expires: Date.now() + 900000, accounts: [{ id: account, generation: '0' }] } }),
      GANNET_BILLING_KEY: ownerKey,
      GANNET_BILLING: {
        async fetch(req) {
          assert.equal(req.url, base + '/system/billing/owner');
          return core.fetch(req.url, { method: req.method, headers: Object.fromEntries(req.headers), body: await req.text() });
        },
      },
    };
    return makeOwner({ env, session: ticket + '.' + account, account, by });
  }
  function publish(sale) {
    for (const [prefix, name] of Object.entries({
      'checkout/sessions': 'session', invoices: 'invoice', subscriptions: 'subscription', customers: 'customer',
      payment_intents: 'intent', charges: 'charge', balance_transactions: 'balance', refunds: 'refund',
    })) {
      const row = sale[name];
      if (row) records.set(prefix + '/' + row.id, row);
    }
  }
  async function send(event, expected = 200, options = {}) {
    const key = 'events/' + event.id;
    if (!records.has(key)) records.set(key, structuredClone(event));
    const t = Math.floor(Date.now() / 1000) + (options.offset ?? 0);
    const raw = options.raw ?? JSON.stringify(event, null, 2) + '\n';
    const signature = hmac(options.key ?? (options.rotate ? previous : signing), t + '.' + raw);
    const header = 't=' + t + ',v1=' + '0'.repeat(64) + ',v1=' + signature + (options.extra ?? '');
    const before = reads;
    const r = await core.fetch(base + path, {
      method: 'POST', body: options.change ? raw.trim() : raw,
      headers: { 'content-type': 'application/json', ...(options.headers ?? { 'stripe-signature': header }) },
    });
    // Null takes whatever the Worker answers.
    if (expected === null) { const text = await r.text(); return { status: r.status, body: text && JSON.parse(text) }; }
    assert.equal(r.status, expected, event.type + ' expected ' + expected + ' got ' + r.status);
    if (expected === 401 || expected === 400) assert.equal(reads, before);
    if (options.drop) { await r.body?.cancel(); return; }
    if (expected === 200) assert.deepEqual(await r.json(), { received: true });
    else await r.text();
  }
  return { shared, start, reopen, hand, deploy, forget, forge, copy, adopt, migrate, inventory, closed, stored, everything, relabel, rewind, close, system, web, user, owner, publish, send, records };
}
