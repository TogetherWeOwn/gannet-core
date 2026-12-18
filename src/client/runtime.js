
// Runtime: decoders and a fetch client that check every response against `openapi`.

const SCHEMAS = openapi.components.schemas;
const REF = '#/components/schemas/';
const ref = (name) => ({ $ref: REF + name });

export class ContractError extends Error {
  constructor(path, expected, options) {
    super(`${path}: expected ${expected}`, options);
    this.name = 'ContractError';
    this.path = path;
    this.expected = expected;
  }
}

export class ApiError extends Error {
  constructor(status, body) {
    super(`HTTP ${status} ${body.code}: ${body.message}`);
    this.name = 'ApiError';
    this.status = status;
    this.code = body.code;
    this.body = body;
  }
}

// An integer as serde reads one: digits, an optional minus and no leading zero, fraction or
// exponent. serde reads `-0`, `5.0` and `5e0` as floats and refuses them where an integer belongs.
const INTEGER = /^(?:0|-?[1-9][0-9]*)$/;

const TYPES = {
  object: (v) => typeof v === 'object' && v !== null && !Array.isArray(v),
  array: Array.isArray,
  string: (v) => typeof v === 'string',
  // `token` is the number as written, when it came off the wire. A double holds every safe integer
  // exactly, and `5.0000000000000001` only reads as 5 because it was rounded.
  integer: (v, token) => Number.isSafeInteger(v) && (token === undefined || INTEGER.test(token)),
  boolean: (v) => typeof v === 'boolean',
};

const show = (value) => JSON.stringify(value);

// `tokens` has the shape of `value` and holds the source text of each number in it: a Map for an
// object, an array for an array, a string for a number.
function check(schema, value, path, tokens) {
  if (schema.$ref !== undefined) {
    check(SCHEMAS[schema.$ref.slice(REF.length)], value, path, tokens);
    return;
  }
  if (schema.type !== undefined && !TYPES[schema.type](value, tokens)) {
    throw new ContractError(path, schema.type === 'integer' ? 'an integer within ±(2^53 - 1)' : `a ${schema.type}`);
  }
  if ('const' in schema && value !== schema.const) throw new ContractError(path, show(schema.const));
  if (schema.enum !== undefined && !schema.enum.includes(value)) {
    throw new ContractError(path, `one of ${schema.enum.map(show).join(', ')}`);
  }
  if (typeof value === 'string' && schema.pattern !== undefined && !new RegExp(schema.pattern, 'u').test(value)) {
    throw new ContractError(path, `a string matching ${schema.pattern}`);
  }
  if (typeof value === 'number') {
    if (schema.minimum !== undefined && value < schema.minimum) throw new ContractError(path, `at least ${schema.minimum}`);
    if (schema.maximum !== undefined && value > schema.maximum) throw new ContractError(path, `at most ${schema.maximum}`);
  }
  if (TYPES.object(value)) {
    for (const key of schema.required ?? []) {
      if (!Object.hasOwn(value, key)) throw new ContractError(`${path}.${key}`, 'a value');
    }
    for (const [key, property] of Object.entries(schema.properties ?? {})) {
      if (Object.hasOwn(value, key)) check(property, value[key], `${path}.${key}`, tokens?.get(key));
    }
  }
  if (Array.isArray(value) && schema.items !== undefined) {
    value.forEach((item, i) => check(schema.items, item, `${path}[${i}]`, tokens?.[i]));
  }
  if (schema.oneOf !== undefined) oneOf(schema.oneOf, value, path, tokens);
}

// Branches here are tagged by a `const` property. Pick the branch whose tag matches and report
// its own error, or report the tag itself when none matches.
function oneOf(branches, value, path, tokens) {
  const tags = (branch) => Object.entries(branch.properties ?? {}).filter(([, s]) => 'const' in s);
  const matching = branches.filter((branch) => tags(branch).every(([key, s]) => value?.[key] === s.const));
  if (matching.length === 1) {
    check(matching[0], value, path, tokens);
    return;
  }
  const keys = new Set(branches.flatMap((branch) => tags(branch).map(([key]) => key)));
  if (matching.length === 0 && keys.size === 1) {
    const [key] = keys;
    const allowed = branches.flatMap((branch) => tags(branch).map(([, s]) => show(s.const)));
    throw new ContractError(`${path}.${key}`, `one of ${allowed.join(', ')}`);
  }
  throw new ContractError(path, `exactly one of ${branches.length} shapes`);
}

// serde_json reads at most 127 nested arrays and objects into a value.
const DEPTH = 127;
const NUMBER = /-?(?:0|[1-9][0-9]*)(?:\.[0-9]+)?(?:[eE][+-]?[0-9]+)?/y;
const LITERALS = { t: ['true', true], f: ['false', false], n: ['null', null] };
const ESCAPES = { '"': '"', '\\': '\\', '/': '/', b: '\b', f: '\f', n: '\n', r: '\r', t: '\t' };
// The member names the contract defines. Any other name came from the reply, so a path shows it as
// `*` and an error never repeats it.
const NAMES = new Set(
  (function names(schema) {
    if (typeof schema !== 'object' || schema === null) return [];
    const own = TYPES.object(schema.properties) ? Object.keys(schema.properties) : [];
    return [...own, ...Object.values(schema).flatMap(names)];
  })(SCHEMAS),
);
const member = (path, key) => (NAMES.has(key) ? `${path}.${key}` : `${path}.*`);

// The value JSON.parse returns, and the `tokens` that `check` needs. It also refuses what JSON.parse
// lets through and serde does not: a member named twice in one object, text that is not well-formed
// Unicode, such as an escaped lone surrogate, and a number past the range of a double.
function parse(text) {
  let at = 0;
  const syntax = () => new ContractError('$', 'a complete JSON document');
  const space = () => {
    while (' \t\n\r'.includes(text[at] || '!')) at++;
  };
  function string(path) {
    let out = '';
    let start = ++at;
    for (;;) {
      const c = text.charCodeAt(at);
      if (!(c >= 0x20)) throw syntax();
      if (c === 0x22) break;
      if (c !== 0x5c) {
        at++;
        continue;
      }
      out += text.slice(start, at);
      const escape = text[at + 1];
      if (escape === 'u' && /^[0-9a-fA-F]{4}$/.test(text.slice(at + 2, at + 6))) {
        out += String.fromCharCode(parseInt(text.slice(at + 2, at + 6), 16));
        at += 6;
      } else if (Object.hasOwn(ESCAPES, escape ?? '')) {
        out += ESCAPES[escape];
        at += 2;
      } else {
        throw syntax();
      }
      start = at;
    }
    out += text.slice(start, at++);
    if (!out.isWellFormed()) throw new ContractError(path, 'well-formed Unicode text');
    return out;
  }
  function value(path, depth) {
    space();
    const c = text[at];
    if (c === '{' || c === '[') {
      if (depth === DEPTH) throw new ContractError(path, `at most ${DEPTH} nested arrays and objects`);
      return c === '{' ? object(path, depth + 1) : array(path, depth + 1);
    }
    if (c === '"') return [string(path), undefined];
    NUMBER.lastIndex = at;
    const token = NUMBER.exec(text)?.[0];
    if (token !== undefined) {
      at += token.length;
      const number = Number(token);
      if (!Number.isFinite(number)) throw new ContractError(path, 'a number within the range of a double');
      return [number, token];
    }
    const [word, literal] = Object.hasOwn(LITERALS, c ?? '') ? LITERALS[c] : [];
    if (word === undefined || !text.startsWith(word, at)) throw syntax();
    at += word.length;
    return [literal, undefined];
  }
  function object(path, depth) {
    const entries = [];
    const tokens = new Map();
    at++;
    space();
    if (text[at] === '}') {
      at++;
      return [{}, tokens];
    }
    for (;;) {
      space();
      if (text[at] !== '"') throw syntax();
      const key = string(path);
      const where = member(path, key);
      if (tokens.has(key)) throw new ContractError(where, 'the only member of this name');
      space();
      if (text[at++] !== ':') throw syntax();
      const [item, token] = value(where, depth);
      entries.push([key, item]);
      tokens.set(key, token);
      space();
      const next = text[at++];
      if (next === '}') return [Object.fromEntries(entries), tokens];
      if (next !== ',') throw syntax();
    }
  }
  function array(path, depth) {
    const items = [];
    const tokens = [];
    at++;
    space();
    if (text[at] === ']') {
      at++;
      return [items, tokens];
    }
    for (;;) {
      const [item, token] = value(`${path}[${items.length}]`, depth);
      items.push(item);
      tokens.push(token);
      space();
      const next = text[at++];
      if (next === ']') return [items, tokens];
      if (next !== ',') throw syntax();
    }
  }
  const result = value('$', 0);
  space();
  if (at !== text.length) throw syntax();
  return result;
}

function decode(text, schema) {
  if (typeof text !== 'string') throw new TypeError('decoders take the response text');
  const [value, tokens] = parse(text);
  check(schema, value, '$', tokens);
  return value;
}

export const parseReceipt = (text) => decode(text, ref('Receipt'));
export const parseReceipts = (text) => decode(text, ref('Receipts'));
export const parseCatalog = (text) => decode(text, ref('Catalog'));
export const parseQuote = (text) => decode(text, ref('Quote'));
export const parseError = (text) => decode(text, ref('ErrorBody'));

// The statuses a ledger can record next in one request's history, after the status of the receipt
// before (`undefined` for the first). A history opens with its hold or denial, and a denial ends it.
// A hold goes pending at most once, then settles or releases once, and only a settle takes
// corrections. A history read while the request is still open stops early, which is not an error.
const NEXT = new Map([
  [undefined, ['held', 'denied']],
  ['held', ['pending', 'settled', 'released']],
  ['pending', ['settled', 'released']],
  ['settled', ['corrected']],
  ['corrected', ['corrected']],
  ['released', []],
  ['denied', []],
]);

// `fatal` refuses bytes that are not UTF-8 instead of replacing them, and `ignoreBOM` keeps a byte
// order mark in the text, where the parser refuses it.
const UTF8 = new TextDecoder('utf-8', { fatal: true, ignoreBOM: true });

export function createClient({ baseUrl, fetch = globalThis.fetch }) {
  const base = String(baseUrl).replace(/\/+$/, '');
  // `answers` checks that a decoded body is the answer to this request. The decoders cannot: they
  // read any valid document of their shape, whoever asked for it.
  async function get(path, schema, answers) {
    const response = await fetch(base + path, { headers: { accept: 'application/json' } });
    // No fallback to `text()`: it has already replaced invalid UTF-8 and dropped a byte order mark.
    if (typeof response?.arrayBuffer !== 'function') {
      throw new TypeError('fetch must resolve to a Response, or an object with ok, status and arrayBuffer(): the client reads the body as bytes and never calls text()');
    }
    const bytes = await response.arrayBuffer();
    try {
      let text;
      try {
        text = UTF8.decode(bytes);
      } catch (cause) {
        throw new ContractError('$', 'UTF-8 text', { cause });
      }
      if (!response.ok) throw new ApiError(response.status, decode(text, ref('ErrorBody')));
      const value = decode(text, schema);
      answers?.(value);
      return value;
    } catch (error) {
      if (error instanceof ContractError) error.status = response.status;
      throw error;
    }
  }
  const expect = (holds, path, expected) => {
    if (!holds) throw new ContractError(path, expected);
  };
  return {
    async getCatalog() {
      return get('/v1/catalog', ref('Catalog'));
    },
    async getQuote(tier, seats) {
      check(ref('TierId'), tier, 'tier');
      check(ref('Seats'), seats, 'seats');
      return get(`/v1/plans/${tier}/quote?seats=${seats}`, ref('Quote'), (quote) => {
        expect(quote.tier === tier, '$.tier', `${show(tier)}, the tier asked for`);
        expect(quote.seats === seats, '$.seats', `${seats}, the seats asked for`);
      });
    },
    async listReceipts(request) {
      check(ref('RequestKey'), request, 'request');
      // A URL drops the path segments "." and "..", so those two keys go in the query.
      const path = request === '.' || request === '..' ? `?request=${request}` : `/${encodeURIComponent(request)}`;
      return get(`/v1/receipts${path}`, ref('Receipts'), (receipts) => {
        expect(receipts.length > 0, '$', 'at least one receipt: a request without any is a 404');
        // An expectation names the caller's request or a position in the reply, never a value the
        // reply holds, such as another account or event.
        const events = new Set();
        let settle;
        receipts.forEach((receipt, i) => {
          const at = `$[${i}]`;
          const prior = receipts[i - 1];
          expect(receipt.request === request, `${at}.request`, `${show(request)}, the request asked for`);
          if (prior === undefined) {
            expect(receipt.event === request, `${at}.event`, `${show(request)}: a history opens with the hold or denial whose event is its request`);
          } else {
            expect(receipt.sequence > prior.sequence, `${at}.sequence`, `more than $[${i - 1}].sequence: receipts come in sequence order`);
            expect(receipt.account === receipts[0].account, `${at}.account`, 'the account of $[0]: one history has one account');
            expect(!events.has(receipt.event), `${at}.event`, 'an event not already in this history');
          }
          events.add(receipt.event);
          const next = NEXT.get(prior?.status);
          const when = prior ? `after ${show(prior.status)}` : 'first';
          expect(next.includes(receipt.status), `${at}.status`, `${next.map(show).join(' or ') || 'no receipt'} ${when}`);
          if (receipt.status === 'settled') settle = i;
          if (receipt.status === 'corrected') {
            const settled = receipts[settle];
            expect(receipt.corrects.event === settled.event, `${at}.corrects.event`, `the event of the settle at $[${settle}]`);
            expect(receipt.corrects.sequence === settled.sequence, `${at}.corrects.sequence`, `the sequence of the settle at $[${settle}]`);
          }
        });
      });
    },
  };
}
