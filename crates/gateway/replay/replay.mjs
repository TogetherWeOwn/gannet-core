#!/usr/bin/env node
// Replays simulated customers against the real Worker and compares every receipt, balance and stored row with the
// oracle, to the picodollar. Exits 0 only without a difference. See ../REPLAY.md.
//
//   node replay/replay.mjs [--requests 4000] [--seed gannet] [--shards N] [--lease-ms 3000] [--build DIR] [--out DIR]
//
// For the runner's own check, `--first` stops at the first difference, `--tamper` changes one stored picodollar
// before the audit, and `--plant N` turns on one planted error in a build from planted.mjs. `--late` plays one account
// for each operation that can come after its lease ended, as on a machine that stands still. Each account also has the
// setup of that case and a healthy request after it. `--wrong-replies` gives the client a wrong reply to each lost lease.
// `--missing-abandon` makes the Worker forget each client that leaves. `--slow` plays one account for each operation, and the
// Worker waits 4 s before it, longer than a lease. `--stop MS` freezes the runtime for so long again and again.
import { fork } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import { isDeepStrictEqual, parseArgs } from 'node:util';
import { startProvider } from '../test/provider.mjs';
import { PROMPT_KEY, ROOT, Runtime, SUPPLIER_KEYS, SUPPLIER_VARS, SYSTEM_KEY, WEB_KEY, get, sleep } from '../test/runtime.mjs';
import { Life, STOPPED } from './life.mjs';
import { text } from './oracle.mjs';
import { account, digest, late, slow } from './trace.mjs';

/// At most this many accounts use one runtime at the same time. Its power fails halfway and at the end. Then their files are
/// compared and deleted, and the next group starts, so a longer replay needs no more memory.
const GROUP = 64;
/// A request that does nothing goes to the runtime this often. If its answer takes longer than STILL_MS, the machine stood still.
/// A machine that is only busy takes up to about 250 ms, and that must not excuse a slow Worker.
const BEAT_MS = 25;
const STILL_MS = 400;
/// When the first stop of `--stop` comes, and how long the runtime then works between two stops. With `--slow`, the first is in
/// the middle of each delay. The second comes after all of them, as it could hold back an alarm until Core has taken the operation.
const FIRST_STOP_MS = 1_500;
const BETWEEN_MS = 4_000;
const SHOWN = 20;
/// A replay of this size must have done everything in WANTED at least once.
const FULL = 100_000;
const POINTS = ['pre', 'mid', 'post'];
const OPERATIONS = ['reserve', 'attempt', 'attempt/refused', 'settle', 'abandon', 'release', 'recover', 'reconcile/apply', 'ledger/credit', 'ledger/hold', 'ledger/settle', 'ledger/release'];
const WANTED = {
  crashes: OPERATIONS.flatMap((op) => POINTS.map((point) => `${op}.${point}`)),
  'power cuts': ['sent', 'streaming', 'commit'],
  bands: ['1.00', '1.10', '1.25', '1.50'],
  answers: ['settled', 'released', 'pending', 'denied', 'recovered', 'streams', 'rate', 'burst_disabled', 'burst_needs_wallet', 'burst_cap', 'burst_no_capacity', 'account_cap_reached'],
  reconciled: ['completed', 'not_started', 'stopped', 'partial', 'over', 'other_model'],
  retries: ['known', 'denied', 'conflict'],
  races: ['distinct', 'same', 'changed'],
  computers: ['free start', 'start fee 0.12', 'start fee 0.15', 'start fee 0.20', 'start_limit', 'insufficient_funds'],
  meter: ['settle', 'release', 'over', 'rounded down'],
};

const { values: opt } = parseArgs({
  options: {
    requests: { type: 'string', default: '4000' }, seed: { type: 'string', default: 'gannet' }, shards: { type: 'string' }, each: { type: 'string' }, 'lease-ms': { type: 'string', default: '3000' },
    build: { type: 'string', default: path.join(ROOT, 'build') }, out: { type: 'string', default: path.join(ROOT, 'target/replay') },
    state: { type: 'string' }, port: { type: 'string', default: '21000' }, shard: { type: 'string' },
    first: { type: 'boolean', default: false }, tamper: { type: 'boolean', default: false }, plant: { type: 'string', default: '0' }, late: { type: 'boolean', default: false }, 'wrong-replies': { type: 'boolean', default: false }, 'missing-abandon': { type: 'boolean', default: false }, slow: { type: 'boolean', default: false }, stop: { type: 'string', default: '0' },
  },
});
const cases = opt.late ? late() : opt.slow ? slow() : null;
const requests = cases ? cases.reduce((n, a) => n + a.requests, 0) : Number(opt.requests);
const each = Number(opt.each ?? Math.min(400, Math.max(20, Math.ceil(requests / 100))));
// Wrangler otherwise writes about 25 kB of its own trace for each request.
process.env.X_LOCAL_OBSERVABILITY = 'false';

/// The accounts of the whole replay. The last one stops at the exact number of requests.
function* accounts() {
  if (cases) return yield* cases;
  for (let index = 0, left = requests; left > 0; index++) {
    const trace = account(opt.seed, index, Math.min(each, left));
    left -= trace.requests;
    yield trace;
  }
}

class Shard {
  constructor(index, dir) {
    Object.assign(this, { index, dir, lease: Number(opt['lease-ms']), began: Date.now(), count: { requests: 0, chat_calls: 0, comparisons: 0, differences: 0, 'accounts with a difference': 0 }, totals: { credited: 0n, spendable: 0n, held: 0n, charged: 0n }, shown: [], wrong: new Set(), beats: new Set() });
  }

  differ(difference) {
    this.count.differences += 1;
    const kind = `${difference.op ?? 'audit'}: ${difference.what}`;
    const kinds = (this.count['kinds of difference'] ??= {});
    kinds[kind] = (kinds[kind] ?? 0) + 1;
    this.wrong.add(difference.account);
    if (this.shown.length < SHOWN) this.shown.push(difference);
    if (opt.first) this.send();
  }

  /// How long the steps of each kind took, for the report.
  time(op, ms) {
    const t = ((this.count.time ??= {})[op] ??= { steps: 0, seconds: 0, 'over 3 s': 0 });
    t.steps += 1;
    t.seconds += ms / 1000;
    if (ms > 3000) t['over 3 s'] += 1;
  }

  async start() {
    const port = Number(opt.port) + this.index;
    this.provider = await startProvider(port + 2000, new Map(), SUPPLIER_KEYS);
    fs.mkdirSync(this.dir, { recursive: true });
    const [config, worker] = ['wrangler.toml', 'worker.js'].map((f) => path.join(this.dir, f));
    fs.writeFileSync(worker, fs.readFileSync(path.join(import.meta.dirname, 'crash.js'), 'utf8').replaceAll('../build/index.js', path.join(path.resolve(opt.build), 'index.js')));
    fs.writeFileSync(config, fs.readFileSync(path.join(ROOT, 'wrangler.toml'), 'utf8').replace('build/index.js', worker).replaceAll('18788', String(port + 2000)));
    const vars = { CLOCK: 'controlled', LEASE_MS: opt['lease-ms'], SYSTEM_KEY, WEB_KEY, PROMPT_KEY, PLANTED: opt.plant, WRONG_REPLIES: opt['wrong-replies'] ? '1' : '0', MISSING_ABANDON: opt['missing-abandon'] ? '1' : '0', ...SUPPLIER_VARS };
    this.rt = new Runtime({ name: `replay-${this.index}`, config, persist: path.join(this.dir, 'state'), port, vars, logDir: this.dir });
    Object.defineProperty(vars, 'STARTS', { enumerable: true, get: () => this.rt.starts });
    await this.rt.start();
    this.watch();
    this.beat();
    if (Number(opt.stop)) this.freeze(Number(opt.stop));
  }

  /// Finds each time in which the machine stood still, for this process or for the runtime.
  beat() {
    let due = Date.now();
    setInterval(() => {
      const beat = { from: Math.min(due, Date.now()), to: null };
      due = Date.now() + BEAT_MS;
      this.beats.add(beat);
      const end = (answered) => {
        beat.to = Date.now();
        if (!answered || beat.to - beat.from <= STILL_MS) this.beats.delete(beat);
      };
      get(`${this.rt.base('direct')}/beat`, 60_000).then(() => end(true), () => end(false));
    }, BEAT_MS);
  }

  /// For how many milliseconds between two times the machine did not stand still, and the test did not hold the request.
  idle(from, to, held) {
    const now = Date.now();
    const stops = [...this.beats].map((b) => ({ from: b.from, to: b.to ?? now })).filter((b) => b.to - b.from > STILL_MS);
    let idle = 0;
    let at = from;
    for (const stop of [...stops, ...(held ? [held] : [])].sort((a, b) => a.from - b.from)) {
      if (stop.to <= at) continue;
      if (stop.from >= to) break;
      idle += Math.max(0, stop.from - at);
      at = stop.to;
    }
    return idle + Math.max(0, to - at);
  }

  async freeze(ms) {
    const signal = (name) => { try { process.kill(-this.rt.child.pid, name); } catch {} };
    while (!this.sent) {
      await sleep(this.count.stops ? BETWEEN_MS : FIRST_STOP_MS);
      // Not while it starts.
      if (!(await get(`${this.rt.base('direct')}/beat`, 1_000).then(() => true, () => false))) continue;
      signal('SIGSTOP');
      await sleep(ms);
      signal('SIGCONT');
      this.count.stops = (this.count.stops ?? 0) + 1;
    }
  }

  /// A machine that stands still makes leases end early, and the replay then differs for no fault of Core. Say so.
  async watch() {
    while (!this.sent) {
      const asked = performance.now();
      const alive = await get(`${this.rt.base('direct')}/healthz`, 60_000).then(() => true, () => false);
      const ms = Math.round(performance.now() - asked);
      if (alive && ms > 1_500) (this.count['standstills in ms'] ??= {})[`shard ${this.index} at ${new Date().toISOString().slice(11, 19)}`] = ms;
      await sleep(250);
    }
  }

  async run(traces) {
    const size = Math.ceil(traces.length / Math.ceil(traces.length / GROUP));
    for (let at = 0; at < traces.length; at += size) {
      if (at) await this.rt.start();
      const group = traces.slice(at, at + size).map((trace) => new Life(this, trace));
      this.absent = group.length;
      this.victims = [];
      this.powerFailed = new Promise((resolve) => (this.powerIsBack = resolve));
      await Promise.all(group.map((life) => life.live().catch((error) => {
        this.differ({ account: life.name, step: life.step, op: life.trace.steps[life.step]?.op, what: STOPPED, got: String(error.stack).slice(0, 600) });
        if (life.trace.steps.slice(life.step).some((s) => s.op === 'cut')) this.arrive({});
      })));
      this.provider.log.length = 0;
      this.provider.received.clear();
      this.provider.attempts.clear();
      this.rt.kill();
      await sleep(200);
      if (opt.tamper && this.index === 0 && !at) this.tamper();
      this.audit(group);
      this.count.requests += group.reduce((n, life) => n + life.trace.requests, 0);
      if (!this.wrong.size) fs.rmSync(this.rt.persist, { recursive: true, force: true });
    }
  }

  powerCut(_, victim = {}) {
    this.arrive(victim);
    return this.powerFailed;
  }

  /// The last account to arrive starts the victims, kills the runtime in the middle of them and starts it again.
  async arrive(victim) {
    this.victims.push(victim);
    if ((this.absent -= 1) > 0) return;
    await Promise.all(this.victims.map((v) => v.first?.()));
    const last = this.victims.filter((v) => v.last);
    for (const v of last) v.last();
    if (last.length) for (let i = 0; i < 50 && await get(`${this.rt.base('direct')}/healthz`, 300).then(() => true, () => false); i++) await sleep(20);
    await this.rt.restart();
    this.count.kills = (this.count.kills ?? 0) + 1;
    this.powerIsBack();
  }

  /// One picodollar more in one stored row of one account.
  tamper() {
    let left = 1;
    this.rt.edit((db) => {
      if (left && db.prepare("UPDATE entry SET wallet_available = wallet_available + 1 WHERE seq = (SELECT MAX(seq) FROM entry WHERE kind = 'settle')").run().changes) left = 0;
    });
  }

  send() {
    this.sent ??= new Promise(() => {
      this.count['accounts with a difference'] = this.wrong.size;
      this.rt.kill();
      process.send({ count: this.count, totals: Object.fromEntries(Object.entries(this.totals).map(([k, v]) => [k, String(v)])), shown: this.shown }, () => process.exit(0));
    });
    return this.sent;
  }

  /// Reads every account's file outside the runtime and compares it with the oracle, row by row.
  audit(group) {
    const lives = new Map(group.map((life) => [life.name, life]));
    const { totals } = this;
    for (const file of this.rt.sqliteFiles()) {
      const db = new DatabaseSync(file, { readOnly: true, readBigInts: true });
      try {
        if (!db.prepare("SELECT 1 FROM sqlite_master WHERE name = 'entry'").get()) continue;
        const name = db.prepare('SELECT account FROM account').get().account;
        const life = lives.get(name);
        lives.delete(name);
        if (!life) continue; // An earlier group's file, kept because it has a difference.
        const { book } = life;
        life.step = life.trace.steps.length;
        const same = (what, expected, got) => {
          this.count.comparisons += 1;
          if (!isDeepStrictEqual(got, expected)) life.differ(`stored ${what}`, expected, got);
        };
        same('file', 'ok', db.prepare('PRAGMA integrity_check').get().integrity_check);
        const rows = db.prepare('SELECT seq, event_key, kind, hold_seq, monthly_available, monthly_held, wallet_available, wallet_held, receipt FROM entry ORDER BY seq').all();
        same('number of entries', book.rows.length, rows.length);
        const sums = [0n, 0n, 0n, 0n];
        rows.forEach((r, i) => {
          const deltas = [r.monthly_available, r.monthly_held, r.wallet_available, r.wallet_held];
          deltas.forEach((d, k) => (sums[k] += d));
          const want = book.rows[i];
          const got = { seq: Number(r.seq), kind: r.kind, event: r.event_key, hold: r.hold_seq === null ? null : Number(r.hold_seq), deltas, receipt: life.strip(JSON.parse(r.receipt)) };
          same('entry', want, got);
        });
        same('balance', [book.monthly, book.wallet, book.held], [sums[0], sums[2], sums[1] + sums[3]]);
        same('books', true, book.balanced());
        const chats = [...book.requests.values()].filter((r) => r.chat && r.state !== 'denied');
        const plain = (list) => list.map((r) => ({ ...r }));
        const byKey = (a, b) => (a.request < b.request ? -1 : 1);
        same('requests', chats.map((r) => ({ request: r.key, state: r.state, reason: r.cause, band: r.band })).sort(byKey),
          plain(db.prepare('SELECT request, state, reason, band FROM request').all()).sort(byKey));
        same('attempts', chats.flatMap((r) => r.attempts.map((a) => ({ attempt: a.attempt, route: a.route, outcome: a.outcome }))).sort((a, b) => (a.attempt < b.attempt ? -1 : 1)),
          plain(db.prepare('SELECT attempt, route, outcome FROM attempt').all()).sort((a, b) => (a.attempt < b.attempt ? -1 : 1)));
        const spent = (r) => (r.state === 'settled' ? BigInt(r.receipts.at(-1).charged.total.replace('.', '')) : r.state === 'pending' || r.state === 'active' ? r.monthly + r.wallet : 0n);
        same('spend', [...book.requests.values()].map((r) => ({ request: r.key, exposure: spent(r) })).sort(byKey), plain(db.prepare('SELECT request, exposure FROM spend').all()).sort(byKey));
        totals.credited += book.credited;
        totals.spendable += sums[0] + sums[2];
        totals.held += sums[1] + sums[3];
        totals.charged += book.charged;
        this.count.entries = (this.count.entries ?? 0) + rows.length;
      } finally {
        db.close();
      }
    }
    for (const name of lives.keys()) this.differ({ account: name, what: 'stored file', expected: 'a file', got: 'none' });
  }
}

async function work(index) {
  const shards = Number(opt.shards);
  const shard = new Shard(index, path.join(path.resolve(opt.state), `shard-${index}`));
  // The runtime has a process group of its own and would outlive this process.
  process.on('exit', () => shard.rt?.child && shard.rt.kill());
  for (const end of ['SIGINT', 'SIGTERM', 'disconnect']) process.on(end, () => process.exit(1));
  await shard.start();
  await shard.run([...accounts()].filter((_, i) => i % shards === index));
  await shard.send();
}

const merge = (into, from) => {
  for (const [k, v] of Object.entries(from)) into[k] = typeof v === 'object' ? merge(into[k] ?? {}, v) : (into[k] ?? 0) + v;
  return into;
};

async function main() {
  const list = [...accounts()];
  const shards = Math.min(Number(opt.shards ?? Math.max(1, Math.min(os.availableParallelism() - 2, 14))), list.length);
  const state = opt.state ?? fs.mkdtempSync(path.join(os.tmpdir(), 'gannet-replay-'));
  const began = performance.now();
  const args = process.argv.slice(2).concat('--shards', String(shards), '--state', state);
  const reports = await Promise.all(Array.from({ length: shards }, (_, i) => new Promise((resolve) => {
    let report = null;
    fork(import.meta.filename, [...args, '--shard', String(i)], { execArgv: ['--max-old-space-size=768'] }).on('message', (m) => (report = m)).on('exit', (code) => resolve(report ?? { failed: code }));
  })));
  const done = reports.filter((r) => r.count);
  const count = done.reduce((all, r) => merge(all, r.count), {});
  const totals = done.reduce((all, r) => Object.fromEntries(Object.entries(r.totals).map(([k, v]) => [k, (all[k] ?? 0n) + BigInt(v)])), {});
  const usd = Object.fromEntries(Object.entries(totals).map(([k, v]) => [k, text(v)]));
  const books = totals.credited === totals.spendable + totals.held + totals.charged;
  const uncovered = Object.entries(WANTED).flatMap(([kind, names]) => names.filter((name) => !count[kind]?.[name]).map((name) => `${kind}: ${name}`));
  const ok = done.length === shards && count.requests === requests && count.differences === 0 && books && !count['lost before its hold'] && !(requests >= FULL && uncovered.length);
  const report = { ok, seed: opt.seed, requests, accounts: list.length, shards, lease_ms: Number(opt['lease-ms']), trace: digest(list), seconds: Math.round((performance.now() - began) / 1000), usd, books, uncovered, count, differences: done.flatMap((r) => r.shown).slice(0, SHOWN), failed: reports.filter((r) => !r.count).length };
  fs.mkdirSync(opt.out, { recursive: true });
  fs.writeFileSync(path.join(opt.out, 'report.json'), `${JSON.stringify(report, (_, v) => (typeof v === 'bigint' ? String(v) : v), 2)}\n`);
  if (!opt.state) fs.rmSync(state, { recursive: true, force: true });
  console.log(JSON.stringify(report, (_, v) => (typeof v === 'bigint' ? String(v) : v), 2));
  console.log(ok ? `PASS ${requests} requests, ${count.comparisons} comparisons, no difference` : `FAIL ${count.differences} differences in ${count['accounts with a difference']} of ${list.length} accounts, ${uncovered.length} cases not covered${count['standstills in ms'] ? ', and the machine stood still' : ''}`);
  process.exitCode = ok ? 0 : 1;
}

await (opt.shard === undefined ? main() : work(Number(opt.shard)));
