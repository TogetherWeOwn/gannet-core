// Test only. The built Worker, but the account object answers some calls late or not for 25 s, and every other call
// at once. The end of a request's key says which: `!lost-2`, `!mute-2` and `!slow-1` hold renewals;
// `!(settle|abandon|both)-(lost|mute|slow)-N` holds `/settle`, `/abandon` or both from the Nth call on.
import { Account as Built } from '../build/index.js';

export * from '../build/index.js';
export { default } from '../build/index.js';
const SILENCE = 25_000;
const calls = new Map();

export const Account = new Proxy(Built, {
  construct(target, args, newTarget) {
    const object = Reflect.construct(target, args, newTarget);
    const { fetch } = object;
    object.fetch = async (request) => {
      const op = new URL(request.url).pathname.slice(1);
      if (!['renew', 'settle', 'abandon'].includes(op)) return fetch.call(object, request);
      const body = await request.text();
      const { request: key } = JSON.parse(body);
      const [, targetOp = 'renew', how, from] = /!(?:(settle|abandon|both)-)?(lost|mute|slow)-(\d+)$/.exec(key) ?? [];
      const matches = targetOp === 'both' ? (op === 'settle' || op === 'abandon') : op === targetOp;
      if (!how || !matches) return fetch.call(object, new Request(request, { body }));
      const seen = `${key}:${op}`;
      const n = (calls.get(seen) ?? 0) + 1;
      calls.set(seen, n);
      const held = n >= Number(from);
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
