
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

const TYPES = {
  object: (v) => typeof v === 'object' && v !== null && !Array.isArray(v),
  array: Array.isArray,
  string: (v) => typeof v === 'string',
  // Every wire integer fits a double exactly. JSON.parse has already rounded anything larger.
  integer: Number.isSafeInteger,
  boolean: (v) => typeof v === 'boolean',
};

const show = (value) => JSON.stringify(value);

function check(schema, value, path) {
  if (schema.$ref !== undefined) {
    check(SCHEMAS[schema.$ref.slice(REF.length)], value, path);
    return;
  }
  if (schema.type !== undefined && !TYPES[schema.type](value)) {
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
      if (Object.hasOwn(value, key)) check(property, value[key], `${path}.${key}`);
    }
  }
  if (Array.isArray(value) && schema.items !== undefined) {
    value.forEach((item, i) => check(schema.items, item, `${path}[${i}]`));
  }
  if (schema.oneOf !== undefined) oneOf(schema.oneOf, value, path);
}

// Branches here are tagged by a `const` property. Pick the branch whose tag matches and report
// its own error, or report the tag itself when none matches.
function oneOf(branches, value, path) {
  const tags = (branch) => Object.entries(branch.properties ?? {}).filter(([, s]) => 'const' in s);
  const matching = branches.filter((branch) => tags(branch).every(([key, s]) => value?.[key] === s.const));
  if (matching.length === 1) {
    check(matching[0], value, path);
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

function decode(text, schema) {
  if (typeof text !== 'string') throw new TypeError('decoders take the response text');
  let value;
  try {
    value = JSON.parse(text);
  } catch (cause) {
    throw new ContractError('$', 'a complete JSON document', { cause });
  }
  check(schema, value, '$');
  return value;
}

export const parseReceipt = (text) => decode(text, ref('Receipt'));
export const parseReceipts = (text) => decode(text, ref('Receipts'));
export const parseCatalog = (text) => decode(text, ref('Catalog'));
export const parseQuote = (text) => decode(text, ref('Quote'));
export const parseError = (text) => decode(text, ref('ErrorBody'));

export function createClient({ baseUrl, fetch = globalThis.fetch }) {
  const base = String(baseUrl).replace(/\/+$/, '');
  // `answers` checks that a decoded body is the answer to this request. The decoders cannot: they
  // read any valid document of their shape, whoever asked for it.
  async function get(path, schema, answers) {
    const response = await fetch(base + path, { headers: { accept: 'application/json' } });
    const text = await response.text();
    try {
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
      // A URL resolves "." and ".." away, escaped or not, so no path can name these requests.
      expect(request !== '.' && request !== '..', 'request', 'a request key other than "." or ".."');
      return get(`/v1/receipts/${encodeURIComponent(request)}`, ref('Receipts'), (receipts) => {
        expect(receipts.length > 0, '$', 'at least one receipt: a request without any is a 404');
        receipts.forEach((receipt, i) => {
          expect(receipt.request === request, `$[${i}].request`, `${show(request)}, the request asked for`);
          const before = receipts[i - 1]?.sequence ?? -1;
          expect(receipt.sequence > before, `$[${i}].sequence`, `more than ${before}: receipts come in sequence order`);
        });
      });
    },
  };
}
