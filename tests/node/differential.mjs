// `cargo test` runs this with the path of a generated `@gannet/contract` module and the path of a
// JSON list of `{ decoder, text, call }`. For each it prints `decoded`, the decoder's verdict, and,
// when `call` names the client method whose response the text is, `fetched`, the fetch client's:
// `null` when accepted, otherwise the ContractError path (and the HTTP status for `fetched`).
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

function rejection(error) {
  if (error instanceof ContractError) return error.status === undefined ? error.path : `${error.path} ${error.status}`;
  throw error;
}

const verdicts = [];
for (const { decoder, text, call } of JSON.parse(readFileSync(process.argv[3], 'utf8'))) {
  const verdict = {};
  try {
    decoders[decoder](text);
    verdict.decoded = null;
  } catch (error) {
    verdict.decoded = rejection(error);
  }
  if (call !== null) {
    const status = decoder === 'error' ? 404 : 200;
    const fetch = async () => ({ ok: status < 300, status, text: async () => text });
    const [method, ...args] = call;
    try {
      await createClient({ baseUrl: 'https://api.example.test', fetch })[method](...args);
      verdict.fetched = null;
    } catch (error) {
      verdict.fetched = error instanceof ApiError ? null : rejection(error);
    }
  }
  verdicts.push(verdict);
}
process.stdout.write(JSON.stringify(verdicts));
