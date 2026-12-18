import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';
import { fixtures, version, openapi, parseCatalog } from '../../../packages/contract/index.js';
import { createBillingClient, createBillingReader } from './web/billing-wire.ts';
import { makeSale, delivery } from './stripe-fixtures.mjs';
import { runtime } from './stripe-runtime.mjs';

const labels = keys => Object.fromEntries(keys.split(' ').map(key => [key, key]));
const read = createBillingReader(parseCatalog(fixtures[version]['catalog.json']), openapi.components.schemas.Amount.pattern,
  labels('subscribe add_seats remove_seats upgrade renew topup reload'), labels('pending paid failed refunded review'));

// Hosted Core exercises the Web signer and decoder byte-for-byte. The paired
// entrypoint instead passes the owner page's actual loader and form action.
function wireOwner({ env, session, account, by }) {
  const call = createBillingClient(env, session);
  return async (action, revision) => {
    const response = await call(account, by, action, revision);
    assert.equal(response.status, 200, action.op + ' HTTP ' + response.status);
    const view = read(await response.json(), account, action);
    if (action.op === 'view' || action.op === 'quote') return view;
    return { accepted: action.op, key: action.key };
  };
}

const plans = [
  [2000, 2000, 88], [10000, 10500, 320], [25000, 26800, 755],
  [50000, 54500, 1480], [100000, 111000, 2930], [200000, 225000, 5830],
].map(([cents, grant, fee]) => ({ cents, grant, fee, tier: 'usd' + cents / 100, tag: 'plan' + cents }));
const extraSeat = { ...plans[0], tag: 'extra' };
const wallet = { cents: 20000, grant: 20400, fee: 610, tag: 'wallet' };
const cases = [...plans, wallet, { cents: 1000000, grant: 1250000, fee: 29030, tag: 'large' }, { ...wallet, tag: 'early' }];
const usd = cents => (BigInt(cents) / 100n) + '.' + String(cents % 100).padStart(2, '0') + '0000000000';
const pico = cents => String(BigInt(cents) * 10000000000n);
const accountFor = row => 'm7_' + row.tag;
const notice = (sale, type, tag) => delivery(sale, type, 'evt_' + sale.link.account + '_' + tag);

async function begin(rt, row, makeOwner) {
  const account = accountFor(row);
  await rt.system(account, 'create', { kind: 'team', owner: 'owner', name: 'Fictional test team' });
  const call = rt.owner(account, makeOwner);
  const purchase = row.tier ? { kind: 'subscribe', tier: row.tier, seats: 1 } : { kind: 'topup', amount: usd(row.cents) };
  const { quote, revision } = await call({ op: 'quote', purchase });
  assert.deepEqual([quote.due, quote.grant, quote.reclaim], [usd(row.cents), usd(row.grant), usd(0)]);
  const key = randomUUID();
  const result = await call({ op: 'checkout', key, purchase, expected_due: quote.due,
    expected_grant: quote.grant, expected_reclaim: quote.reclaim }, revision);
  assert.deepEqual(result, { accepted: 'checkout', key });
  const sale = makeSale({ ...row, account, key });
  rt.publish(sale);
  const register = (link = sale.link, status) => rt.system(account, 'billing/stripe-link', link, status);
  const compare = async (state, settled = false) => {
    const v = await call({ op: 'view' });
    const l = await rt.system(account, 'ledger/state');
    const cash = await rt.system(account, 'billing/report');
    const paid = state === 'paid' || state === 'refunded';
    const credit = state === 'paid' ? row.grant : 0;
    const gross = paid ? row.cents : 0, fee = paid ? row.fee : 0;
    const refund = state === 'refunded' ? row.cents : 0;
    const monthly = usd(row.tier ? credit : 0), wallet = usd(row.tier ? 0 : credit);
    assert.deepEqual([v.monthly, v.wallet, v.liability, l.balance.monthly, l.balance.wallet],
      [monthly, wallet, usd(credit), monthly, wallet]);
    assert.deepEqual([cash.gross, cash.fees, cash.refunds, cash.net_pico, cash.pending_net, cash.suspense_pico],
      [usd(gross), usd(fee), usd(refund), pico(gross - fee - refund), usd(settled ? 0 : gross - fee), '0']);
    assert.equal(l.entries.length, state === 'refunded' && row.tag !== 'early' ? 2 : Number(credit > 0));
    assert.equal(v.burst_enabled, false);
    assert.equal(v.invoices.length, 1);
    const [invoice] = v.invoices;
    assert.deepEqual([invoice.key, invoice.state, invoice.due, invoice.settled, invoice.refund],
      [key, state, usd(row.cents), settled, usd(refund)]);
    assert.equal(v.tier, credit && row.tier ? row.tier : null);
    if (v.tier) assert.equal(v.seats, 1);
    return v;
  };
  await compare('pending');
  return { account, call, register, compare, sale, row };
}

async function refusals(rt, c) {
  const { sale: s, register, compare } = c;
  const event = s.event;
  await rt.send(event, 401, { change: true });
  await rt.send(event, 401, { offset: -301 });
  await rt.send(event, 401, { extra: ',t=1' });
  await rt.send(event, 400, { raw: '{"id":"evt_a","id":"evt_b"}' });
  await rt.send({ ...event, livemode: true }, 409);
  await rt.send({ ...event, account: 'acct_elsewhere' }, 409);
  await rt.send(event, 409);
  await register({ ...s.link, invoice: undefined }, 400);
  await register({ ...s.link, customer: 'cus_elsewhere' }, 409);
  await register({ ...s.link, amount: usd(1) }, 409);
  await register();
  await register({ ...s.link, intent: 'pi_wrong' }, 409);
  await rt.system(c.account, 'billing/event', {
    delivery: 'evt_normalized', account: c.account, currency: 'USD', price_version: '2026-12-18',
    event: { op: 'paid', key: s.link.key, payment: s.link.intent, settled: true, amount: s.link.amount, fee: usd(c.row.fee) },
  }, 409);
  const controls = [
    ['account', { id: 'acct_elsewhere' }],
    ['webhook_endpoints/we_test', { status: 'disabled' }],
    ['events/' + event.id, { created: 1 }],
    ['customers/' + s.customer.id, { metadata: {} }],
    ['checkout/sessions/' + s.session.id, { invoice: null }],
    ['subscriptions/' + s.subscription.id, { customer: 'cus_other' }],
    ['subscriptions/' + s.subscription.id, { latest_invoice: 'in_other' }],
    ['subscriptions/' + s.subscription.id, { status: 'canceled' }],
    ['checkout/sessions/' + s.session.id, { payment_intent: 'pi_other' }],
    ['invoices/' + s.invoice.id, { amount_paid: s.link.quantity }],
    ['invoices/' + s.invoice.id, { lines: { ...s.invoice.lines, has_more: true } }],
    ['invoices/' + s.invoice.id, { lines: { ...s.invoice.lines, data: [{ ...s.invoice.lines.data[0], price: null }] } }],
    ['payment_intents/' + s.intent.id, { invoice: 'in_other' }],
    ['charges/' + s.charge.id, { payment_intent: 'pi_other' }],
    ['balance_transactions/' + s.balance.id, { net: -1 }],
    ['balance_transactions/' + s.balance.id, 503],
  ];
  for (const [path, patch] of controls) {
    const original = rt.records.get(path);
    rt.records.set(path, patch === 503 ? patch : { ...original, ...patch });
    await rt.send(event, patch === 503 ? 503 : 409);
    rt.records.set(path, original);
    await compare('pending');
  }
  console.log('M7 signature altered/stale/ambiguous=401 duplicate JSON=400 isolated link/API controls=409/503 expected credit=0 actual=0');
}

async function pay(rt, c) {
  const { sale: s, compare, register, row } = c;
  await register();
  rt.records.set('events/' + s.event.id, { ...structuredClone(s.event), pending_webhooks: 1 });
  await rt.send(notice(s, 'checkout.session.completed', 'checkout'), 200, { rotate: true });
  if (row.tier) await rt.send(notice(s, 'customer.subscription.updated', 'subscription'));
  await compare('pending');
  await Promise.all([rt.send(s.event, 200, { drop: true }), rt.send(notice(s, 'payment_intent.succeeded', 'intent'))]);
  await compare('paid');
  s.balance.status = 'available';
  await rt.send(notice(s, 'charge.updated', 'available'));
  const v = await compare('paid', true);
  console.log('M7 ' + row.tag + ' checkout=0 race expected/actual postings=1/1 expected/actual liability=' +
    usd(row.grant) + '/' + v.liability + ' gross=' + usd(row.cents) + ' fee=' + usd(row.fee) + ' net_pico=' + pico(row.cents - row.fee));
}

async function refund(rt, c, early) {
  const { sale: s, row, compare } = c;
  const { id, balance_transaction: tx } = s.refund;
  Object.assign(s.charge, { refunded: true, amount_refunded: row.cents, refunds: { object: 'list', has_more: false, data: [s.refund] } });
  rt.records.set('balance_transactions/' + tx, { id: tx, object: 'balance_transaction', livemode: false, currency: 'usd',
    source: id, amount: -row.cents, net: -row.cents, fee: 0, type: 'refund' });
  if (early) await rt.send(s.event, 409);
  await rt.send(notice(s, 'refund.created', 'returned'));
  await rt.send(notice(s, 'charge.refunded', 'refunded'));
  await rt.send(s.event);
  await compare('refunded', true);
  console.log('M7 ' + row.tag + ' refund expected/actual liability=0/0 net_pico=' + pico(-row.fee) + ' late paid=0');
}

// Only the internal scheduler can open a reload or advance the term. The
// processor path must still confirm each paid or failed invoice independently.
async function closeTerm(rt, { account, call, row, sale }) {
  const view = () => call({ op: 'view' });
  const schedule = (event, status) => rt.system(account, 'billing/event', {
    delivery: randomUUID(), account, event, currency: 'USD', price_version: '2026-12-18', clock_ms: event.end_ms,
  }, status);
  const configure = async () => call({ op: 'configure', key: randomUUID(), amount: usd(wallet.cents),
    cap: usd(wallet.cents) }, (await view()).revision);
  async function attempt(index) {
    const key = randomUUID();
    await schedule({ op: 'trigger', key });
    const refill = makeSale({ ...wallet, account, key, tag: row.tag + '_reload' + index });
    rt.publish(refill);
    await rt.system(account, 'billing/stripe-link', refill.link);
    return refill;
  }
  await configure();
  for (let i = 1; i <= 3; i++) {
    const failed = await attempt(i);
    Object.assign(failed.session, { payment_status: 'unpaid' });
    Object.assign(failed.invoice, { paid: false, status: 'open', amount_paid: 0, amount_remaining: wallet.cents });
    Object.assign(failed.intent, { status: 'requires_payment_method', amount_received: 0 });
    await rt.send(notice(failed, 'invoice.payment_failed', 'failed' + i));
    await rt.send(notice(failed, 'payment_intent.payment_failed', 'retry' + i));
    const v = await view();
    assert.deepEqual([v.wallet, v.reload.spent, v.reload.declines, v.reload.enabled], [usd(0), usd(0), i, i < 3]);
    assert.equal((await rt.system(account, 'billing/report')).gross, usd(row.cents));
  }
  assert.equal((await schedule({ op: 'trigger', key: randomUUID() }, 409)).error, 'reload_disabled');
  await configure();
  const refill = await attempt(4);
  refill.balance.status = 'available';
  await rt.send(refill.event);
  await rt.send(notice(refill, 'payment_intent.succeeded', 'refill'));
  const paid = await view();
  assert.deepEqual([paid.reload.spent, paid.reload.cap, paid.wallet, paid.monthly, paid.liability],
    [usd(wallet.cents), usd(wallet.cents), usd(wallet.grant), usd(row.grant), usd(row.grant + wallet.grant)]);
  const end = { op: 'boundary', key: randomUUID(), end_ms: paid.renew_at_ms };
  await schedule(end);
  await schedule(end);
  await rt.send(sale.event);
  await rt.send(refill.event);
  const v = await view();
  assert.deepEqual([v.tier, v.monthly, v.wallet, v.liability, v.reload.enabled], [null, usd(0), usd(wallet.grant), usd(wallet.grant), false]);
  const l = await rt.system(account, 'ledger/state');
  assert.deepEqual([l.balance.monthly, l.balance.wallet, l.entries.length], [v.monthly, v.wallet, 3]);
  const report = await rt.system(account, 'billing/report');
  const gross = row.cents + wallet.cents, fees = row.fee + wallet.fee;
  assert.deepEqual([report.gross, report.fees, report.net_pico, report.pending_net, report.suspense_pico],
    [usd(gross), usd(fees), pico(gross - fees), usd(0), '0']);
  console.log('M7 ' + row.tier + ' declines=3 cap=200 after cancellation monthly/wallet expected=0/204 actual=' + v.monthly + '/' + v.wallet);
}

async function addSeat(rt, makeOwner) {
  const c = await begin(rt, extraSeat, makeOwner);
  await pay(rt, c);
  const { account, call, sale } = c;
  const before = await call({ op: 'view' });
  const purchase = { kind: 'add_seats', seats: 1 };
  const { quote, revision } = await call({ op: 'quote', purchase });
  // Within the first 1/2000 of a 30-day term, an additional $20
  // seat rounds up to $20. The remaining grant rounds down to $19.99.
  const elapsed = before.as_of_ms + 30 * 86400000 - before.renew_at_ms;
  assert.ok(elapsed > 0 && elapsed < 30 * 86400000 / 2000);
  assert.deepEqual([quote.due, quote.grant], [usd(2000), usd(1999)]);
  const key = randomUUID();
  await call({ op: 'checkout', key, purchase, expected_due: quote.due,
    expected_grant: quote.grant, expected_reclaim: quote.reclaim }, revision);
  const addition = makeSale({ ...extraSeat, account, key, tag: 'addition', subscription: sale.subscription.id });
  addition.balance.status = 'available';
  rt.publish(addition);
  await rt.system(account, 'billing/stripe-link', addition.link);
  await rt.send(addition.event, 409);
  const unchanged = await call({ op: 'view' });
  assert.deepEqual([unchanged.seats, unchanged.monthly], [1, usd(2000)]);
  addition.subscription.items.data[0].quantity = 2;
  await Promise.all([rt.send(addition.event), rt.send(notice(addition, 'payment_intent.succeeded', 'added'))]);
  await rt.reopen();
  await rt.send(sale.event);
  await rt.send(addition.event);
  const v = await call({ op: 'view' });
  const ledger = await rt.system(account, 'ledger/state');
  const cash = await rt.system(account, 'billing/report');
  assert.deepEqual([v.seats, v.monthly, v.liability, ledger.entries.length, ledger.balance.monthly],
    [2, usd(3999), usd(3999), 2, usd(3999)]);
  assert.deepEqual([cash.gross, cash.fees, cash.net_pico], [usd(4000), usd(176), pico(3824)]);
  console.log('M7 add seat wrong quantity=409 old invoice replay seats=2 postings=2 expected/actual monthly=39.99/' + v.monthly);
}

export async function runPaired(makeOwner) {
  const rt = runtime(plans.map(p => p.tier), [...cases, extraSeat].map(accountFor));
  try {
    await rt.start();
    await rt.system('billing', 'capacity/inventory', { seats: 6 });
    const first = await begin(rt, plans[0], makeOwner);
    await rt.reopen('save');
    await refusals(rt, first);
    await pay(rt, first);
    await rt.system(first.account, 'downgrade/check', {}, 409);
    await rt.reopen('damage', first.account);
    assert.equal((await rt.system(first.account, 'ledger/state', {}, 503)).error, 'schema_mismatch');
    await rt.reopen('restore');
    first.sale.balance.status = 'pending';
    await first.compare('pending');
    await rt.send(first.sale.event, 409);
    await pay(rt, first);
    console.log('M7 downgrade=409 damaged link checkpoint=503 restored v1 pending=0 reprocessed postings=1');
    const paid = [first];
    for (const row of cases.slice(1, -1)) {
      const c = await begin(rt, row, makeOwner);
      await pay(rt, c);
      paid.push(c);
    }
    await rt.reopen();
    for (const c of paid) {
      await rt.send(c.sale.event);
      await rt.send(notice(c.sale, 'invoice.paid', 'late'));
      const v = await c.compare('paid', true);
      if (c.row.tier) {
        await c.call({ op: 'cancel', key: randomUUID() }, v.revision);
        await rt.send(c.sale.event);
        assert.equal((await c.compare('paid', true)).cancel_at_end, true);
      }
    }
    const stock = await rt.system('billing', 'capacity/inventory', { seats: 6 });
    assert.equal(stock.reserved, 6);
    console.log('M7 reopened replay and cancellation expected/actual reserved=6/6 one grant per payment');
    for (const c of paid.filter(c => c.row.tier)) await closeTerm(rt, c);
    assert.equal((await rt.system('billing', 'capacity/inventory', { seats: 6 })).reserved, 0);
    await refund(rt, paid.find(c => c.row.tag === 'wallet'), false);
    const early = await begin(rt, cases.at(-1), makeOwner);
    await early.register();
    early.sale.balance.status = 'available';
    await refund(rt, early, true);
    await addSeat(rt, makeOwner);
  } finally { await rt.close(); }
}

if (import.meta.main) await runPaired(wireOwner);
