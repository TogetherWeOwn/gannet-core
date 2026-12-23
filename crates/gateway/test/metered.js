// Test only. The built Worker with a meter on SQLite. `/meter` returns what was used since it was last asked:
// `read` is the rows that SQLite read, and `loaded` the rows that it handed to the Worker, for requests and alarms.
// `request` has the same two without what alarms used, because an alarm can run while a request is measured.
// A request and an alarm each change jobs in one transaction. `jobs` has the number of jobs that each request saved
// and kept, and `undone` the number that each request saved before it rolled back. `alarms` has the account and the
// number of jobs of each alarm that saved any. `/meter/idle?account=` says whether that account has no alarm to run.
import Gateway, { Account as Built } from '../build/index.js';

export { Capacity } from '../build/index.js';

let cursors = [], loaded = 0, requested = 0, jobs = [], undone = [], alarms = [], saved = new Set(), unmetered = false;
const patched = new WeakSet(), skipped = new WeakSet(), names = new WeakMap(), running = new WeakSet(), reset = new WeakSet();
// The storage of each SQL object, and the cursors that an alarm opened.
const stores = new WeakMap(), alarmed = new WeakSet();
// The accounts that have set an alarm that has not run yet.
const pending = new Set();

function meter(object, patch) {
  const proto = Object.getPrototypeOf(object);
  if (patched.has(proto)) return;
  patched.add(proto);
  Object.assign(proto, patch(proto));
}

function load(cursor, rows) {
  if (skipped.has(cursor)) return;
  loaded += rows;
  if (!alarmed.has(cursor)) requested += rows;
}

// The account of an object, read once and left out of the meter. An object without one is named by its ID.
function account(storage) {
  const name = names.get(storage);
  if (!name.account) {
    unmetered = true;
    try {
      name.account = storage.sql.exec('SELECT account FROM access_account').toArray()[0]?.account;
    } catch {
      // No table yet.
    } finally {
      unmetered = false;
    }
  }
  return name.account ?? name.id;
}

export const Account = new Proxy(Built, {
  construct(target, args, newTarget) {
    const storage = args[0].storage;
    names.set(storage, { id: args[0].id.toString() });
    stores.set(storage.sql, storage);
    meter(storage.sql, ({ exec }) => ({
      exec(...query) {
        const cursor = exec.apply(this, query);
        if (unmetered) {
          skipped.add(cursor);
          return cursor;
        }
        if (query[0].startsWith('INSERT') && String(query[1]).startsWith('vm1/run/')) saved.add(query[1]);
        meter(cursor, ({ toArray, one, next }) => ({
          toArray() { const rows = toArray.call(this); load(this, rows.length); return rows; },
          one() { load(this, 1); return one.call(this); },
          next() { const row = next.call(this); load(this, row.done ? 0 : 1); return row; },
        }));
        if (running.has(stores.get(this))) alarmed.add(cursor);
        cursors.push(cursor);
        return cursor;
      },
    }));
    meter(storage, ({ transactionSync, setAlarm, deleteAlarm }) => ({
      transactionSync(work) {
        saved = new Set();
        let kept = false;
        try {
          const done = transactionSync.call(this, work);
          kept = true;
          return done;
        } finally {
          if (saved.size && running.has(this)) alarms.push([account(this), saved.size]);
          else if (saved.size) (kept ? jobs : undone).push(saved.size);
        }
      },
      setAlarm(...time) {
        const set = setAlarm.apply(this, time);
        pending.add(account(this));
        if (running.has(this)) reset.add(this);
        return set;
      },
      deleteAlarm(...options) {
        pending.delete(account(this));
        return deleteAlarm.apply(this, options);
      },
    }));
    const object = Reflect.construct(target, args, newTarget);
    const { alarm } = object;
    object.alarm = async function (...info) {
      running.add(storage);
      reset.delete(storage);
      try {
        const done = await alarm.apply(this, info);
        if (!reset.has(storage)) pending.delete(account(storage));
        return done;
      } finally {
        running.delete(storage);
      }
    };
    return object;
  },
});

export default class extends Gateway {
  async fetch(request) {
    const url = new URL(request.url);
    if (url.pathname === '/meter/idle') return Response.json(!pending.has(url.searchParams.get('account')));
    if (url.pathname !== '/meter') return super.fetch(request);
    const read = (some) => some.reduce((sum, cursor) => sum + cursor.rowsRead, 0);
    const own = { read: read(cursors.filter((cursor) => !alarmed.has(cursor))), loaded: requested };
    const used = { read: read(cursors), loaded, request: own, jobs, undone, alarms };
    cursors = [];
    jobs = [];
    undone = [];
    alarms = [];
    loaded = 0;
    requested = 0;
    return Response.json(used);
  }
}
