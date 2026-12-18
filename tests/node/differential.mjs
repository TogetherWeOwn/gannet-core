// `cargo test` runs this with the path of a generated `@gannet/contract` module and the path of a
// JSON list of `{ decoder, text or hex, call }`. For each it prints `decoded`, the decoder's verdict, and,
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

// As the fetch client reads a body: bytes that are not UTF-8 fail at `$`, and a byte order mark stays.
const UTF8 = new TextDecoder('utf-8', { fatal: true, ignoreBOM: true });

const verdicts = [];
for (const { decoder, text, hex, call } of JSON.parse(readFileSync(process.argv[3], 'utf8'))) {
  const bytes = hex === undefined ? new TextEncoder().encode(text) : Buffer.from(hex, 'hex');
  const verdict = {};
  try {
    let decoded;
    try {
      decoded = UTF8.decode(bytes);
    } catch {
      throw new ContractError('$', 'UTF-8 text');
    }
    decoders[decoder](decoded);
    verdict.decoded = null;
  } catch (error) {
    verdict.decoded = rejection(error);
  }
  if (call !== null) {
    const status = decoder === 'error' ? 404 : 200;
    const fetch = async () => ({ ok: status < 300, status, arrayBuffer: async () => new Uint8Array(bytes).buffer });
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
