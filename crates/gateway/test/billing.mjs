// Only fictional signed examples. Compare each notification with the independent
// CommerceProof oracle, the owner's Rust view, the cash report and the M1 ledger.
import assert from 'node:assert/strict';
import { createHmac } from 'node:crypto';
import fs from 'node:fs';
import { DatabaseSync } from 'node:sqlite';
import { BILLING_OWNER_KEY, provision, sleep, system, user } from './runtime.mjs';
import { scan } from './guard.mjs';

const day = 86_400_000;
const start = 1_897_776_000_000;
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
const checkout = (key, purchase, due, grant) => ({
  op: 'checkout', key, purchase, expected_due: usd(due), expected_grant: usd(grant), expected_reclaim: zero,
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
  const account = t.acct(name);
  const by = 'owner';
  const token = await provision(t.base(), account, { owner: by, kind: 'team' });
  const call = (path, body = {}, options) => system(t.base(), path, account, body, options);
  const owner = (action, clock_ms = start, who = by) =>
    call('billing/owner', { by: who, action, clock_ms }, { key: BILLING_OWNER_KEY });
  const envelope = (delivery, event, clock_ms) =>
    ({ account, currency: 'USD', price_version: '2026-12-18', clock_ms, event, delivery });
  const post = (delivery, event, now = start, opts) => call('billing/event', envelope(delivery, event, now), opts);
  const begin = async (key, purchase, now = start) => {
    const { quote } = status(await owner({ op: 'quote', purchase }, now));
    return status(await owner({ op: 'checkout', key, purchase, expected_due: quote.due,
      expected_grant: quote.grant, expected_reclaim: quote.reclaim }, now));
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
  assert.equal(status(await inventory(2)).reserved, 0);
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
    for (const file of rt.sqliteFiles()) {
      const db = new DatabaseSync(file);
      try {
        if (db.prepare("SELECT 1 FROM sqlite_master WHERE name='access_account'").get() &&
            db.prepare('SELECT account FROM access_account').get()?.account === c.account) {
          db.exec("DELETE FROM gateway_meta WHERE k='billing_post'");
        }
      } finally { db.close(); }
    }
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
  await rollback(t);
}
