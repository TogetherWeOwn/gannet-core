// `cargo test` runs this with the path of a generated `@gannet/contract` module and the path of a
// JSON list of `{ decoder, text or hex, call }`. For each it prints `decoded`, the decoder's verdict, and,
// when `call` names the client method whose response the text is, `fetched`, the fetch client's:
// `null` when accepted, otherwise the ContractError path (and the HTTP status for `fetched`). A verdict
// also lists, as `leaked`, any string or integer of the body that a ContractError repeats, unless the
// contract itself or the call holds that text.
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

const CONTRACT = JSON.stringify(contract.openapi);

const digits = (text) => new RegExp(`(?<![0-9])${text}(?![0-9])`);

// The strings of a body, member names included, and its integers of two digits or more, that only
// the body could have put in an error: the contract and the call hold none of them.
function identifiers(bytes, call) {
  const found = [];
  const body = new TextDecoder().decode(bytes);
  for (const [token] of body.matchAll(/"(?:[^"\\]|\\.)*"/g)) {
    let text;
    try {
      text = JSON.parse(token);
    } catch {
      continue;
    }
    const passed = (call ?? []).some((arg) => String(arg).includes(text));
    if (text.length >= 3 && !CONTRACT.includes(text) && !passed) found.push([text, (m) => m.includes(text)]);
  }
  for (const [token] of body.replace(/"(?:[^"\\]|\\.)*"/g, '""').matchAll(/(?<![0-9.eE+-])[0-9]{2,}(?![0-9.eE])/g)) {
    if (!digits(token).test(CONTRACT)) found.push([token, (m) => digits(token).test(m)]);
  }
  return found;
}

let ids = [];
let leaked = new Set();
function rejection(error) {
  if (!(error instanceof ContractError)) throw error;
  for (const [id, shows] of ids) if (shows(error.message)) leaked.add(id);
  return error.status === undefined ? error.path : `${error.path} ${error.status}`;
}

// As the fetch client reads a body: bytes that are not UTF-8 fail at `$`, and a byte order mark stays.
const UTF8 = new TextDecoder('utf-8', { fatal: true, ignoreBOM: true });

const verdicts = [];
for (const { decoder, text, hex, call } of JSON.parse(readFileSync(process.argv[3], 'utf8'))) {
  const bytes = hex === undefined ? new TextEncoder().encode(text) : Buffer.from(hex, 'hex');
  const verdict = {};
  ids = identifiers(bytes, call);
  leaked = new Set();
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
    const fetch = async () => new Response(bytes, { status });
    const [method, ...args] = call;
    try {
      await createClient({ baseUrl: 'https://api.example.test', fetch })[method](...args);
      verdict.fetched = null;
    } catch (error) {
      verdict.fetched = error instanceof ApiError ? null : rejection(error);
    }
  }
  if (leaked.size > 0) verdict.leaked = [...leaked];
  verdicts.push(verdict);
}
process.stdout.write(JSON.stringify(verdicts));
