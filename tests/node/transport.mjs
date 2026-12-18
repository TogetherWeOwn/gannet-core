// `cargo test --test transport` runs this with the path of a `@gannet/contract` module and the path
// of a JSON object `{ calls, raw }`. Each call `{ base, request }` runs `listReceipts` with Node's own
// `fetch` and prints the receipts it resolved to or the error it rejected with. Each raw `{ base,
// target }` is a plain `fetch` of `base + target`, printed as its status.
import { readFileSync } from 'node:fs';
import { pathToFileURL } from 'node:url';

const { createClient } = await import(pathToFileURL(process.argv[2]).href);
const { calls, raw } = JSON.parse(readFileSync(process.argv[3], 'utf8'));

const results = { calls: [], raw: [] };
for (const { base, request } of calls) {
  try {
    results.calls.push({ receipts: await createClient({ baseUrl: base }).listReceipts(request) });
  } catch (error) {
    const { name, status = null, code = null, path = null } = error;
    results.calls.push({ error: { name, status, code, path } });
  }
}
for (const { base, target } of raw) {
  results.raw.push((await fetch(base + target)).status);
}
process.stdout.write(JSON.stringify(results));
