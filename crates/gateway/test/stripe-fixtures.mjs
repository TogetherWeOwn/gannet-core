// Fictional API records. Changing a lookup result must leave the registered
// purchase, earlier snapshots and every other lookup untouched.
export function makeSale({ account, key, tier = null, quantity = 1, cents, fee, tag, subscription }) {
  const link = {
    sandbox: 'acct_gannet_fixture', account, key, customer: 'cus_' + account,
    checkout: 'cs_test_' + tag, invoice: 'in_' + tag, line: 'il_' + tag,
    intent: 'pi_' + tag, charge: 'ch_' + tag, subscription: tier ? subscription ?? 'sub_' + tag : null,
    price: tier ? 'price_' + tier : null, tier, quantity,
    amount: (BigInt(cents) / 100n) + '.' + String(cents % 100).padStart(2, '0') + '0000000000',
  };
  const metadata = () => ({ gannet_account: account, gannet_order: key, price_version: '2026-12-18' });
  const usd = { livemode: false, currency: 'usd' };
  const price = () => tier ? { ...usd, object: 'price', id: link.price, type: 'recurring' } : null;
  const purchase = { ...usd, customer: link.customer, invoice: link.invoice, payment_intent: link.intent };
  const balance = {
    ...usd, object: 'balance_transaction', id: 'txn_' + tag, type: 'charge', source: link.charge,
    amount: cents, fee, net: cents - fee, status: 'pending',
  };
  const sale = {
    link,
    customer: { object: 'customer', id: link.customer, livemode: false, metadata: { gannet_account: account } },
    session: {
      ...purchase, object: 'checkout.session', id: link.checkout, mode: tier ? 'subscription' : 'payment',
      status: 'complete', payment_status: 'paid', amount_total: cents, client_reference_id: key,
      subscription: link.subscription, payment_intent: tier ? null : link.intent, metadata: metadata(),
    },
    invoice: {
      ...usd, object: 'invoice', id: link.invoice, customer: link.customer, subscription: link.subscription,
      payment_intent: link.intent, charge: link.charge, status: 'paid', paid: true,
      amount_paid: cents, amount_due: cents, amount_remaining: 0, total: cents, metadata: metadata(),
      lines: {
        object: 'list', has_more: false, data: [{
          ...usd, object: 'line_item', id: link.line, invoice: link.invoice, subscription: link.subscription,
          amount: cents, quantity, price: price(), metadata: metadata(),
        }],
      },
    },
    subscription: tier ? {
      ...usd, object: 'subscription', id: link.subscription, customer: link.customer, status: 'active',
      latest_invoice: link.invoice, metadata: metadata(),
      items: { object: 'list', has_more: false, data: [{ id: 'si_' + tag, object: 'subscription_item', price: price(), quantity }] },
    } : null,
    intent: {
      ...usd, object: 'payment_intent', id: link.intent, customer: link.customer, invoice: link.invoice,
      latest_charge: link.charge, status: 'succeeded', amount: cents, amount_received: cents, metadata: metadata(),
    },
    charge: {
      ...purchase, object: 'charge', id: link.charge, balance_transaction: balance.id,
      status: 'succeeded', paid: true, captured: true, amount: cents, amount_captured: cents,
      refunded: false, amount_refunded: 0, metadata: metadata(),
    },
    balance,
    refund: {
      ...usd, object: 'refund', id: 're_' + tag, payment_intent: link.intent, charge: link.charge,
      status: 'succeeded', amount: cents, balance_transaction: 'txn_refund_' + tag, metadata: metadata(),
    },
  };
  sale.event = delivery(sale, 'invoice.paid', 'evt_' + tag);
  return sale;
}

const records = {
  'checkout.session': 'session', 'customer.subscription': 'subscription',
  invoice: 'invoice', payment_intent: 'intent', charge: 'charge', refund: 'refund',
};

export function delivery(sale, type, id) {
  const record = records[type.slice(0, type.lastIndexOf('.'))];
  if (!record || !sale[record]) throw new Error('Missing fixture for ' + type);
  return {
    object: 'event', id, type, account: sale.link.sandbox, api_version: '2025-02-24.acacia',
    livemode: false, created: 1797552000, data: { object: structuredClone(sale[record]) },
  };
}
