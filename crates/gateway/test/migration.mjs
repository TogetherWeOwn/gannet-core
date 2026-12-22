// The migration from an earlier Worker, as an operator does it. The expected books come from the
// raw rows of each store and from nothing that the Worker under test says.
import assert from 'node:assert/strict';
import { cpSync, existsSync, mkdtempSync, readdirSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { DatabaseSync } from 'node:sqlite';

const pico = text => BigInt(text.replace('.', '')), sum = (rows, pick) => String(rows.reduce((total, row) => total + pick(row), 0n));

// `db` has to read integers as BigInt. An object that has no account and no pool holds nothing.
export function booksOf(db) {
  const has = name => !!db.prepare("SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?").get(name);
  const rows = name => has(name) ? db.prepare('SELECT * FROM ' + name).all() : [];
  if (has('gateway_meta')) {
    const entries = rows('entry'), [plan] = rows('plan'), [allowance] = rows('burst_allowance');
    // A Worker from before the allowance keeps its settings in the plan, and they may only lower it.
    const limits = [allowance, plan && (plan.burst_enabled || plan.burst_cap) && { enabled: plan.burst_enabled, cap: plan.burst_cap }].filter(Boolean);
    const least = limits.map(l => l.cap).sort((a, b) => a < b ? -1 : 1)[0];
    const billing = JSON.parse(rows('gateway_meta').find(r => r.k === 'billing')?.v ?? 'null');
    const orders = Object.values(billing?.orders ?? {}), paid = orders.filter(o => o.payment);
    // The rows alone do not say what an order under review is about. Take that from the processor's statement.
    const clear = orders.every(({ invoice, processor_returned: returned, refunds_seen: seen }) => invoice.state !== 'review' && !Object.keys(seen ?? {}).length && pico(returned ?? '0') <= pico(invoice.refund));
    return {
      account: rows('access_account')[0]?.account ?? null, members: String(rows('member').filter(m => m.active).length),
      seats: plan ? String(plan.purchased) : null, burst: limits.length && limits.every(l => l.enabled) ? String(least) : null,
      requests: String(rows('request').length), entries: String(entries.length),
      monthly: sum(entries, r => r.monthly_available), monthly_held: sum(entries, r => r.monthly_held),
      wallet: sum(entries, r => r.wallet_available), wallet_held: sum(entries, r => r.wallet_held),
      billing: billing && {
        revision: String(billing.revision), gross: sum(paid, o => pico(o.invoice.due)),
        fees: sum(paid, o => pico(o.payment.fee)), refunds: sum(orders, o => pico(o.invoice.refund)),
        pending_net: sum(paid.filter(o => !o.invoice.settled), o => pico(o.invoice.due) - pico(o.payment.fee)), suspense: clear ? '0' : null, disputed: clear ? '0' : null,
      },
    };
  }
  if (!has('headroom')) return null;
  const room = rows('estimate')[0] ?? rows('headroom').find(r => r.version < 2n ** 63n - 1n), lent = rows('allocation');
  const books = {
    headroom: room ? Object.fromEntries(['version', 'requests', 'tokens', 'paused'].map(k => [k, String(room[k])])) : null,
    proof: rows('proof')[0]?.id ?? null, revoked: String(rows('revocation').length),
    allocations: String(lent.length), allocated: sum(lent, r => r.tokens),
  };
  const own = has('pool_limit') ? 'pool' : 'seat', [limit] = rows(own + '_limit'), claims = rows(own + '_claim'), attempts = rows(own + '_attempt');
  if (!has(own + '_limit')) return books;
  const most = new Map();
  for (const { account, units } of [...claims, ...attempts]) if (units >= (most.get(account) ?? 0n)) most.set(account, units);
  const paused = has('pool_pause') ? rows('pool_pause').length : db.prepare("SELECT 1 FROM sqlite_master WHERE type = 'trigger' AND name = 'seat_pause'").all().length;
  return { ...books, seats: { limit: limit ? String(limit.seats) : null, paused: String(paused), accounts: String(claims.length), attempts: String(attempts.length), reserved: sum([...most.values()], u => u) } };
}

// The objects with stored data under `directory`, as the platform lists them by id.
export function listing(directory) {
  const copy = mkdtempSync(join(tmpdir(), 'gannet-listing-')), found = [];
  try {
    for (const [binding, kind] of [['ACCOUNT', '-Account'], ['CAPACITY', '-Capacity']]) {
      const name = existsSync(directory) && readdirSync(directory).find(d => d.endsWith(kind));
      if (!name) continue;
      cpSync(join(directory, name), join(copy, name), { recursive: true });
      for (const file of readdirSync(join(copy, name)).filter(f => /^[0-9a-f]{64}\.sqlite$/.test(f))) {
        const db = new DatabaseSync(join(copy, name, file), { readBigInts: true });
        try {
          const tables = db.prepare("SELECT name FROM sqlite_master WHERE type = 'table'").all().map(t => t.name).filter(t => !t.startsWith('_cf_'));
          if (tables.length) found.push({ binding, id: file.slice(0, 64), registry: tables.includes('registry'), books: booksOf(db) });
        } finally { db.close(); }
      }
    }
    return found;
  } finally { rmSync(copy, { recursive: true, force: true }); }
}

// Adopts every stored account and the pools, and gives the names of the accounts. That is all a
// release needs. `ask(op, body)` sends a signed call to the registry. A pool does not store its name,
// so its books only have to be among the stored ones.
export async function adoptAll(directory, ask, pools = ['billing', 'burst']) {
  const stored = listing(directory), adopt = async (binding, name, books) => ask('term/adopt', { binding, name, books });
  const accounts = stored.filter(o => o.binding === 'ACCOUNT').map(o => o.books);
  for (const books of accounts) assert.equal((await adopt('ACCOUNT', books.account, books)).status, 200, books.account);
  for (const name of pools) {
    const { status, body: { books } } = await adopt('CAPACITY', name, null);
    assert.equal(status, 409, name);
    const { headroom, seats } = books;
    if (headroom || seats?.limit) assert(stored.some(o => JSON.stringify(o.books) === JSON.stringify(books)), name);
    assert.equal((await adopt('CAPACITY', name, books)).status, 200, name);
  }
  return accounts.map(b => b.account);
}

// The same, and then the whole listing. That opens the stores.
export async function migrate(directory, ask, pools) {
  const names = await adoptAll(directory, ask, pools);
  const ids = binding => listing(directory).filter(o => o.binding === binding).map(o => o.id);
  const inventory = known => ask('term/inventory', { earlier_stopped: true, accounts: known, objects: { ACCOUNT: ids('ACCOUNT'), CAPACITY: ids('CAPACITY') } });
  if (names.length) {
    const short = await inventory(names.slice(1));
    assert.deepEqual([short.status, short.body.unnamed?.map(s => s.name)], [409, [names[0]]]);
  }
  const end = await inventory(names);
  assert.deepEqual([end.status, end.body.phase], [200, 'open'], JSON.stringify(end.body));
  return names.length;
}
