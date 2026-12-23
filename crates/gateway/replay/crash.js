// Test only. The built Worker, with crashes at exact points. A request key or a credit event that ends in `!op.point`
// resets the account object once in that operation: `pre` before it starts, `mid` after its first transaction made every
// write and before the commit, and `post` right after that commit, before any code that follows. `hangN` stops the whole
// runtime in the same place as `mid`, if this is its Nth start, so that the runner can kill it there. `lateN` holds the
// operation on attempt N until its lease has ended, and holds the alarm until the operation is over. `laterN` holds it
// until the alarm has ended the request, or for a minute. `/held` lists what was held, from the call and the stored row and not
// from the key. `slowN` delays the operation on attempt N by 3.5 s, as a slow Worker would, and nothing says so. `/late` lists
// each operation of a writer that ended after its lease, with or without a hold, and what that writer had done and waited for.
// `/beat` answers at once. With `MISSING_ABANDON`, no `abandon` of a client that left arrives. With `WRONG_REPLIES`, the client
// gets a wrong reply to each lost lease. Core and its store do not change.
import Gateway, { Account as Built } from '../build/index.js';

export * from '../build/index.js';
export default class extends Gateway {
  async fetch(request) {
    const { pathname } = new URL(request.url);
    if (pathname === '/held') return Response.json(held);
    if (pathname === '/late') return Response.json(late);
    if (pathname === '/beat') return new Response();
    if (pathname !== '/v1/chat') return super.fetch(request);
    const chat = request.clone().json();
    request.signal.addEventListener('abort', async () => {
      const found = Date.now();
      gone.set(`${request.headers.get('x-replay-account')} ${(await chat).request}`, found);
    });
    if (this.env.WRONG_REPLIES !== '1') return super.fetch(request);
    const wrong = WRONG[(await chat).request.split('!')[1]];
    const right = await super.fetch(request);
    // To rewrite a stream takes all of it, and then no client could leave in the middle.
    if (!wrong || (right.status === 200 && wrong === WRONG['abandon.later'])) return right;
    const text = await right.text();
    const { status, headers } = right;
    const lines = text.split('\n').filter(Boolean).map((line) => JSON.parse(line));
    const last = lines.at(-1);
    const lost = last.error === 'stale_lease' || last.reason === 'lease_lost' || last.status?.cause === 'lease_expired';
    return lost ? wrong({ status, headers, lines }) : new Response(text, { status, headers });
  }
}

const json = (status, body) => () => Response.json(body, { status });
const again = ({ status, headers, lines }, change) => new Response(lines.map((line) => `${JSON.stringify(line)}\n`).join(''), { status, headers, ...change });
const LOST = { type: 'stopped', reason: 'lease_lost' };
/// A wrong reply for each operation that can come too late. Each one still says in some way that the lease is over.
const WRONG = {
  'attempt/refused.late1': json(503, { reason: 'lease_lost' }),
  'attempt.late1': json(503, { reason: 'lease_lost' }),
  'attempt.later1': json(200, LOST),
  'attempt/refused.later1': (right) => again(right, { status: 503 }),
  'attempt.late2': json(409, { reason: 'lease_lost' }),
  'attempt.later2': json(409, { error: 'stale_lease', detail: 'another' }),
  'attempt/refused.late2': json(502, { type: 'pending', status: { cause: 'lease_expired' } }),
  'attempt/refused.later2': () => again({ status: 200, headers: { 'content-type': 'application/x-ndjson' }, lines: [{ type: 'accepted' }, LOST] }),
  'release.late': json(429, { reason: 'lease_lost' }),
  'release.later': json(409, { error: 'stale_lease' }),
  'abandon.later': (right) => again(right, { status: 503 }),
  'settle.late': ({ lines, ...right }) => again({ ...right, lines: lines.with(-1, { ...lines.at(-1), type: 'pending' }) }),
  'settle.later': (right) => again(right, { status: 503 }),
  'renew.late': ({ lines, ...right }) => again({ ...right, lines: lines.toSpliced(-1, 0, { type: 'receipt', receipt: {} }) }),
  'renew.later': ({ lines, ...right }) => again({ ...right, lines: lines.with(-1, { error: 'stale_lease', detail: '' }) }),
};

const held = [];
const late = [];
/// When the runtime found that the client of a request had left, by account and request.
const gone = new Map();
/// Requests whose lease started again with a renewal.
const renewed = new Set();
/// What the writer of a request can ask for. Each needs the lease.
const WRITES = ['attempt', 'attempt/refused', 'settle', 'release', 'abandon', 'renew'];
const SLOW_MS = 3_500;
const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const done = new Set();
/// What happens in the next transaction of each storage.
const next = new WeakMap();
const patched = new WeakSet();
/// Storages whose schema is up to date. That is the first transaction of every account object.
const ready = new WeakSet();

function patch(storage) {
  const proto = Object.getPrototypeOf(storage);
  if (patched.has(proto)) return;
  patched.add(proto);
  const { transactionSync } = proto;
  proto.transactionSync = function (work) {
    const point = ready.has(this) ? next.get(this) : null;
    if (point) next.delete(this);
    ready.add(this);
    // A reset from here would stop inside the Wasm module and hang every object in the isolate, so these throw instead.
    const answer = transactionSync.call(this, () => {
      const result = work();
      while (point === 'hang');
      if (point === 'mid') throw new Error('crash before the commit');
      return result;
    });
    if (point === 'post') throw new Error('crash after the commit');
    return answer;
  };
}

export const Account = new Proxy(Built, {
  construct(target, args, newTarget) {
    const [state, env] = args;
    const { storage } = state;
    patch(storage);
    const object = Reflect.construct(target, args, newTarget);
    const { fetch, alarm } = object;

    const find = (key, op, attempt) => {
      for (const [name, at, point, n] of (key ?? '').matchAll(/!([a-z/]+)\.(pre|mid|post|hang|later|late|slow)(\d*)/g)) {
        const id = `${state.id}/${key}${name}`;
        if (at === op && !done.has(id) && (!n || n === (/^(late|slow)/.test(point) ? attempt : env.STARTS))) return { id, point, key };
      }
      return null;
    };
    const expired = () => {
      try {
        return storage.sql.exec("SELECT request FROM request WHERE state = 'active' AND lease_expires_ms < ? AND request GLOB '*!recover.*'", Date.now())
          .toArray().map((row) => find(row.request, 'recover')).find(Boolean);
      } catch {
        return null; // No table yet.
      }
    };
    const row = (key) => storage.sql.exec('SELECT state, lease_expires_ms AS ends FROM request WHERE request = ?', key).toArray()[0];
    let holding = null; // The request that is held, and what waits for it or ends its wait.
    const hold = async ({ point, key }, call, work) => {
      // The machine stood still and the lease is over already. Nothing is held, and the replay says so.
      const { state: now, ends: end } = row(key);
      if (now !== 'active' || end < Date.now()) return work();
      const from = Date.now();
      let over;
      holding = { key, late: point === 'late', over: new Promise((resolve) => (over = resolve)), alarm: false };
      if (holding.late) for (let left; (left = row(key).ends - Date.now()) >= 0;) await wait(left + 1);
      // Without an alarm it goes on after a minute and reports that no alarm came, which the replay does not accept.
      else await new Promise((resolve) => { holding.ended = resolve; setTimeout(resolve, 60_000); });
      const { state, ends } = row(key);
      held.push({ ...call, state, expired: ends < Date.now(), alarm: holding.alarm });
      call.held = { from, to: Date.now() };
      try {
        return await work();
      } finally {
        holding = null;
        over();
      }
    };
    const run = async (crash, work, call) => {
      if (!crash) return work();
      done.add(crash.id);
      if (crash.point.startsWith('late')) return hold(crash, call, work);
      if (crash.point === 'slow') return wait(SLOW_MS).then(work);
      if (crash.point === 'pre') state.abort('crash before the operation');
      next.set(storage, crash.point);
      const answer = await work();
      if (crash.point === 'post') await storage.sync();
      state.abort(`crash in ${crash.id}`);
      return answer;
    };
    object.fetch = async (request) => {
      const op = new URL(request.url).pathname.slice(1);
      if (op === 'leases/recover') return run(expired(), () => fetch.call(object, request));
      const body = await request.text();
      const input = WRITES.includes(op) || body.includes('!') ? JSON.parse(body) : {};
      if (op === 'abandon' && input.cause === 'client_gone' && env.MISSING_ABANDON === '1') return new Response('missing', { status: 500 });
      const attempt = input.n ?? (input.attempt ? Number(input.attempt.split('#').at(-1)) : null);
      const call = { account: request.headers.get('x-gannet-account'), request: input.request, op, attempt };
      // A stale renewal of another request would recover the held one too.
      if (op === 'renew' && holding) await holding.over;
      return run(find(input.request ?? input.event, op, String(attempt)), async () => {
        try {
          return await fetch.call(object, new Request(request, { body }));
        } finally {
          // A renewal in time moves the end of the lease, so this holds only if the operation came too late.
          const { ends } = (WRITES.includes(op) && row(input.request)) || {};
          const id = `${call.account} ${call.request}`;
          if (ends < Date.now()) {
            const [{ attempts }] = storage.sql.exec('SELECT COUNT(*) AS attempts FROM attempt WHERE request = ?', input.request).toArray();
            late.push({ ...call, ends, over: Date.now(), attempts, renewed: renewed.has(id), gone: input.cause === 'client_gone' ? gone.get(id) : undefined });
          } else if (op === 'renew') renewed.add(id);
        }
      }, call);
    };
    object.alarm = async (...info) => {
      if (holding?.late) await holding.over;
      const waiting = holding;
      const active = () => row(waiting.key).state === 'active';
      const before = waiting && active();
      const answer = await run(expired(), () => alarm.apply(object, info));
      if (before && !active()) {
        waiting.alarm = true;
        waiting.ended?.();
      }
      return answer;
    };
    return object;
  },
});
