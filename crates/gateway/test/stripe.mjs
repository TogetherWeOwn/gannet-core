import assert from 'node:assert/strict';
import { randomUUID } from 'node:crypto';
import { setTimeout as sleep } from 'node:timers/promises';
import { fixtures, version, openapi, parseCatalog } from '../../../packages/contract/index.js';
import { createBillingClient, createBillingReader } from './web/billing-wire.ts';
import { makeSale, delivery, refundsOf, reassign } from './stripe-fixtures.mjs';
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
const expired = { ...plans[0], tag: 'expired' };
const successor = { ...plans[0], tag: 'successor' };
const lapsed = { ...plans[0], tag: 'lapsed' };
const wallet = { cents: 20000, grant: 20400, fee: 610, tag: 'wallet' };
const returned = { ...wallet, tag: 'returned' };
const bystander = { ...wallet, tag: 'bystander' };
const undone = { ...wallet, tag: 'undone' };
const hidden = { ...wallet, tag: 'hidden' };
const unmoved = { ...wallet, tag: 'unmoved' };
const rival = { ...wallet, tag: 'rival' };
const sooner = { ...wallet, tag: 'sooner' };
const cases = [...plans, wallet, { cents: 1000000, grant: 1250000, fee: 29030, tag: 'large' }, { ...wallet, tag: 'early' }];
const usd = cents => (BigInt(cents) / 100n) + '.' + String(cents % 100).padStart(2, '0') + '0000000000';
const pico = cents => String(BigInt(cents) * 10000000000n);
const accountFor = row => 'm7_' + row.tag;
const notice = (sale, type, tag) => delivery(sale, type, 'evt_' + sale.link.account + '_' + tag);

// The owner confirms every amount the quote showed.
const confirmed = quote => ({
  expected_due: quote.due, expected_offset: quote.offset, expected_grant: quote.grant, expected_reclaim: quote.reclaim,
});

async function open(rt, row, makeOwner) {
  const account = accountFor(row);
  await rt.system(account, 'create', { kind: 'team', owner: 'owner', name: 'Fictional test team' });
  return { account, call: rt.owner(account, makeOwner) };
}

async function begin(rt, row, makeOwner, opened) {
  const { account, call } = opened ?? await open(rt, row, makeOwner);
  const purchase = row.tier ? { kind: 'subscribe', tier: row.tier, seats: 1 } : { kind: 'topup', amount: usd(row.cents) };
  const { quote, revision } = await call({ op: 'quote', purchase });
  assert.deepEqual([quote.due, quote.grant, quote.reclaim], [usd(row.cents), usd(row.grant), usd(0)]);
  const key = randomUUID(), order = { op: 'checkout', key, purchase, ...confirmed(quote) };
  const result = await call(order, revision);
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
  // The same order once more, by an owner of `rt.owner`.
  const resend = by => by(order, revision);
  return { account, call, register, compare, sale, row, resend };
}

async function refusals(rt, c) {
  const { sale: s, register, compare } = c;
  const event = s.event;
  await rt.send(event, 401, { change: true });
  await rt.send(event, 401, { offset: -301 });
  await rt.send(event, 401, { extra: ',t=1' });
  // No other key of this Worker opens this door, and neither does the account's own.
  for (const key of ['systemKey', 'webKey', 'ownerKey']) await rt.send(event, 401, { key: rt.shared[key] });
  await rt.user(c.account, '/v1/balance');
  for (const headers of [{}, { 'x-gannet-account': c.account }, { authorization: 'Bearer ' + rt.shared.keys.get(c.account + ' owner') }]) await rt.send(event, 401, { headers });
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
  await call({ op: 'checkout', key, purchase, ...confirmed(quote) }, revision);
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

// No payment can follow these records. Every one of them must agree.
function endUnpaid({ session, invoice, intent }) {
  Object.assign(session, { status: 'expired', payment_status: 'unpaid' });
  Object.assign(invoice, { status: 'void', paid: false, amount_paid: 0, amount_remaining: invoice.amount_due });
  Object.assign(intent, { status: 'canceled', amount_received: 0, latest_charge: null });
}

function succeed({ session, invoice, intent, charge }) {
  Object.assign(session, { status: 'complete', payment_status: 'paid' });
  Object.assign(invoice, { status: 'paid', paid: true, amount_paid: invoice.amount_due, amount_remaining: 0 });
  Object.assign(intent, { status: 'succeeded', amount_received: intent.amount, latest_charge: charge.id });
}

// An expired session alone proves nothing. Its seat and plan lock stay until the
// processor's own records rule out a payment, and they are returned only once.
async function expiry(rt, makeOwner) {
  const pool = seats => rt.system('billing', 'capacity/inventory', { seats });
  const occupied = (await pool(6)).reserved;
  const total = occupied + 1;
  const reserved = async () => (await pool(total)).reserved;
  const c = await begin(rt, expired, makeOwner);
  await c.register();
  const { sale: s, compare } = c;
  endUnpaid(s);
  s.subscription.status = 'incomplete_expired';
  const closed = notice(s, 'checkout.session.expired', 'expired');
  const at = {
    session: 'checkout/sessions/' + s.session.id, invoice: 'invoices/' + s.invoice.id,
    intent: 'payment_intents/' + s.intent.id, subscription: 'subscriptions/' + s.subscription.id,
  };
  const waiting = await open(rt, successor, makeOwner);
  const ambiguous = [
    ['session', { status: 'open' }], ['session', { status: 'complete', payment_status: 'paid' }], ['session', 503],
    ['invoice', { status: 'open' }], ['invoice', { status: 'uncollectible' }],
    ['invoice', { status: 'paid', paid: true, amount_paid: s.invoice.amount_due }], ['invoice', { amount_paid: 1 }], ['invoice', 503],
    ['intent', { status: 'requires_payment_method' }], ['intent', { status: 'processing' }],
    ['intent', { amount_received: 1 }], ['intent', { latest_charge: undefined }],
    ['intent', { latest_charge: s.charge.id }], ['intent', 503],
    ['subscription', { status: 'active' }], ['subscription', { status: 'incomplete' }], ['subscription', 503],
  ];
  for (const [name, patch] of ambiguous) {
    const original = rt.records.get(at[name]);
    rt.records.set(at[name], patch === 503 ? patch : { ...original, ...patch });
    await rt.send(closed, patch === 503 ? 503 : 409);
    rt.records.set(at[name], original);
    await compare('pending');
    assert.equal(await reserved(), total);
  }
  // A declined card leaves the session open for another attempt.
  const before = structuredClone([s.session, s.invoice, s.intent, s.subscription]);
  s.session.status = 'open';
  s.invoice.status = 'open';
  s.intent.status = 'requires_payment_method';
  s.subscription.status = 'incomplete';
  await rt.send(notice(s, 'invoice.payment_failed', 'declined'));
  await rt.send(notice(s, 'payment_intent.payment_failed', 'retryable'));
  await compare('pending');
  await assert.rejects(begin(rt, successor, makeOwner, waiting));
  assert.equal(await reserved(), total);
  [s.session, s.invoice, s.intent, s.subscription].forEach((record, i) => Object.assign(record, before[i]));
  console.log('M7 expired checkout ambiguous records=' + ambiguous.length + ' declines=2 expected/actual reserved=' + total + '/' + total + ' order=pending');

  await rt.send(closed, 200, { drop: true });
  await rt.reopen();
  await rt.send(closed);
  await Promise.all([rt.send(notice(s, 'invoice.voided', 'voided')), rt.send(notice(s, 'customer.subscription.deleted', 'ended')),
    rt.send(notice(s, 'payment_intent.canceled', 'canceled'))]);
  await compare('failed');
  assert.equal(await reserved(), occupied);
  const next = await begin(rt, successor, makeOwner, waiting);
  assert.equal(await reserved(), total);
  await rt.send(closed);
  await pay(rt, next);
  assert.equal(await reserved(), total);
  console.log('M7 unpaid expiry, lost reply, reopened replay and 3 other notices released=1 last seat claimed by another account');

  succeed(s);
  await Promise.all([rt.send(s.event), rt.send(notice(s, 'payment_intent.succeeded', 'late'))]);
  await rt.send(closed, 409);
  await suspended(rt, c, expired.cents);
  assert.equal(await reserved(), total);
  console.log('M7 payment after expiry review=true grants=0 reserved=' + total + '/' + total);
  await resume(rt, next, () => pool(total + 1));
}

async function suspended(rt, { account, call }, cents) {
  const v = await call({ op: 'view' });
  const cash = await rt.system(account, 'billing/report');
  assert.deepEqual([v.review, cash.suspense_pico], [true, pico(cents)]);
  return v;
}

// An unpaid addition or upgrade returns the plan it started from.
async function resume(rt, c, grow) {
  const { account, call, sale } = c;
  const view = () => call({ op: 'view' });
  const subscription = sale.subscription.id;
  const { reserved } = await grow();
  const start = async (purchase, tag) => {
    const { quote, revision } = await call({ op: 'quote', purchase });
    const key = randomUUID();
    await call({ op: 'checkout', key, purchase, ...confirmed(quote) }, revision);
    const cents = Number(BigInt(quote.due.replace('.', '')) / 10000000000n);
    const tier = purchase.tier ?? c.row.tier;
    const change = makeSale({ account, key, tier, cents, fee: 88, tag: 'successor_' + tag, subscription });
    // Until it is paid, the processor still bills the plan the account already has.
    Object.assign(change.subscription, { latest_invoice: sale.invoice.id, metadata: sale.subscription.metadata });
    change.subscription.items = structuredClone(sale.subscription.items);
    rt.publish(change);
    await rt.system(account, 'billing/stripe-link', change.link);
    return { ...change, cents, quote };
  };
  const addition = { kind: 'add_seats', seats: 1 }, upgrade = { kind: 'upgrade', tier: 'usd100' };
  const original = await view();
  for (const [purchase, tag] of [[addition, 'add'], [upgrade, 'upgrade']]) {
    const change = await start(purchase, tag);
    await assert.rejects(call({ op: 'quote', purchase: upgrade }));
    endUnpaid(change);
    const notify = notice(change, 'checkout.session.expired', tag);
    const [item] = change.subscription.items.data;
    item.quantity = 2;
    await rt.send(notify, 409);
    item.quantity = 1;
    await Promise.all([rt.send(notify), rt.send(notice(change, 'invoice.voided', tag + '_void'))]);
    const v = await view();
    assert.deepEqual([v.tier, v.seats, v.monthly, v.review], [original.tier, 1, original.monthly, false]);
    assert.equal((await grow()).reserved, reserved);
    if (tag === 'add') c.late = change;
  }
  const paid = await start(upgrade, 'resumed');
  Object.assign(paid.subscription, { latest_invoice: paid.invoice.id, metadata: paid.invoice.metadata });
  paid.subscription.items.data[0].price = paid.invoice.lines.data[0].price;
  await rt.send(paid.event);
  const upgraded = await view();
  assert.deepEqual([upgraded.tier, upgraded.seats], ['usd100', 1]);
  // The subscription has moved on, but a late payment is still recorded.
  succeed(c.late);
  await rt.send(c.late.event);
  const v = await suspended(rt, c, c.late.cents);
  assert.deepEqual([v.tier, v.seats, v.monthly], ['usd100', 1, upgraded.monthly]);
  assert.equal((await grow()).reserved, reserved);
  console.log('M7 unpaid addition and upgrade released=1 each, next upgrade paid, late addition payment review=true seats=1');
}

// A renewal that nobody paid ends the plan only after the processor has ended the
// subscription. Its seat is then returned once, and the owner can subscribe again.
async function lapse(rt, makeOwner) {
  const reserved = async () => (await rt.system('billing', 'capacity/inventory', { seats: 6 })).reserved;
  const occupied = await reserved();
  const c = await begin(rt, lapsed, makeOwner);
  await pay(rt, c);
  const { account, call, sale } = c;
  const view = () => call({ op: 'view' });
  const { renew_at_ms: end } = await view();
  const key = randomUUID();
  await rt.system(account, 'billing/event', { delivery: randomUUID(), account, currency: 'USD', price_version: '2026-12-18',
    event: { op: 'boundary', key, end_ms: end }, clock_ms: end });
  const renewal = makeSale({ ...lapsed, account, key, tag: 'lapsed_renewal', subscription: sale.subscription.id });
  endUnpaid(renewal);
  renewal.subscription.status = 'past_due';
  rt.publish(renewal);
  await rt.system(account, 'billing/stripe-link', renewal.link);
  const order = async () => {
    const v = await view();
    return [v.invoices.find(i => i.key === key).state, v.tier, v.review, await reserved()];
  };
  await rt.send(notice(renewal, 'invoice.voided', 'lapsed_void'));
  assert.deepEqual(await order(), ['pending', lapsed.tier, false, occupied + 1]);
  renewal.subscription.status = 'canceled';
  const ended = notice(renewal, 'customer.subscription.deleted', 'lapsed_end');
  await rt.send(ended, 200, { drop: true });
  await rt.reopen();
  await Promise.all([rt.send(ended), rt.send(notice(renewal, 'payment_intent.canceled', 'lapsed_intent'))]);
  assert.deepEqual(await order(), ['failed', null, false, occupied]);
  const { quote } = await call({ op: 'quote', purchase: { kind: 'subscribe', tier: lapsed.tier, seats: 1 } });
  assert.equal(quote.due, usd(lapsed.cents));
  console.log('M7 unpaid renewal past_due=pending canceled=failed expected/actual reserved=' + occupied + '/' + await reserved() + ' new plan quoted');
}

async function order(rt, { account, call }, tag) {
  const purchase = { kind: 'topup', amount: usd(wallet.cents) };
  const { quote, revision } = await call({ op: 'quote', purchase });
  const key = randomUUID();
  await call({ op: 'checkout', key, purchase, ...confirmed(quote) }, revision);
  const sale = makeSale({ ...wallet, account, key, tag });
  sale.balance.status = 'available';
  rt.publish(sale);
  await rt.system(account, 'billing/stripe-link', sale.link);
  return sale;
}

async function fund(rt, c, tag) {
  const sale = await order(rt, c, tag);
  await rt.send(sale.event);
  return sale;
}

// The charge shows what the processor returned. That total stops new spend even when
// its refund notices are late, incomplete or out of order, until they explain all of it.
async function unmatched(rt, makeOwner) {
  const c = await open(rt, returned, makeOwner), other = await open(rt, bystander, makeOwner);
  const sale = await fund(rt, c, 'returned');
  await fund(rt, c, 'kept');
  await fund(rt, other, 'bystander');
  const hold = (id, request, status) => rt.user(id, '/v1/ledger/hold',
    { request, item: { kind: 'machine', size: 'default' }, max: usd(100) }, status);
  const release = (id, request) => rt.system(id, 'ledger/release', { request, event: 'no-work-' + request });
  let attempts = 0;
  const check = async (suspense, state = 'paid', credit = 40800) => {
    const v = await c.call({ op: 'view' });
    const cash = await rt.system(c.account, 'billing/report');
    const { balance } = await rt.system(c.account, 'ledger/state');
    assert.deepEqual([v.review, cash.suspense_pico, v.liability, v.invoices.find(i => i.key === sale.link.key).state],
      [suspense !== 0, pico(suspense), usd(credit), state]);
    assert.equal(v.wallet, balance.wallet);
    const request = 'spend-' + attempts++;
    if (suspense === 0) {
      await hold(c.account, request);
      await release(c.account, request);
    } else {
      assert.equal((await hold(c.account, request, 409)).error, 'billing_reconciliation');
      await assert.rejects(c.call({ op: 'quote', purchase: { kind: 'topup', amount: usd(wallet.cents) } }));
    }
    await hold(other.account, request);
    await release(other.account, request);
    return cash;
  };
  const show = cents => Object.assign(sale.charge, { amount_refunded: cents, refunded: cents === wallet.cents });
  const part = (cents, n) => {
    const refund = { ...sale.refund, id: sale.refund.id + '_' + n, amount: cents, balance_transaction: 'txn_part_' + n };
    rt.records.set('refunds/' + refund.id, refund);
    rt.records.set('balance_transactions/' + refund.balance_transaction, { id: refund.balance_transaction,
      object: 'balance_transaction', livemode: false, currency: 'usd', source: refund.id, amount: -cents, net: -cents, fee: 0, type: 'refund' });
    return refund;
  };
  const parts = [part(5000, 0), part(15000, 1)];
  const said = (n, tag) => delivery({ ...sale, refund: parts[n] }, 'refund.created', 'evt_part_' + n + tag);

  await hold(c.account, 'in-flight');
  await check(0);
  // A failed or contradictory read of the charge proves nothing.
  const late = notice(sale, 'invoice.paid', 'late');
  show(5000);
  const charge = 'charges/' + sale.charge.id;
  for (const [record, status] of [[503, 503], [{ ...sale.charge, payment_intent: 'pi_other' }, 409], [{ ...sale.charge, refunded: true }, 409]]) {
    rt.records.set(charge, record);
    await rt.send(late, status);
    rt.records.set(charge, sale.charge);
    await check(0);
  }
  await rt.send(late, 409);
  await check(-5000);
  await release(c.account, 'in-flight');
  // The total counts even when the event that carried it cannot be read in full.
  show(wallet.cents);
  Object.assign(sale.charge, { refunds: { object: 'list', has_more: false, data: parts } });
  const both = notice(sale, 'charge.refunded', 'both');
  rt.records.set('balance_transactions/' + sale.balance.id, 503);
  await rt.send(both, 503);
  rt.records.set('balance_transactions/' + sale.balance.id, sale.balance);
  await check(-20000);
  await Promise.all([rt.send(both, 409), rt.send(late, 409)]);
  show(0);
  await rt.send(late, 409);
  show(wallet.cents);
  await rt.reopen();
  await check(-20000);

  await Promise.all([rt.send(said(1, 'a')), rt.send(said(1, 'b'))]);
  await check(-20000, 'review');
  await rt.send(said(0, 'a'), 200, { drop: true });
  await rt.reopen();
  await Promise.all([rt.send(said(0, 'a')), rt.send(said(0, 'b')), rt.send(said(1, 'c'))]);
  for (const event of [both, late, sale.event]) await rt.send(event);
  const cash = await check(0, 'refunded', 20400);
  assert.deepEqual([cash.gross, cash.fees, cash.refunds, cash.net_pico], [usd(40000), usd(1220), usd(20000), pico(18780)]);
  const { entries } = await rt.system(c.account, 'ledger/state');
  assert.equal(entries.filter(e => e.event_key.startsWith('billing ')).length, 3);
  console.log('M7 unmatched return 50, then 200 in two late refunds. New spend refused until both matched, across two restarts. Postings=3 other account unaffected');
}

// A refund can fail after it was counted. The processor's complete list of refunds must name it and
// show the transaction that took the money back. A smaller total by itself restores nothing.
async function failedRefund(rt, makeOwner) {
  const c = await open(rt, undone, makeOwner);
  const sale = await fund(rt, c, 'undone');
  await fund(rt, c, 'undone_kept');
  const refunds = refundsOf(sale, rt.records);
  let orders = 2, attempts = 0;
  const check = async ({ suspense = 0, refunded = 0, orders: credited = orders, state = 'paid', of = sale }) => {
    const v = await c.call({ op: 'view' });
    const cash = await rt.system(c.account, 'billing/report');
    const { balance, entries } = await rt.system(c.account, 'ledger/state');
    assert.deepEqual([v.review, cash.suspense_pico, cash.refunds, cash.fees, cash.net_pico, v.wallet, v.invoices.find(i => i.key === of.link.key).state],
      [suspense !== 0, pico(suspense), usd(refunded), usd(orders * wallet.fee), pico(orders * (wallet.cents - wallet.fee) - refunded), usd(credited * wallet.grant), state]);
    assert.equal(balance.wallet, v.wallet);
    const request = 'undone-' + attempts++;
    const hold = { request, item: { kind: 'machine', size: 'default' }, max: usd(100) };
    const answer = await rt.user(c.account, '/v1/ledger/hold', hold, suspense ? 409 : 200);
    if (suspense) assert.equal(answer.error, 'billing_reconciliation');
    else await rt.system(c.account, 'ledger/release', { request, event: 'no-work-' + request });
    return entries.filter(e => e.event_key.startsWith('billing ')).length;
  };

  // The charge shows a return, and its refund fails before any notice of it was accepted.
  const late = notice(sale, 'invoice.paid', 'undone');
  const stopped = async (end = refunds.fail, status) => {
    const refund = refunds.add(wallet.cents, status);
    await rt.send(late, 409);
    await check({ suspense: -wallet.cents });
    end(refund);
    return refund;
  };
  const lost = await stopped(), failed = refunds.notice(lost, 'refund.failed');
  await Promise.all([rt.send(failed), rt.send(failed), rt.send(refunds.notice(lost, 'refund.updated')), rt.send(late)]);
  await check({});

  const list = 'charges/' + sale.charge.id + '/refunds', out = 'balance_transaction', back = 'failure_balance_transaction';
  // Each case replaces some records. An undefined field is absent, which is not the same as null.
  const refuse = async (cases, events) => {
    for (const [why, changed] of Object.entries(cases)) {
      const real = Object.keys(changed).map(path => [path, rt.records.get(path)]);
      for (const event of events) {
        for (const [path, record] of Object.entries(changed)) rt.records.set(path, Array.isArray(record) ? [...record] : record);
        try { await rt.send(event, Object.values(changed).includes(503) ? 503 : 409); }
        catch (e) { throw new Error(why + ', ' + event.type, { cause: e }); }
      }
      for (const [path, record] of real) rt.records.set(path, record);
    }
    await rt.reopen();
    await check({ suspense: -wallet.cents });
  };
  const unclear = await stopped(), told = refunds.notice(unclear, 'refund.failed');
  const own = 'refunds/' + unclear.id, listed = rt.records.get(list), undo = 'balance_transactions/' + unclear[back], reversal = rt.records.get(undo);
  const row = patch => ({ [list]: { ...listed, data: [lost, { ...unclear, ...patch }] } }), record = patch => ({ [own]: { ...unclear, ...patch } });
  // Complete transactions of the same refund that only one of its two records names.
  for (const [id, as] of [['txn_out_twin', unclear[out]], ['txn_back_twin', unclear[back]]]) rt.records.set('balance_transactions/' + id, { ...rt.records.get('balance_transactions/' + as), id });
  const unproven = {
    'no list': { [list]: undefined }, 'list unavailable': { [list]: 503 }, 'more pages': { [list]: { ...listed, has_more: true } },
    'not listed': { [list]: { ...listed, data: [lost] } }, 'listed twice': { [list]: { ...listed, data: [lost, unclear, unclear] } },
    'listed as succeeded': row({ status: 'succeeded' }), 'unknown status': row({ status: 'unknown' }), 'other charge': row({ charge: 'ch_other' }), 'other amount': row({ amount: 1 }),
    'list without a way back': row({ [back]: null }), 'list without a way out': row({ [out]: null }),
    'no reversal': { [undo]: undefined }, 'reversal unavailable': { [undo]: 503 }, 'reversal of another refund': { [undo]: { ...reversal, source: 're_other' } },
    'reversal of another kind': { [undo]: { ...reversal, type: 'refund' } }, 'smaller reversal': { [undo]: { ...reversal, amount: 1, net: 1 } },
    'charge still counts it': { ['charges/' + sale.charge.id]: { ...sale.charge, amount_refunded: wallet.cents, refunded: true } },
    'list omits both transactions': row({ [out]: undefined, [back]: undefined }), 'list says no transactions': row({ [out]: null, [back]: null }),
    'record omits both transactions': record({ [out]: undefined, [back]: undefined }), 'record says no transactions': record({ [out]: null, [back]: null }),
    'both omit both transactions': { ...row({ [out]: undefined, [back]: undefined }), ...record({ [out]: undefined, [back]: undefined }) },
    'list names another way out': row({ [out]: 'txn_out_twin' }), 'list names another way back': row({ [back]: 'txn_back_twin' }),
    'record names another way out': record({ [out]: 'txn_out_twin' }), 'record names another way back': record({ [back]: 'txn_back_twin' }),
    'no record': { [own]: undefined }, 'record unavailable': { [own]: 503 }, 'record still succeeded': record({ status: 'succeeded' }), 'record of another amount': record({ amount: 1 }),
  };
  // The notice of the failure names both transactions, and every record says that nothing moved.
  // It is refused. A later notice does not say what the first one said, but the records have not
  // explained it either.
  const nothing = { [out]: null, [back]: null };
  const denied = { ...row(nothing), ...record(nothing) };
  const later = ['invoice.paid', 'charge.updated', 'charge.refunded'].map(type => notice(sale, type, 'undone_' + type.replace('.', '_')));
  await refuse({ 'notice names both, records say nothing moved': denied }, [told]);
  await refuse({ 'the notice before named both, records say nothing moved': denied }, later);
  // The notice of the failure asks for the list. So does a payment notice that comes later.
  await refuse(unproven, [told, late]);
  const twin = refunds.notice(unclear, 'refund.failed', '_twin');
  twin.data.object[back] = 'txn_back_twin';
  await refuse({ 'notice names another way back': {} }, [twin]);

  // The Worker reads the same refund more than once for one notice, and the answers differ.
  // Whatever the last ones say, the first one is not forgotten.
  const absent = { [out]: undefined, [back]: undefined }, stands = { status: 'succeeded', [back]: null };
  const then = (first, last) => ({ [own]: [first, last].map(patch => ({ ...unclear, ...patch })), ...row(last) });
  const vague = refunds.notice(unclear, 'refund.updated', '_vague');
  Object.assign(vague.data.object, { status: 'pending', ...nothing });
  const total = { ...sale.charge, amount_refunded: wallet.cents, refunded: true };
  const changing = {
    'record names both, then nothing moved': then({}, nothing), 'record says nothing moved, then names both': then(nothing, {}),
    'record omits both, then names both': then(absent, {}), 'record omits both, then nothing moved': then(absent, nothing),
    'record names another way back first': then({ [back]: 'txn_back_twin' }, {}), 'record names another way out first': then({ [out]: 'txn_out_twin' }, {}),
    'record canceled first': then({ status: 'canceled' }, {}),
    'record failed, then stands': { ...then({}, stands), ['charges/' + sale.charge.id]: total },
  };
  await refuse(changing, [vague, told]);
  // The charge lists its refunds too, and so does its notice. Those are more answers about the same refund.
  const listing = patch => ({ refunds: { object: 'list', has_more: false, data: [lost, { ...unclear, ...patch }] } });
  const shows = { ['charges/' + sale.charge.id]: { ...sale.charge, ...listing(nothing) } };
  await refuse({ 'charge says nothing moved, record names both': shows }, [notice(sale, 'charge.refunded', 'undone'), late]);
  const charged = notice(sale, 'charge.refunded', 'undone_both');
  Object.assign(charged.data.object, listing({}));
  await refuse({ 'charge notice names both, records say nothing moved': { ...row(nothing), ...record(nothing) } }, [charged]);
  // Another refund of the same size explains the return, but the list lacks the one that was just
  // read. A payment notice does not read that one, and the list still lacks it.
  const stray = refunds.add(wallet.cents);
  refunds.fail(stray);
  await refuse({ 'list lacks a refund that was read': { [list]: { ...listed, data: [lost, stray] } } }, [vague, told, late]);
  // The notice says that the refund failed, without a transaction. Every record still says that it stands.
  const ended = refunds.notice(unclear, 'refund.failed', '_ended');
  ended.data.object[back] = null;
  await refuse({ 'notice failed, records stand': { ...row(stands), ...record(stands), ['charges/' + sale.charge.id]: total } }, [ended]);
  const contradictions = Object.keys(changing).length + 6;
  await rt.send(told, 401, { change: true });
  // Answers named both twins, and the balance attributes them to this refund as well. Records that
  // agree do not settle that. It ends once the twins are proven to belong to something else.
  for (const event of [late, told]) await rt.send(event, 409);
  await rt.reopen();
  await check({ suspense: -wallet.cents });
  for (const id of ['txn_out_twin', 'txn_back_twin']) reassign(rt.records, id);
  await rt.send(late);
  await rt.send(told);
  assert.equal(await check({}), 2);

  // The account read that this refund took money. Nulls in every later answer do not undo that.
  let taker;
  const erased = await stopped(refund => { taker = refund[out]; refunds.cancel(refund); });
  await refuse({ 'every record forgot the way out': {} }, [refunds.notice(erased, 'refund.updated'), ...later]);
  erased[out] = taker;
  refunds.fail(erased);
  await Promise.all([late, refunds.notice(erased, 'refund.failed'), late].map(event => rt.send(event)));
  assert.equal(await check({}), 2);

  // This one was canceled. Neither silence nor two nulls in both records say that no money moved.
  const unsent = await stopped(refunds.cancel, 'pending'), mine = 'refunds/' + unsent.id, all = rt.records.get(list);
  const silent = fields => ({ ...unsent, ...Object.fromEntries(fields.map(field => [field, undefined])) });
  const silence = Object.fromEntries([[out], [back], [out, back]].flatMap(fields => [
    ['list omits ' + fields, { [list]: { ...all, data: [...all.data.slice(0, -1), silent(fields)] } }], ['record omits ' + fields, { [mine]: silent(fields) }],
    ['both omit ' + fields, { [list]: { ...all, data: [...all.data.slice(0, -1), silent(fields)] }, [mine]: silent(fields) }],
  ]));
  await refuse({ ...silence, 'both say nothing moved': {} }, [refunds.notice(unsent, 'refund.updated'), late]);
  // Notices that name a movement and are not proven to be about this refund leave no doubt behind.
  const moved = { [out]: unclear[out], [back]: unclear[back] };
  const claim = (tag, patch) => { const e = refunds.notice(unsent, 'refund.failed', tag); Object.assign(e.data.object, moved, patch); return e; };
  await rt.send(claim('_unsigned'), 401, { change: true });
  const unknown = claim('_unknown');
  rt.records.set('events/' + unknown.id, refunds.notice(unsent, 'refund.failed', '_unknown'));
  await rt.send(unknown, 409);
  for (const [tag, patch] of Object.entries({ _charge: { charge: 'ch_other' }, _intent: { payment_intent: 'pi_other' }, _order: { metadata: { ...unsent.metadata, gannet_order: 'other' } } })) await rt.send(claim(tag, patch), 409);
  // The money had left after all. It is back, and both records name the two movements.
  refunds.fail(unsent, 'canceled');
  await rt.send(late);
  assert.equal(await check({}), 2);

  // The refund was recorded and its credit removed. Its failure puts the credit back once.
  const taken = refunds.add(wallet.cents);
  const takenCreated = refunds.notice(taken, 'refund.created');
  await rt.send(takenCreated);
  await check({ refunded: wallet.cents, orders: 1, state: 'refunded' });
  const shown = ['charges/' + sale.charge.id, list, 'refunds/' + taken.id];
  const old = shown.map(path => structuredClone(rt.records.get(path))), created = refunds.notice(taken, 'refund.created', 'old');
  refunds.fail(taken);
  const takenFailed = refunds.notice(taken, 'refund.failed');
  await rt.send(takenFailed, 200, { drop: true });
  await rt.reopen();
  await Promise.all(['refund.failed', 'refund.updated', 'refund.created'].map(type => rt.send(refunds.notice(taken, type, 'again'))));
  for (const event of [failed, late, sale.event]) await rt.send(event);
  assert.equal(await check({}), 4);

  // Repeating an accepted refund.created after that refund failed is acknowledged unchanged.
  // The same event ID with different content is still refused.
  const snapshot = async () => {
    const { database_size, ...ledger } = await rt.system(c.account, 'ledger/state');
    return {
      revision: (await c.call({ op: 'view' })).revision,
      report: await rt.system(c.account, 'billing/report'),
      ledger,
    };
  };
  const before = await snapshot();
  for (let i = 0; i < 3; i++) {
    await rt.send(takenCreated);
    assert.deepEqual(await snapshot(), before);
  }
  await rt.reopen();
  await rt.send(takenCreated);
  assert.deepEqual(await snapshot(), before);
  const eventPath = 'events/' + takenCreated.id;
  const savedEvent = rt.records.get(eventPath);
  const alteredAmount = structuredClone(takenCreated);
  alteredAmount.data.object.amount = wallet.cents - 1;
  const differentType = { ...notice(sale, 'invoice.paid', 'swap'), id: takenCreated.id };
  const otherFailed = { ...refunds.notice(lost, 'refund.created', 'swap'), id: takenCreated.id };
  for (const [body, swap] of [
    [alteredAmount, false],
    [alteredAmount, true],
    [differentType, false],
    [differentType, true],
    [otherFailed, true],
  ]) {
    rt.records.set(eventPath, swap ? structuredClone(body) : savedEvent);
    await rt.send(body, 409);
    assert.deepEqual(await snapshot(), before);
  }
  rt.records.set(eventPath, savedEvent);
  await rt.send(takenCreated);
  assert.deepEqual(await snapshot(), before);

  // An answer from before that failure changes nothing, and the processor has to try again.
  const now = shown.map(path => rt.records.get(path));
  shown.forEach((path, n) => rt.records.set(path, old[n]));
  const failedOld = refunds.notice(taken, 'refund.failed', 'old_fail');
  const updatedOld = refunds.notice(taken, 'refund.updated', 'old_upd');
  const beforeStale = await snapshot();
  for (const event of [created, late, failedOld, takenFailed, updatedOld]) {
    await rt.send(event, 503);
    assert.deepEqual(await snapshot(), beforeStale);
  }
  await rt.system(c.account, 'billing/recheck', { key: sale.link.key }, 503);
  assert.deepEqual(await snapshot(), beforeStale);
  await rt.reopen();
  assert.deepEqual(await snapshot(), beforeStale);
  assert.equal((await c.call({ op: 'view' })).review, false);
  await rt.user(c.account, '/v1/ledger/hold', { request: 'stale-open', item: { kind: 'machine', size: 'default' }, max: usd(100) }, 200);
  await rt.system(c.account, 'ledger/release', { request: 'stale-open', event: 'no-work-stale-open' });
  const afterHold = await snapshot();
  // Mixed stale-standing answers stay retryable 503 without changing books or spending.
  const oldChargeEmbedded = { ...old[0], refunds: { object: 'list', has_more: false, data: [old[2]] } };
  rt.records.set(shown[0], oldChargeEmbedded);
  rt.records.set(shown[1], now[1]);
  rt.records.set(shown[2], now[2]);
  for (const event of [late, failedOld]) {
    await rt.send(event, 503);
    assert.deepEqual(await snapshot(), afterHold);
  }
  rt.records.set(shown[0], now[0]);
  rt.records.set(shown[1], old[1]);
  rt.records.set(shown[2], now[2]);
  await rt.send(failedOld, 503);
  assert.deepEqual(await snapshot(), afterHold);
  // Mid-delivery recovery: charge and refund flip from stale to fresh on retry within one delivery.
  rt.records.set(shown[0], [old[0], now[0]]);
  rt.records.set(shown[1], now[1]);
  rt.records.set(shown[2], [old[2], now[2]]);
  await rt.send(failedOld, 200);
  // A rival transaction name on a stale read stays a conflict (409) and pauses spending until proven foreign.
  shown.forEach((path, n) => rt.records.set(path, old[n]));
  const rivalTxn = 'txn_stale_rival';
  rt.records.set('balance_transactions/' + rivalTxn, { ...rt.records.get('balance_transactions/' + taken[out]), id: rivalTxn });
  const rivalNotice = refunds.notice(taken, 'refund.failed', 'old_rival');
  rivalNotice.data.object[out] = rivalTxn;
  rt.records.set('events/' + rivalNotice.id, structuredClone(rivalNotice));
  await rt.send(rivalNotice, 409);
  const paused = await rt.user(c.account, '/v1/ledger/hold', { request: 'stale-rival', item: { kind: 'machine', size: 'default' }, max: usd(100) }, 409);
  assert.equal(paused.error, 'billing_reconciliation');
  shown.forEach((path, n) => rt.records.set(path, now[n]));
  await rt.reopen();
  await rt.system(c.account, 'billing/recheck', { key: sale.link.key }, 409);
  reassign(rt.records, rivalTxn);
  await rt.system(c.account, 'billing/recheck', { key: sale.link.key }, 200);
  await rt.user(c.account, '/v1/ledger/hold', { request: 'stale-healed', item: { kind: 'machine', size: 'default' }, max: usd(100) }, 200);
  await rt.system(c.account, 'ledger/release', { request: 'stale-healed', event: 'no-work-stale-healed' });
  for (const event of [created, late, takenFailed, updatedOld]) await rt.send(event);
  await rt.system(c.account, 'billing/recheck', { key: sale.link.key }, 200);
  assert.equal(await check({}), 4);

  // One of two refunds fails. The other one stands, so the order waits until the rest is returned.
  const [small, large] = [refunds.add(5000), refunds.add(15000)];
  for (const refund of [large, small]) await rt.send(refunds.notice(refund, 'refund.created'));
  await check({ refunded: wallet.cents, orders: 1, state: 'refunded' });
  refunds.fail(large);
  await rt.send(refunds.notice(large, 'refund.failed'));
  await check({ suspense: -5000, refunded: 5000, state: 'review' });
  await rt.send(refunds.notice(refunds.add(15000), 'refund.created'));
  assert.equal(await check({ refunded: wallet.cents, orders: 1, state: 'refunded' }), 7);

  // The refund comes before its payment, which therefore grants nothing until the refund fails.
  const early = await order(rt, c, 'undone_early');
  const first = refundsOf(early, rt.records), returnedFirst = first.add(wallet.cents);
  await rt.send(first.notice(returnedFirst, 'refund.created'));
  await rt.send(early.event);
  orders++;
  await check({ refunded: 2 * wallet.cents, orders: 1, state: 'refunded', of: early });
  first.fail(returnedFirst);
  await rt.send(first.notice(returnedFirst, 'refund.failed'));
  await rt.send(early.event);
  assert.equal(await check({ refunded: wallet.cents, orders: 2, of: early }), 8);

  // Repeating an accepted refund.created after failure, before refund.failed arrives, restores
  // the credit once and acknowledges subsequent exact repeats unchanged.
  const repeatSale = await fund(rt, c, 'undone_repeat');
  orders++;
  const repeatRefunds = refundsOf(repeatSale, rt.records), repeatRefund = repeatRefunds.add(wallet.cents);
  const repeatCreated = repeatRefunds.notice(repeatRefund, 'refund.created');
  await rt.send(repeatCreated);
  await check({ refunded: 2 * wallet.cents, orders: 2, state: 'refunded', of: repeatSale });
  repeatRefunds.fail(repeatRefund);
  await rt.send(repeatCreated);
  assert.equal(await check({ refunded: wallet.cents, orders: 3, of: repeatSale }), 11);
  const afterRestore = await snapshot();
  await rt.send(repeatCreated);
  assert.deepEqual(await snapshot(), afterRestore);
  assertRollbackCompatible(await rt.stored());
  console.log('M7 failed refund unproven records=' + (Object.keys({ ...unproven, ...silence }).length + 2) + ' changing answers=' + contradictions + ' stayed paused. Failure before, after and between notices restored each credit once, postings=11');
}

// A refund is pending, takes the money and fails or is canceled. Nobody says where the money is.
// Only a transaction that brought it back ends that.
const out = 'balance_transaction', back = 'failure_balance_transaction', nothing = { [out]: null, [back]: null };
const empty = { object: 'list', has_more: false, data: [] };
const payments = ['invoice.paid', 'charge.updated', 'charge.refunded'];

// One account and its refunds, each with an order of its own.
async function watch(rt, row, makeOwner) {
  const c = await open(rt, row, makeOwner);
  await rt.system(c.account, 'members/add', { by: 'owner', user: 'member', role: 'member' });
  let orders = 0, attempts = 0;
  // The return shows on the charge first, or the account hears of the refund only once it has failed.
  const begun = async (seen, end = 'fail', status) => {
    const sale = await fund(rt, c, row.tag + orders++), refunds = refundsOf(sale, rt.records), refund = refunds.add(wallet.cents, 'pending');
    if (seen) await rt.send(notice(sale, 'invoice.paid', row.tag + '_seen' + orders), 409);
    refunds[end](refund, status);
    const s = { sale, refunds, refund, real: { ...refund }, movements: 'balance_transactions?source=' + refund.id };
    s.tell = (type, said = {}) => {
      const tag = '_' + row.tag + attempts++, event = type.startsWith('refund.') ? refunds.notice(refund, type, tag) : notice(sale, type, tag);
      Object.assign(event.data.object, said);
      return event;
    };
    s.names = (real = s.real) => Object.assign(refund, real);
    s.blanks = () => Object.assign(refund, nothing);
    return s;
  };
  const book = async () => JSON.parse((await rt.stored()).find(o => o.name === c.account).rows.find(([t]) => t === 'gateway_meta')[1].find(r => r.k === 'billing').v);
  const check = async (stopped, suspense = 0) => {
    const v = await c.call({ op: 'view' }), cash = await rt.system(c.account, 'billing/report'), { entries } = await rt.system(c.account, 'ledger/state');
    // Only an owner sees the amount under review, and nobody is told that stopped credit is spendable.
    const shown = async by => [(await rt.web(c.account, 'dashboard', by)).balance, (await rt.user(c.account, '/v1/computers', undefined, 200, by)).balance, await rt.user(c.account, '/v1/balance', undefined, 200, by)].map(b => [b.spendable, b.disputed]);
    const spendable = usd(stopped ? 0 : orders * wallet.grant);
    assert.deepEqual([v.invoices.map(i => i.disputed).filter(Boolean), cash.disputed, await shown('owner'), await shown('member')],
      [stopped ? [usd(wallet.cents)] : [], usd(stopped ? wallet.cents : 0), Array(3).fill([spendable, stopped ? usd(wallet.cents) : undefined]), Array(3).fill([spendable, undefined])]);
    assert.deepEqual([v.review, cash.suspense_pico, v.wallet, cash.gross, cash.fees, cash.refunds, entries.filter(e => e.event_key.startsWith('billing ')).length],
      [stopped, pico(suspense), usd(orders * wallet.grant), usd(orders * wallet.cents), usd(orders * wallet.fee), usd(0), orders]);
    const request = row.tag + '-' + attempts++, answer = await rt.user(c.account, '/v1/ledger/hold', { request, item: { kind: 'machine', size: 'default' }, max: usd(100) }, stopped ? 409 : 200);
    if (stopped) assert.equal(answer.error, 'billing_reconciliation');
    else await rt.system(c.account, 'ledger/release', { request, event: 'no-work-' + request });
  };
  // Nothing that comes now may reopen the account, before and after a restart.
  const held = async (s, events, suspense) => {
    for (const event of events) await rt.send(event, 409);
    await rt.reopen();
    for (const type of payments) await rt.send(s.tell(type), 409);
    await check(true, suspense);
  };
  // The records name both movements at last. Copies arrive together and again after a restart.
  const recovered = async (s, real = s.real) => {
    s.names(real);
    const told = s.tell('refund.failed');
    await Promise.all([told, told, s.tell('refund.updated'), s.tell('invoice.paid')].map(event => rt.send(event)));
    await rt.reopen();
    for (const event of [told, ...payments.map(type => s.tell(type))]) await rt.send(event);
    await check(false);
    const { failures, orders: kept } = await book();
    assert.equal(failures[s.refund.id].reversal, real[back]);
    assert.equal(Object.values(kept).some(order => order.refunds_seen), false);
  };
  // Every notice of this return is over. The system only names the order, and the Worker reads the
  // processor's records again.
  const recheck = (s, status = 200) => rt.system(c.account, 'billing/recheck', { key: s.sale.link.key }, status);
  return { begun, check, held, recovered, recheck, count: () => orders };
}

async function lateMovement(rt, makeOwner) {
  const { begun, check, held, recovered, recheck, count } = await watch(rt, hidden, makeOwner);
  // The money left and has not come back. The records and the balance learn of both movements last.
  // Until then this refund looks the same as one that never moved money, so none of them reopens.
  // Both words for the end of a refund say the same about its money.
  for (const word of ['failed', 'canceled']) for (const type of ['refund.failed', ...payments]) {
    const s = await begun(true, 'leave', word), debit = { ...s.refund };
    s.blanks();
    rt.records.set(s.movements, empty);
    await held(s, [s.tell(type), s.tell(type)], -wallet.cents);
    rt.records.set(s.movements, 503);
    await rt.send(s.tell('refund.failed'), 503);
    await check(true, -wallet.cents);
    // The balance shows the debit first. The records name it later, and nothing brought it back yet.
    rt.records.delete(s.movements);
    await held(s, [s.tell(type)], -wallet.cents);
    s.names(debit);
    await held(s, [s.tell('refund.failed')], -wallet.cents);
    s.refunds.fail(s.refund, word);
    await recovered(s, { ...s.refund });
  }
  // The last notice came before the records were complete. No other one comes, and the order of
  // another account gives no answer here.
  for (const word of ['failed', 'canceled']) {
    const s = await begun(true, 'leave', word), debit = { ...s.refund };
    s.blanks();
    rt.records.set(s.movements, empty);
    await held(s, [s.tell('refund.failed')], -wallet.cents);
    for (const status of [409, 409]) assert.equal((await recheck(s, status)).error, 'reconcile_purchase');
    rt.records.set(s.movements, 503);
    await recheck(s, 503);
    rt.records.delete(s.movements);
    s.names(debit);
    await recheck(s, 409);
    await check(true, -wallet.cents);
    s.refunds.fail(s.refund, word);
    await Promise.all([recheck(s), recheck(s), recheck(s)]);
    await rt.reopen();
    await recheck(s);
    await rt.send(s.tell('refund.failed'));
    await check(false);
  }
  const gone = await begun(true);
  for (const question of [{}, { key: gone.sale.link.key, settled: true }]) await rt.system(accountFor(hidden), 'billing/recheck', question, 400);
  await rt.system(accountFor(wallet), 'billing/recheck', { key: gone.sale.link.key }, 409);
  await recheck(gone);
  await check(false);

  // A cancellation with two proven movements settles like any other failure.
  await recovered(await begun(true, 'fail', 'canceled'));

  // The balance shows both movements and the first answers all say that nothing moved.
  for (const [seen, type] of [[true, 'refund.failed'], [true, 'invoice.paid'], [false, 'refund.failed']]) {
    const s = await begun(seen);
    s.blanks();
    await held(s, [s.tell(type)], seen ? -wallet.cents : 0);
    await recovered(s);
  }
  // The account never saw the return, and the first notice about it comes with the charge.
  const charged = await begun(false);
  await rt.send(charged.tell('charge.refunded', { refunds: { ...empty, data: [{ ...charged.real }] } }));
  await recovered(charged);

  // This refund was canceled before any money moved. Its account stays stopped whatever the balance
  // answers, because all of that reads the same while a debit is out.
  const quiet = await watch(rt, unmoved, makeOwner), clean = await quiet.begun(true, 'cancel');
  const unclear = { missing: 404, unavailable: 503, 'no JSON': '{"object":', 'no list': { ...empty, object: 'refund' }, 'more pages': { ...empty, has_more: true }, 'no rows': { ...empty, data: undefined },
    'a movement of another refund': { ...empty, data: [{ object: 'balance_transaction', id: 'txn_other', type: 'refund', source: 're_other' }] },
    'a movement of another kind': { ...empty, data: [{ object: 'balance_transaction', id: 'txn_other', type: 'adjustment', source: clean.refund.id }] },
    'a movement without a name': { ...empty, data: [{ object: 'balance_transaction', type: 'refund', source: clean.refund.id }] } };
  for (const answer of Object.values(unclear)) {
    rt.records.set(clean.movements, answer);
    for (const type of ['refund.updated', 'invoice.paid']) await rt.send(clean.tell(type), answer === 503 ? 503 : 409);
    await quiet.check(true, -wallet.cents);
  }
  rt.records.delete(clean.movements);
  await quiet.held(clean, ['refund.updated', 'refund.failed', ...payments].map(type => clean.tell(type)), -wallet.cents);
  // Reading again proves nothing new either.
  for (let n = 0; n < 2; n++) await quiet.recheck(clean, 409);
  await quiet.check(true, -wallet.cents);

  // A notice named another transaction. It stands until that transaction's own complete record and
  // the record of its owner both say that it belongs there. Neither an unfamiliar source nor an
  // unfamiliar type says that.
  let invalid;
  for (const field of [out, back]) {
    const s = await begun(true), odd = 'txn_odd_' + s.refund.id, path = 'balance_transactions/' + odd, real = rt.records.get('balance_transactions/' + s.real[field]);
    await rt.send(s.tell('refund.failed', { [field]: odd }), 409);
    rt.records.set(path, { ...real, id: odd });
    reassign(rt.records, odd);
    const other = rt.records.get(path), owner = rt.records.get('refunds/re_other');
    invalid = { missing: undefined, unavailable: 503, 'no JSON': '{"object":', 'no source': { ...other, source: undefined }, 'null source': { ...other, source: null }, 'another ID': { ...other, id: 'txn_other' },
      'another object': { ...other, object: 'charge' }, 'no type': { ...other, type: undefined }, live: { ...other, livemode: true }, 'the same refund': { ...real, id: odd },
      'an unfamiliar source': { ...real, id: odd, source: 'xx_other' }, 'an unfamiliar type': { ...real, id: odd, type: 'unfamiliar' }, 'both unfamiliar': { ...real, id: odd, source: 'xx_other', type: 'unfamiliar' },
      'an unfamiliar type of another refund': { ...other, type: 'unfamiliar' }, 'a type that this owner cannot have': { ...other, type: 'charge' }, 'an owner without a record': { ...other, source: 're_nobody' } };
    const stays = async (why, record, answer = record) => {
      rt.records.set(path, record);
      s.names();
      for (const type of ['refund.failed', 'invoice.paid']) await rt.send(s.tell(type), answer === 503 ? 503 : 409);
      // The name was not lost, so nulls prove nothing either.
      s.blanks();
      await rt.send(s.tell('invoice.paid'), 409);
      await check(true, -wallet.cents).catch(cause => { throw new Error(field + ' ' + why, { cause }); });
    };
    for (const [why, record] of Object.entries(invalid)) await stays(why, record);
    for (const [why, record] of Object.entries({ missing: undefined, unavailable: 503, 'names another one': { ...owner, [field]: 'txn_else' }, 'names it the other way': { ...owner, [field]: null, [field === out ? back : out]: odd } })) {
      rt.records.set('refunds/re_other', record);
      await stays('its owner, ' + why, other, record);
    }
    rt.records.set('refunds/re_other', owner);
    await recovered(s);
  }
  // A charge can own the transaction. So can this refund, if it is the other one of its own two.
  for (const owner of ['charge', 'the same refund']) {
    const s = await begun(true);
    s.blanks();
    await rt.send(s.tell('refund.failed', { [back]: owner === 'charge' ? s.sale.balance.id : s.real[out] }), 409);
    await recovered(s);
  }
  console.log('M7 late movement held while the debit was out=8 unnamed=3 unclear balance=' + Object.keys(unclear).length + ' unclear earlier name=' + 2 * (Object.keys(invalid).length + 4) + '. Each recovered once, postings=' + count() + '. A cancellation without a movement=1 stayed held');
}

// The processor attributes two complete pairs of movements to one refund. Whichever pair was
// recorded first, the account stops until the other one is proven to belong to something else.
async function rivalMovement(rt, makeOwner) {
  const { begun, check, held, recovered, count } = await watch(rt, rival, makeOwner);
  for (const first of ['real', 'twin']) for (const right of ['real', 'twin']) {
    const s = await begun(true), pairs = { real: s.real, twin: { ...s.real, [out]: 'txn_twin_out_' + s.refund.id, [back]: 'txn_twin_back_' + s.refund.id } };
    for (const field of [out, back]) rt.records.set('balance_transactions/' + pairs.twin[field], { ...rt.records.get('balance_transactions/' + s.real[field]), id: pairs.twin[field] });
    const second = first === 'real' ? 'twin' : 'real', wrong = right === 'real' ? 'twin' : 'real';
    // The balance lists only the first pair for now. That pair is complete, and it is recorded.
    const listed = [back, out].map(field => rt.records.get('balance_transactions/' + pairs[first][field]));
    rt.records.set(s.movements, { ...empty, data: listed });
    await recovered(s, pairs[first]);
    // Then the same refund gets the second pair. No answer takes either one back.
    s.names(pairs[second]);
    await held(s, [s.tell('refund.failed'), s.tell('refund.updated')]);
    for (const pair of [first, second]) {
      s.names(pairs[pair]);
      await held(s, [s.tell('refund.failed')]);
    }
    rt.records.delete(s.movements);
    await held(s, [s.tell('refund.failed')]);
    for (const field of [out, back]) reassign(rt.records, pairs[wrong][field]);
    await recovered(s, pairs[right]);
  }
  // The balance lists both pairs at once, so neither one is recorded.
  const s = await begun(true), twins = [out, back].map(field => ({ ...rt.records.get('balance_transactions/' + s.real[field]), id: 'txn_both_' + s.real[field].slice(4) }));
  for (const twin of twins) rt.records.set('balance_transactions/' + twin.id, twin);
  await held(s, [s.tell('refund.failed')], -wallet.cents);
  for (const twin of twins) reassign(rt.records, twin.id);
  await recovered(s);
  console.log('M7 rival movement recorded first=2 right=2 orders, and both at once=1. Stopped until one pair belonged elsewhere, then each recovered once, postings=' + count());
}

// One answer names a transaction, and no later answer repeats it. The name stands until it is
// proven to belong to something else, also if the rest of that read fails or stops early.
async function firstAnswers(rt, makeOwner) {
  const { begun, check, recheck, count } = await watch(rt, sooner, makeOwner);
  const movement = id => 'balance_transactions/' + id;
  const standsUntilProven = async (s, names) => {
    for (let n = 0; n < 2; n++) {
      await Promise.all([recheck(s, 409), recheck(s, 409)]);
      for (const type of ['refund.failed', ...payments]) await rt.send(s.tell(type), 409);
      await check(true, -wallet.cents);
      await rt.reopen();
    }
    for (const [name, like] of names) {
      await recheck(s, 409);
      rt.records.set(movement(name), { ...rt.records.get(movement(like)), id: name });
      reassign(rt.records, name);
    }
    await Promise.all([recheck(s), recheck(s), recheck(s)]);
    await rt.reopen();
    await recheck(s);
    await check(false);
  };
  // Only the first list of a recheck has the name. What follows is complete, empty or missing.
  for (const word of ['failed', 'canceled']) for (const field of [out, back]) for (const next of [409, 'null', 503]) {
    const s = await begun(true, 'fail', word), path = 'charges/' + s.sale.charge.id + '/refunds', list = rt.records.get(path);
    const odd = 'txn_odd_' + s.refund.id, customer = 'customers/' + s.sale.customer.id;
    rt.records.set(path, [{ ...list, data: [{ ...s.real, [field]: odd }] }, list]);
    if (next === 'null') s.blanks();
    if (next === 503) rt.records.set(customer, 503);
    await recheck(s, next === 503 ? 503 : 409).catch(cause => { throw new Error(word + ' ' + field + ' ' + next, { cause }); });
    rt.records.set(customer, s.sale.customer);
    rt.records.set(path, list);
    s.names();
    await standsUntilProven(s, [[odd, s.real[field]]]);
  }
  // A list that says less than the later ones takes nothing away.
  const later = await begun(true), all = 'charges/' + later.sale.charge.id + '/refunds', full = rt.records.get(all);
  rt.records.set(all, [{ ...full, data: [{ ...later.real, ...nothing }] }, full]);
  await recheck(later);
  await check(false);
  // The read stops at one row, and only a row behind it has the name.
  for (const answer of ['list', 'charge', 'balance']) {
    const s = await begun(true), other = s.refunds.add(wallet.cents), charge = 'charges/' + s.sale.charge.id, path = { list: charge + '/refunds', charge, balance: s.movements }[answer];
    s.refunds.fail(other);
    const record = rt.records.get(path), [first, second] = ['txn_stops_' + s.refund.id, 'txn_behind_' + s.refund.id];
    const rows = answer === 'balance' ? [{ object: 'balance_transaction', id: first, type: 'refund', source: 're_other' }, { ...rt.records.get(movement(s.real[back])), id: second }]
      : [{ ...s.real, [back]: first }, { ...other, [back]: second }];
    rt.records.set(path, answer === 'charge' ? { ...record, refunds: { ...empty, data: rows } } : { ...empty, data: rows });
    await rt.send(s.tell('refund.failed'), 409);
    if (record) rt.records.set(path, record); else rt.records.delete(path);
    await standsUntilProven(s, answer === 'balance' ? [[second, s.real[back]]] : [[first, s.real[back]], [second, other[back]]])
      .catch(cause => { throw new Error('behind a row of the ' + answer, { cause }); });
  }
  // The Worker ends while the next record is on its way. Only the last answer before that had the name.
  for (const type of ['recheck', 'invoice.paid', 'refund.failed']) {
    const s = await begun(true), odd = 'txn_before_' + s.refund.id, next = movement(s.real[out]), record = rt.records.get(next);
    rt.records.set(s.movements, { ...empty, data: [{ ...rt.records.get(movement(s.real[back])), id: odd }] });
    const asked = new Promise(resolve => rt.records.set(next, () => { resolve(); return new Promise(() => {}); }));
    const cut = (type === 'recheck' ? recheck(s) : rt.send(s.tell(type))).catch(() => {});
    await asked;
    await rt.reopen();
    await cut;
    rt.records.set(next, record);
    rt.records.delete(s.movements);
    await standsUntilProven(s, [[odd, s.real[back]]]).catch(cause => { throw new Error('ended during ' + type, { cause }); });
  }
  console.log('M7 first answers names said once=18 stood through later answers, refusals and restarts. Each recovered once when the name belonged elsewhere, postings=' + count());
}

// The Worker stops, or loses an answer, between the seat reservation and the account's decision.
// Nobody returns to that checkout. The pool then asks the account, which decides for good.
async function abandoned(makeOwner) {
  const row = tag => ({ ...plans[0], tag: 'seat_' + tag });
  const teams = ['unsent', 'unheard', 'uncleaned', 'late', 'stocked', 'next', 'kept', 'away', 'bought', 'buyer'];
  const pass = async () => false;
  // The pool asks again and again on its own time. So that no time decides here, the relay loses each of its
  // questions, and no seat becomes free by itself. A case names the account whose answer comes through.
  // What happens to a question is settled once, on its way there, also if the case goes on meanwhile.
  const asks = new Map(teams.map(tag => [accountFor(row(tag)), { lose: 'question', question: 0, answer: 0 }])), ask = tag => asks.get(accountFor(row(tag)));
  const relay = async ({ op, name, when }) => {
    if (op !== 'billing/close-checkout') return null;
    const its = asks.get(name);
    if (when === 'before') its.now = its.lose;
    const lost = its.now === (when === 'before' ? 'question' : 'answer');
    if (lost) its[its.now]++;
    return lost;
  };
  let interrupt = pass;
  const rt = runtime(plans.map(p => p.tier), teams.map(tag => accountFor(row(tag))), { interrupt: async call => await relay(call) ?? interrupt(call), seatCheck: 400 });
  // The limit only ends a run in which it never happens.
  const until = async (done, what) => { for (const end = Date.now() + 30_000; !await done(); await sleep(20)) assert(Date.now() < end, what); };
  const lost = async (tag, kind = 'question', times = 2) => { const its = ask(tag), before = its[kind]; its.lose = kind; await until(() => its[kind] >= before + times, 'the pool stopped asking ' + tag); };
  const purchase = { kind: 'subscribe', tier: plans[0].tier, seats: 1 };
  try {
    await rt.start();
    const pool = async (seats = 1) => (await rt.system('billing', 'capacity/inventory', { seats })).reserved;
    await pool();
    const owners = Object.fromEntries(await Promise.all(teams.map(async tag => [tag, await open(rt, row(tag), makeOwner)])));
    const confirm = async tag => {
      const { quote, revision } = await owners[tag].call({ op: 'quote', purchase });
      const action = { op: 'checkout', key: randomUUID(), purchase, ...confirmed(quote) };
      return () => owners[tag].call(action, revision);
    };
    const pause = async paused => (await rt.system('billing', 'capacity/pause', { paused })).open;
    const orders = async tag => (await owners[tag].call({ op: 'view' })).invoices.map(i => i.state);
    // Loses one call of this account. With `hold`, the call waits for it instead.
    const at = (tag, op, when, { hold, after = 0 } = {}) => {
      let seen = 0;
      const name = op === 'inventory/apply' ? 'billing' : accountFor(row(tag));
      return new Promise(reached => {
        interrupt = async call => {
          if (call.op !== op || call.name !== name || call.when !== when || seen++ !== after) return false;
          reached();
          await hold;
          return !hold;
        };
      });
    };
    const freed = async (tag, why) => { ask(tag).lose = null; await until(async () => await pool() === 0, why); };

    // The reservation is the last thing that happened.
    for (const [tag, op, when] of [['unsent', 'billing/owner', 'before'], ['stocked', 'inventory/apply', 'after']]) {
      const checkout = await confirm(tag), next = await confirm('next');
      at(tag, op, when);
      await assert.rejects(checkout());
      interrupt = pass;
      await assert.rejects(next());
      assert.equal(await pool(), 1);
      await rt.reopen();
      assert.equal(await pool(), 1);
      await freed(tag, tag + ' still holds the last seat');
      assert.deepEqual(await orders(tag), []);
      await assert.rejects(checkout());
      assert.equal(await pool(), 0);
    }

    // The account refused while the pool was unreachable, so the pool never heard of it.
    const moved = await confirm('uncleaned'), { revision } = await owners.uncleaned.call({ op: 'view' });
    let go, hold = new Promise(resolve => { go = resolve; });
    const waiting = at('uncleaned', 'billing/owner', 'before', { hold });
    const refused = assert.rejects(moved());
    await waiting;
    interrupt = async call => call.op === 'inventory/apply';
    await assert.rejects(owners.uncleaned.call({ op: 'configure', key: randomUUID(), amount: usd(wallet.cents), cap: usd(wallet.cents) }, revision));
    go();
    await refused;
    interrupt = pass;
    assert.equal(await pool(), 1);
    await freed('uncleaned', 'a refused checkout still holds the last seat');

    // No answer from the account is no evidence. The seat stays reserved until there is one.
    const late = await confirm('late'), next = await confirm('next');
    hold = new Promise(resolve => { go = resolve; });
    const started = at('late', 'billing/owner', 'before', { hold });
    const overtaken = assert.rejects(late());
    await started;
    interrupt = pass;
    for (const kind of ['answer', 'question']) {
      await lost('late', kind);
      await assert.rejects(next());
      assert.equal(await pool(), 1);
    }
    await freed('late', 'an answered checkout still holds the last seat');
    // Another account takes the seat, and only then does the old request arrive.
    await next();
    go();
    await overtaken;
    await assert.rejects(late());
    assert.deepEqual([await orders('late'), await orders('next'), await pool(1)], [[], ['pending'], 1]);

    // The account committed the order and its reply was lost. That seat is sold.
    await pool(2);
    const kept = await confirm('kept');
    at('kept', 'billing/owner', 'after');
    await assert.rejects(kept());
    interrupt = pass;
    await rt.reopen();
    // The pool has heard of the order once no checkout is open there.
    ask('kept').lose = null;
    await until(async () => await pause(false) === 0, 'a sold seat stays an open checkout');
    await assert.rejects((await confirm('uncleaned'))());
    await kept();
    assert.deepEqual([await orders('kept'), await pool(2)], [['pending'], 2]);
    console.log('M7 abandoned checkout last seat released after the account closed it, 4 ways. Kept while unanswered=1 and when sold=1. Late request=409');

    // A previous Worker cannot finish a checkout. Before one may serve, the pool has to be paused
    // and show that no checkout is open. Two accounts do not answer, and only one of them bought.
    const guard = status => rt.system('billing', 'capacity/guard', {}, status);
    await pool(5);
    const [away, bought, buyer] = await Promise.all(['away', 'bought', 'buyer'].map(confirm));
    const silent = { [accountFor(row('away'))]: 'before', [accountFor(row('bought'))]: 'after' };
    interrupt = async ({ op, name, when }) => op === 'billing/owner' && when === silent[name];
    for (const checkout of [away, bought]) await assert.rejects(checkout());
    assert.equal((await guard(409)).error, 'seat_checkouts_not_paused');
    assert.equal(await pause(true), 2);
    for (let n = 0; n < 3; n++) {
      await Promise.all(['away', 'bought'].map(tag => lost(tag)));
      assert.equal((await guard(409)).error, 'seat_checkouts_open');
      await rt.reopen();
    }
    await assert.rejects(buyer());
    assert.equal(await pause(true), 2);
    interrupt = pass;
    for (const tag of ['away', 'bought']) ask(tag).lose = null;
    await until(async () => await pause(true) === 0, 'an answered checkout stays open');
    assert.deepEqual([await pause(true), await orders('away'), await orders('bought'), await pool(5)], [0, [], ['pending'], 3]);
    assert.equal((await guard()).guarded, true);
    // An earlier Worker resumes the pool and sells a seat. The pool stays paused and sells none.
    await rt.reopen('earlier');
    for (const checkout of [away, buyer]) await assert.rejects(checkout());
    await bought();
    assert.equal((await guard()).guarded, true);
    assert.equal(await pause(false), 0);
    await buyer();
    assert.equal((await guard(409)).error, 'seat_checkouts_not_paused');
    assert.equal(await pool(5), 4);
    console.log('M7 rollback pause open checkouts=2 refused the downgrade until both accounts answered. Then sold=1 abandoned=1 open=0, and no checkout until resumed');
  } finally { await rt.close(); }
}

// 5e3aa46 can read every billing record, but it does not know the claim. Once it may write to a
// store, nothing ends a process of it that was retired. So no check and no step opens a store.
async function rollback(makeOwner) {
  const row = tag => ({ ...plans[0], tag: 'back_' + tag }), refunded = { ...wallet, tag: 'back_refunded' };
  const rt = runtime(plans.map(p => p.tier), [...['paid', 'pending', 'plain', 'new'].map(row), refunded].map(accountFor));
  try {
    await rt.start();
    const seats = async () => (await rt.system('billing', 'capacity/inventory', { seats: 3 })).reserved;
    await seats();
    const paid = await begin(rt, row('paid'), makeOwner), plain = await open(rt, row('plain'), makeOwner);
    await pay(rt, paid);
    const pending = await begin(rt, row('pending'), makeOwner);
    await rt.system(plain.account, 'ledger/credit', { event: 'seed', credit: { source: 'wallet', amount: usd(1000) } });
    // A refused notice named both transactions of a failed refund. The records still say nothing moved.
    const open_refund = await begin(rt, refunded, makeOwner);
    await pay(rt, open_refund);
    const refunds = refundsOf(open_refund.sale, rt.records), refund = refunds.add(refunded.cents);
    await rt.send(notice(open_refund.sale, 'invoice.paid', 'back_seen'), 409);
    refunds.fail(refund);
    const told = refunds.notice(refund, 'refund.failed'), real = { ...refund };
    Object.assign(refund, nothing);
    await rt.send(told, 409);
    await rt.system('billing', 'capacity/pause', { paused: true });
    await rt.system('burst', 'capacity/guard');

    const managed = [paid, pending, open_refund].map(c => c.account), before = await rt.stored();
    // An earlier build read HANDOFF as a fence and then opened each store to the target.
    const handoff = JSON.stringify({ id: 'synthetic-handoff-1', target: '5e3aa46145d0d6cc1a0f3379438a62ac47ff7b75' });
    for (const value of [undefined, handoff, undefined]) {
      await rt.hand(value);
      for (const account of managed) assert.equal((await rt.system(account, 'downgrade/check', {}, 409)).error, 'unsafe_downgrade');
      await rt.system(plain.account, 'downgrade/check');
      for (const pot of ['billing', 'burst']) await rt.system(pot, 'capacity/guard');
      assert.deepEqual(await rt.closed(), [...managed, plain.account, 'billing', 'burst'].sort());
      assert.deepEqual(await rt.stored(), before);
    }
    // Nothing was handed over, so everything goes on here, once.
    await pay(rt, pending);
    await rt.send(paid.sale.event);
    await paid.compare('paid', true);
    await rt.send(notice(open_refund.sale, 'invoice.paid', 'back_null'), 409);
    Object.assign(refund, real);
    for (let n = 0; n < 2; n++) await rt.send(told);
    await open_refund.compare('paid', true);
    await rt.user(plain.account, '/v1/ledger/hold', { request: 'hold-after-the-checks', item: { kind: 'machine', size: 'default' }, max: usd(100) });
    await rt.system('billing', 'capacity/pause', { paused: false });
    await begin(rt, row('new'), makeOwner);
    assert.equal(await seats(), 3);
    console.log('M7 rollback accounts=4 managed=3 pools=2 open refunds=1 stayed closed to 5e3aa46 before, during and after the checks');
  } finally { await rt.close(); }
}

// One wrong dollar in a store that is in service. No call that an operator repeats opens it, also not
// with the books that the Worker itself names. The true rows and books from elsewhere do.
async function differs({ rt, adopt, credit, paid, plain, books, accounts }) {
  const dollar = n => `UPDATE entry SET wallet_available = wallet_available + ${n}000000000000 WHERE seq = 1`, told = (account, status) => rt.user(account, '/v1/balance', undefined, status);
  assert.equal((await told(plain)).wallet, '20.000000000000');
  await rt.forge(plain, [dollar(1)], { loaded: true });
  const hold = { request: 'wrong', item: { kind: 'machine', size: 'default' }, max: usd(100) };
  assert.deepEqual([(await told(plain, 409)).error, (await rt.user(plain, '/v1/ledger/hold', hold, 409)).error], ['books_differ', 'books_differ']);
  await rt.forge(plain, [dollar(-1)], { loaded: true });
  assert.equal((await told(plain)).wallet, '20.000000000000');
  await rt.forge(plain, [dollar(1)]);
  assert.equal((await told(plain, 409)).error, 'books_differ');
  for (let n = 0; n < 2; n++) {
    assert.equal((await adopt(plain, books, 409)).error, 'books_differ');
    const report = await rt.inventory(accounts, 409);
    assert.deepEqual([report.complete, report.unreconciled, report.uncompared], [false, [{ binding: 'ACCOUNT', name: plain }], 0]);
    assert.equal((await rt.system('term', 'term/open')).unreconciled, 1);
    assert.deepEqual([(await told(plain, 409)).error, (await credit(plain, 'wrong', 409)).error], ['unregistered_store', 'unregistered_store']);
  }
  await paid.compare('paid', true);
  // The rows add up again, and now the stored balance is the wrong one.
  const wrong = { monthly: '0.000000000000', wallet: '21.000000000000', held: '0.000000000000', spendable: '21.000000000000' };
  await rt.forge(plain, [dollar(-1), `INSERT INTO gateway_meta (k, v) VALUES ('ledger/balance', '${JSON.stringify({ sequence: 2, balance: wrong })}')`]);
  const { books: named } = await adopt(plain, books, 409);
  assert.deepEqual([named.wallet, named.served], ['20000000000000', wrong]);
  assert.equal((await adopt(plain, named, 409)).error, 'books_differ');
  assert.equal((await told(plain, 409)).error, 'unregistered_store');
  // Two credits of $10.
  await rt.forge(plain, ["DELETE FROM gateway_meta WHERE k = 'ledger/balance'"]);
  await adopt(plain, { ...books, entries: '2', wallet: '20000000000000' });
  await rt.inventory(accounts);
  assert.equal((await told(plain)).wallet, '20.000000000000');
  console.log('M7 one wrong dollar after the admission, in the rows and in the stored balance. Same books, listing and the named books each refused, spend=409. True rows with own books opened it');
}

// The first deployment with a number serves nobody until the stores are compared. Later two accounts
// turn up that an earlier Worker left. Each one opens only with its own books.
async function migrated(makeOwner) {
  const row = tag => ({ ...(tag === 'paid' ? wallet : plans[0]), tag: 'moved_' + tag }), accounts = ['paid', 'plain', 'empty'].map(row).map(accountFor), [paying, plain, empty] = accounts;
  const rt = runtime(plans.map(p => p.tier), accounts), credit = (account, event, status) => rt.system(account, 'ledger/credit', { event, credit: { source: 'wallet', amount: usd(1000) } }, status);
  const adopt = (name, books, status) => rt.system('term', 'term/adopt', { binding: 'ACCOUNT', name, books }, status), phase = async () => (await rt.system('term', 'term/open')).phase;
  try {
    await rt.deploy(1);
    const create = status => rt.system(plain, 'create', { kind: 'team', owner: 'owner', name: 'Fictional test team' }, status);
    assert.equal((await create(503)).error, 'not_migrated');
    assert.equal((await rt.system('billing', 'capacity/inventory', { seats: 1 }, 503)).error, 'not_migrated');
    assert.equal((await rt.system('term', 'term/inventory', { earlier_stopped: false, accounts: [], objects: { ACCOUNT: [], CAPACITY: [] } }, 409)).error, 'earlier_not_stopped');
    const missing = await rt.system('term', 'term/inventory', { earlier_stopped: true, accounts: [plain], objects: { ACCOUNT: [], CAPACITY: [] } }, 409);
    assert.deepEqual([missing.phase, missing.unreconciled.map(s => s.name)], ['closed', [plain, 'billing', 'burst']]);
    await rt.migrate();
    const paid = await begin(rt, row('paid'), makeOwner);
    await pay(rt, paid);
    for (const tag of ['plain', 'empty']) await open(rt, row(tag), makeOwner);
    await credit(plain, 'seed');

    await rt.forget(plain, empty);
    for (const account of [plain, empty]) assert.equal((await credit(account, 'late', 409)).error, 'unregistered_store');
    // One owner and one credit of $10. These books come from what this test did, not from the store.
    const books = { account: plain, members: '1', seats: null, burst: null, requests: '0', entries: '1', monthly: '0', monthly_held: '0', wallet: '10000000000000', wallet_held: '0', billing: null };
    const { error, books: found } = await adopt(plain, null, 409);
    assert.deepEqual([error, found], ['books_differ', books]);
    assert.equal((await credit(plain, 'late', 409)).error, 'unregistered_store');
    for (let n = 0; n < 2; n++) await adopt(plain, books);
    await credit(plain, 'late');
    // The answer to the adoption could be lost, and the account worked since. The same books still confirm it.
    await adopt(plain, books);
    assert.equal((await adopt(plain, null, 409)).error, 'store_in_service');
    assert.deepEqual([(await credit(empty, 'late', 409)).error, await phase()], ['unregistered_store', 'open']);
    await paid.compare('paid', true);
    await adopt(empty, { ...books, account: empty, entries: '0', wallet: '0' });
    await credit(empty, 'late');
    await rt.inventory(accounts);
    await differs({ rt, adopt, credit, paid, plain, books, accounts });

    // Back to the Worker from before billing. That one compares nothing, so the stores go back only under
    // a number that has served nobody, and only if all of them agree under it. It cannot read the
    // managed account, so that one stays closed.
    await rt.system('billing', 'capacity/pause', { paused: true });
    assert.equal((await rt.system('term', 'term/release', {}, 409)).error, 'still_open');
    for (const account of accounts) await rt.user(account, '/v1/balance');
    await rt.deploy(2);
    const refusal = { error: 'unreconciled', unreconciled: 5, uncompared: 0 };
    assert.deepEqual(await rt.system('term', 'term/release', {}, 409), refusal);
    await rt.adopt();
    await rt.forge(plain, ['UPDATE entry SET wallet_available = wallet_available + 1000000000000 WHERE seq = 1', 'UPDATE tenure SET wallet = wallet + 1000000000000']);
    assert.deepEqual(await rt.system('term', 'term/release', {}, 409), { ...refusal, unreconciled: 1 });
    await rt.forge(plain, ['UPDATE entry SET wallet_available = wallet_available - 1000000000000 WHERE seq = 1', 'UPDATE tenure SET wallet = wallet - 1000000000000']);
    assert.deepEqual([await phase(), await rt.closed()], ['closed', [...accounts, 'billing', 'burst'].sort()]);
    await adopt(plain, { ...books, entries: '2', wallet: '20000000000000' });
    const { left, refused } = await rt.system('term', 'term/release', {}, 409);
    assert.deepEqual([left, refused], [1, [{ binding: 'ACCOUNT', name: paying, error: 'unsafe_downgrade' }]]);
    // The Worker from before billing has no seats, so their tables keep refusing.
    for (const account of accounts) assert.deepEqual([(await rt.user(account, '/v1/balance', undefined, 503)).error, (await rt.system(account, 'ledger/state', {}, 503)).error], ['not_migrated', 'not_migrated']);
    assert.deepEqual(await rt.closed(), ['billing', paying]);
    for (const account of accounts) assert.equal((await rt.user(account, '/v1/balance', undefined, 503)).error, 'not_migrated');
    assert.equal((await credit(plain, 'released', 503)).error, 'not_migrated');
    await rt.deploy(3);
    assert.equal((await credit(plain, 'released', 503)).error, 'not_migrated');
    await rt.migrate();
    assert.deepEqual(await rt.closed(), [...accounts, 'billing', 'burst'].sort());
    await credit(plain, 'released');
    await paid.compare('paid', true);
    console.log('M7 migration closed to everyone until both pools and every account agreed. Two missed accounts opened one by one. A release took no open number and no wrong dollar, and it closed all of it again');
  } finally { await rt.close(); }
}

// An account asks for its grant, and the next number starts and gives the stores back before the answer
// arrives. The account refuses to go back, so nothing else would end what a late grant starts.
async function overtaken(makeOwner) {
  const row = { ...wallet, tag: 'overtaken' }, account = accountFor(row), tiers = plans.map(p => p.tier);
  const asked = Promise.withResolvers(), released = Promise.withResolvers();
  const interrupt = async ({ op, when }) => { if (op === 'term/grant' && when === 'after') { asked.resolve(); await released.promise; } return false; };
  const first = runtime(tiers, [account]), rt = runtime(tiers, [account], { beside: first, interrupt });
  try {
    await first.deploy(1);
    await first.migrate();
    await pay(first, await begin(first, row, makeOwner));
    await first.user(account, '/v1/balance');
    await first.system('billing', 'capacity/pause', { paused: true });
    await first.deploy(2);
    await first.migrate();
    await rt.deploy(2);
    const late = rt.user(account, '/v1/balance', undefined, 503);
    late.catch(() => {}); // Otherwise its failure would hide an earlier one.
    await asked.promise;
    await first.deploy(3);
    await first.adopt();
    const { refused } = await first.system('term', 'term/release', {}, 409);
    assert.deepEqual(refused, [{ binding: 'ACCOUNT', name: account, error: 'unsafe_downgrade' }]);
    released.resolve();
    assert.equal((await late).error, 'term_ended');
    for (const [side, error] of [[rt, 'term_ended'], [first, 'not_migrated']]) assert.equal((await side.user(account, '/v1/balance', undefined, 503)).error, error);
    console.log('M7 next number and release before the answer to a grant: the account answered 503 then and later');
  } finally { released.resolve(); try { await rt.close(); } finally { await first.close(); } }
}

// A store can be wrong and agree with itself. So a higher number serves nobody before every store was
// compared with books from elsewhere. Here they are worked out by hand from what this test did.
async function gated(makeOwner) {
  const row = { ...wallet, tag: 'gate_paid' }, second = { ...wallet, tag: 'gate_again' }, other = { ...plans[0], tag: 'gate_other' };
  const [paying, plain] = [row, other].map(accountFor), rt = runtime(plans.map(p => p.tier), [paying, plain]);
  const adopt = (name, books, status, binding = 'ACCOUNT') => rt.system('term', 'term/adopt', { binding, name, books }, status);
  const credit = (event, status) => rt.system(plain, 'ledger/credit', { event, credit: { source: 'wallet', amount: usd(1000) } }, status);
  const hold = (account, request, status) => rt.user(account, '/v1/ledger/hold', { request, item: { kind: 'machine', size: 'default' }, max: usd(100) }, status);
  // Two top-ups of $200 with a fee of $6.10 and a grant of $204 each. The second one is not settled yet. The
  // revision counts each order, each registration and each notice about money. That makes 5 for the first
  // one, which hears of its payment twice and of the settlement once, and 3 for the second.
  const pool = { headroom: null, proof: null, revoked: '0', allocations: '0', allocated: '0' };
  const books = { account: paying, members: '1', seats: null, burst: null, requests: '0', entries: '2', monthly: '0', monthly_held: '0', wallet: pico(40800), wallet_held: '0',
    billing: { revision: '8', gross: pico(40000), fees: pico(1220), refunds: '0', pending_net: pico(19390), suspense: '0', disputed: '0' } };
  const all = () => [['ACCOUNT', paying, books], ['ACCOUNT', plain, { ...books, account: plain, entries: '1', wallet: pico(1000), billing: null }],
    ['CAPACITY', 'billing', { ...pool, seats: { limit: null, paused: '0', accounts: '1', attempts: '0', reserved: '0' } }], ['CAPACITY', 'burst', pool]];
  const send = async (list = all()) => { for (const [binding, name, books] of list) await adopt(name, books, 200, binding); };
  let paid, again;
  // Everyone who could read or spend. The processor hears that it has to come back.
  const nobody = async why => {
    for (const account of [paying, plain]) {
      for (const r of [await rt.user(account, '/v1/balance', undefined, 503), await hold(account, 'closed', 503), await rt.system(account, 'billing/report', {}, 503)]) assert.equal(r.error, 'not_migrated', why);
      await assert.rejects(
        rt.owner(account, makeOwner)({ op: 'view' }),
        err => err instanceof Error && (
          err.message === 'Owner billing unavailable.'
          || (err.code === 'ERR_ASSERTION' && err.actual === 503 && err.expected === 200 && /^view HTTP 503(?:\n|$)/.test(err.message))
        ),
        why,
      );
    }
    assert.equal((await credit('closed', 503)).error, 'not_migrated', why);
    assert.equal((await rt.system('billing', 'capacity/inventory', { seats: 9 }, 503)).error, 'not_migrated', why);
    await rt.send(again.sale.event, 503);
  };
  const served = async (wallet, pending) => {
    const report = await rt.system(paying, 'billing/report');
    assert.deepEqual([(await rt.user(paying, '/v1/balance')).wallet, report.gross, report.fees, report.pending_net], [usd(wallet), usd(40000), usd(1220), usd(pending)]);
  };
  try {
    await rt.deploy(1);
    await rt.migrate();
    paid = await begin(rt, row, makeOwner);
    await pay(rt, paid);
    await open(rt, other, makeOwner);
    await credit('seed');
    for (const account of [paying, plain]) await rt.user(account, '/v1/balance');
    const older = await rt.copy(paying);
    // `compare` of `begin` knows accounts with one order only.
    const purchase = { kind: 'topup', amount: usd(second.cents) }, call = rt.owner(paying, makeOwner), { quote, revision } = await call({ op: 'quote', purchase }), key = randomUUID();
    await call({ op: 'checkout', key, purchase, ...confirmed(quote) }, revision);
    again = { sale: makeSale({ ...second, account: paying, key }) };
    rt.publish(again.sale);
    await rt.system(paying, 'billing/stripe-link', again.sale.link);
    await rt.send(again.sale.event);
    await served(40800, 19390);
    const right = await rt.copy(paying);

    // Each change with the books that it leaves. Every one of them agrees with itself.
    const dollar = 1000000000000, billing = change => ({ ...books, billing: { ...books.billing, ...change } }), wrong = {
      'a dollar more in a row and in the sum': [{ ...books, wallet: pico(40900) }, () => rt.forge(paying, [`UPDATE entry SET wallet_available = wallet_available + ${dollar} WHERE seq = 2`, `UPDATE tenure SET wallet = wallet + ${dollar}`])],
      'an older copy of the whole store': [{ ...billing({ revision: '5', gross: pico(20000), fees: pico(610), pending_net: '0' }), entries: '1', wallet: pico(20400) }, () => rt.copy(paying, older)],
      'another fee of both payments': [billing({ fees: pico(1420), pending_net: pico(19290) }), () => rt.forge(paying, ["UPDATE gateway_meta SET v = replace(v, '6.100000000000', '7.100000000000') WHERE k = 'billing'"])],
      'a payment that is called settled': [billing({ pending_net: '0' }), () => rt.forge(paying, ["UPDATE gateway_meta SET v = replace(v, '\"settled\":false', '\"settled\":true') WHERE k = 'billing'"])],
    };
    let term = 1;
    for (const [why, [left, change]] of Object.entries(wrong)) {
      await change();
      await rt.deploy(++term);
      await nobody(why);
      const { error, books: found } = await adopt(paying, books, 409);
      assert.deepEqual([error, found], ['books_differ', left], why);
      await send(all().slice(1));
      const report = await rt.inventory([paying, plain], 409);
      assert.deepEqual([report.phase, report.complete, report.unreconciled], ['closed', false, [{ binding: 'ACCOUNT', name: paying }]], why);
      await nobody(why + ', after the listing');
      // The higher number comes first, and then the right store.
      await rt.deploy(++term);
      await rt.copy(paying, right);
      await nobody(why + ', put back');
    }
    // A stop after each step, an account that the list leaves out, and an adoption that nobody sent.
    for (const [n, body] of all().entries()) {
      await send([body]);
      await nobody('after ' + (n + 1) + ' adoptions');
      if (n < 3) assert.equal((await rt.inventory([paying, plain], 409)).unreconciled.length, 3 - n);
      await rt.reopen();
    }
    assert.deepEqual((await rt.inventory([paying], 409)).unnamed, [{ binding: 'ACCOUNT', name: plain }]);
    await nobody('one account left out');
    await send();
    assert.equal((await rt.inventory([paying, plain])).phase, 'open');
    // The first answer of everyone is right, and what comes now counts once.
    await served(40800, 19390);
    assert.equal((await rt.user(plain, '/v1/balance')).wallet, usd(1000));
    again.sale.balance.status = 'available';
    for (let n = 0; n < 2; n++) await rt.send(again.sale.event);
    await rt.send(notice(again.sale, 'invoice.paid', 'gate_settled'));
    await hold(paying, 'later');
    await credit('later');
    await served(40700, 0);
    // The next number starts over, also for the stores that agreed. The bodies of before are too old now.
    await rt.deploy(++term);
    await nobody('the next number');
    assert.equal((await adopt(paying, books, 409)).error, 'books_differ');
    await rt.migrate();
    await served(40700, 0);
    console.log('M7 gate wrong stores=' + Object.keys(wrong).length + ' that agree with themselves served nobody. No step, stop or list with a gap opened anything, and the right store opened with its later entries');
  } finally { await rt.close(); }
}

// An operator mistypes the name of a pool. The listing could never explain a record of it, so nothing is
// stored for it, and the right call goes on at once. A record that is there already keeps every number
// closed, until the registry and that pool are back at a moment before it.
async function mistyped(makeOwner) {
  const row = { ...wallet, tag: 'mistyped' }, account = accountFor(row), rt = runtime(plans.map(p => p.tier), [account]);
  const adopt = (name, books, status) => rt.system('term', 'term/adopt', { binding: 'CAPACITY', name, books }, status), registry = () => rt.system('term', 'term/open');
  const closed = async why => { for (const target of ['/v1/balance', '/v1/computers']) assert.equal((await rt.user(account, target, undefined, 503)).error, 'not_migrated', why); };
  const pool = { headroom: null, proof: null, revoked: '0', allocations: '0', allocated: '0' };
  // Each of these is refused, and no row of any object is another one afterwards.
  const refused = async (why, calls) => {
    const before = await rt.everything();
    for (const call of calls) assert.equal((await call()).error, 'invalid_store', why);
    assert.deepEqual(await rt.everything(), before, why);
  };
  const adoptions = ['biling', 'bursts', 'term', account].flatMap(name => [pool, null].map(books => () => adopt(name, books, 400)));
  try {
    await rt.start();
    const paid = await begin(rt, row, makeOwner);
    await pay(rt, paid);
    await rt.user(account, '/v1/balance');
    await rt.reopen('save');
    // Without a number this is the test stand, and only that one may start a pool of another name. It
    // leaves the record that an earlier revision left everywhere.
    await rt.system('biling', 'capacity/guard');
    for (const number of [2, 3]) {
      await rt.deploy(number);
      await rt.adopt();
      const report = await rt.inventory([account], 409);
      assert.deepEqual([report.phase, report.complete, report.unnamed], ['closed', false, [{ binding: 'CAPACITY', name: 'biling' }]]);
      await refused('a record that is there', adoptions);
      await closed('a record that is there');
    }
    // The higher number comes first. The older registry has fewer closures than the stores.
    await rt.deploy(4);
    assert.equal((await registry()).phase, 'closed');
    await rt.rewind('biling');
    assert.equal((await registry()).phase, 'closed');
    await closed('put back');
    assert.equal((await adopt('burst', null, 503)).error, 'closure_superseded');
    await rt.migrate();
    await paid.compare('paid', true);

    await refused('a pool of another name while accounts are served', [['capacity/guard', {}], ['capacity/pause', { paused: true }], ['capacity/state', {}]].map(([op, body]) => () => rt.system('biling', op, body, 400)));
    await refused('an adoption while accounts are served', adoptions);
    await paid.compare('paid', true);
    // The first call of a number does not even start it.
    await rt.deploy(5);
    await refused('the first call of a number', adoptions);
    assert.deepEqual([(await registry()).phase, (await registry()).term], ['closed', 5]);
    await refused('nothing is adopted yet', adoptions);
    await rt.adopt();
    await refused('everything is adopted', adoptions);
    await closed('everything is adopted');
    assert.equal((await rt.inventory([account])).phase, 'open');
    await paid.compare('paid', true);
    await rt.deploy(6);
    await rt.migrate();
    await paid.compare('paid', true);
    console.log('M7 mistyped pools stored nothing before, during and after a take-over, and the right names went on under the same number. An older record of one kept two numbers closed until the registry and the pool were put back');
  } finally { await rt.close(); }
}

// Two revisions under one number are kept apart by their labels only. Each refuses every label but its own. So
// this one has to refuse the earlier labels, and may leave none of them for an earlier revision to find.
async function labelled(makeOwner) {
  const row = { ...wallet, tag: 'labelled' }, account = accountFor(row), rt = runtime(plans.map(p => p.tier), [account]);
  const calls = [
    ['term', 'term/open', {}], ['term', 'term/adopt', { binding: 'CAPACITY', name: 'billing', books: null }], ['term', 'term/release', {}],
    [account, 'ledger/credit', { event: 'taken', credit: { source: 'wallet', amount: usd(1000) } }],
    ['billing', 'capacity/inventory', { seats: 9 }], ['burst', 'capacity/guard', {}],
  ];
  // Every call is refused and no row of any object changes. The second round comes after a restart.
  const taken = async (label, { sale }) => {
    const before = await rt.everything();
    for (const round of [label, label + ', started again']) {
      for (const [name, op, body] of calls) assert.equal((await rt.system(name, op, body, 503)).error, 'term_taken', `${op}, ${round}`);
      assert.equal((await rt.user(account, '/v1/balance', undefined, 503)).error, 'term_taken', round);
      await rt.send(sale.event, 503);
      assert.deepEqual(await rt.everything(), before, round);
    }
  };
  try {
    await rt.deploy(1);
    await rt.migrate();
    const paid = await begin(rt, row, makeOwner);
    await pay(rt, paid);
    await paid.compare('paid', true);
    await rt.user(account, '/v1/balance');
    const { build } = await rt.system('term', 'term/open'), earlier = ['term2', 'term3'].map(revision => build.replace(/term\d+$/, revision));
    for (const label of earlier) {
      assert.deepEqual(await rt.relabel(label), [build]);
      await taken(label, paid);
      assert.deepEqual(await rt.relabel(build), [label]);
      await paid.compare('paid', true);
    }
    assert(!earlier.includes(build), build + ' is the label of an earlier revision');
    // A higher number takes over from an earlier revision.
    await rt.relabel(earlier.at(-1));
    await rt.deploy(2);
    await rt.migrate();
    await paid.compare('paid', true);
    console.log('M7 number of an earlier revision: ' + build + ' answered term_taken to every call, also after a restart, and changed no row. No row of its own has an earlier label. A higher number took over');
  } finally { await rt.close(); }
}

// A replaced Worker still runs, and calls that began before the switch reach its objects. Only the
// Worker that claimed a store last may change it.
async function replaced(makeOwner) {
  const row = tag => ({ ...(tag === 'pack' ? wallet : plans[0]), tag: 'late_' + tag }), tags = ['plan', 'pack', 'idle'];
  const accounts = tags.map(row).map(accountFor), tiers = plans.map(p => p.tier);
  const old = runtime(tiers, accounts), next = runtime(tiers, accounts, { beside: old });
  try {
    await old.start();
    await old.system('billing', 'capacity/inventory', { seats: 2 });
    const [plan, pack] = await Promise.all(['plan', 'pack'].map(tag => begin(old, row(tag), makeOwner)));
    await plan.register(); await pack.register();
    for (const c of [plan, pack]) c.sale.balance.status = 'available';
    const idle = await open(old, row('idle'), makeOwner);
    await old.send(plan.sale.event);
    const hold = request => [plan.account, '/v1/ledger/hold', { request, item: { kind: 'machine', size: 'default' }, max: usd(100) }];
    await old.user(...hold('before'));
    const purchase = { kind: 'subscribe', tier: plans[0].tier, seats: 1 };
    const order = async (rt, { account }) => {
      const call = rt.owner(account, makeOwner), { quote, revision } = await call({ op: 'quote', purchase });
      const action = { op: 'checkout', key: randomUUID(), purchase, ...confirmed(quote) };
      return (by = call) => by(action, revision);
    };
    const late = await order(old, idle), reload = { op: 'configure', key: randomUUID(), amount: usd(wallet.cents), cap: usd(wallet.cents) }, { revision } = await plan.call({ op: 'view' });

    // The new one answers for each store once. Both processes live, and the late calls arrive.
    await next.start();
    for (const account of accounts) await next.system(account, 'ledger/state');
    await next.system('billing', 'capacity/inventory', { seats: 2 });
    const books = async rt => JSON.stringify([await Promise.all(accounts.map(async a => [await rt.system(a, 'ledger/state'), (await rt.owner(a, makeOwner)({ op: 'view' })).invoices])), (await rt.system('billing', 'capacity/inventory', { seats: 2 })).reserved]);
    const before = await books(next);
    for (let n = 0; n < 2; n++) {
      await old.send(pack.sale.event, 503);
      await assert.rejects(late(), /503/);
      await assert.rejects(plan.call(reload, revision), /503/);
      assert.equal((await old.user(...hold('late'), 503)).error, 'stale_writer');
      assert.equal((await old.user(plan.account, '/v1/balance', undefined, 503)).error, 'stale_writer');
      for (const [op, body] of [['capacity/inventory', { seats: 9 }], ['capacity/pause', { paused: true }]]) assert.equal((await old.system('billing', op, body, 503)).error, 'stale_writer');
      assert.equal((await old.system(plan.account, 'billing/stripe-link', pack.sale.link, 503)).error, 'stale_writer');
      assert.equal(await books(next), before);
    }
    // The callers come back to the writer, and each call counts once.
    for (let n = 0; n < 2; n++) {
      await next.send(pack.sale.event);
      await late(next.owner(idle.account, makeOwner));
      await next.user(...hold('late'));
      await next.owner(plan.account, makeOwner)(reload, revision);
    }
    const ends = await Promise.all([plan, pack].map(async c => (await next.system(c.account, 'ledger/state')).entries.length));
    assert.deepEqual([ends, (await next.system('billing', 'capacity/inventory', { seats: 2 })).reserved], [[3, 1], 2]);
    // The old Worker starts again. It is then the last to claim, and the other one stops.
    await old.hand();
    await old.user(...hold('again'));
    assert.equal((await next.user(...hold('other'), 503)).error, 'stale_writer');
    console.log('M7 replaced Worker late notice, checkout, settings, spend, link, seat limit and pause=503 with unchanged books. The writer took each once');
  } finally { try { await next.close(); } finally { await old.close(); } }
}

// An owner who hears every answer, also a refusal. `stock` is what the seat pool compares.
function probeOwner({ env, session, account, by }) {
  const call = createBillingClient(env, session);
  return async (action, revision) => {
    const response = await call(account, by, action, revision), body = await response.json();
    return { status: response.status, error: body.error ?? null, stock: body.stock ?? null };
  };
}
const answer = r => { const error = r.error ?? r.body?.error; return String(r.status) + (error ? ' ' + error : ''); };

// Item 10, one store at a time. A seat checkout takes its seat from the pool `billing`, so an account
// and that pool are linked while the account has a seat checkout or seats there, now or in the copy.
// Each case puts a store back as the README says: a higher number, the copy, the books of every store
// as they are then, the listing, and what the store missed. The pool has one seat, and at the end a
// rival account asks for it.
async function putBack(makeOwner, { tag, row: kind, at, back }) {
  const row = { ...kind, tag: 'back_' + tag }, rival = { ...plans[0], tag: 'back_' + tag + '_rival' };
  const [account, other] = [row, rival].map(accountFor), rt = runtime(plans.map(p => p.tier), [account, other]);
  // The raw rows of the pool: [revision, units] of each claim, and the open checkouts.
  const claims = async () => {
    const rows = new Map((await rt.stored()).find(o => o.kind === 'pot' && o.name === 'billing').rows);
    const claim = name => rows.get('pool_claim').filter(c => c.account === name).map(c => [Number(c.revision), Number(c.units)])[0] ?? null;
    return { claim: claim(account), rival_claim: claim(other), open_checkouts: rows.get('pool_attempt').length };
  };
  try {
    let term = 1;
    await rt.deploy(term);
    await rt.migrate();
    await rt.system('billing', 'capacity/inventory', { seats: 1 });
    const opened = await open(rt, row, makeOwner);
    await open(rt, rival, makeOwner);
    // Both stores, as they are at one stop.
    const save = async () => ({ account: await rt.copy(account), pool: await rt.copy('billing') });
    let copy = at === 'order' && await save();
    const c = await begin(rt, row, makeOwner, opened);
    if (at === 'checkout') copy = await save();
    await pay(rt, c);
    const s = c.sale, owner = () => rt.owner(account, probeOwner), before = (await owner()({ op: 'view' })).stock;

    await rt.deploy(++term);
    let turn;
    for (let n = 0; n < 3 && turn?.ready !== 1; n++) turn = await rt.system('term', 'term/open');
    assert.deepEqual([turn.phase, turn.ready], ['closed', 1]);
    for (const store of back) await rt.copy(store === 'pool' ? 'billing' : account, copy[store]);
    await rt.migrate();
    const seen = {};
    if (back.includes('account')) {
      // The account missed its order, the registration and the processor's notices. They come again in
      // the order of the first time, as in item 10.
      seen.order = answer(await c.resend(owner()));
      seen.unregistered = answer(await rt.send(s.event, null));
      seen.register = answer(await c.register(s.link, null));
      s.balance.status = 'pending';
      rt.records.set('events/' + s.event.id, { ...structuredClone(s.event), pending_webhooks: 1 });
      const notices = [['checkout.session.completed', 'checkout'], ...(row.tier ? [['customer.subscription.updated', 'subscription']] : []), ['invoice.paid'], ['payment_intent.succeeded', 'intent'], ['charge.updated', 'available']];
      seen.notices = [];
      for (const [type, name] of notices) {
        if (name === 'available') s.balance.status = 'available';
        seen.notices.push(answer(await rt.send(name ? notice(s, type, name) : s.event, null)));
      }
    }
    // Then the account writes twice: a repeated notice, and its own reload settings.
    seen.repeat = answer(await rt.send(s.event, null));
    const { stock: now } = await owner()({ op: 'view' });
    seen.settings = answer(await owner()({ op: 'configure', key: randomUUID(), amount: usd(wallet.cents), cap: usd(wallet.cents) }, now && Number(now.revision)));
    const purchase = { kind: 'subscribe', tier: rival.tier, seats: 1 }, theirs = rt.owner(other, probeOwner);
    const { quote, revision } = await rt.owner(other, makeOwner)({ op: 'quote', purchase });
    seen.rival = answer(await theirs({ op: 'checkout', key: randomUUID(), purchase, ...confirmed(quote) }, revision));
    const end = (await owner()({ op: 'view' })).stock, stock = await rt.system('billing', 'capacity/inventory', { seats: 1 }, null);
    const rivalUnits = Number((await theirs({ op: 'view' })).stock?.units ?? 0);
    Object.assign(seen, {
      postings: (await rt.system(account, 'ledger/state')).entries.length, seats: Number(end.units),
      revision: [Number(before.revision), Number(end.revision)], ...await claims(),
      reserved: stock.status === 200 ? Number(stock.body.reserved) : answer(stock), sold: Number(end.units) + rivalUnits,
    });
    console.log('M7 put back ' + back.join(' and ') + ' from the ' + at + ' ' + JSON.stringify(seen));
    return seen;
  } finally { await rt.close(); }
}

// What every case measured. The copy is from the pending seat checkout of item 10, or from before that
// order. The pair is the control: one posting, one seat, and a pool whose claim is the account's revision.
const resent = { order: '200', unregistered: '409 reconcile_purchase', register: '200' };
const kept = { repeat: '200', settings: '200', rival: '409 no_capacity', postings: 1, seats: 1, revision: [5, 6], claim: [6, 1], rival_claim: null, open_checkouts: 0, reserved: 1, sold: 1 };
const putBacks = {
  pair: { row: plans[0], at: 'checkout', back: ['account', 'pool'], expect: { ...resent, notices: Array(5).fill('200'), ...kept } },
  // Alone from the pending checkout, both stores still hold the same seat, and nothing goes wrong.
  account: { row: plans[0], at: 'checkout', back: ['account'], expect: { ...resent, notices: Array(5).fill('200'), ...kept } },
  pool: { row: plans[0], at: 'checkout', back: ['pool'], expect: kept },
  // An account from before its seat checkout: the pool's claim is newer, so the order is refused, the
  // payment is never granted, and the pool keeps that seat for nobody.
  account_early: {
    row: plans[0], at: 'order', back: ['account'], expect: {
      order: '409 reservation_conflict', unregistered: '409 reconcile_purchase', register: '409 unknown_invoice', notices: Array(5).fill('409 reconcile_purchase'),
      repeat: '409 reconcile_purchase', settings: '200', rival: '409 no_capacity', postings: 0, seats: 0, revision: [5, 1], claim: [5, 1], rival_claim: null, open_checkouts: 0, reserved: 1, sold: 0,
    },
  },
  // A pool from before the seat checkout: it sells the account's seat again, and every billing write of
  // the account answers 503 after the account stored it.
  pool_early: {
    row: plans[0], at: 'order', back: ['pool'], expect: {
      repeat: '503 retry_delivery', settings: '503 inventory_reconciliation_pending', rival: '200', postings: 1, seats: 1, revision: [5, 6], claim: null, rival_claim: [1, 1], open_checkouts: 0, reserved: 1, sold: 2,
    },
  },
  // A wallet top-up takes no seat. The account is not linked, goes back alone, and the free seat stays for sale.
  unlinked: { row: wallet, at: 'checkout', back: ['account'], expect: { ...resent, notices: Array(4).fill('200'), ...kept, rival: '200', seats: 0, claim: [6, 0], rival_claim: [1, 1] } },
};

export async function restoredAlone(makeOwner = wireOwner, only = Object.keys(putBacks)) {
  for (const tag of only) assert.deepEqual(await putBack(makeOwner, { tag, ...putBacks[tag] }), putBacks[tag].expect, tag);
  console.log('M7 put back as a pair, or alone from the pending checkout: one posting and one seat. Alone from before the seat checkout: a pool sold the seat twice, and an account never got the payment. An unlinked account went back alone');
}

const ROLLBACK_EVENT_FIELDS = {
  pending: ['key', 'op'],
  failed: ['key', 'op'],
  paid: ['amount', 'fee', 'key', 'op', 'payment', 'settled'],
  settled: ['key', 'net', 'op', 'payment'],
  refund: ['amount', 'key', 'op', 'payment', 'refund'],
  trigger: ['key', 'op'],
  boundary: ['end_ms', 'key', 'op'],
};

function assertRollbackCompatible(stored) {
  for (const obj of stored.filter(o => o.kind === 'account')) {
    const raw = (new Map(obj.rows).get('gateway_meta') ?? []).find(r => r.k === 'billing')?.v;
    if (!raw) continue;
    const book = JSON.parse(raw);
    for (const [id, event] of Object.entries(book.deliveries ?? {})) {
      const expected = Object.hasOwn(ROLLBACK_EVENT_FIELDS, event?.op) ? ROLLBACK_EVENT_FIELDS[event.op] : null;
      assert.ok(expected, `${obj.name} delivery ${id} uses incompatible op ${JSON.stringify(event?.op)}`);
      assert.deepEqual(Object.keys(event).sort(), expected, `${obj.name} delivery ${id} has incompatible fields`);
    }
  }
}

async function rollbackAfterFailedRefund(makeOwner) {
  const failedRow = { ...wallet, tag: 'rb_failed' }, plainRow = { ...wallet, tag: 'rb_plain' };
  const rt = runtime(plans.map(p => p.tier), [failedRow, plainRow].map(accountFor));
  try {
    await rt.deploy(1);
    await rt.migrate();
    const paidA = await begin(rt, failedRow, makeOwner), paidB = await begin(rt, plainRow, makeOwner);
    await pay(rt, paidA);
    await pay(rt, paidB);
    const refunds = refundsOf(paidA.sale, rt.records);
    const r1 = refunds.add(wallet.cents), r1Created = refunds.notice(r1, 'refund.created');
    await rt.send(r1Created);
    refunds.fail(r1);
    const r1Failed = refunds.notice(r1, 'refund.failed');
    await rt.send(r1Failed);
    const r2 = refunds.add(wallet.cents), r2Created = refunds.notice(r2, 'refund.created');
    await rt.send(r2Created);
    refunds.fail(r2, 'canceled');
    const r2Canceled = refunds.notice(r2, 'refund.failed');
    await rt.send(r2Canceled);
    const r3 = refunds.add(wallet.cents);
    await rt.send(refunds.notice(r3, 'refund.created'));
    refunds.fail(r3);
    await rt.send(refunds.notice(r3, 'refund.failed'));
    assertRollbackCompatible(await rt.stored());

    await rt.deploy(2);
    await rt.migrate();
    const snapshot = async c => {
      const { database_size, ...ledger } = await rt.system(c.account, 'ledger/state');
      return {
        revision: (await c.call({ op: 'view' })).revision,
        report: await rt.system(c.account, 'billing/report'),
        ledger,
      };
    };
    for (const c of [paidA, paidB]) {
      const s = await snapshot(c);
      assert.equal(s.ledger.balance.wallet, usd(wallet.grant));
      assert.equal(s.report.refunds, usd(0));
      assert.equal(s.report.suspense_pico, '0');
    }
    const before = await snapshot(paidA);
    for (const event of [r1Created, r1Failed, r2Created, r2Canceled]) {
      await rt.send(event);
      assert.deepEqual(await snapshot(paidA), before);
    }
    for (const [baseEvent, type] of [[r1Created, 'refund.created'], [r1Failed, 'refund.failed']]) {
      const eventPath = 'events/' + baseEvent.id, savedEvent = rt.records.get(eventPath);
      const alteredAmount = structuredClone(baseEvent);
      alteredAmount.data.object.amount = wallet.cents - 1;
      const differentType = { ...notice(paidA.sale, 'invoice.paid', 'rb_swap'), id: baseEvent.id };
      const otherFailed = { ...refunds.notice(r3, type, 'rb_swap'), id: baseEvent.id };
      for (const [body, swap] of [
        [alteredAmount, false],
        [alteredAmount, true],
        [differentType, false],
        [differentType, true],
        [otherFailed, true],
      ]) {
        rt.records.set(eventPath, swap ? structuredClone(body) : savedEvent);
        await rt.send(body, 409);
        assert.deepEqual(await snapshot(paidA), before);
      }
      rt.records.set(eventPath, savedEvent);
      await rt.send(baseEvent);
      assert.deepEqual(await snapshot(paidA), before);
    }
    const chargePath = 'charges/' + paidA.sale.charge.id;
    const listPath = chargePath + '/refunds';
    const r1Path = 'refunds/' + r1.id;
    const curCharge = rt.records.get(chargePath), curList = rt.records.get(listPath), curR1 = rt.records.get(r1Path);
    rt.records.set(chargePath, { ...curCharge, amount_refunded: wallet.cents, refunded: true });
    rt.records.set(listPath, {
      ...curList,
      data: curList.data.map(r => r.id === r1.id ? { ...r, status: 'succeeded', failure_balance_transaction: null } : r),
    });
    rt.records.set(r1Path, { ...curR1, status: 'succeeded', failure_balance_transaction: null });
    const wrongAmtStale = structuredClone(r1Failed);
    wrongAmtStale.id = 'evt_rb_stale_wrong_amt';
    wrongAmtStale.data.object.amount = wallet.cents - 1;
    rt.records.set('events/' + wrongAmtStale.id, structuredClone(wrongAmtStale));
    await rt.send(wrongAmtStale, 409);
    rt.records.set(chargePath, curCharge);
    rt.records.set(listPath, curList);
    rt.records.set(r1Path, curR1);
    console.log('M7 rollback after failed and canceled refund: both accounts compatible, balances=204, replays=200, mismatches=409');
  } finally { await rt.close(); }
}

export async function runPaired(makeOwner) {
  const rt = runtime(plans.map(p => p.tier), [...cases, extraSeat, expired, successor, lapsed, returned, bystander, undone, hidden, unmoved, rival, sooner].map(accountFor));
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
    await unmatched(rt, makeOwner);
    await failedRefund(rt, makeOwner);
    await lateMovement(rt, makeOwner);
    await rivalMovement(rt, makeOwner);
    await firstAnswers(rt, makeOwner);
    await lapse(rt, makeOwner);
    await expiry(rt, makeOwner);
  } finally { await rt.close(); }
  await replaced(makeOwner);
  await abandoned(makeOwner);
  await rollback(makeOwner);
  await migrated(makeOwner);
  await overtaken(makeOwner);
  await gated(makeOwner);
  await mistyped(makeOwner);
  await labelled(makeOwner);
  await restoredAlone(makeOwner);
  await rollbackAfterFailedRefund(makeOwner);
}

if (import.meta.main) await runPaired(wireOwner);
