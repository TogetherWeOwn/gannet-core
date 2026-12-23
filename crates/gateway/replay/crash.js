// Test only. The built Worker, with crashes at exact points. A request key or a credit event that ends in `!op.point`
// resets the account object once in that operation: `pre` before it starts, `mid` after its first transaction made every
// write and before the commit, and `post` right after that commit, before any code that follows. `hangN` stops the whole
// runtime in the same place as `mid`, if this is its Nth start, so that the runner can kill it there. `lateN` holds the
// operation on attempt N until its lease has ended, and `laterN` until the alarm has also recovered the request.
import Gateway, { Account as Built } from '../build/index.js';

export * from '../build/index.js';
export default Gateway;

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
      for (const [name, at, point, n] of (key ?? '').matchAll(/!([a-z/]+)\.(pre|mid|post|hang|later|late)(\d*)/g)) {
        const id = `${state.id}/${key}${name}`;
        if (at === op && !done.has(id) && (!n || n === (point.startsWith('late') ? attempt : env.STARTS))) return { id, point, key };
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
    const run = async (crash, work) => {
      if (!crash) return work();
      done.add(crash.id);
      if (crash.point.startsWith('late')) {
        const [{ ends }] = storage.sql.exec('SELECT lease_expires_ms AS ends FROM request WHERE request = ?', crash.key).toArray();
        await new Promise((resolve) => setTimeout(resolve, ends - Date.now() + (crash.point === 'late' ? 5 : 500)));
        return work();
      }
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
      const input = body.includes('!') ? JSON.parse(body) : {};
      return run(find(input.request ?? input.event, op, String(input.n ?? input.attempt?.split('#').at(-1))), () => fetch.call(object, new Request(request, { body })));
    };
    object.alarm = (...info) => run(expired(), () => alarm.apply(object, info));
    return object;
  },
});
