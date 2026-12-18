// `cargo test` runs this with the path of a generated `@gannet/contract` module and the path of a
// JSON list of `{ decoder, text }`. For each it prints `decoded`, the decoder's verdict, and, when an
// endpoint returns that shape, `fetched`, the fetch client's: `null` when accepted, otherwise the
// ContractError path (and the HTTP status for `fetched`).
import { readFileSync } from 'node:fs';
import { pathToFileURL } from 'node:url';

const contract = await import(pathToFileURL(process.argv[2]).href);
const { ApiError, ContractError, createClient } = contract;

const decoders = {
  receipt: contract.parseReceipt,
  receipts: contract.parseReceipts,
  catalog: contract.parseCatalog,
  quote: contract.parseQuote,
  error: contract.parseError,
};
const endpoints = {
  receipts: [200, (client) => client.listReceipts('req-probe')],
  catalog: [200, (client) => client.getCatalog()],
  quote: [200, (client) => client.getQuote('usd20', 1)],
  error: [404, (client) => client.listReceipts('req-probe')],
};

function rejection(error) {
  if (error instanceof ContractError) return error.status === undefined ? error.path : `${error.path} ${error.status}`;
  throw error;
}

const verdicts = [];
for (const { decoder, text } of JSON.parse(readFileSync(process.argv[3], 'utf8'))) {
  const verdict = {};
  try {
    decoders[decoder](text);
    verdict.decoded = null;
  } catch (error) {
    verdict.decoded = rejection(error);
  }
  if (decoder in endpoints) {
    const [status, call] = endpoints[decoder];
    const fetch = async () => ({ ok: status < 300, status, text: async () => text });
    try {
      await call(createClient({ baseUrl: 'https://api.example.test', fetch }));
      verdict.fetched = null;
    } catch (error) {
      verdict.fetched = error instanceof ApiError ? null : rejection(error);
    }
  }
  verdicts.push(verdict);
}
process.stdout.write(JSON.stringify(verdicts));
