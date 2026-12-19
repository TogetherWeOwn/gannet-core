// Only fictional signed examples. Compare each notification with the independent
// CommerceProof oracle, the owner's Rust view, the cash report and the M1 ledger.
import assert from 'node:assert/strict';
import { createHmac } from 'node:crypto';
import fs from 'node:fs';
import { DatabaseSync } from 'node:sqlite';
import { BILLING_OWNER_KEY, provision, sleep, system, user } from './runtime.mjs';
import { scan } from './guard.mjs';

const day = 86_400_000;
const start = Date.now();
const half = start + 15 * day;
const end = start + 30 * day;
const usd = cents => (BigInt(cents) / 100n) + '.' + String(cents % 100).padStart(2, '0') + '0000000000';
const pico = cents => String(BigInt(cents) * 10_000_000_000n);
const zero = usd(0);
const rows = fs.readFileSync(new URL('../../../tests/billing/commerce.jsonl', import.meta.url), 'utf8')
  .trim().split('\n').map(line => JSON.parse(line));
const tape = name => rows.filter(r => r.packet.body.account === 'synthetic-' + name);
const subscribe = tier => ({ kind: 'subscribe', tier: 'usd' + tier, seats: 1 });
const topup = cents => ({ kind: 'topup', amount: usd(cents) });
const paid = (key, cents, fee = 0) => ({ op: 'paid', key, amount: usd(cents), fee: usd(fee), payment: 'p_' + key, settled: true });
const confirmed = quote => ({
  expected_due: quote.due, expected_offset: quote.offset, expected_grant: quote.grant, expected_reclaim: quote.reclaim,
});
const checkout = (key, purchase, due, grant) => ({
  op: 'checkout', key, purchase, ...confirmed({ due: usd(due), offset: zero, grant: usd(grant), reclaim: zero }),
});

function signed(packet) {
  const example = createHmac('sha256', 'public-example-only-GN02')
    .update(JSON.stringify(packet.body, Object.keys(packet.body).sort())).digest('hex');
  return packet.signature === example;
}

function status(response, expected = 200) {
  assert.equal(response.status, expected, 'expected HTTP ' + expected + ', got ' + response.status + ' ' + (response.json?.error ?? ''));
  return response.json;
}

async function client(t, name) {
  const account = t.acct('m7_' + name);
  const by = 'owner';
  const token = await provision(t.base(), account, { owner: by, kind: 'team' });
  const call = (path, body = {}, options) => system(t.base(), path, account, body, options);
  const owner = (action, clock_ms = start, who = by, generation = '0') =>
    call('billing/owner', { by: who, generation, action, clock_ms }, { key: BILLING_OWNER_KEY });
  const envelope = (delivery, event, clock_ms) =>
    ({ account, currency: 'USD', price_version: '2026-12-18', clock_ms, event, delivery });
  const post = (delivery, event, now = start, opts) => call('billing/event', envelope(delivery, event, now), opts);
  const begin = async (key, purchase, now = start) => {
    const { quote } = status(await owner({ op: 'quote', purchase }, now));
    return status(await owner({ op: 'checkout', key, purchase, ...confirmed(quote) }, now));
  };
  const spend = async (request, cents) => {
    const hold = { request, item: { kind: 'machine', size: 'default' }, max: usd(cents) };
    status(await user(t.base(), '/v1/ledger/hold', token, hold));
    const input = { request, event: 'settled-' + request, usage: { machine_seconds: cents * 360 } };
    const receipt = status(await call('ledger/settle', input));
    assert.equal(receipt.charged.total, usd(cents));
    assert.deepEqual(status(await call('ledger/settle', input)), receipt);
  };
  return { account, call, owner, post, begin, spend, token };
}

async function compare(c, expected, plan) {
  const view = status(await c.owner({ op: 'view' }));
  const cash = status(await c.call('billing/report'));
  const { balance } = status(await c.call('ledger/state'));
  const actual = [view.monthly, view.wallet, view.liability, balance.monthly, balance.wallet,
    cash.gross, cash.fees, cash.refunds, cash.net_pico, cash.pending_net, cash.suspense_pico];
  const e = expected;
  assert.deepEqual(actual, [usd(e.monthly), usd(e.wallet), usd(e.monthly + e.wallet), usd(e.monthly), usd(e.wallet),
    usd(e.gross), usd(e.fees), usd(e.refunds), pico(e.net), usd(e.pending_net), pico(e.suspense)]);
  if (plan) assert.equal(view.tier === null ? 0 : view.seats, e.seats);
  assert.equal(view.burst_enabled, false);
  return view;
}

async function tiers(t) {
  for (const tier of [20, 100, 250, 500, 1000, 2000]) {
    const c = await client(t, 'tier' + tier);
    const opened = new Set();
    for (const { packet, expected } of tape('tier' + tier)) {
      const b = packet.body;
      const key = b.business;
      const at = b.op === 'seat' ? half : start;
      if (!opened.has(key)) {
        const purchase = b.op === 'subscription' ? subscribe(tier)
          : b.op === 'seat' ? { kind: 'add_seats', seats: 1 } : topup(b.amount);
        await c.begin(key, purchase, at);
        opened.add(key);
      }
      if (packet.received === 16) {
        status(await c.call('members/add', { by: 'owner', user: 'member', role: 'member' }));
        status(await c.call('members/add', { by: 'owner', user: 'third', role: 'member' }), 409);
        status(await c.owner({ op: 'view' }, half, 'member'), 403);
        status(await c.owner({ op: 'quote', purchase: { kind: 'remove_seats', seats: 1 } }, half), 409);
        const scheduled = status(await c.owner({ op: 'cancel', key: 'cancel' }, half));
        assert.equal(scheduled.cancel_at_end, true);
        const cancelled = status(await c.post('boundary', { op: 'boundary', key: 'end', end_ms: end }, end));
        assert.deepEqual([cancelled.seats, cancelled.monthly, cancelled.wallet, cancelled.stock.units], [1, zero, usd(20400), 0]);
        await c.spend('carry', 100);
      }
      const event = b.state && b.state !== 'paid' ? { op: b.state, key } : paid(key, b.amount, b.fee);
      status(await c.post(packet.delivery, event, at));
      if (packet.lost_ack) {
        // Drop the reply before recording anything client-side and reopen the same storage.
        if (tier === 20) await t.rt.restart();
        status(await c.post('retry-' + packet.delivery, event, at));
      }
      const v = await compare(c, expected, true);
      if (packet.received === 16) {
        assert.equal(v.invoices.length, 4);
        console.log('T8 tier', tier, 'gross/fees/net cents expected and matched', expected.gross, expected.fees, expected.net,
          'post-cancel monthly/wallet', v.monthly, v.wallet);
      }
    }
    t.check('tier ' + tier + ' invoices and carryover match each signed record', true);
  }
}

async function callbacks(t) {
  const c = await client(t, 'callbacks');
  status(await c.call('ledger/credit', { event: 'opening', credit: { source: 'monthly', amount: usd(2000) } }));
  await c.begin('buy', topup(20000));
  const payment = paid('buy', 20000, 610);
  status(await c.post('bad', payment, start, { signedBody: '{}' }), 401);
  status(await c.post('bad', payment, start, { key: BILLING_OWNER_KEY }), 401);
  status(await c.post('bad', payment, start, { at: 1 }), 401);
  status(await c.call('billing/event', { account: 'different', delivery: 'x', currency: 'USD',
    price_version: '2026-12-18', event: payment }), 409);
  for (const { packet, expected } of tape('callbacks')) {
    if (signed(packet)) {
      const b = packet.body;
      if (packet.received === 11) await c.begin('large', topup(b.amount));
      const event = b.op === 'settled' ? { op: 'settled', key: b.link, payment: 'p_' + b.link, net: usd(b.amount) }
        : b.state && b.state !== 'paid' ? { op: b.state, key: b.business }
        : { ...paid(b.business, b.amount, b.fee), settled: b.settlement !== 'pending' };
      status(await c.post(packet.delivery, event), expected.status === 'conflict' ? 409 : 200);
      if (packet.lost_ack) await t.rt.restart();
    }
    await compare(c, expected, false);
  }
  const { entries } = status(await c.call('ledger/state'));
  assert.equal(entries.filter(e => e.wallet_available !== '0').length, 2);
  t.check('two wallet grants through failed, stale, changed, lost and repeated notifications', true);
  for (const name of ['refund', 'reversed', 'partial', 'expired']) {
    const a = await client(t, name);
    const key = name === 'reversed' ? 'missing' : name === 'expired' ? 'late' : 'original';
    await a.begin(key, name === 'expired' ? subscribe(100) : topup(name === 'reversed' ? 1500 : 20000));
    for (const { packet, expected } of tape(name)) {
      const b = packet.body;
      if (name === 'partial' && b.op === 'refund') await a.spend('used', 20000);
      const event = b.op === 'refund'
        ? { op: 'refund', key, payment: 'p_' + key, refund: b.business, amount: usd(b.amount) }
        : paid(key, b.amount, b.fee);
      status(await a.post(packet.delivery, event, name === 'expired' ? half : start), expected.status === 'over_refund' ? 409 : 200);
      const v = await compare(a, expected, false);
      if (expected.suspense !== 0) {
        assert.equal(v.review, true);
        status(await user(t.base(), '/v1/ledger/hold', a.token, {
          request: 'blocked', item: { kind: 'machine', size: 'default' }, max: usd(1),
        }), 409);
      }
    }
    t.check(name + ' matches linked refund and suspense', true);
  }
}

async function reloads(t) {
  for (const name of ['reload', 'declines']) {
    const c = await client(t, name);
    const success = name === 'reload';
    const amount = success ? 1500 : 20000;
    const opening = success ? 500 : 2000;
    const trigger = key => c.post('trigger-' + key, { op: 'trigger', key });
    status(await c.call('ledger/credit', { event: 'opening', credit: { source: 'wallet', amount: usd(opening) } }));
    assert.equal(status(await trigger('off'), 409).error, 'reload_disabled');
    status(await c.owner({ op: 'configure', key: 'configure', amount: usd(amount), cap: usd(2 * amount) }));
    assert.equal(status(await trigger('equal'), 409).error, 'above_threshold');
    await c.spend('one-cent', 1);
    let last;
    let distinct = 0;
    for (const { packet, expected } of tape(name)) {
      const b = packet.body;
      const key = b.business;
      if (key !== last) {
        if (success && last) await c.spend('consume-' + last, amount);
        status(await trigger(key));
        assert.equal(status(await trigger('pending-' + key), 409).error, 'reconcile_first');
        last = key;
        distinct++;
      }
      const event = success ? paid(key, b.amount, b.fee) : { op: 'failed', key };
      status(await c.post(packet.delivery, event));
      const v = await compare(c, expected, false);
      assert.equal(v.reload.declines, success ? 0 : distinct);
      assert.equal(v.reload.spent, usd(success ? distinct * amount : 0));
      assert.equal(v.reload.enabled, distinct < 3);
    }
    if (success) await c.spend('consume-last', amount);
    assert.equal(status(await trigger('extra'), 409).error, success ? 'reload_cap' : 'reload_disabled');
    t.check(name + ' serializes outstanding reloads and stops at the limit', true);
  }
}

async function upgrades(t) {
  const c = await client(t, 'upgrade');
  const example = JSON.parse(fs.readFileSync(new URL('../../../tests/billing/owner.json', import.meta.url), 'utf8'));
  const opened = start;
  status(await c.call('ledger/credit', { event: 'opening', credit: { source: 'wallet', amount: usd(1500) } }));
  await c.begin('inv1', subscribe(20), opened);
  status(await c.post('subscription', paid('inv1', 2000, 88), opened));
  await c.spend('usage', 1500);
  const purchase = { kind: 'upgrade', tier: 'usd100' };
  const at = half;
  const quote = () => c.owner({ op: 'quote', purchase }, at);
  status(await user(t.base(), '/v1/ledger/hold', c.token, {
    request: 'hold', item: { kind: 'machine', size: 'default' }, max: usd(100),
  }));
  assert.equal(status(await quote(), 409).error, 'resolve_holds');
  status(await c.call('ledger/release', { request: 'hold', event: 'no-work' }));
  assert.deepEqual(status(await quote()), { ...example, account: c.account, as_of_ms: at, renew_at_ms: end });
  const renewal = at + 30 * day;
  for (const { packet, expected } of tape('upgrade')) {
    const b = packet.body;
    if (b.op === 'renew') {
      status(await c.owner({ op: 'downgrade', key: 'schedule', tier: 'usd20' }, at));
      status(await c.post('boundary', { op: 'boundary', key: 'next', end_ms: renewal }, renewal));
    } else if (expected.status !== 'duplicate') {
      await c.begin(b.business, purchase, at);
    }
    const event = b.state === 'failed' ? { op: 'failed', key: b.business } : paid(b.business, b.amount, b.fee);
    status(await c.post(packet.delivery, event, b.op === 'renew' ? renewal : at));
    // The oracle starts mid-cycle. This Worker also collected the opening invoice.
    await compare(c, { ...expected, gross: expected.gross + 2000, fees: expected.fees + 88, net: expected.net + 1912 }, true);
  }
  t.check('owner quote agrees with Web, holds block changes, downgrade waits for renewal', true);
}

async function sharedBalance(t) {
  const c = await client(t, 'shared');
  await c.begin('inv1', subscribe(20));
  status(await c.post('first', paid('inv1', 2000, 88)));
  await c.begin('wallet', topup(100));
  status(await c.post('second', paid('wallet', 100)));
  status(await user(t.base(), '/v1/ledger/hold', c.token, {
    request: 'ai', item: { kind: 'model', model: 'deepseek-v4.1-flash-1214' }, max: usd(1200),
  }));
  const ai = status(await c.call('ledger/settle', {
    request: 'ai', event: 'ai-done', usage: { tokens: { input: 120000000, output: 0, cached: 125000000 } },
  }));
  assert.equal(ai.charged.monthly, usd(1200));
  await c.spend('eighty-hours', 800);
  await c.spend('two-hours', 20);
  const v = status(await c.owner({ op: 'view' }));
  assert.deepEqual([v.monthly, v.wallet, v.liability], [zero, usd(80), usd(80)]);
  assert.equal(status(await c.call('ledger/state')).balance.wallet, v.wallet);
  t.check('T2 one prepaid balance, replayed runtime, $0.80 left', true);
}

async function prorations(t) {
  // Two earlier cases still have a paid seat each. Leave room for five pooled
  // members, two reserved seats and one independent upgrade.
  status(await system(t.base(), 'capacity/inventory', 'billing', { seats: 10 }));
  for (const name of ['pool', 'reserved', 'time_bound']) {
    const c = await client(t, name);
    for (const { packet, expected } of tape(name)) {
      const b = packet.body;
      let at = start;
      let initial = {};
      if (b.op === 'subscription') {
        for (let n = 1; n < b.members; n++) {
          status(await c.call('members/add', { by: 'owner', user: 'member' + n, role: 'member' }));
        }
        await c.begin(b.business, { ...subscribe(b.target), seats: b.reserved });
      } else if (b.op === 'renew') {
        const view = await c.begin('unused', { kind: 'remove_seats', seats: 1 }, half);
        assert.deepEqual([view.seats, view.monthly, view.invoice_credit, view.liability],
          [1, usd(15750), usd(5000), usd(20750)]);
        at = end;
        status(await c.post('renew', { op: 'boundary', key: b.business, end_ms: end }, at));
      } else {
        assert.equal(b.op, 'upgrade');
        await c.begin('opening', subscribe(20));
        status(await c.post('opening', paid('opening', 2000, 88)));
        await c.spend('usage', 200);
        at = end - b.days * day;
        await c.begin(b.business, { kind: 'upgrade', tier: 'usd100' }, at);
        initial = { gross: expected.gross + 2000, fees: expected.fees + 88, net: expected.net + 1912 };
      }
      const event = paid(b.business, b.amount, b.fee);
      status(await c.post(packet.delivery, event, at));
      status(await c.post('retry-' + packet.delivery, event, at));
      const view = await compare(c, { ...expected, ...initial }, true);
      assert.equal(view.invoice_credit, zero);
    }
    t.check(name + ' matches prorated invoice, credit and membership', true);
  }
}

async function lastSeat(t) {
  const inventory = seats => system(t.base(), 'capacity/inventory', 'billing', { seats });
  assert.equal(status(await inventory(1)).reserved, 0);
  const teams = await Promise.all(['left', 'right'].map(name => client(t, name)));
  const action = checkout('seat', subscribe(20), 2000, 2000);
  const contenders = await Promise.all(teams.map(c => c.owner(action)));
  assert.deepEqual(contenders.map(r => r.status).sort(), [200, 409]);
  const index = contenders.findIndex(r => r.status === 200);
  const winner = teams[index];
  const loser = teams[1 - index];
  status(await inventory(0), 409);
  const event = paid('seat', 2000, 88);
  const retry = status(await winner.owner(action));
  assert.equal(retry.invoices.length, 1);
  status(await winner.owner({ ...action, expected_grant: usd(4000) }), 409);
  status(await loser.post('wrong', event), 409);
  const paidTwice = await Promise.all(['a','b'].map(id => winner.post(id, event)));
  for (const response of paidTwice) assert.equal(status(response).monthly, usd(2000));
  const row = status(await winner.call('ledger/state'));
  assert.equal(row.entries.length, 1);
  assert.equal(status(await loser.call('ledger/state')).entries.length, 0);
  assert.equal(status(await inventory(1)).reserved, 1);
  t.check('two accounts, one seat, concurrent deliveries, exactly one posting', true);
  status(await winner.owner({ op: 'cancel', key: 'cancel' }));
  status(await winner.post('end', { op: 'boundary', key: 'next', end_ms: end }, end));
  status(await winner.call('recover', { user: 'owner' }));
  status(await winner.owner(action), 401);
  status(await winner.owner({ op: 'view' }), 401);
  assert.equal(status(await winner.owner({ op: 'view' }, end, 'owner', '1')).monthly, zero);
  t.check('account recovery invalidates the signed owner grant even on replay', true);
  assert.equal(status(await inventory(2)).reserved, 0);
  // A failure returns a unit. Even a signed late success cannot reclaim it.
  await loser.begin('vacated', subscribe(20));
  status(await loser.post('fail', { op: 'failed', key: 'vacated' }));
  assert.equal(status(await inventory(0)).reserved, 0);
  const late = status(await loser.post('late', paid('vacated', 2000, 88)));
  assert.deepEqual([late.review, late.monthly, late.stock.units], [true, zero, 0]);
  assert.equal(status(await inventory(2)).reserved, 0);
}

// The credit for a removed seat falls through the term. Ten seconds is enough to
// lose a cent that the amount due, always zero, cannot show.
async function confirmedCredit(t) {
  const c = await client(t, 'credit');
  await c.begin('opening', { ...subscribe(100), seats: 2 });
  status(await c.post('opening', paid('opening', 20000, 610)));
  const purchase = { kind: 'remove_seats', seats: 1 };
  const [shown, later] = [end - 1296264000, end - 1296254000];
  const quote = async at => status(await c.owner({ op: 'quote', purchase }, at)).quote;
  const first = await quote(shown);
  assert.deepEqual([first.due, first.offset, first.reclaim], [zero, usd(5001), usd(5252)]);
  const before = status(await c.owner({ op: 'view' }, later));
  const { expected_offset, ...older } = confirmed(first);
  const refused = [];
  for (const amounts of [confirmed(first), older]) {
    const reply = await c.owner({ op: 'checkout', key: 'remove', purchase, ...amounts }, later);
    refused.push(status(reply, 409).error);
  }
  assert.deepEqual(refused, ['billing_conflict', 'billing_conflict']);
  assert.deepEqual(status(await c.owner({ op: 'view' }, later)), before);
  const fresh = await quote(later);
  assert.deepEqual([fresh.due, fresh.offset, fresh.reclaim], [zero, usd(5000), usd(5252)]);
  const action = { op: 'checkout', key: 'remove', purchase, ...confirmed(fresh) };
  for (const at of [later, end - day]) {
    const v = status(await c.owner(action, at));
    assert.deepEqual([v.seats, v.invoice_credit, v.invoices.length], [1, fresh.offset, 2]);
  }
  t.check('a removed seat records the confirmed credit or asks for a new quote', true, { shown: first.offset, recorded: fresh.offset });
}

// On the real clock, these seats move the amount due by a cent every 80, 40, 20 or
// 10 ms. Some quotes pass the first check, reserve their seats and are refused by the
// second. The owner must then be able to confirm a new quote.
async function movedQuotes(t) {
  const inventory = async () => status(await system(t.base(), 'capacity/inventory', 'billing', { seats: 2000 })).reserved;
  const others = await inventory();
  const c = await client(t, 'moved');
  await c.begin('opening', subscribe(2000));
  status(await c.post('opening', paid('opening', 200000, 5830)));
  let moved = 0;
  for (let i = 0; i < 120; i++) {
    const key = 'add' + i;
    const purchase = { kind: 'add_seats', seats: 162 * 2 ** (i % 4) };
    const { quote } = status(await c.owner({ op: 'quote', purchase }, null));
    const reply = await c.owner({ op: 'checkout', key, purchase, ...confirmed(quote) }, null);
    if (reply.status === 200) {
      status(await c.post('unpaid' + i, { op: 'failed', key }));
    } else {
      assert.equal(status(reply, 409).error, 'billing_conflict');
      moved++;
    }
    assert.equal(await inventory(), others + 1);
  }
  t.check('a quote that moved during checkout leaves no seat behind', moved > 0, { moved });
}

// Every term here fits the limit of one payment. Only their sum passes it.
async function lifetime(t) {
  status(await system(t.base(), 'capacity/inventory', 'billing', { seats: 4000 }));
  const c = await client(t, 'lifetime');
  const seats = 3000, due = 600_000_000, fee = 500_000_000, monthly = 675_000_000;
  let at = start;
  for (let n = 1; n <= 3; n++) {
    const key = 'term' + n;
    await c.begin(key, { ...subscribe(2000), seats }, at);
    const event = paid(key, due, fee);
    for (const delivery of ['paid', 'replay']) status(await c.post(delivery + n, event, at));
    await compare(c, { monthly, wallet: 0, gross: n * due, fees: n * fee, refunds: 0, net: n * (due - fee), pending_net: 0, suspense: 0, seats }, true);
    status(await c.owner({ op: 'cancel', key: 'cancel' + n }, at));
    const next = at + 30 * day;
    status(await c.post('end' + n, { op: 'boundary', key: 'boundary' + n, end_ms: next }, next));
    at = next;
  }
  const { entries } = status(await c.call('ledger/state'));
  assert.equal(entries.length, 6);
  t.check('lifetime totals past 9,223,372.04 dollars still post each paid order once', true);
}

// One account file, edited only while its writer is stopped.
function edit(rt, account, sql) {
  let edited = 0;
  for (const file of rt.sqliteFiles()) {
    const db = new DatabaseSync(file);
    try {
      if (db.prepare("SELECT 1 FROM sqlite_master WHERE name='access_account'").get() &&
          db.prepare('SELECT account FROM access_account').get()?.account === account) {
        db.exec(sql);
        edited++;
      }
    } finally { db.close(); }
  }
  assert.equal(edited, 1);
}

// A later release may rename its tables. This Worker must say that it cannot read
// the account, and must leave the file as it found it.
async function laterSchema(t) {
  const c = await client(t, 'later');
  await c.begin('buy', topup(20000));
  status(await c.post('first', paid('buy', 20000, 610)));
  const before = status(await c.call('ledger/state'));
  const change = async sql => {
    t.rt.kill();
    await sleep(400);
    edit(t.rt, c.account, sql);
    await t.rt.start();
  };
  await change("UPDATE gateway_meta SET v='3' WHERE k='schema'; ALTER TABLE entry RENAME TO posting; ALTER TABLE member RENAME TO person;");
  const refused = [];
  for (const reply of [await c.call('ledger/state'), await c.owner({ op: 'view' }), await c.post('second', paid('buy', 20000, 610)),
    await user(t.base(), '/v1/balance', c.token, undefined, 'GET')]) refused.push([reply.status, reply.json?.error]);
  await change("ALTER TABLE person RENAME TO member; ALTER TABLE posting RENAME TO entry; UPDATE gateway_meta SET v='2+billing-v1' WHERE k='schema' AND v='3';");
  assert.deepEqual(refused, Array(4).fill([503, 'schema_mismatch']));
  assert.deepEqual(status(await c.call('ledger/state')).entries, before.entries);
  t.check('a later schema with renamed tables is refused with schema_mismatch and left unchanged', true);
}

// Test an isolated restore and replay. The old schema-2 writer must stay offline
// after any billing mutation, even when balances returned to their starting value.
async function rollback(t) {
  const c = await client(t, 'restore');
  const rt = t.rt;
  const saved = rt.persist;
  const copy = saved + '-billing-recovery';
  const guard = () => scan(rt.persist, { accounts: [c.account], pots: [] });
  const stop = async () => { rt.kill(); await sleep(400); };
  const apply = async () => {
    await c.begin('buy', topup(20000));
    status(await c.post('first', paid('buy', 20000, 610)));
    status(await c.post('duplicate', paid('buy', 20000, 610)));
    const ledger = status(await c.call('ledger/state'));
    assert.equal(ledger.entries.length, 1);
    assert.equal(ledger.balance.wallet, usd(20400));
    status(await c.call('downgrade/check'), 409);
    return ledger.balance;
  };
  status(await c.call('downgrade/check'));
  await stop();
  fs.cpSync(saved, copy, { recursive: true });
  try {
    await rt.start();
    const before = await apply();
    await stop();
    assert.ok(guard().unsafe.some(o => o.name === c.account && o.problems.some(p => p.includes('2+billing-v1'))));
    rt.persist = copy;
    await rt.start();
    assert.equal(status(await c.call('ledger/state')).balance.wallet, zero);
    assert.deepEqual(await apply(), before);
    await stop();
    edit(rt, c.account, "DELETE FROM gateway_meta WHERE k='billing_post'");
    await rt.start();
    assert.equal(status(await c.call('ledger/state'), 503).error, 'schema_mismatch');
  } finally {
    await stop();
    rt.persist = saved;
    fs.rmSync(copy, { recursive: true, force: true });
    await rt.start();
  }
  assert.equal(status(await c.call('ledger/state')).balance.wallet, usd(20400));
  t.check('rollback guard, restore, replay, truncated checkpoint refusal and recovery', true);
}

export async function billing(t) {
  for (const { packet, expected } of rows) assert.equal(signed(packet), expected.status !== 'invalid_signature');
  t.check('signed CommerceProof inputs, including altered and absent signatures', true, rows.length);
  await lastSeat(t);
  await tiers(t);
  await callbacks(t);
  await reloads(t);
  await upgrades(t);
  await sharedBalance(t);
  await prorations(t);
  await movedQuotes(t);
  await confirmedCredit(t);
  await lifetime(t);
  await laterSchema(t);
  await rollback(t);
}
