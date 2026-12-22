// Every way into the Worker, for the identity matrix in isolation.mjs. `published` reads the router's own source, so
// an entry point that nobody adds to ENTRIES fails the run.
import fs from 'node:fs';
import { MODEL, USAGE, ZERO } from './cases.mjs';
import { makeSale } from './stripe-fixtures.mjs';

const DAY = '0.080000000000';
const model = { kind: 'model', model: MODEL };

/// Reads the routes from the source. `cargo fmt` fixes its layout, so an arm is one line at one depth. Whatever this
/// can't read is reported in `unread`, never skipped.
export function published(read = (file) => fs.readFileSync(new URL('../src/' + file, import.meta.url), 'utf8')) {
  const lib = read('lib.rs');
  const routes = new Set();
  const unread = [];
  const list = (text, name) => {
    const body = text.match(new RegExp(`const ${name}: &\\[&str\\] = &\\[([^\\]]*)\\];`))?.[1];
    const names = [], rest = body?.replace(/\/\/.*$/gm, '').replace(/"([^"]*)"/g, (_, op) => (names.push(op), '')).replace(/[\s,]/g, '');
    if (rest !== '') unread.push(`list ${name}: ${rest}`);
    return names;
  };
  for (const op of [...list(lib, 'SYSTEM_OPS'), ...list(lib, 'SYNTHETIC_OPS')]) routes.add('/system/' + op);
  for (const path of list(read('web.rs'), 'OPS')) routes.add(path);

  const body = (name) => lib.match(new RegExp(`\\nasync fn ${name}\\([\\s\\S]*?\\n}\\n`))?.[0].replace(/\/\/.*$/gm, '') ?? (unread.push(`fn ${name}`), '');
  const arms = (text, open) => {
    const block = text.match(new RegExp(`\\n( *)[^\\n]*${open} \\{\\n([\\s\\S]*?)\\n\\1\\}`));
    if (!block) unread.push(`match ${open}`);
    const depth = ' '.repeat((block?.[1].length ?? 0) + 4);
    return (block?.[2] ?? '').split('\n').filter((l) => l.startsWith(depth) && /[^\s})]/.test(l[depth.length] ?? ' ')).map((l) => l.trim());
  };

  // The bearer door: one arm for each method and path. A computer call is one route for each action.
  const router = body('fetch');
  const actions = arms('\n' + read('account/computers.rs'), 'enum Action').flatMap((l) => l.match(/^[A-Z]\w+/) ?? []).map((v) => v.replace(/\B[A-Z]/g, '_$&').toLowerCase());
  if (!actions.length) unread.push('enum Action');
  for (const arm of arms(router, 'match \\(req\\.method\\(\\), path\\.as_str\\(\\)\\)')) {
    const [, methods, literal, prefix] = arm.match(/^\((Method::\w+(?: \| Method::\w+)*), (?:"([^"]+)"\)(?: if synthetic\(&gate\.env\))?|p\) if p\.starts_with\("([^"]+)"\)) => /) ?? [];
    for (const [, method] of (methods ?? '').matchAll(/::(\w+)/g)) {
      const route = `${method.toUpperCase()} ${literal ?? prefix}`;
      for (const r of route === 'POST /v1/computers' ? actions.map((op) => `${route} ${op}`) : [route]) routes.add(r);
    }
    if (!methods && arm !== '_ => error(404, "no_route"),') unread.push(arm);
  }
  // Three come before the arms. Any other use of the path, the query or a header could be a route in a form that is new here.
  let rest = router.replace(/\s+/g, ' ');
  for (const [text, ...found] of [
    ['if path == "/healthz" {', '/healthz'],
    ['if path == stripe::PATH { return stripe::receive(req, env).await; }', read('stripe.rs').match(/pub const PATH: &str = "([^"]+)";/)?.[1]],
    ['let receipts = req.method() == Method::Get && (path == "/v1/receipts" || path.starts_with("/v1/receipts/"));', 'GET /v1/receipts', 'GET /v1/receipts/'],
  ]) {
    if (rest.includes(text)) for (const route of found) routes.add(route);
    rest = rest.replace(text, '');
  }
  for (const text of ['let path = req.path();', 'if path.starts_with("/system/") || path.starts_with("/web/") { return signed(req, env, &path).await; }', '{path}?', 'None => path,', 'path.as_str()']) rest = rest.replace(text, '');
  for (const text of rest.split(/[;{}]/)) if (/\bpath\b|url\(\)\?\.(?!query\(\))|headers\(\)\.get\("(?!authorization")/.test(text)) unread.push(text.trim());

  // The signed doors take every name from the lists above. A change here needs a look at this function.
  const doors = 'match path.strip_prefix("/system/") { Some("billing/owner") if synthetic(&env) => { let owner_key = signing_key(&env, "BILLING_OWNER_KEY") '
    + '.filter(|key| system_key.as_ref().is_some_and(|system| system != key)) .filter(|key| web_key.as_ref() != Some(key)); ("billing/owner", owner_key) } Some(op) if SYSTEM_OPS.contains(&op) || (synthetic(&env) && SYNTHETIC_OPS.contains(&op)) => { (op, system_key) } '
    + 'None if synthetic(&env) && web::OPS.contains(&path) => (&path[1..], web_key), _ => return error(404, "no_route"), };';
  if (!body('signed').replace(/\s+/g, ' ').includes(doors)) unread.push('fn signed');

  // Workers can also start on a schedule, a queue or a message.
  const events = [...lib.matchAll(/#\[event\((\w+)/g)].map((m) => m[1]);
  if (events.join() !== 'fetch') unread.push(`events: ${events}`);

  // What the objects answer to the Worker alone.
  const handled = ['account.rs', 'capacity.rs', 'term.rs'].flatMap((file) => read(file).split('\n'))
    .filter((l) => /^ {8}(?: {4})?"[a-z/-]+"(?: \| "[a-z/-]+")*(?: =>| if |$)/.test(l)).flatMap((l) => [...l.matchAll(/"([a-z/-]+)"/g)].map((m) => m[1]));
  const internal = [...new Set(handled)].filter((op) => !routes.has('/system/' + op) && !routes.has('/' + op));
  return { routes: [...routes].sort(), unread, internal };
}

/// Paths of synthetic mode. In any other mode they don't exist, whoever asks.
export const SYNTHETIC = new Set([
  '/webhooks/stripe/test/v1', '/v1/computers', '/v1/ledger/hold', '/web/dashboard', '/web/receipts', '/web/keys/issue', '/web/keys/rotate', '/web/keys/revoke',
  ...['ledger/state', 'ledger/receipt', 'ledger/settle', 'ledger/release', 'computers/control', 'probe/int', 'probe/sequence', 'reconcile/apply',
    'settle', 'capacity/state', 'capacity/proof', 'capacity/revoke', 'billing/owner', 'billing/event', 'billing/stripe-link', 'billing/report',
    'billing/recheck', 'capacity/inventory', 'capacity/pause'].map((op) => '/system/' + op),
]);

/// One entry:
///   route    what `published` calls it: a path, with its method if it takes a key
///   door     `key` takes a bearer key, `system`, `web` and `owner` a signature with their own key, `public` nothing. The
///            signature of `processor` needs the processor's records, so stripe.mjs tries that one
///   item     what the call names: a key of `w.items`. Its owner is bob, or alice when bob is the one who tries
///   scope    the kind of key that this call must refuse, if scope matters here
///   ask      the call for one item, made by user `by` of `w.a` or `w.b`
///   own      what a caller gets who has a good identity, but not for this item: `view` its own data, `make` something
///            new under a name that it chose, `other` the same call on the other account, for that account's server
///            only. Without it, everyone but the right person is refused
///   self     every active member may do this for itself, so no member is a wrong one
///   fresh    the item is a name for something new, so the control takes one that is free
///   last     it changes the other account, so it runs after the entries that compare names there
///   right    who makes the call in the control, what the answer must show, and on which account
///   writes   the control must change stored data
///   status   what the right person gets, if that isn't 200
///   pot      the shared object that the call names in place of an account
///   ends     nobody can write a store of this runtime afterwards, so this one comes last
const key = (name, route, entry) => ({ name, route, door: 'key', ...entry });
const get = (path) => ({ method: 'GET', path });
const post = (path, body) => ({ method: 'POST', path, body });
const ok = (r) => r.status === 200;

const READS = [
  { name: 'GET /healthz', route: '/healthz', door: 'public', ask: () => get('/healthz'), right: ['bob', (r) => r.json?.ok === true] },
  key('GET /v1/balance', 'GET /v1/balance', { own: 'view', ask: () => get('/v1/balance'), right: ['bob', (r, w) => r.json?.monthly === w.balance.monthly] }),
  key('GET /v1/requests/{id}', 'GET /v1/requests/', { item: 'chat', ask: (w, id) => get('/v1/requests/' + id), right: ['bob', (r) => r.json?.state === 'settled'] }),
  key('GET /v1/receipts/{id}', 'GET /v1/receipts/', { item: 'chat', ask: (w, id) => get('/v1/receipts/' + id), right: ['bob', (r) => r.json?.length === 2] }),
  key('GET /v1/receipts?request={id}', 'GET /v1/receipts', { item: 'dot', ask: (w, id) => get('/v1/receipts?request=' + id), right: ['alice', (r) => r.json?.length === 1] }),
];

const POSTS = [
  key('POST /v1/cancel', 'POST /v1/cancel', { item: 'live', ask: (w, request) => post('/v1/cancel', { request }), right: ['bob', (r) => r.json?.state === 'active'], writes: true }),
];

/// Each computer call twice: with the whole view, and with a limit, which takes another path through the code.
const machines = (query) => {
  const path = '/v1/computers' + query;
  const act = (op, item, fields = {}, more = {}) => key(`POST ${path} ${op}${item === 'snap' && op === 'resume' ? ' a snapshot' : ''}`, `POST /v1/computers ${op}`, {
    item, scope: 'models', writes: true,
    ask: (w, source) => post(path, { request: w.fresh('job'), action: { op, source, ...fields } }),
    right: ['bob', (r) => r.json?.account != null], ...more,
  });
  const time = { seconds: 60, max_fee: ZERO };
  const created = (r, w) => r.json?.runs?.some((run) => run.id === w.items.job.missing);
  return [
    key(`GET ${path}`, 'GET /v1/computers', { own: 'view', scope: 'models', ask: () => get(path), right: ['bob', (r) => r.json?.runs?.length === 2] }),
    ...(query ? [key(`GET ${path}&after={id}`, 'GET /v1/computers', { own: 'view', item: 'before', scope: 'models', ask: (w, id) => get(`${path}&after=${id}`), right: ['bob', (r) => r.json?.runs?.length === 1] })] : []),
    act('fork', 'box', time), act('resume', 'kept', time), act('resume', 'snap', time), act('stop', 'box'), act('remove', 'kept'),
    act('snapshot', 'kept', { name: 'copy', max_fee: DAY }), act('renew', 'paid', { max_fee: DAY }), act('delete_snapshot', 'snap'),
    key(`POST ${path} for a named user`, 'POST /v1/computers create', {
      item: 'user', scope: 'models', writes: true, right: ['bob', ok],
      ask: (w, expected_user) => post(path, { expected_user, request: w.fresh('job'), action: { op: 'create', size: 'default', ...time } }),
    }),
    key(`POST ${path} create`, 'POST /v1/computers create', {
      own: 'make', fresh: true, last: true, item: 'job', scope: 'models', writes: true, right: ['bob', created],
      ask: (w, request) => post(path, { request, action: { op: 'create', size: 'default', ...time } }),
    }),
  ];
};

const settled = (r) => r.status === 200 && /"status":"settled"/.test(r.text);
const NEW = [
  key('POST /v1/chat', 'POST /v1/chat', {
    own: 'make', fresh: true, last: true, item: 'chat', scope: 'machines', chat: true, writes: true, right: ['bob', settled],
    ask: (w, request) => post('/v1/chat', { request, model: MODEL, messages: [{ role: 'user', content: w.prompt }], max_output_tokens: 200 }),
  }),
  key('POST /v1/chat without messages', 'POST /v1/chat', {
    own: 'make', fresh: true, last: true, item: 'count', scope: 'machines', chat: true, writes: true, right: ['bob', settled],
    ask: (w, request) => post('/v1/chat', { request, model: MODEL, input_tokens: USAGE.input, max_output_tokens: 2000 }),
  }),
  key('POST /v1/ledger/hold', 'POST /v1/ledger/hold', {
    own: 'make', fresh: true, last: true, item: 'hold', scope: 'machines', writes: true, right: ['bob', (r) => r.json?.status === 'held'],
    ask: (w, request) => post('/v1/ledger/hold', { request, item: model, max: '0.001000000000' }),
  }),
];

/// `by` is the user that a signed call names, in the member called `names`. A call without one is the server's own.
const system = (op, entry) => ({ name: '/system/' + op, route: '/system/' + op, door: 'system', right: ['alice', ok], ...entry, ask: (w, id, by) => post('/system/' + op, entry.body(w, id, by)) });
const SYSTEM = [
  system('create', { names: 'owner', body: (w, _, by) => ({ kind: 'team', owner: by, name: w.name }) }),
  system('members/burst', { names: 'by', item: 'user', body: (w, user, by) => ({ by, user, granted: true }), writes: true }),
  system('members/jobs', { names: 'by', item: 'user', body: (w, user, by) => ({ by, user, jobs: 7 }), writes: true }),
  system('members/remove', { names: 'by', item: 'user', own: 'other', last: true, body: (w, user, by) => ({ by, user }), writes: true }),
  system('caps/member', { names: 'by', item: 'user', body: (w, user, by) => ({ by, user, cap: '3.000000000000' }), writes: true }),
  system('caps/account', { names: 'by', own: 'other', body: (w, _, by) => ({ by, cap: '900.000000000000' }), writes: true }),
  system('keys/issue', { names: 'by', own: 'other', last: true, self: true, body: (w, _, by) => ({ by, scope: 'all' }), right: ['bob', (r) => r.json?.token != null], writes: true }),
  system('keys/rotate', { names: 'by', item: 'key', body: (w, key, by) => ({ by, key }), right: ['bob', (r) => r.json?.token != null], writes: true }),
  system('keys/revoke', { names: 'by', item: 'key', body: (w, key, by) => ({ by, key }), right: ['bob', ok], writes: true }),
  system('recover', { names: 'user', visitor: 'ned', own: 'other', last: true, self: true, body: (w, _, by) => ({ user: by }), right: ['bob', ok], writes: true }),
  system('spend', { names: 'by', own: 'other', body: (w, _, by) => ({ by }), right: ['alice', (r) => r.json?.members?.length > 2] }),
  // Billing alone sets the plan and the credit of an account that pays.
  system('plan', { own: 'other', last: true, body: (w) => w.plan, right: ['alice', ok, 'empty'] }),
  system('leases/recover', { own: 'other', last: true, body: () => ({}) }),
  system('reconcile', { own: 'other', last: true, body: () => ({}) }),
  // Refused while the account has computers, so the control asks about one that has none.
  system('downgrade/check', { own: 'other', body: () => ({}), right: ['alice', (r) => r.json?.guarded === true, 'empty'] }),
  system('ledger/state', { own: 'other', body: () => ({}), right: ['alice', (r) => r.json?.entries?.length > 2] }),
  system('ledger/receipt', { item: 'chat', body: (w, event) => ({ event }), right: ['alice', (r) => r.json?.status === 'held'] }),
  system('ledger/settle', { item: 'hold', body: (w, request) => ({ request, event: 'end-' + request, usage: { tokens: { input: 10, output: 1, cached: 0 } } }), writes: true }),
  system('ledger/release', { item: 'hold', body: (w, request) => ({ request, event: 'free-' + request }), writes: true }),
  system('reconcile/apply', { item: 'live', body: (w, request) => ({ request, evidence: { kind: 'inconclusive' } }) }),
  system('settle', { item: 'live', body: (w, request) => ({ request, epoch: 1, attempt: request + '#1', model: MODEL, usage: { tokens: { input: 40, output: 10, cached: 0 } } }), writes: true }),
  system('computers/control', { own: 'other', body: () => ({}), right: ['alice', (r) => r.json?.attempts?.length > 2] }),
  system('probe/int', { own: 'other', last: true, body: () => ({ value: '7' }), writes: true }),
  system('probe/sequence', { own: 'other', last: true, body: () => ({ start: '1000000' }), writes: true }),
  system('ledger/credit', { own: 'other', last: true, fresh: true, item: 'event', body: (w, event) => ({ event, credit: { source: 'monthly', amount: '1.000000000000' } }), right: ['alice', ok, 'empty'], writes: true }),
  system('members/add', { names: 'by', own: 'other', last: true, fresh: true, item: 'user', body: (w, user, by) => ({ by, user, role: 'member' }), writes: true }),
];

/// These name a pot where the others name an account. Synthetic mode serves a pot of any name.
const pot = (op, body, shows = ok, writes = false) => ({ ...system('capacity/' + op, { body: () => body, right: ['alice', shows], writes }), pot: 'burst' });
const now = Date.now();
const POTS = [
  pot('guard', {}, (r) => r.json?.guarded === true),
  pot('headroom', { version: 2, burst_headroom: { ai_requests_per_minute: 9, ai_tokens_per_minute: 9 }, pause: [] }, ok, true),
  pot('proof', { id: 'matrix', basis: 'synthetic', ai_requests_per_minute: 9, ai_tokens_per_minute: 9, issued_at_ms: now, expires_at_ms: now + 3_600_000 }, ok, true),
  pot('state', {}, (r) => r.json?.headroom != null),
  pot('revoke', { id: 'matrix' }, ok, true),
];

const web = (op, item, entry, fields = (id) => ({ [item === 'model' ? 'key' : 'request']: id })) => ({
  name: `/web/${op}${op === 'dashboard' && item ? ' for one request' : ''}`, route: '/web/' + op, door: 'web', names: 'by', item, right: ['bob', ok], ...entry,
  ask: (w, id, by, generation) => post('/web/' + op, { by, generation, ...(item ? fields(id) : {}) }),
});
const WEB = [
  web('dashboard', null, { own: 'view', right: ['bob', (r) => r.json?.requests?.length > 2] }),
  web('dashboard', 'chat', { own: 'view', right: ['bob', (r) => r.json?.requests?.length === 1] }),
  web('receipts', 'chat', { right: ['bob', (r) => r.json?.length === 2] }),
  web('keys/issue', null, { own: 'make', last: true, self: true, right: ['bob', (r) => r.json?.scope === 'models'], writes: true }),
  web('keys/rotate', 'model', { right: ['bob', (r) => r.json?.scope === 'models'], writes: true }),
  web('keys/revoke', 'model', { writes: true }),
];

/// The owner's billing commands. `paid` is an account with a plan and no open holds.
const usd = (n) => n + '.000000000000';
const topup = { kind: 'topup', amount: usd(200) }, seat = { kind: 'add_seats', seats: 1 };
const owner = (name, action, entry = {}) => ({
  ...system('billing/owner', { names: 'by', own: 'other', ...entry, body: () => null }), name: '/system/billing/owner ' + name, door: 'owner',
  ask: (w, id, by, generation) => post('/system/billing/owner', { by, generation, clock_ms: w.opened, action: action(w, id) }),
});
const buys = { last: true, writes: true }, planned = { ...buys, right: ['alice', ok, 'paid'] };
/// The account that a server's own call is about.
const about = (w, by) => (by === 'usr_mallory' ? w.b : w.a);
const paid = (account, key) => ({ delivery: 'evt-' + key, account, currency: 'USD', price_version: '2026-12-18', clock_ms: null,
  event: { op: 'paid', key, payment: 'pi-' + key, settled: true, amount: usd(200), fee: usd(6) } });
const registry = (op, entry) => ({ ...system('term/' + op, entry), pot: 'term' });
const seats = (op, body) => ({ ...system('capacity/' + op, { last: true, writes: true, body: () => body }), pot: 'billing' });
const BILLING = [
  owner('view', () => ({ op: 'view' }), { right: ['alice', (r, w) => r.json?.wallet === w.balance.wallet] }),
  owner('quote', () => ({ op: 'quote', purchase: topup }), { right: ['alice', (r) => r.json?.quote?.due === usd(200)] }),
  owner('checkout', (w, key) => ({ op: 'checkout', key, purchase: topup, expected_due: usd(200), expected_offset: usd(0), expected_grant: usd(204), expected_reclaim: usd(0) }), { ...buys, fresh: true, item: 'order' }),
  owner('checkout of a seat', (w, key) => ({ op: 'checkout', key, purchase: seat, expected_due: usd(250), expected_offset: usd(0), expected_grant: usd(268), expected_reclaim: usd(0) }), { ...planned, fresh: true, item: 'order' }),
  owner('configure', () => ({ op: 'configure', key: 'set-reload', amount: usd(200), cap: usd(400) }), buys),
  owner('disable', () => ({ op: 'disable', key: 'set-none' }), buys),
  owner('downgrade', () => ({ op: 'downgrade', key: 'set-lower', tier: 'usd100' }), planned),
  owner('cancel', () => ({ op: 'cancel', key: 'set-end' }), planned),
  system('billing/event', { own: 'other', item: 'order', body: (w, key, by) => paid(about(w, by), key), writes: true }),
  { ...system('billing/event', { own: 'other', item: 'order', body: (w, key) => paid(w.a, key), writes: true }), name: '/system/billing/event about the first customer' },
  system('billing/report', { own: 'other', body: () => ({}), right: ['alice', (r) => r.json?.gross === usd(1500)] }),
  // This runtime has no processor. The right person gets as far as that, and stripe.mjs goes on from there.
  system('billing/stripe-link', { own: 'other', item: 'order', body: (w, key, by) => makeSale({ account: about(w, by), key, cents: 20_000, fee: 610, tag: 'matrix' }).link, status: 409, right: ['alice', (r) => r.json?.error === 'wrong_stripe_route'] }),
  system('billing/recheck', { own: 'other', item: 'order', body: (w, key) => ({ key }), status: 404, right: ['alice', (r) => r.json?.error === 'no_route'] }),
  { name: '/webhooks/stripe/test/v1', route: '/webhooks/stripe/test/v1', door: 'processor', ask: () => post('/webhooks/stripe/test/v1', {}) },
  seats('inventory', { seats: 2_000_000 }), seats('pause', { paused: true }),
  registry('open', { body: () => ({}), right: ['alice', (r) => r.json?.phase === 'open'] }),
  registry('adopt', { last: true, fresh: true, item: 'store', body: (w, name) => ({ binding: 'ACCOUNT', name, books: null }), writes: true }),
  registry('inventory', { body: () => ({ earlier_stopped: true, accounts: [], objects: { ACCOUNT: [], CAPACITY: [] } }), status: 409, right: ['alice', (r) => r.json?.unnamed?.length > 2] }),
  registry('release', { last: true, ends: true, body: () => ({}), status: 409, right: ['alice', (r) => r.json?.phase === 'released'], writes: true }),
];

export const ENTRIES = [...READS, ...POSTS, ...machines(''), ...machines('?max_bytes=65536'), ...WEB, ...SYSTEM, ...POTS, ...NEW, ...BILLING]
  .sort((a, b) => !!a.last - !!b.last || !!a.ends - !!b.ends);
