import Gateway, { Account as Built } from '../build/index.js';

export * from '../build/index.js';

const MAX_HOLD_MS = 25_000;
const held = new Set();
const intercepted = new Set();
const released = new Set();
const results = new Map();

export default class extends Gateway {
  async fetch(request) {
    const { pathname } = new URL(request.url);
    if (pathname === '/late-settle') return Response.json({ held: [...held], results: Object.fromEntries(results) });
    if (pathname === '/late-settle/release') {
      const { id } = await request.json();
      released.add(id);
      return Response.json({ released: true });
    }
    return super.fetch(request);
  }
}

export const Account = new Proxy(Built, {
  construct(target, args, newTarget) {
    const [state] = args;
    const { storage } = state;
    const object = Reflect.construct(target, args, newTarget);
    const { fetch } = object;
    object.fetch = async (request) => {
      if (new URL(request.url).pathname !== '/settle') return fetch.call(object, request);
      const body = await request.text();
      const { request: key } = JSON.parse(body);
      const account = request.headers.get('x-gannet-account');
      const id = `${account}/${key}`;
      const headers = [...request.headers];
      const { url, method } = request;
      const forward = () => fetch.call(object, new Request(url, { method, headers, body }));
      if (!key.endsWith('!late-settle') || intercepted.has(id)) return forward();
      intercepted.add(id);
      held.add(id);
      const work = (async () => {
        for (const end = Date.now() + MAX_HOLD_MS; !released.has(id) && Date.now() < end;) await scheduler.wait(10);
        const before = storage.sql.exec('SELECT state, lease_expires_ms AS ends FROM request WHERE request = ?', key).toArray()[0];
        const ran_at = Date.now();
        const answer = await forward();
        const text = await answer.text();
        const finished_at = Date.now();
        let json = null;
        try { json = JSON.parse(text); } catch {}
        results.set(id, {
          status: answer.status,
          text,
          json,
          before_state: before?.state ?? null,
          before_lease_expires_ms: before?.ends == null ? null : Number(before.ends),
          ran_at,
          finished_at,
        });
        return new Response(text, { status: answer.status, headers: answer.headers });
      })();
      state.waitUntil(work.catch(() => {}));
      return work;
    };
    return object;
  },
});
