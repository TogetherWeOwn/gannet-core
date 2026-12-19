// The guarded downgrade, local only. Before a previous Worker may serve this build's
// storage, every persisted object must carry the guard: each account its triggers
// (src/guard.sql) with legacy plan burst columns at 0, each pot its legacy headroom pinned
// at the largest version with nothing to lend, and the deployment pot "burst" among them.
// `guard` asks the running build to install and confirm it for named objects; `scan` then
// reads every object file with the runtime stopped and refuses on anything unguarded.
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import { isDeepStrictEqual } from 'node:util';
import { system } from './runtime.mjs';

export const PIN = 9223372036854775807n;
const layout = fs.readFileSync(new URL('../src/access_layout.sql', import.meta.url), 'utf8');
const { tiers } = JSON.parse(fs.readFileSync(new URL('../../../contract/v1/catalog.json', import.meta.url), 'utf8'));
const streams = new Map(tiers.map((t, i) => [t.seat_price, {
  streams: BigInt(t.streams), ceiling: tiers[i + 1] ? BigInt(tiers[i + 1].streams) : null,
}]));
const norm = (s) => s.replace(/\s+/g, ' ').trim();
/// The trigger statements by name, as SQLite stores them.
export const TRIGGERS = new Map(
  fs.readFileSync(path.join(import.meta.dirname, '../src/guard.sql'), 'utf8')
    .split(/\n\s*\n/).map((b) => b.trim()).filter((b) => b.startsWith('CREATE TRIGGER'))
    .map((b) => [b.split(/\s+/)[2], norm(b)]),
);

/// Asks the running build to guard `accounts` and `pots`, the deployment pot always.
export async function guard(base, { accounts = [], pots = [] } = {}) {
  const asked = [];
  for (const pot of new Set(['burst', ...pots])) {
    const r = await system(base, 'capacity/guard', pot, {});
    asked.push({ kind: 'pot', name: pot, status: r.status, body: r.json ?? r.text });
  }
  for (const account of accounts) {
    const r = await system(base, 'downgrade/check', account, {});
    asked.push({ kind: 'account', name: account, status: r.status, body: r.json ?? r.text });
  }
  return { ready: asked.every((r) => r.status === 200 && r.body?.guarded === true), asked };
}

/// Whether the answers permit the next Worker to start. `stored` names every stored object and
/// `handoff` is the value that the running build was started with. An object needs an answer, and
/// each of its answers has to pass and repeat that value. One from before that start, or from
/// another handoff, proves nothing, because the object could change after it.
export function permits(asked, stored, handoff) {
  const pots = ['billing', 'burst'].map((name) => ({ kind: 'pot', name }));
  return [...stored, ...pots].every(({ kind, name }) => {
    const answers = asked.filter((a) => a.kind === kind && a.name === name);
    return answers.length > 0 && answers.every(({ status, body }) =>
      status === 200 && body?.guarded === true && isDeepStrictEqual(body.handoff, handoff));
  });
}

function inspect(db, cls) {
  const tables = new Set(db.prepare("SELECT name FROM sqlite_master WHERE type = 'table'").all().map((r) => r.name));
  const name = tables.has('__miniflare_do_name') ? db.prepare('SELECT name FROM __miniflare_do_name').get()?.name ?? null : null;
  const problems = [];
  if (cls === 'Account') {
    if (!tables.has('gateway_meta')) return { kind: 'account', name, empty: true, problems };
    if (db.prepare(layout).get().layout !== 'guarded') problems.push('incompatible access tables');
    const limits = tables.has('stream_tier') ? db.prepare('SELECT * FROM stream_tier').all() : [];
    if (limits.length !== streams.size || limits.some((r) =>
      r.streams !== streams.get(r.price)?.streams || r.ceiling !== streams.get(r.price)?.ceiling)) {
      problems.push('stream tiers differ from the catalog');
    }
    const stored = new Map(db.prepare("SELECT name, sql FROM sqlite_master WHERE type = 'trigger'").all().map((r) => [r.name, norm(r.sql)]));
    for (const [n, sql] of TRIGGERS) if (stored.get(n) !== sql) problems.push(stored.has(n) ? `trigger ${n} altered` : `trigger ${n} missing`);
    if (!tables.has('burst_allowance')) problems.push('burst_allowance missing');
    const plan = tables.has('plan') ? db.prepare('SELECT burst_enabled, burst_cap FROM plan').all() : [];
    if (plan.some((p) => p.burst_enabled !== 0n || p.burst_cap !== 0n)) problems.push('legacy plan can burst');
    const vm = kind => db.prepare('SELECT v FROM gateway_meta WHERE k GLOB ?').all('vm1/' + kind + '/*').map(r => JSON.parse(r.v));
    const runs = vm('run');
    const attempts = vm('attempt');
    const control = JSON.parse(db.prepare("SELECT v FROM gateway_meta WHERE k='vm1/control'").get()?.v ?? '{}');
    const inventory = new Map(attempts.map(a => [a.attempt,a]));
    if (runs.length !== attempts.length || inventory.size !== runs.length || runs.some(r => {
      const a = inventory.get(name + '/attempt/' + r.id);
      return !a || a.tenant !== name || a.size !== r.size ||
        (r.start !== null && a.start !== r.start) || (r.stop !== null && a.stop !== r.stop) ||
        (a.start === null && !a.removed) || !a.machine?.startsWith(name + '/vm/') ||
        (r.fresh ? a.machine !== name + '/vm/' + r.id :
          inventory.get(name + '/attempt/' + a.source)?.machine !== a.machine);
    })) problems.push('computer inventory mismatch');
    if (runs.some(r => !['removed','refused'].includes(r.state)) ||
        control.unisolated || control.conflicting || attempts.some(a => !a.removed) ||
        vm('snapshot').length) problems.push('computers still require recovery');
    if (runs.some(r => r.fee !== '0.000000000000') &&
        db.prepare('SELECT enabled FROM burst_allowance').get()?.enabled !== 0n) problems.push('old premium reader cannot count start fees');
    const schema = db.prepare("SELECT v FROM gateway_meta WHERE k = 'schema'").get()?.v;
    if (schema !== '2') problems.push(`schema ${schema}: the previous Worker would refuse every call`);
    return { kind: 'account', name, problems };
  }
  if (!tables.has('headroom')) return { kind: 'pot', name, empty: true, problems };
  const rows = db.prepare('SELECT version, requests, tokens, paused FROM headroom').all();
  const pinned = rows.length === 1 && rows[0].version === PIN && rows[0].requests === 0n && rows[0].tokens === 0n && rows[0].paused === 1n;
  if (!pinned) problems.push(`headroom not pinned: ${JSON.stringify(rows, (_, v) => (typeof v === 'bigint' ? String(v) : v))}`);
  return { kind: 'pot', name, problems };
}

/// Reads every account and pot file under `persist`, with the runtime stopped. Ready only
/// when nothing is unguarded and the deployment pot is pinned. An object with no tables
/// yet is listed, not refused: the previous Worker would create it unguarded, and the
/// pinned pot refuses its bursts.
export function scan(persist, { accounts, pots }) {
  const objects = [];
  // A killed runtime leaves recent writes in each file's write-ahead log, which a
  // read-only open may not see. Each object is read from a copy that SQLite may recover.
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), 'gannet-scan-'));
  try {
    for (const cls of ['Account', 'Capacity']) {
      const dir = path.join(persist, 'v3', 'do', `gannet-gateway-${cls}`);
      if (!fs.existsSync(dir)) continue;
      // metadata.sqlite is the local runtime's own index, not an object.
      for (const f of fs.readdirSync(dir).filter((f) => f.endsWith('.sqlite') && f !== 'metadata.sqlite').sort()) {
        for (const ext of ['', '-wal', '-shm']) if (fs.existsSync(path.join(dir, f + ext))) fs.copyFileSync(path.join(dir, f + ext), path.join(tmp, f + ext));
        const db = new DatabaseSync(path.join(tmp, f), { readBigInts: true });
        try {
          objects.push({ file: f.slice(0, 12), ...inspect(db, cls) });
        } finally {
          db.close();
        }
      }
    }
  } finally {
    fs.rmSync(tmp, { recursive: true, force: true });
  }
  const unsafe = objects.filter((o) => o.problems.length > 0);
  for (const [kind, names] of [['account', accounts], ['pot', pots]]) {
    for (const name of names) {
      const matches = objects.filter((o) => o.kind === kind && o.name === name && !o.empty);
      if (matches.length !== 1) unsafe.push({ kind, name, problems: ['missing or duplicate object'] });
    }
  }
  const deployment = objects.some((o) => o.kind === 'pot' && o.name === 'burst' && !o.empty && o.problems.length === 0);
  return { ready: unsafe.length === 0 && deployment, deployment, objects: objects.length, empty: objects.filter((o) => o.empty).length, unsafe };
}
