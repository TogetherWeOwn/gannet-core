// Test only. The built Worker, but a request whose key ends in `!N` waits in the account object once its attempt N is
// stored. It goes on when the runtime has told the Worker that the client is gone, or after 1.5 s, which is within the
// lease. `/held` lists the requests that came that far.
import Gateway, { Account as Built } from '../build/index.js';

export * from '../build/index.js';
const held = [];
const gone = new Set();

export default class extends Gateway {
  async fetch(request) {
    const { pathname } = new URL(request.url);
    if (pathname === '/held') return Response.json(held);
    if (pathname === '/v1/chat') {
      const chat = request.clone().json();
      request.signal.addEventListener('abort', async () => gone.add((await chat).request));
    }
    return super.fetch(request);
  }
}

export const Account = new Proxy(Built, {
  construct(target, args, newTarget) {
    const object = Reflect.construct(target, args, newTarget);
    const { fetch } = object;
    object.fetch = async (request) => {
      if (new URL(request.url).pathname !== '/attempt') return fetch.call(object, request);
      const body = await request.text();
      const { request: key, n } = JSON.parse(body);
      const answer = await fetch.call(object, new Request(request, { body }));
      if (!key.endsWith(`!${n}`)) return answer;
      held.push(key);
      for (const end = Date.now() + 1_500; !gone.has(key) && Date.now() < end;) await scheduler.wait(5);
      return answer;
    };
    return object;
  },
});
