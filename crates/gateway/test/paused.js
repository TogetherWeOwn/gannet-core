// Test only. The built Worker. Before an account object stores the first attempt of a request, it asks PAUSE and waits for
// the answer. By then the request has its hold, and no supplier has heard of it.
import Gateway, { Account as Built } from '../build/index.js';

export * from '../build/index.js';
export default Gateway;

export const Account = new Proxy(Built, {
  construct(target, args, newTarget) {
    const object = Reflect.construct(target, args, newTarget);
    const { fetch: answer } = object;
    object.fetch = async (request) => {
      if (new URL(request.url).pathname !== '/attempt') return answer.call(object, request);
      const body = await request.text();
      const input = JSON.parse(body);
      if (input.n === 1) await fetch(`${args[1].PAUSE}/${encodeURIComponent(input.request)}`);
      return answer.call(object, new Request(request, { body }));
    };
    return object;
  },
});
