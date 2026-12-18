import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { test } from 'node:test';

import {
  ApiError,
  ContractError,
  createClient,
  fixtures,
  openapi,
  parseCatalog,
  parseError,
  parseQuote,
  parseReceipt,
  parseReceipts,
  version,
} from '@gannet/contract';

const current = fixtures['1.1.2-rc.4'];
const previous = fixtures['1.0.0'];
const cases = JSON.parse(current['cases.json']);
const decoders = {
  receipt: parseReceipt,
  receipts: parseReceipts,
  catalog: parseCatalog,
  quote: parseQuote,
  error: parseError,
};
const decoderOf = new Map(cases.map((c) => [c.file, decoders[c.decoder]]));
const sha256 = (text) => createHash('sha256').update(text, 'utf8').digest('hex');
const RECEIPTS = ['held', 'settled', 'settled-split', 'released', 'denied', 'pending', 'corrected'];

test('the package is version 1.1.2-rc.4 and the previous contract is 1.0.0', () => {
  assert.equal(version, '1.1.2-rc.4');
  assert.equal(openapi.info.version, '1.1.2-rc.4');
  assert.deepEqual(Object.keys(fixtures), ['1.1.2-rc.4', '1.0.0']);
});

for (const [name, files] of [['1.1.2-rc.4', current], ['1.0.0', previous]]) {
  test(`${name}: every embedded file matches its SHA256SUMS`, () => {
    const sums = files.SHA256SUMS.trim().split('\n').map((line) => line.split('  '));
    assert.deepEqual(sums.map(([, path]) => path), Object.keys(files).filter((p) => p !== 'SHA256SUMS'));
    for (const [sum, path] of sums) assert.equal(sha256(files[path]), sum, path);
  });

  test(`${name}: successful, denied, pending and corrected receipts and the catalog decode exactly`, () => {
    const instances = Object.keys(files).filter((path) => decoderOf.has(path) && !path.startsWith('damaged/'));
    for (const r of RECEIPTS) assert.ok(instances.includes(`fixtures/${r}.json`), r);
    assert.ok(instances.includes('catalog.json'));
    for (const path of instances) {
      const decoded = decoderOf.get(path)(files[path]);
      assert.deepEqual(decoded, JSON.parse(files[path]), path);
    }
    assert.equal(parseReceipt(files['fixtures/denied.json']).status, 'denied');
    assert.equal(parseReceipt(files['fixtures/corrected.json']).corrects.event, 'evt-corrected-settle');
  });
}

test('the 1.0.0 files are the frozen bytes', () => {
  assert.equal(sha256(previous.SHA256SUMS), '9a1718fb7742c62edd00c2759f689a739a36a9c93bb1849e448467cdd1f9431c');
  assert.equal(parseCatalog(previous['catalog.json']).plans, undefined);
});

test('quotes, receipt lists and error bodies decode', () => {
  const quotes = cases.filter((c) => c.decoder === 'quote' && c.error_path === null);
  assert.deepEqual(quotes.map((c) => c.file).sort(), [
    'quotes/usd1000x1.json', 'quotes/usd100x1.json', 'quotes/usd100x6.json', 'quotes/usd2000x1.json',
    'quotes/usd2000x3.json', 'quotes/usd20x1.json', 'quotes/usd20x20.json', 'quotes/usd20x5.json',
    'quotes/usd250x1.json', 'quotes/usd500x1.json',
  ]);
  const five = parseQuote(current['quotes/usd20x5.json']);
  assert.deepEqual(five.limits, {
    calls_per_minute: 9, tokens_per_minute: 900000, streams: 3, computers: 1, saved_slots: 0,
    starts: { per_minute: 1, per_hour: 5, per_day: 14 },
  });
  assert.equal(five.price, '100.000000000000');
  const list = parseReceipts(current['receipts/req-settled.json']);
  assert.deepEqual(list.map((r) => r.status), ['held', 'settled']);
  assert.equal(parseError(current['errors/unknown-request.json']).code, 'unknown_request');
});

test('damaged responses are rejected with the JSONPath of the damage', () => {
  const damaged = cases.filter((c) => c.error_path !== null);
  assert.deepEqual(damaged.map((c) => c.file.slice('damaged/'.length, -'.json'.length)).sort(), [
    'amount-over-max', 'amount-over-max-leading-zeros', 'catalog-amount-over-max', 'catalog-money-as-number',
    'error-missing-code', 'fractional-quantity', 'malformed-json', 'missing-field', 'money-11-decimals',
    'money-as-number', 'quote-amount-oversized', 'quote-unknown-tier', 'quote-unsafe-tokens',
    'receipts-amount-over-max', 'receipts-unsafe-sequence', 'truncated', 'unknown-status',
    'unsafe-corrects-sequence', 'unsafe-quantity', 'unsafe-recorded-at', 'unsafe-sequence', 'wrong-contract',
  ]);
  for (const c of damaged) {
    assert.throws(
      () => decoders[c.decoder](current[c.file]),
      (error) => error instanceof ContractError && error.path === c.error_path,
      `${c.file} should fail at ${c.error_path}`,
    );
  }
});

test('JSON.parse already lost the unsafe sequence; the decoder refuses what is left', () => {
  const text = current['damaged/unsafe-sequence.json'];
  assert.match(text, /"sequence": 9007199254740993,/);
  assert.equal(JSON.parse(text).sequence, 9007199254740992);
  assert.throws(() => parseReceipt(text), { name: 'ContractError', path: '$.sequence' });
});

test('9007.199254740995 round-trips unchanged', () => {
  const text = current['fixtures/held.json'].replace('"monthly": "0.990000000000"', '"monthly": "9007.199254740995"');
  assert.notEqual(text, current['fixtures/held.json']);
  const receipt = parseReceipt(text);
  assert.equal(receipt.balance.monthly, '9007.199254740995');
  assert.equal(JSON.stringify(receipt).includes('"9007.199254740995"'), true);
  // As a count of picodollars the same value no longer fits a double.
  assert.equal(Number('9007199254740995'), 9007199254740996);
});

const MAX = '9223372.036854775807';
const WITHIN = [MAX, '0009223372.036854775807', '000.000000000000', '0.000000000001'];
const OVER = ['9223372.036854775808', '0009223372.036854775808', '9999999999999999999999.000000000000'];
const AMOUNTS = [
  ['fixtures/settled.json', parseReceipt, ['balance', 'wallet'], '$.balance.wallet'],
  ['fixtures/settled.json', parseReceipt, ['lines', 0, 'unit_price'], '$.lines[0].unit_price'],
  ['receipts/req-settled.json', parseReceipts, [0, 'held', 'monthly'], '$[0].held.monthly'],
  ['catalog.json', parseCatalog, ['models', 0, 'input'], '$.models[0].input'],
  ['quotes/usd100x6.json', parseQuote, ['price'], '$.price'],
];
const at = (value, keys) => keys.reduce((node, key) => node[key], value);
function withValue(file, keys, text) {
  const value = JSON.parse(current[file]);
  at(value, keys.slice(0, -1))[keys.at(-1)] = text;
  return JSON.stringify(value, null, 2);
}

test('amounts up to 9223372.036854775807 decode as the exact text, larger ones fail at their path', () => {
  for (const [file, decode, keys, path] of AMOUNTS) {
    for (const text of WITHIN) assert.equal(at(decode(withValue(file, keys, text)), keys), text, `${path} ${text}`);
    for (const text of OVER) {
      assert.throws(
        () => decode(withValue(file, keys, text)),
        (error) => error instanceof ContractError && error.path === path,
        `${path} ${text}`,
      );
    }
  }
});

test('the same text is only an error where an amount belongs', () => {
  for (const text of [...OVER, MAX]) {
    const value = JSON.parse(current['fixtures/settled.json']);
    value.request = text;
    value.external_reference = text;
    const receipt = parseReceipt(JSON.stringify(value));
    assert.equal(receipt.request, text);
    assert.equal(receipt.external_reference, text);
  }
});

// Every value in `value` with its keys and JSONPath.
function* nodes(value, keys = [], path = '$') {
  yield [keys, path, value];
  if (typeof value !== 'object' || value === null) return;
  for (const [key, item] of Object.entries(value)) {
    const k = Array.isArray(value) ? Number(key) : key;
    yield* nodes(item, [...keys, k], Array.isArray(value) ? `${path}[${k}]` : `${path}.${k}`);
  }
}
const MARK = '\u0001probe\u0001';
// The file as pretty JSON with `raw` written verbatim as the value at `keys`.
function withRaw(file, keys, raw) {
  const value = JSON.parse(current[file]);
  if (keys.length === 0) return raw;
  at(value, keys.slice(0, -1))[keys.at(-1)] = MARK;
  return JSON.stringify(value, null, 2).replace(JSON.stringify(MARK), raw);
}
const INSTANCES = [...decoderOf.keys()].filter((path) => !path.startsWith('damaged/') && path in current);
const rejectsAt = (decode, text, path, message) =>
  assert.throws(() => decode(text), (error) => error instanceof ContractError && error.path === path, message);

// Forms of `n` that JSON.parse reads as `n` and serde refuses where an integer belongs: a fraction
// of zero, exponents, and fractions a double rounds away.
const lossy = (n) =>
  n === 0
    ? ['0.0', '0e0', '0E+0', '-0', '1e-400']
    : [`${n}.0`, `${n}e0`, `${n}E+0`, `${n}.0000000000000001`, `${n - Math.sign(n)}.99999999999999999`];

test('every integer decodes exactly from plain digits and fails at its path in any other form', () => {
  let positions = 0;
  for (const file of INSTANCES) {
    const decode = decoderOf.get(file);
    for (const [keys, path, n] of nodes(JSON.parse(current[file]))) {
      if (typeof n !== 'number') continue;
      positions++;
      assert.equal(at(decode(withRaw(file, keys, String(n))), keys), n, `${file} ${path}`);
      for (const token of lossy(n)) {
        assert.ok(JSON.parse(token) === n, token);
        rejectsAt(decode, withRaw(file, keys, token), path, `${file} ${path} = ${token}`);
      }
    }
  }
  assert.ok(positions > 150, `${positions} integers`);
});

test('a member named twice fails at its path, which shows a name the contract does not define as *', () => {
  for (const file of INSTANCES) {
    const decode = decoderOf.get(file);
    for (const [keys, path, value] of nodes(JSON.parse(current[file]))) {
      if (typeof value !== 'object' || value === null || Array.isArray(value)) continue;
      for (const [key, item] of [...Object.entries(value), ['external_reference', 'x']]) {
        const body = JSON.stringify({ ...value, [key]: item }).slice(1, -1);
        const twice = `{${body},${JSON.stringify(key)}:${JSON.stringify(item)}}`;
        const at = key === 'external_reference' ? `${path}.*` : `${path}.${key}`;
        rejectsAt(decode, withRaw(file, keys, twice), at, `${file} ${path}.${key}`);
      }
    }
  }
});

test('text keeps every code point and escape exactly, and a lone surrogate fails at its path', () => {
  const text = 'x\u{1F600}é\u0000\u001f"\\/\b\f\n\r\t\u2028 ';
  const escaped = String.raw`"x\ud83d\ude00\u00e9\u0000\u001f\"\\\/\b\f\n\r\t\u2028 "`;
  assert.equal(JSON.parse(escaped), text);
  for (const [file, keys] of [
    ['fixtures/settled.json', ['price_version']],
    ['fixtures/settled.json', ['external_reference']],
    ['receipts/req-settled.json', [1, 'price_version']],
    ['catalog.json', ['models', 0, 'name']],
    ['errors/unknown-request.json', ['message']],
  ]) {
    const decode = decoderOf.get(file);
    for (const raw of [escaped, JSON.stringify(text)]) assert.equal(at(decode(withRaw(file, keys, raw)), keys), text);
    const name = (k) => (k === 'external_reference' ? '*' : k);
    const path = keys.reduce((p, k) => (typeof k === 'number' ? `${p}[${k}]` : `${p}.${name(k)}`), '$');
    for (const raw of [String.raw`"\ud800"`, String.raw`"\udc00x"`, String.raw`"x\ude00\ud83d"`]) {
      rejectsAt(decode, withRaw(file, keys, raw), path, `${file} ${path} = ${raw}`);
    }
  }
});

test('unknown members of every type decode as JSON.parse reads them', () => {
  const extra = '{"a":"é","b":1.5,"c":-1.5e300,"d":[-0,{"e":null}],"f":true,"__proto__":{"g":1}}';
  for (const file of INSTANCES) {
    const keys = file.startsWith('receipts/') ? [0, 'external_reference'] : ['external_reference'];
    const text = withRaw(file, keys, extra);
    const decoded = decoderOf.get(file)(text);
    assert.deepEqual(decoded, JSON.parse(text), file);
    assert.ok(Object.hasOwn(at(decoded, keys), '__proto__'), file);
    assert.equal(at(decoded, keys).g, undefined, file);
  }
});

test('a number past the range of a double fails at its path, wherever it is', () => {
  for (const raw of ['1e400', '-1e400', '1.8e308']) {
    rejectsAt(parseQuote, withRaw('quotes/usd100x6.json', ['x'], `[0, ${raw}]`), '$.*[1]', raw);
    rejectsAt(parseQuote, withRaw('quotes/usd100x6.json', ['seats'], raw), '$.seats', raw);
  }
  assert.equal(parseQuote(withRaw('quotes/usd100x6.json', ['x'], '1.7e308')).x, 1.7e308);
});

test('up to 127 nested arrays and objects decode, and only one JSON document with surrounding space', () => {
  const nested = (n) => '['.repeat(n) + ']'.repeat(n);
  const quote = 'quotes/usd100x6.json';
  assert.equal(parseQuote(withRaw(quote, ['x'], nested(126))).x.flat(Infinity).length, 0);
  rejectsAt(parseQuote, withRaw(quote, ['x'], nested(127)), `$.*${'[0]'.repeat(126)}`, '128 deep');
  const text = current[quote];
  assert.deepEqual(parseQuote(` \t\r\n${text} \t\r\n`), JSON.parse(text));
  for (const bad of [`\uFEFF${text}`, `${text}{}`, `${text},`, text.slice(0, -2), '', ' ']) {
    rejectsAt(parseQuote, bad, '$', JSON.stringify(bad.slice(0, 8)));
  }
});

// A fetch that answers each call with the next `[status, body]` as a real `Response`.
function stub(responses) {
  const calls = [];
  const fetch = async (url, init) => {
    calls.push({ url, init });
    const [status, body] = responses.shift();
    const bytes = typeof body === 'string' ? new TextEncoder().encode(body) : new Uint8Array(body);
    return new Response(bytes, { status, headers: { 'content-type': 'application/json' } });
  };
  return { calls, client: createClient({ baseUrl: 'https://api.example.test/', fetch }) };
}

test('fetch client: 200 receipts', async () => {
  const { calls, client } = stub([[200, current['receipts/req-settled.json']]]);
  const receipts = await client.listReceipts('req-settled');
  assert.deepEqual(receipts, JSON.parse(current['receipts/req-settled.json']));
  assert.equal(calls[0].url, 'https://api.example.test/v1/receipts/req-settled');
  assert.equal(calls[0].init.headers.accept, 'application/json');
});

test('fetch client: 200 denied', async () => {
  const { client } = stub([[200, current['receipts/req-denied.json']]]);
  const [denied, ...rest] = await client.listReceipts('req-denied');
  assert.equal(rest.length, 0);
  assert.equal(denied.status, 'denied');
  assert.equal(denied.required, '100.000000000000');
});

test('fetch client: 404 error body', async () => {
  const { client } = stub([[404, current['errors/unknown-request.json']]]);
  await assert.rejects(client.listReceipts('req-missing'), (error) => {
    assert.ok(error instanceof ApiError);
    assert.equal(error.status, 404);
    assert.equal(error.code, 'unknown_request');
    assert.equal(error.body.message, 'unknown request');
    return true;
  });
});

test('fetch client: 500 damaged body', async () => {
  const { client } = stub([[500, '<html>upstream failed</html>']]);
  await assert.rejects(client.getCatalog(), { name: 'ContractError', path: '$', status: 500 });
});

test('fetch client: catalog, quote and argument checks', async () => {
  const { calls, client } = stub([
    [200, current['catalog.json']],
    [200, current['quotes/usd20x5.json']],
    [200, current['quotes/usd20x5.json'].replace('"seats": 5', '"seats": 9007199254740993')],
    // The request and the event of its hold.
    [200, current['receipts/req-held.json'].replaceAll('"req-held"', '"req/held?#"')],
  ]);
  assert.equal((await client.getCatalog()).plans.length, 6);
  assert.equal((await client.getQuote('usd20', 5)).limits.calls_per_minute, 9);
  await assert.rejects(client.getQuote('usd20', 5), { name: 'ContractError', path: '$.seats', status: 200 });
  await client.listReceipts('req/held?#');
  assert.deepEqual(calls.map((c) => c.url), [
    'https://api.example.test/v1/catalog',
    'https://api.example.test/v1/plans/usd20/quote?seats=5',
    'https://api.example.test/v1/plans/usd20/quote?seats=5',
    'https://api.example.test/v1/receipts/req%2Fheld%3F%23',
  ]);
  await assert.rejects(client.getQuote('usd30', 1), { name: 'ContractError', path: 'tier' });
  await assert.rejects(client.getQuote('usd20', 0), { name: 'ContractError', path: 'seats' });
  await assert.rejects(client.getQuote('usd20', 1.5), { name: 'ContractError', path: 'seats' });
  await assert.rejects(client.listReceipts(''), { name: 'ContractError', path: 'request' });
  assert.equal(calls.length, 4);
});

test('fetch client: amounts above the maximum fail at their path, the maximum arrives exactly', async () => {
  const list = (text) => withValue('receipts/req-settled.json', [0, 'held', 'monthly'], text);
  const named = JSON.parse(list(OVER[0]));
  named[0].request = OVER[0];
  named[0].external_reference = OVER[0];
  const { client } = stub([
    [200, list(MAX)],
    [200, list('0009223372.036854775807')],
    [200, JSON.stringify(named)],
    [200, list(OVER[0])],
    [200, list(OVER[1])],
    [200, withValue('catalog.json', ['models', 0, 'input'], OVER[0])],
    [200, withValue('quotes/usd100x6.json', ['price'], OVER[2])],
  ]);
  assert.equal((await client.listReceipts('req-settled'))[0].held.monthly, MAX);
  assert.equal((await client.listReceipts('req-settled'))[0].held.monthly, '0009223372.036854775807');
  await assert.rejects(client.listReceipts('req-settled'), { name: 'ContractError', path: '$[0].held.monthly', status: 200 });
  await assert.rejects(client.listReceipts('req-settled'), { name: 'ContractError', path: '$[0].held.monthly', status: 200 });
  await assert.rejects(client.listReceipts('req-settled'), { name: 'ContractError', path: '$[0].held.monthly', status: 200 });
  await assert.rejects(client.getCatalog(), { name: 'ContractError', path: '$.models[0].input', status: 200 });
  await assert.rejects(client.getQuote('usd100', 6), { name: 'ContractError', path: '$.price', status: 200 });
});

const QUOTES = cases.filter((c) => c.decoder === 'quote' && c.error_path === null).map((c) => c.file);
const LISTS = Object.keys(current).filter((path) => path.startsWith('receipts/'));

test('fetch client: a quote answers exactly the tier and seats asked for', async () => {
  for (const asked of QUOTES) {
    const { tier, seats } = parseQuote(current[asked]);
    for (const answered of QUOTES) {
      const quote = parseQuote(current[answered]);
      const { client } = stub([[200, current[answered]]]);
      if (answered === asked) {
        assert.deepEqual(await client.getQuote(tier, seats), quote);
      } else {
        // The tier is compared first, so a quote for another tier fails there.
        const path = quote.tier !== tier ? '$.tier' : '$.seats';
        await assert.rejects(client.getQuote(tier, seats), { name: 'ContractError', path, status: 200 }, `${asked} ${answered}`);
      }
    }
  }
});

test('fetch client: five usd20 seats never resolve to the usd100 x6 quote, which still decodes alone', async () => {
  const { client } = stub([[200, current['quotes/usd100x6.json']]]);
  await assert.rejects(client.getQuote('usd20', 5), (error) => {
    assert.ok(error instanceof ContractError);
    assert.deepEqual([error.path, error.expected, error.status], ['$.tier', '"usd20", the tier asked for', 200]);
    return true;
  });
  assert.equal(parseQuote(current['quotes/usd100x6.json']).price, '600.000000000000');
});

test('fetch client: every receipt answers the request asked for, in sequence order', async () => {
  for (const asked of LISTS) {
    const request = parseReceipts(current[asked])[0].request;
    for (const answered of LISTS) {
      const { client } = stub([[200, current[answered]]]);
      if (answered === asked) {
        assert.deepEqual(await client.listReceipts(request), JSON.parse(current[answered]));
      } else {
        await assert.rejects(client.listReceipts(request), { name: 'ContractError', path: '$[0].request', status: 200 }, `${asked} ${answered}`);
      }
    }
  }
  const held = JSON.parse(current['receipts/req-held.json']);
  const settled = JSON.parse(current['receipts/req-settled.json']);
  const answers = [
    ['req-held', [...held, ...settled], '$[1].request'],
    ['req-settled', [...settled, ...held], '$[2].request'],
    ['req-held', [], '$'],
    ['req-settled', [settled[0], { ...settled[1], sequence: settled[0].sequence }], '$[1].sequence'],
    ['req-settled', [settled[0], settled[0], settled[1]], '$[1].sequence'],
  ];
  for (const [request, list, path] of answers) {
    const { client } = stub([[200, JSON.stringify(list)]]);
    await assert.rejects(client.listReceipts(request), { name: 'ContractError', path, status: 200 }, path);
    // The decoder alone has no request to compare with, so it reads the same text.
    assert.deepEqual(parseReceipts(JSON.stringify(list)), list);
  }
});

test('fetch client: every request key reaches its one URL and comes back exactly', async () => {
  const history = (request) => JSON.stringify(JSON.parse(current['receipts/req-held.json']).map((r) => ({ ...r, request, event: request })));
  // `requests.json` holds the target Rust's `receipts_target` builds for keys that are easy to get wrong.
  const targets = JSON.parse(current['requests.json']);
  assert.deepEqual(targets.slice(0, 2), [
    { request: '.', target: '/v1/receipts?request=.' },
    { request: '..', target: '/v1/receipts?request=..' },
  ]);
  for (const { request, target } of targets) {
    const { calls, client } = stub([[200, history(request)]]);
    const [receipt] = await client.listReceipts(request);
    assert.equal(receipt.request, request);
    assert.equal(calls[0].url, `https://api.example.test${target}`, request);
    assert.equal(new URL(calls[0].url).href, calls[0].url, `URL parsing keeps ${request}`);
  }
  const printable = Array.from({ length: 0x7e - 0x20 }, (_, i) => String.fromCharCode(0x21 + i));
  const names = [
    ...printable,
    ...printable.map((c) => `req${c}x`),
    ...printable.map((c) => `${c}${c}`),
    ...printable.map((c) => `${c}${c}${c}`),
    printable.join(''),
    '%2e%2e', '.%2e', '%2E', '...', '.x', 'x.', '..x', 'a/../b', '%', '%%', '%41', '?a=1', '#frag', '\\', 'req-'.repeat(32),
  ];
  for (const name of names) {
    const { calls, client } = stub([[200, history(name)]]);
    const [receipt] = await client.listReceipts(name);
    assert.equal(receipt.request, name);
    const url = new URL(calls[0].url);
    assert.equal(url.href, calls[0].url, name);
    assert.equal(url.hash, '', name);
    if (name === '.' || name === '..') {
      assert.equal(url.pathname, '/v1/receipts', name);
      assert.deepEqual([...url.searchParams], [['request', name]]);
    } else {
      const segment = url.pathname.slice('/v1/receipts/'.length);
      assert.equal(url.pathname, `/v1/receipts/${segment}`, name);
      assert.ok(!segment.includes('/') && url.search === '', name);
      assert.equal(decodeURIComponent(segment), name);
    }
  }
  for (const name of ['', ' ', 'req held', 'é', 'r'.repeat(129)]) {
    const { calls, client } = stub([]);
    await assert.rejects(client.listReceipts(name), { name: 'ContractError', path: 'request' }, name);
    assert.equal(calls.length, 0);
  }
});

test('fetch client: a body must be UTF-8 bytes with no byte order mark', async () => {
  const encode = (text) => new TextEncoder().encode(text);
  const quote = JSON.parse(current['quotes/usd20x5.json']);
  const withNote = (bytes) => {
    const [head, tail] = JSON.stringify({ note: '@note@', ...quote }).split('@note@');
    return Uint8Array.from([...encode(head), ...bytes, ...encode(tail)]);
  };
  const ok = await stub([[200, withNote(encode('é😀'))]]).client.getQuote('usd20', 5);
  assert.equal(ok.note, 'é😀');
  for (const [what, body] of [
    ['byte order mark', Uint8Array.from([0xef, 0xbb, 0xbf, ...encode(current['quotes/usd20x5.json'])])],
    ['byte ff', withNote([0xff])],
    ['overlong /', withNote([0xc0, 0xaf])],
    ['encoded surrogate', withNote([0xed, 0xa0, 0x80])],
    ['cut é', withNote([0xc3])],
  ]) {
    await assert.rejects(stub([[200, body]]).client.getQuote('usd20', 5), { name: 'ContractError', path: '$', status: 200 }, what);
  }
  const error = Uint8Array.from([0xef, 0xbb, 0xbf, ...encode(current['errors/unknown-request.json'])]);
  await assert.rejects(stub([[404, error]]).client.listReceipts('req-x'), { name: 'ContractError', path: '$', status: 404 });
});

const list = (name) => JSON.parse(current[`receipts/${name}.json`]);
const listReceipts = (request, receipts) => stub([[200, JSON.stringify(receipts)]]).client.listReceipts(request);

test('fetch client: every history a ledger records reads back, also as read before it ended', async () => {
  for (const asked of LISTS) {
    const receipts = JSON.parse(current[asked]);
    for (let end = 1; end <= receipts.length; end += 1) {
      const before = receipts.slice(0, end);
      assert.deepEqual(await listReceipts(receipts[0].request, before), before, `${asked} to ${end}`);
    }
  }
  // A 1.0.0 receipt in place of the current one at its sequence.
  for (const name of RECEIPTS) {
    const older = JSON.parse(previous[`fixtures/${name}.json`]);
    const history = list(older.request).map((r) => (r.sequence === older.sequence ? older : r));
    assert.ok(history.includes(older), name);
    assert.deepEqual(await listReceipts(older.request, history), history, name);
  }
});

test('fetch client: a history no ledger records fails at the receipt that breaks it', async () => {
  const dot = list('dot');
  const [held, settled, corrected] = list('req-corrected');
  const [, pending] = list('req-pending');
  const [, released] = list('req-released');
  const [denied] = list('req-denied');
  // `next` is a receipt of req-corrected's history after `prior`, as another status would record it.
  const next = (prior, receipt, rest = {}) => ({ ...receipt, request: 'req-corrected', sequence: prior.sequence + 1, ...rest });
  const cases = [
    ['.', [dot[0], { ...dot[1], account: 'acct_other' }], '$[1].account', 'the account of $[0]: one history has one account'],
    ['.', [...dot, { ...dot[1], sequence: dot[1].sequence + 1 }], '$[2].event', 'an event not already in this history'],
    ['.', [dot[1]], '$[0].event', '".": a history opens with the hold or denial whose event is its request'],
    ['req-corrected', [{ ...held, event: 'evt-other' }], '$[0].event', '"req-corrected": a history opens with the hold or denial whose event is its request'],
    ['req-corrected', [{ ...settled, event: 'req-corrected' }], '$[0].status', '"held" or "denied" first'],
    ['req-corrected', [held, next(held, pending, { event: 'req-corrected' })], '$[1].event', 'an event not already in this history'],
    ['req-corrected', [held, next(held, held, { event: 'evt-again' })], '$[1].status', '"pending" or "settled" or "released" after "held"'],
    ['req-corrected', [held, corrected], '$[1].status', '"pending" or "settled" or "released" after "held"'],
    ['req-corrected', [held, next(held, pending), next(next(held, pending), pending, { event: 'evt-again' })], '$[2].status', '"settled" or "released" after "pending"'],
    ['req-corrected', [held, settled, next(settled, pending)], '$[2].status', '"corrected" after "settled"'],
    ['req-corrected', [held, settled, next(settled, released)], '$[2].status', '"corrected" after "settled"'],
    ['req-corrected', [held, next(held, released), next(next(held, released), settled, { event: 'evt-again' })], '$[2].status', 'no receipt after "released"'],
    ['req-denied', [denied, { ...settled, request: 'req-denied', sequence: denied.sequence + 1 }], '$[1].status', 'no receipt after "denied"'],
    ['req-corrected', [held, settled, { ...corrected, corrects: { ...corrected.corrects, event: 'evt-other' } }], '$[2].corrects.event', 'the event of the settle at $[1]'],
    ['req-corrected', [held, settled, { ...corrected, corrects: { ...corrected.corrects, sequence: 11 } }], '$[2].corrects.sequence', 'the sequence of the settle at $[1]'],
  ];
  for (const [request, receipts, path, expected] of cases) {
    await assert.rejects(listReceipts(request, receipts), (error) => {
      assert.ok(error instanceof ContractError, path);
      assert.deepEqual([error.path, error.expected, error.status], [path, expected, 200]);
      return true;
    });
    // The decoder alone has no history to judge, so it reads the same text.
    assert.deepEqual(parseReceipts(JSON.stringify(receipts)), receipts);
  }
});

test('fetch client: a custom fetch must resolve to something with arrayBuffer(), and text() is never read', async () => {
  const body = current['receipts/dot.json'];
  let read = 0;
  const textOnly = async () => ({ ok: true, status: 200, text: async () => ((read += 1), body) });
  for (const fetch of [textOnly, async () => undefined]) {
    await assert.rejects(createClient({ baseUrl: 'https://api.example.test', fetch }).listReceipts('.'), (error) => {
      assert.ok(error instanceof TypeError);
      assert.match(error.message, /^fetch must resolve to a Response, or an object with ok, status and arrayBuffer\(\)/);
      assert.match(error.message, /never calls text\(\)$/);
      return true;
    });
  }
  assert.equal(read, 0);
  const plain = async () => ({ ok: true, status: 200, arrayBuffer: async () => new TextEncoder().encode(body).buffer });
  assert.deepEqual(await createClient({ baseUrl: 'https://api.example.test', fetch: plain }).listReceipts('.'), JSON.parse(body));
});

// Everything a caller can show of an error: its message, path, expectation and stack.
const shown = (error) => [error.message, error.path, error.expected, error.stack, JSON.stringify(error)].join('\n');
const number = (n) => new RegExp(`(?<![0-9])${n}(?![0-9])`);

test('fetch client: an error names positions and never an account, event or sequence of the response', async () => {
  const dot = list('dot');
  const [held, settled, corrected] = list('req-corrected');
  const [, other] = list('req-settled');
  const cases = [
    ['first row of another account', '.', [{ ...dot[0], account: 'acct_unrelated_example' }, dot[1]], '$[1].account'],
    ['later row of another account', '.', [dot[0], { ...dot[1], account: 'acct_unrelated_example' }], '$[1].account'],
    ['settle under another event', 'req-corrected', [held, { ...settled, event: 'evt_other_example' }, corrected], '$[2].corrects.event'],
    ['settle of another history in its place', 'req-corrected', [held, { ...other, request: 'req-corrected', sequence: settled.sequence }, corrected], '$[2].corrects.event'],
    ['correction naming another event', 'req-corrected', [held, settled, { ...corrected, corrects: { ...corrected.corrects, event: 'evt_other_example' } }], '$[2].corrects.event'],
    ['correction naming another sequence', 'req-corrected', [held, settled, { ...corrected, corrects: { ...corrected.corrects, sequence: 977 } }], '$[2].corrects.sequence'],
    ['settle out of sequence order', 'req-corrected', [held, { ...settled, sequence: held.sequence }, corrected], '$[1].sequence'],
  ];
  for (const [what, request, receipts, path] of cases) {
    const secrets = [
      ...new Set(receipts.flatMap((r) => [r.account, r.event, r.corrects?.event].filter((id) => id !== undefined && id !== request))),
    ];
    const sequences = receipts.flatMap((r) => [r.sequence, r.corrects?.sequence]).filter((n) => n !== undefined);
    await assert.rejects(listReceipts(request, receipts), (error) => {
      assert.ok(error instanceof ContractError, what);
      assert.equal(error.path, path, what);
      const text = shown(error);
      for (const secret of secrets) assert.ok(!text.includes(secret), `${what} shows ${secret}: ${text}`);
      for (const n of sequences) assert.doesNotMatch(error.message, number(n), what);
      return true;
    });
  }
});

test('a member the contract does not define is * in every path, and its name never appears', async () => {
  const name = 'acct_secret_example';
  const settled = current['fixtures/settled.json'];
  const withMember = (raw) => `{"${name}":${raw},${settled.trimStart().slice(1)}`;
  const cases = [
    [withMember('1').replace('{', `{"${name}":0,`), '$.*'],
    [withMember(String.raw`"\ud800"`), '$.*'],
    [withMember('1e400'), '$.*'],
    [withMember(`{"${name}":"\\udc00"}`), '$.*.*'],
    [withMember(String.raw`{"account":"\ud800"}`), '$.*.account'],
    // In a list the receipt is one level deeper, so the limit comes one array sooner.
    [withMember(`${'['.repeat(127)}${']'.repeat(127)}`), `$.*${'[0]'.repeat(126)}`, `$[0].*${'[0]'.repeat(125)}`],
  ];
  for (const [text, path, inList = path.replace('$', '$[0]')] of cases) {
    assert.throws(() => parseReceipt(text), (error) => {
      assert.ok(error instanceof ContractError, path);
      assert.equal(error.path, path);
      assert.ok(!shown(error).includes(name), shown(error));
      return true;
    });
    const list = `[${text}]`;
    await assert.rejects(stub([[200, list]]).client.listReceipts('req-settled'), (error) => {
      assert.equal(error.path, inList);
      assert.ok(!shown(error).includes(name), shown(error));
      return true;
    });
  }
});
