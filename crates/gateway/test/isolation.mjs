// Every way into the Worker against every wrong identity. Two customers share one runtime. Each try names something of
// the first customer and then something that doesn't exist. Both answers must be the same, say nothing about that
// customer and leave every stored row of every object as it was. The right person then makes the same call.
import crypto from 'node:crypto';
import fs from 'node:fs';
import path from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import { MODEL, std, ZERO } from './cases.mjs';
import { ENTRIES, published, SYNTHETIC } from './entries.mjs';
import { BILLING_OWNER_KEY, CANARY, chat, request, Runtime, SYSTEM_KEY, system, web, WEB_KEY } from './runtime.mjs';

const hex = (n) => crypto.randomBytes(n).toString('hex');
const text = (body) => (body == null ? '' : JSON.stringify(body));
const U = Object.fromEntries(['alice', 'bob', 'carol', 'olive', 'opal', 'mallory', 'ned', 'nobody'].map((n) => [n, 'usr_' + n]));
const LATE = 310_000;
/// The key of each signed door.
const SIGNERS = { system: SYSTEM_KEY, web: WEB_KEY, owner: BILLING_OWNER_KEY };
const PLAN = { seat_price: '250.000000000000', members: 1, purchased: 1, burst_enabled: false, burst_cap: ZERO };
/// Long enough for a try to use its own rate window on the controlled clock.
let minute = 200_000_000;

const sure = async (call, what) => {
  const r = await call;
  if (r.status !== 200) throw new Error(`${what}: ${r.status} ${r.text}`);
  return r.json;
};

/// All rows of all objects, read outside the runtime. `read` gives what changed since the last time.
class Store {
  constructor(rt) { Object.assign(this, { rt, files: new Map() }); }

  read() {
    const changes = [];
    for (const file of this.rt.sqliteFiles()) {
      // metadata.sqlite is the local runtime's own index, not an object.
      if (path.basename(file) === 'metadata.sqlite') continue;
      const f = this.files.get(file) ?? { db: new DatabaseSync(file, { readOnly: true, readBigInts: true, timeout: 5000 }), rows: new Set() };
      this.files.set(file, f);
      const { data_version } = f.db.prepare('PRAGMA data_version').get();
      if (data_version === f.version) continue;
      const tables = f.db.prepare("SELECT name FROM sqlite_master WHERE type = 'table'").all().map((r) => r.name);
      if (tables.includes('__miniflare_do_name')) f.name = f.db.prepare('SELECT name FROM __miniflare_do_name').get()?.name;
      const rows = new Set();
      for (const table of tables.filter((n) => !/^(_cf_|__miniflare|sqlite_)/.test(n))) {
        for (const row of f.db.prepare(`SELECT * FROM "${table}"`).all()) {
          // An object takes a new claim on its own store each time it wakes up.
          if (table === 'tenure') delete row.claim;
          rows.add(table + ' ' + JSON.stringify(row, (_, v) => (typeof v === 'bigint' ? String(v) : v instanceof Uint8Array ? Buffer.from(v).toString('hex') : v)));
        }
      }
      for (const row of rows) if (!f.rows.has(row)) changes.push({ object: f.name, row });
      for (const row of f.rows) if (!rows.has(row)) changes.push({ object: f.name, row, gone: true });
      Object.assign(f, { rows, version: data_version });
    }
    return changes;
  }

  close() { for (const { db } of this.files.values()) db.close(); }
}

/// Customer A has two people with items, a third member, two who left and a reset sign-in. Customer B is a stranger.
export async function world(t, base, n) {
  const w = { base, a: `iso_${n}_a`, b: `iso_${n}_b`, none: `iso_${n}_x`, empty: `iso_${n}_e`, paid: `iso_${n}_p`, opened: Date.now(), used: hex(16), name: `Quiet Harbor ${n}`, plan: PLAN, keys: {}, spoken: new Set(), jobs: 0 };
  w.prompt = `When does the harbor open? ${CANARY}`;
  w.fresh = (kind) => `${kind}-${n}-${String((w.jobs += 1)).padStart(6, '0')}`;
  const on = (account) => (op, body) => sure(system(base, op, account, body), op);
  const A = on(w.a), B = on(w.b);
  const issue = (to, by, scope = 'all') => to('keys/issue', { by: U[by], scope }).then((k) => k.token);
  const member = (user, role) => A('members/add', { by: U.alice, user: U[user], role });
  const leave = (user) => A('members/remove', { by: U.alice, user: U[user] });

  // Every dead key of A belonged to an owner, so only the check on that key stands between it and everything.
  await A('create', { kind: 'team', owner: U.alice, name: w.name });
  w.keys.reset = await issue(A, 'alice');
  await A('recover', { user: U.alice });
  for (const [name, scope] of [['alice', 'all'], ['revoked', 'all'], ['replaced', 'all'], ['alice_models', 'models'], ['alice_machines', 'machines']]) w.keys[name] = await issue(A, 'alice', scope);
  const id = (name) => w.keys[name].split('.')[2];
  await A('keys/revoke', { by: U.alice, key: id('revoked') });
  await A('keys/rotate', { by: U.alice, key: id('replaced') });
  for (const user of ['olive', 'opal']) {
    await member(user, 'owner');
    w.keys[user] = await issue(A, user);
    await leave(user);
  }
  await member('opal', 'owner');
  for (const user of ['bob', 'carol']) {
    await member(user, 'member');
    w.keys[user] = await issue(A, user);
    w.keys[user + '_models'] = await issue(A, user, 'models');
  }
  await A('ledger/credit', { event: 'grant-a', credit: { source: 'wallet', amount: '4321.987654321012' } });
  await A('ledger/credit', { event: 'grant-b', credit: { source: 'wallet', amount: '87.654321098765' } });
  for (const account of [w.empty, w.paid]) await on(account)('create', { kind: 'team', owner: U.alice, name: w.name });
  await on(w.paid)('recover', { user: U.alice });
  // Billing gives a plan only to an account without holds or monthly credit, and seats only while the pool isn't paused.
  await sure(system(base, 'capacity/pause', 'billing', { paused: false }, { nonce: w.used }), 'capacity/pause');
  await sure(system(base, 'capacity/inventory', 'billing', { seats: 1_000_000 }), 'capacity/inventory');
  const buy = async (account, key, purchase) => {
    const ask = (action) => sure(system(base, 'billing/owner', account, { by: U.alice, generation: '1', clock_ms: w.opened, action }, { key: BILLING_OWNER_KEY }), action.op);
    const { due, offset, grant, reclaim } = (await ask({ op: 'quote', purchase })).quote;
    await ask({ op: 'checkout', key, purchase, expected_due: due, expected_offset: offset, expected_grant: grant, expected_reclaim: reclaim });
    return due;
  };
  for (const account of [w.a, w.paid]) {
    const amount = await buy(account, 'ord-plan', { kind: 'subscribe', tier: 'usd250', seats: 6 });
    await on(account)('billing/event', { delivery: 'evt-plan', account, currency: 'USD', price_version: '2026-12-18', clock_ms: w.opened, event: { op: 'paid', key: 'ord-plan', payment: 'pi-plan', settled: true, amount, fee: '7.000000000000' } });
  }
  await buy(w.a, 'ord-open', { kind: 'topup', amount: '200.000000000000' });

  await B('create', { kind: 'team', owner: U.mallory, name: `Far Shore ${n}` });
  w.keys.mallory = await issue(B, 'mallory');
  await B('members/add', { by: U.mallory, user: U.ned, role: 'member' });
  await B('ledger/credit', { event: 'first', credit: { source: 'monthly', amount: '55.000000000000' } });
  await B('plan', { ...w.plan, seat_price: '2000.000000000000' });

  // `missing` has the length of the others, so that only its absence can show.
  w.items = {
    chat: { bob: 'bob-chat', alice: 'ali-chat', missing: 'nob-chat' }, count: { bob: 'bob-count', alice: 'ali-count', missing: 'nob-count' },
    hold: { bob: 'bob-hold', alice: 'ali-hold', missing: 'nob-hold' }, live: { bob: 'bob-live', alice: 'ali-live', missing: 'nob-live' },
    kept: { bob: 'bob-bin', alice: 'ali-bin', missing: 'nob-bin' }, box: { bob: 'bob-box', alice: 'ali-box', missing: 'nob-box' },
    snap: { bob: 'bob-snap', alice: 'ali-snap', missing: 'nob-snap' }, paid: { bob: 'bob-paid', alice: 'ali-paid', missing: 'nob-paid' },
    order: { bob: 'ord-open', alice: 'ord-open', missing: 'ord-none' }, store: { bob: w.a, alice: w.a, missing: `iso_${n}_n` },
    dot: { bob: '.', alice: '.', missing: '..' }, event: { bob: 'grant-a', alice: 'grant-a', missing: 'grant-x' },
    user: { bob: U.bob, alice: U.alice, missing: U.nobody },
    key: { bob: id('bob'), alice: id('alice'), missing: hex(12) }, model: { bob: id('bob_models'), alice: id('alice_models'), missing: hex(12) },
  };
  w.items.job = w.items.box;
  // A page starts after this ID. The missing one sorts before each caller's own runs, as the two others do.
  w.items.before = { ...w.items.kept, missing: 'aob-bin' };

  const call = (who, path, body) => request('POST', base + path, { authorization: `Bearer ${w.keys[who]}`, 'x-gannet-clock-ms': String((minute += 61_000)), 'x-synthetic-scenario': JSON.stringify(std({ usage: undefined, chunks: 1 })) }, text(body));
  const act = async (who, request, action) => sure(call(who, '/v1/computers', { request, action }), `computers ${request}`);
  const create = { op: 'create', size: 'default', seconds: 604_800, max_fee: ZERO };
  const hold = (who, request) => sure(call(who, '/v1/ledger/hold', { request, item: { kind: 'model', model: MODEL }, max: '0.001000000000' }), `hold ${request}`);
  await hold('alice', '.');
  await A('computers/control', { at: 0 });
  for (const who of ['bob', 'alice']) await act(who, w.items.kept[who], create);
  await A('computers/control', { at: 100 });
  for (const who of ['bob', 'alice']) {
    const mine = Object.fromEntries(Object.entries(w.items).map(([kind, ids]) => [kind, ids[who]]));
    await act(who, mine.box, create);
    await act(who, `${who}-stop`, { op: 'stop', source: mine.kept });
    await act(who, mine.snap, { op: 'snapshot', source: mine.kept, name: `${who}-harbor-map`, max_fee: ZERO });
    await sure(call(who, '/v1/chat', { request: mine.chat, model: MODEL, messages: [{ role: 'user', content: w.prompt }], max_output_tokens: 200 }), 'chat');
    await sure(call(who, '/v1/chat', { request: mine.count, model: MODEL, input_tokens: 40, max_output_tokens: 40 }), 'chat');
    await hold(who, mine.hold);
  }
  // A saved copy costs something once the plan's twelve included ones are taken.
  for (let i = 3; i <= 12; i += 1) await act('alice', `ali-snap-${i}`, { op: 'snapshot', source: w.items.kept.alice, name: `alice-harbor-map-${i}`, max_fee: ZERO });
  for (const who of ['bob', 'alice']) await act(who, w.items.paid[who], { op: 'snapshot', source: w.items.kept[who], name: `${who}-harbor-log`, max_fee: '0.080000000000' });
  await A('computers/control', { at: 200 });
  await B('computers/control', { at: 200 });
  await sure(call('mallory', '/v1/computers', { request: 'mal-box', action: create }), 'computers');
  // A stream that stays open and quiet, so that a cancellation has something to stop.
  await Promise.all(['bob', 'alice'].map((who) => new Promise((ready, failed) => {
    chat(base, null, { request: w.items.live[who], model: MODEL, input_tokens: 40, max_output_tokens: 40 }, {
      token: w.keys[who], clock: (minute += 61_000), scenario: std({ usage: undefined, chunks: 2, gaps: { 2: 3_600_000 } }), onLine: (l) => l.type === 'chunk' && ready(),
    }).then((r) => failed(new Error(`stream: ${r.status}`)), failed);
  })));
  // The first dashboard of an account adds a table.
  await sure(web(base, 'dashboard', w.a, { by: U.bob, generation: '0' }), 'dashboard');
  await sure(web(base, 'dashboard', w.b, { by: U.mallory, generation: '0' }), 'dashboard');
  for (const [account, op] of [[w.a, 'leases/recover'], ['burst', 'capacity/guard'], ['term', 'term/open']]) await sure(system(base, op, account, {}, { nonce: w.used }), op);
  w.balance = (await A('ledger/state', {})).balance;

  const owned = (who) => [...Object.entries(w.items).filter(([kind]) => !['dot', 'event', 'store'].includes(kind)).map(([, ids]) => ids[who]), `${who}-stop`, `${who}-harbor-map`, `${who}-harbor-log`];
  w.private = { alice: owned('alice'), bob: owned('bob'), carol: [U.carol, id('carol'), id('carol_models')], left: [U.olive, U.opal, id('olive'), id('opal')] };
  w.shared = [w.a, w.name, ...Object.values(w.balance).filter((v) => v !== ZERO)];
  return w;
}

/// How a wrong identity presents itself. A card with `token` or `raw` is a bearer key. One with `flaw` is the right
/// server call with one thing wrong in the signature. One with `by` is a good signature that names this user. `home`
/// is the account that a good key or user belongs to. `dead` identities get the same 401 whatever they ask for.
const key = (name, cards, more = {}) => ({ name, dead: true, ...more, cards });
const flaw = (name, flaws) => ({ name, dead: true, cards: (w, e) => flaws(w, e).map((f, i) => ({ flaw: f, group: i })) });
const by = (user, generation = '0', more = {}) => ({ by: U[user], generation, on: 'a', ...more });
const splice = (account, token) => ['gnt', account, ...token.split('.').slice(2)].join('.');
const wrong = (token) => token.slice(0, -1) + (token.endsWith('0') ? '1' : '0');
export const IDENTITIES = [
  key('no key', () => [{ token: null }]),
  key('broken key', (w) => [{ token: 'gnt.not-a-key' }, { token: w.keys.alice.slice(0, -1) }, { token: w.keys.alice + '.x' }, { raw: w.keys.alice }, { raw: `Token ${w.keys.alice}` }]),
  key('right key ID, wrong secret', (w) => [{ token: wrong(w.keys.alice) }, { token: wrong(splice(w.none, w.keys.alice)) }]),
  key('unknown key or user', (w) => [{ token: `gnt.${w.a}.${hex(12)}.${hex(32)}` }, { token: `gnt.${w.none}.${hex(12)}.${hex(32)}` }, by('nobody'), by('mallory')]),
  key('revoked key', (w) => [{ token: w.keys.revoked }]),
  key('replaced key', (w) => [{ token: w.keys.replaced }]),
  key('key or session from before a sign-in reset', (w) => [{ token: w.keys.reset }, by('alice', '0', { session: true })]),
  key('removed member', (w) => [{ token: w.keys.olive }, by('olive', '1')]),
  key('member who came back, old key or session', (w) => [{ token: w.keys.opal }, by('opal', '0', { session: true })]),
  key('key of one account under the name of another', (w) => [{ token: splice(w.b, w.keys.alice) }, { token: splice(w.a, w.keys.mallory) }]),
  key('person from another account', (w) => [{ token: w.keys.mallory, home: 'b' }, by('mallory', '0', { on: 'b', home: 'b' })], { dead: false }),
  key('another member', (w) => [{ token: w.keys.carol, home: 'a' }, by('carol', '0', { home: 'a' })], { dead: false, me: 'carol' }),
  key('member used as owner', (w) => [{ token: w.keys.bob, home: 'a' }, by('bob', '0', { home: 'a' })], { dead: false, me: 'bob', victim: 'alice' }),
  key('key without the scope', (w, e) => (e.scope ? [{ token: w.keys['alice_' + e.scope], me: 'alice' }] : [{ token: w.keys.carol_models, home: 'a' }])
    // The web door may only touch keys for models, not its own user's other keys.
    .concat(e.item === 'model' ? [by('alice', '1', { ids: [w.items.key.alice, w.items.key.missing], me: 'alice' })] : []), { dead: false, me: 'carol' }),
  key('made-up account header', (w) => [{ token: null, header: w.a }, { token: null, header: w.none }, { token: w.keys.mallory, header: w.a, home: 'b' }, { token: w.keys.mallory, header: w.none, home: 'b' }], { dead: false }),
  flaw('signed with a wrong key', (w, e) => [{ key: hex(32) }, ...Object.entries(SIGNERS).filter(([door]) => door !== e.door).map(([, key]) => ({ key }))]),
  flaw('changed signature', () => [{ change: (s) => wrong(s) }, { change: (s) => s.toUpperCase() }, { change: (s) => s.slice(0, 63) }]),
  flaw('old or future time', () => [{ at: Date.now() - LATE }, { at: Date.now() + LATE }]),
  flaw('reused or malformed nonce', (w) => [{ nonce: w.used }, { nonce: 'short' }]),
  flaw('signed for another account', (w, e) => [{ account: e.pot ? 'other-pot' : w.b }]),
  flaw('signed for another path', (w, e) => [{ path: e.route === '/system/spend' ? '/system/plan' : '/system/spend' }]),
  flaw('signed for another body', () => [{ body: '{}  ' }]),
  { name: 'account that does not exist', cards: (w) => [{ flaw: {}, to: w.none }] },
];

/// The people of the control. Alice had her sign-in reset once.
const session = { alice: '1', bob: '0' };

/// Whether this identity can make this call at all. A reason stands for what is left out.
function left(entry, card) {
  if (card.by == null) return entry.name === '/system/create' && card.to ? 'creating an account is what this call is for' : null;
  if (!SIGNERS[entry.door]) return 'takes no signature';
  if (entry.pot) return 'a pot belongs to no customer';
  if (entry.names == null && card.on !== 'b') return 'names no user';
  if (card.session && entry.door === 'system') return 'names no session';
  if (entry.self && card.home === 'a') return 'every member may do this for itself';
  return null;
}

/// Sends one call as this card presents it. Returns the reply, and the nonce if the signature was a good one.
async function send(w, entry, card, id) {
  const who = entry.right[0];
  const visitor = card.on === 'b' && entry.visitor ? U[entry.visitor] : card.by;
  const call = entry.ask(w, id, visitor ?? U[who], card.generation ?? session[who]);
  const body = text(call.body), headers = { 'content-type': 'application/json' };
  let good = null;
  if (entry.chat) Object.assign(headers, { 'x-gannet-clock-ms': String((minute += 61_000)), 'x-synthetic-scenario': JSON.stringify(std({ usage: undefined, chunks: 1 })) });
  if (card.token != null) headers.authorization = `Bearer ${card.token}`;
  if (card.raw != null) headers.authorization = card.raw;
  if (card.flaw || card.by) {
    const f = card.flaw ?? {}, at = String(f.at ?? Date.now()), nonce = f.nonce ?? hex(16);
    const account = card.to ?? entry.pot ?? w[card.on ?? 'a'];
    const signed = ['gannet-system-v1', 'POST', f.path ?? call.path, f.account ?? account, at, nonce, crypto.createHash('sha256').update(f.body ?? body).digest('hex')].join('\n');
    const signature = crypto.createHmac('sha256', f.key ?? SIGNERS[entry.door] ?? SYSTEM_KEY).update(signed).digest('hex');
    Object.assign(headers, { 'x-gannet-account': account, 'x-gannet-time': at, 'x-gannet-nonce': nonce, 'x-gannet-signature': f.change ? f.change(signature) : signature });
    if (card.by || card.to) good = nonce;
  } else if (card.header ?? entry.door !== 'key') {
    headers['x-gannet-account'] = card.header ?? entry.pot ?? w.a;
  }
  const r = await request(call.method, w.base + call.path, headers, body || null);
  try { r.json = JSON.parse(r.text); } catch {}
  return { r, good, said: [id, visitor, headers['x-gannet-account'], card.token?.split('.')[1]].filter(Boolean) };
}

/// All tries of one identity on one entry. `cell` counts what the table shows.
async function cell(t, w, store, entry, who) {
  const out = { tried: 0, refused: 0, own: 0, leaked: 0, changed: 0, nonces: 0, why: [], odd: [] };
  const groups = new Map();
  for (const [i, card] of who.cards(w, entry).entries()) {
    const why = left(entry, card);
    if (why) {
      out.why.push(why);
      continue;
    }
    const home = entry.door === 'key' || card.by ? card.home : null;
    const mates = home === 'a' && entry.fresh && entry.own === 'make';
    const mine = home === 'b' ? w.b : entry.pot && card.to;
    // The registry lists every store and the seat pool every account. A row there belongs to the one that it names.
    const ours = (c) => c.object === mine || (['term', 'billing'].includes(c.object) && c.row.includes(`"${mine}"`));
    const ids = card.ids ?? (entry.item ? [w.items[entry.item][who.victim ?? 'bob'], w.items[entry.item].missing] : [null]);
    for (const id of ids) {
      // A free name is this member's to take.
      if (mates && id === w.items[entry.item].missing) continue;
      for (const c of store.read()) out.odd.push(`before: ${c.object} ${c.row.split(' ')[0]}`);
      const from = t.provider.log.length;
      const { r, good, said } = await send(w, entry, card, id);
      const changes = store.read();
      out.tried += 1;
      const say = (kind, what) => { out[kind] += 1; out.odd.push(`${kind}: card ${i}, ${id ?? 'no item'}, ${r.status} ${what}`); };

      const served = r.status < 400;
      const may = entry.door === 'public' || (home === 'b' && entry.own) || (home === 'a' && entry.own === 'view') || (entry.pot && card.to);
      const starts = t.provider.since(from).filter((e) => e.ev === 'start' && e.attempt.startsWith(`${w.a}/`));
      if (served) out.own += 1; else out.refused += 1;
      if (served && !may) say('leaked', 'was served');
      if (!served && home && entry.own === 'view') out.odd.push(`card ${i}: ${r.status} for its own data`);
      if (r.status >= 500) say('leaked', 'broke');
      if (mates && !(r.status === 409 && r.json?.error === 'conflict')) say('leaked', 'is not the answer for a name in use');
      if (who.dead && entry.door !== 'public' && card.by == null && r.status !== 401) say('leaked', 'is not 401');

      // Nothing that the caller didn't say itself and that belongs to someone else.
      const me = card.me ?? who.me;
      const others = [...(me ? [] : w.shared), ...Object.entries(w.private).filter(([name]) => name !== me).flatMap(([, marks]) => marks), CANARY];
      if (served && home === 'b') for (const s of said) w.spoken.add(s);
      if (served && home === 'b' && entry.chat) w.spoken.add(CANARY);
      const reply = said.filter((x) => x.length > 2).reduce((s, x) => s.replaceAll(x, '*'), JSON.stringify([r.status, r.text, { ...r.headers, date: null }]));
      const shown = others.filter((m) => !w.spoken.has(m) && !said.includes(m) && reply.includes(m));
      if (shown.length) say('leaked', `shows ${shown.length} things of others`);

      // The answer for something of theirs is the answer for nothing. What `make` returns is new each time, and a
      // write on the caller's own account moves its amounts. An owner gets the whole bill, with each order so far.
      const same = !served ? reply : entry.own === 'make' || entry.door === 'owner' ? String(r.status) : entry.writes ? reply.replace(/\d+/g, '#') : reply;
      const group = who.dead && card.flaw == null && card.by == null ? 'dead' : card.group ?? (who.name === 'unknown key or user' ? 'by' : i);
      if (!groups.has(group)) groups.set(group, same);
      else if (groups.get(group) !== same) say('leaked', 'differs from the other answers');

      for (const c of changes) {
        if (good && c.row.startsWith('system_nonce ') && c.row.includes(`"${good}"`)) out.nonces += 1;
        // A pot of any name keeps the nonce first, also for a call that it then refuses.
        else if (!(may && (served || card.to) && ours(c))) say('changed', `${c.gone ? 'lost' : 'got'} a row in ${c.object}: ${c.row.split(' ')[0]}`);
      }
      if (starts.length) say('changed', 'reached the supplier');
    }
  }
  return out;
}

/// The same call by the right person, in a world of its own if it writes.
async function control(w, store, entry) {
  const [who, shows, where] = entry.right;
  const id = entry.item ? w.items[entry.item][entry.fresh ? 'missing' : who] : null;
  store.read();
  const card = entry.door === 'key' ? { token: w.keys[who] } : entry.door === 'public' ? {} : { by: U[who], generation: session[who] };
  // An owner's server call acts on bob.
  const target = entry.names && entry.item === 'user' && !entry.fresh ? w.items.user.bob : id;
  const { r } = await send(where ? { ...w, a: w[where] } : w, entry, card, target);
  const wrote = store.read().some((c) => !c.row.startsWith('system_nonce '));
  return { ok: r.status === (entry.status ?? 200) && !!shows(r, w) && (!entry.writes || wrote), status: r.status, wrote };
}

const pathOf = (route) => route.match(/\/\S*/)[0];

/// The entry list against the router's source, and the objects' own operations from outside.
export async function t5_entry_points(t) {
  const { routes, unread, internal } = published();
  const listed = new Set(ENTRIES.map((e) => e.route));
  t.check('the router has no route that this test can’t read', unread.length === 0, unread);
  t.check('every route has an entry in entries.mjs', routes.every((r) => listed.has(r)), routes.filter((r) => !listed.has(r)));
  t.check('every entry is still a route', [...listed].every((r) => routes.includes(r)), [...listed].filter((r) => !routes.includes(r)));
  t.check('the objects have operations of their own', internal.length > 10, internal.length);
  const base = t.base(), account = t.acct('inner');
  const { json } = await system(base, 'create', account, { kind: 'team', owner: U.alice, name: 'Inner' }).then(() => system(base, 'keys/issue', account, { by: U.alice, scope: 'all' }));
  const reached = [];
  for (const op of internal) {
    const body = { request: 'x', epoch: 1, nonce: hex(16), op: 'create' };
    const doors = {
      system: system(base, op, account, body), web: web(base, op, account, { by: U.alice, generation: '0' }),
      v1: request('POST', `${base}/v1/${op}`, { authorization: `Bearer ${json.token}` }, text(body)),
    };
    for (const [door, r] of await Promise.all(Object.entries(doors).map(async ([name, reply]) => [name, await reply]))) {
      if (r.status !== 404 || JSON.parse(r.text).error !== 'no_route') reached.push([op, door, r.status]);
    }
  }
  // Three of them share their name with an entry of the same door, which has its own checks.
  const paths = new Set(ENTRIES.map((e) => pathOf(e.route)));
  t.check('no operation of an object is a route', reached.every(([op, door]) => paths.has(`/${door}/${op}`) || paths.has(`/${door}/${op}/`)), reached);
}

/// Someone who was an owner and came back as a member. An old Stop is still theirs, so it gets its answer again, but
/// that answer must not show the other member's job any more.
export async function t5_former_owner(t) {
  const base = t.base(), account = t.acct('former');
  const on = (op, body) => sure(system(base, op, account, body), op);
  const join = async (user, role) => {
    await on('members/add', { by: U.alice, user: U[user], role });
    return (await on('keys/issue', { by: U[user], scope: 'all' })).token;
  };
  const call = (token, body, query = '') => request(body ? 'POST' : 'GET', `${base}/v1/computers${query}`, { authorization: `Bearer ${token}` }, text(body));
  const create = { op: 'create', size: 'default', seconds: 3600, max_fee: ZERO }, stop = { request: 'opal-stop', action: { op: 'stop', source: 'bob-box' } };
  const jobs = (r) => r.status === 200 && JSON.parse(r.text).runs.map((run) => run.id).join();
  await on('create', { kind: 'team', owner: U.alice, name: 'Former' });
  await on('plan', PLAN);
  await on('ledger/credit', { event: 'grant', credit: { source: 'monthly', amount: '100.000000000000' } });
  await on('computers/control', { at: 100 });
  const bob = await join('bob', 'member'), owner = await join('opal', 'owner');
  await sure(call(bob, { request: 'bob-box', action: create }), 'computers');
  const bound = '?max_bytes=65536', first = await call(owner, stop, bound);
  t.check('an owner stops the job of a member and sees it', jobs(first) === 'bob-box', [first.status, first.text]);
  await on('members/remove', { by: U.alice, user: U.opal });
  const opal = await join('opal', 'member'), before = (await call(bob)).text;
  for (const query of ['', bound]) {
    const again = await call(opal, stop, query);
    t.check(`the old Stop shows a member no job of another${query}`, jobs(again) === '' && !again.text.includes('bob-box'), [again.status, again.text]);
  }
  const after = await call(bob);
  t.check('the job is as it was', jobs(after) === 'bob-box' && after.text === before, [before, after.text]);
}

/// The same build outside synthetic mode: the routes of that mode are gone for the right person too, and no other is.
export async function t5_entry_points_outside_synthetic_mode(t) {
  const base = t.base(), account = t.acct('outside');
  const { json } = await system(base, 'create', account, { kind: 'team', owner: U.alice, name: 'Outside' }).then(() => system(base, 'keys/issue', account, { by: U.alice, scope: 'all' }));
  const w = { base, a: account, keys: { alice: json.token }, fresh: () => 'outside-1' };
  const wrong = [];
  for (const entry of ENTRIES) {
    const card = entry.door === 'key' ? { token: json.token } : entry.ends ? { flaw: { nonce: 'short' } } : { by: U.alice, generation: '0' };
    const { r } = await send(w, { ...entry, right: ['alice'] }, card, 'x');
    if ((r.status === 404 && r.json?.error === 'no_route') !== SYNTHETIC.has(pathOf(entry.route))) wrong.push([entry.name, r.status, r.text]);
  }
  t.check('only the routes of synthetic mode are gone', wrong.length === 0, wrong);
  const other = await system(base, 'capacity/guard', 'other-pot', {});
  t.check('no pot but the one of the deployment', other.status === 404 && other.json?.error === 'no_route', other.status);
}

/// The whole matrix, shared out over runtimes of their own that run side by side. Leases last as long as the run, so
/// no timer writes in between.
export async function isolation(t, entries = ENTRIES.filter((e) => e.door !== 'processor'), name = 'isolation', lanes = 4) {
  const rows = entries.map((entry) => ({ entry: entry.name, cells: {} }));
  const lane = async (l) => {
    const rt = new Runtime({ ...t.rt, name: `${name}-${l}`, persist: path.join(t.rt.logDir, `state-${name}-${l}`), port: 18837 + 10 * l, vars: { ...t.rt.vars, LEASE_MS: '3600000', RENEW_MS: '3000000' } });
    const mine = [...entries.entries()].filter(([i]) => i % lanes === l);
    let store, n = 0;
    try {
      await rt.start();
      store = new Store(rt);
      const next = () => world(t, rt.base('direct'), `${l}_${(n += 1)}`);
      const w = await next();
      store.read();
      for (const [i, entry] of mine) {
        for (const who of IDENTITIES) {
          const c = (rows[i].cells[who.name] = await cell(t, w, store, entry, who));
          t.check(`${entry.name}: ${who.name}`, (c.tried > 0 || c.why.length > 0) && !c.leaked && !c.changed && !c.odd.length, c);
        }
      }
      const shared = await next();
      for (const [i, entry] of mine) {
        const right = (rows[i].right = await control(entry.writes ? await next() : shared, store, entry));
        t.check(`${entry.name}: the right person`, right.ok, right);
      }
    } finally {
      store?.close();
      rt.kill();
    }
  };
  const done = await Promise.allSettled(Array.from({ length: lanes }, (_, l) => lane(l)));
  for (const d of done) if (d.status === 'rejected') throw d.reason;
  fs.writeFileSync(path.join(t.rt.logDir, `${name}.json`), JSON.stringify({ identities: IDENTITIES.map((i) => i.name), rows }, null, 1));
  const sum = (k) => rows.reduce((s, r) => s + Object.values(r.cells).reduce((m, c) => m + c[k], 0), 0);
  const totals = Object.fromEntries(['tried', 'refused', 'own', 'leaked', 'changed', 'nonces'].map((k) => [k, sum(k)]));
  console.log(`isolation: ${rows.length} entries, ${IDENTITIES.length} identities, ${JSON.stringify(totals)}, ${rows.filter((r) => r.right.ok).length} controls pass`);
  return totals;
}

export const t5_isolation = (t) => isolation(t);
