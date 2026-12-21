// Test only. The built Worker with a meter on SQLite. `/meter` returns what was used since it was last asked:
// `read` is the rows that SQLite read, and `loaded` the rows that it handed to the Worker.
import Gateway, { Account as Built } from '../build/index.js';

export { Capacity } from '../build/index.js';

let cursors = [], loaded = 0;
const patched = new WeakSet();

function meter(object, patch) {
  const proto = Object.getPrototypeOf(object);
  if (patched.has(proto)) return;
  patched.add(proto);
  Object.assign(proto, patch(proto));
}

export const Account = new Proxy(Built, {
  construct(target, args, newTarget) {
    meter(args[0].storage.sql, ({ exec }) => ({
      exec(...query) {
        const cursor = exec.apply(this, query);
        meter(cursor, ({ toArray, one, next }) => ({
          toArray() { const rows = toArray.call(this); loaded += rows.length; return rows; },
          one() { loaded += 1; return one.call(this); },
          next() { const row = next.call(this); loaded += row.done ? 0 : 1; return row; },
        }));
        cursors.push(cursor);
        return cursor;
      },
    }));
    return Reflect.construct(target, args, newTarget);
  },
});

export default class extends Gateway {
  async fetch(request) {
    if (new URL(request.url).pathname !== '/meter') return super.fetch(request);
    const used = { read: cursors.reduce((sum, cursor) => sum + cursor.rowsRead, 0), loaded };
    cursors = [];
    loaded = 0;
    return Response.json(used);
  }
}
