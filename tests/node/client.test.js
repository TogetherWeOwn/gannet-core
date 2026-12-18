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

const current = fixtures['1.1.2-rc.1'];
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

test('the package is version 1.1.2-rc.1 and the previous contract is 1.0.0', () => {
  assert.equal(version, '1.1.2-rc.1');
  assert.equal(openapi.info.version, '1.1.2-rc.1');
  assert.deepEqual(Object.keys(fixtures), ['1.1.2-rc.1', '1.0.0']);
});

for (const [name, files] of [['1.1.2-rc.1', current], ['1.0.0', previous]]) {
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

function stub(responses) {
  const calls = [];
  const fetch = async (url, init) => {
    calls.push({ url, init });
    const [status, body] = responses.shift();
    return { ok: status >= 200 && status < 300, status, text: async () => body };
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
    [200, current['receipts/req-held.json'].replace('"request": "req-held"', '"request": "req/held?#"')],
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
    ['req-settled', [...settled].reverse(), '$[1].sequence'],
    ['req-settled', [settled[0], settled[0], settled[1]], '$[1].sequence'],
  ];
  for (const [request, list, path] of answers) {
    const { client } = stub([[200, JSON.stringify(list)]]);
    await assert.rejects(client.listReceipts(request), { name: 'ContractError', path, status: 200 }, path);
    // The decoder alone has no request to compare with, so it reads the same text.
    assert.deepEqual(parseReceipts(JSON.stringify(list)), list);
  }
});

test('fetch client: every request key travels as one path segment and comes back exactly', async () => {
  const printable = Array.from({ length: 0x7e - 0x20 }, (_, i) => String.fromCharCode(0x21 + i));
  const names = [
    ...printable.filter((c) => c !== '.'),
    ...printable.map((c) => `req${c}x`),
    ...printable.map((c) => `${c}${c}${c}`),
    printable.join(''),
    '%2e%2e', '.%2e', '%2E', '...', '.x', 'x.', '..x', 'a/../b', '%', '%%', '%41', '?a=1', '#frag', '\\', 'req-'.repeat(32),
  ];
  const held = JSON.parse(current['receipts/req-held.json']);
  for (const name of names) {
    const { calls, client } = stub([[200, JSON.stringify(held.map((r) => ({ ...r, request: name })))]]);
    const [receipt] = await client.listReceipts(name);
    assert.equal(receipt.request, name);
    const url = new URL(calls[0].url);
    assert.equal(url.origin + url.pathname.slice(0, '/v1/receipts/'.length), 'https://api.example.test/v1/receipts/', name);
    const segment = url.pathname.slice('/v1/receipts/'.length);
    assert.ok(!segment.includes('/') && url.search === '' && url.hash === '', name);
    assert.equal(decodeURIComponent(segment), name);
  }
  for (const name of ['.', '..']) {
    const { calls, client } = stub([]);
    await assert.rejects(client.listReceipts(name), { name: 'ContractError', path: 'request' });
    assert.equal(calls.length, 0);
  }
  for (const name of ['', ' ', 'req held', 'é', 'r'.repeat(129)]) {
    await assert.rejects(stub([]).client.listReceipts(name), { name: 'ContractError', path: 'request' }, name);
  }
});
