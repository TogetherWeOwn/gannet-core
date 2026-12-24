// Test only. The built Worker, but the account object answers some renewals late or not for 25 s, and every other call
// at once. The end of a request's key says which: `!lost-2` holds each renewal from the second on and never stores it,
// `!mute-2` stores it first, and `!slow-1` stores it and answers after 1.5 s.
import { Account as Built } from '../build/index.js';

export * from '../build/index.js';
export { default } from '../build/index.js';
const SILENCE = 25_000;
const renewals = new Map();

export const Account = new Proxy(Built, {
  construct(target, args, newTarget) {
    const object = Reflect.construct(target, args, newTarget);
    const { fetch } = object;
    object.fetch = async (request) => {
      if (new URL(request.url).pathname !== '/renew') return fetch.call(object, request);
      const body = await request.text();
      const { request: key } = JSON.parse(body);
      const n = (renewals.get(key) ?? 0) + 1;
      renewals.set(key, n);
      const [, how, from] = /!(lost|mute|slow)-(\d+)$/.exec(key) ?? [];
      const held = how && n >= Number(from);
      if (held && how === 'lost') {
        await scheduler.wait(SILENCE);
        return new Response('silent', { status: 500 });
      }
      const answer = await fetch.call(object, new Request(request, { body }));
      if (held) await scheduler.wait(how === 'slow' ? 1_500 : SILENCE);
      return answer;
    };
    return object;
  },
});
