// Runs every M5 acceptance case against `wrangler dev --local`: the real Rust Worker,
// its SQLite Durable Object and the JS binding between them. Exits non-zero on failure.
//
//   node test/run.mjs [--out DIR] [--only name,name] [--routes direct,proxy] [--no-lossy]
import fs from 'node:fs';
import path from 'node:path';
import { parseArgs } from 'node:util';
import * as C from './cases.mjs';
import { startProvider, now } from './provider.mjs';
import { ROOT, Runtime, call } from './runtime.mjs';

const { values: opt } = parseArgs({
  options: {
    out: { type: 'string', default: path.join(ROOT, '.test-run') },
    only: { type: 'string' },
    routes: { type: 'string', default: 'direct,proxy' },
    'no-lossy': { type: 'boolean', default: false },
  },
});
const OUT = path.resolve(opt.out);
fs.rmSync(OUT, { recursive: true, force: true });
fs.mkdirSync(OUT, { recursive: true });
const PROVIDER_PORT = 18788;
const VARS = { FIRST_BYTE_TIMEOUT_MS: '1500', CLOCK: 'controlled' };
const only = opt.only ? new Set(opt.only.split(',')) : null;
const want = (name) => !only || only.has(name);

/// Cases that run once per path, in order. T3 replays on both paths; so does everything
/// else that is cheap enough.
const PER_ROUTE = [
  'probe_int', 'm1_fixtures', 'sequence_past_2_53', 'numeric_wire_rejected', 'last_credit_race', 'gateway_last_credit_race',
  'gateway_vectors', 't3_incremental', 't3_slow_reader', 't3_disconnect', 'abort_signals', 't3_silence_keepalive', 't3_cancel',
  't3_reload_after_settlement', 't3_crash_mid_stream',
  't6_reroute', 't6_all_refuse', 't6_timeout_then_reconcile', 't6_uncertain_status', 't6_partial_stream',
  't6_tool_call_failure', 't6_missing_usage', 't6_duplicate_usage', 't6_substitution', 't6_client_retry',
  'lease_timer_renewal', 'lease_chunk_renewal_control', 'stale_completion', 'kill_writer_recover',
  'streams_third_refused',
  't7_twenty_bands', 't7_clock_boundaries', 't7_tokens', 't7_wallet_and_disabled', 't7_plan_change',
];
/// Long sweeps whose subject is pricing, not transport: direct path only.
const ONCE = ['t7_all_tiers'];

const results = [];

async function runCase(rt, route, name, fn, provider) {
  const checks = [];
  const notes = [];
  const t = {
    rt, route, provider,
    base: () => rt.base(route),
    acct: (n) => `acct_${route}_${n}`.toLowerCase(),
    check: (label, ok, observed) => checks.push({ check: label, pass: !!ok, observed: observed ?? null }),
    note: (n) => notes.push(n),
  };
  const t0 = now();
  let error = null;
  let value;
  try {
    value = await fn(t);
  } catch (e) {
    error = String(e?.stack ?? e);
  }
  const r = { runtime: rt.name, mode: rt.mode, route, case: name, ms: Math.round(now() - t0), error, checks, notes, value };
  r.pass = !error && checks.length > 0 && checks.every((c) => c.pass);
  results.push(r);
  const bad = checks.filter((c) => !c.pass);
  console.log(`${r.pass ? 'PASS' : 'FAIL'} ${rt.name}/${route} ${name} (${checks.length - bad.length}/${checks.length}, ${r.ms} ms)`);
  for (const c of bad) console.log(`     x ${c.check}: ${JSON.stringify(c.observed)?.slice(0, 400)}`);
  if (error) console.log(`     ! ${error.split('\n').slice(0, 3).join(' | ')}`);
  return r;
}

/// The M1 vectors return one result per fixture. On the real path each check is a case check.
const fixtureCase = (fn) => async (t) => {
  const per = await fn(t);
  for (const [i, f] of per.entries()) for (const c of f.checks) t.check(`fixture ${i + 1} ${f.credit}: ${c.name}`, c.pass, c.observed);
  return per.map((f) => ({ credit: f.credit, remaining: f.remaining, pass: f.pass }));
};

/// The lossy build must show the opposite: fixtures 1 and 3 fail, fixture 2 stays exact.
const lossyFixtures = (fn) => async (t) => {
  const per = await fn(t);
  const failed = (f) => f.checks.filter((c) => !c.pass).map((c) => ({ check: c.name, observed: c.observed }));
  t.check('fixture 1 (9007.199254740995) fails through JS Number', !per[0].pass, failed(per[0]));
  t.check('fixture 2 (12500.000000000000) stays exact through JS Number', per[1].pass, failed(per[1]));
  t.check('fixture 3 (12500.000000000001) fails through JS Number', !per[2].pass, failed(per[2]));
  return per.map((f) => ({ credit: f.credit, pass: f.pass, failed: failed(f) }));
};

const lossyGateway = async (t) => {
  const inner = [];
  const sub = { ...t, check: (label, ok, observed) => inner.push({ label, ok: !!ok, observed }), note: () => {} };
  await C.t6_reroute(sub);
  const exact = inner.find((c) => c.label === 'balance exact');
  t.check('a rerouted request on the lossy build leaves a wrong balance for 9007.199254740995', exact && !exact.ok, exact?.observed);
  t.check('the routing itself still behaves', inner.filter((c) => c.label !== 'balance exact').every((c) => c.ok), inner.filter((c) => !c.ok));
  return inner;
};

const provider = await startProvider(PROVIDER_PORT);
const runtimes = [];
try {
  const exact = new Runtime({ name: 'exact', config: 'wrangler.toml', persist: path.join(OUT, 'state-exact'), port: 18797, vars: VARS, logDir: OUT });
  runtimes.push(exact);
  await exact.start();
  console.log(`exact runtime ready in ${Math.round(exact.ready_ms)} ms, mode ${exact.mode}, proxy :${exact.port}, direct :${exact.direct}`);
  if (exact.mode !== 'exact') throw new Error(`exact build reports mode ${exact.mode}`);

  for (const route of opt.routes.split(',')) {
    for (const name of PER_ROUTE.filter(want)) {
      const fn = ['m1_fixtures', 'last_credit_race', 'gateway_vectors'].includes(name) ? fixtureCase(C[name]) : C[name];
      await runCase(exact, route, name, fn, provider);
    }
    if (route === 'direct') for (const name of ONCE.filter(want)) await runCase(exact, route, name, C[name], provider);
  }
  if (want('storage_rollback')) await runCase(exact, 'direct', 'storage_rollback', (t) => C.storage_rollback(t, fs), provider);
  exact.kill();

  if (!opt['no-lossy'] && (want('lossy_control') || !only)) {
    const lossy = new Runtime({ name: 'lossy', config: 'wrangler.lossy.toml', persist: path.join(OUT, 'state-lossy'), port: 18807, vars: VARS, logDir: OUT });
    runtimes.push(lossy);
    await lossy.start();
    console.log(`lossy runtime ready, mode ${lossy.mode}, direct :${lossy.direct}`);
    await runCase(lossy, 'direct', 'lossy_mode', async (t) => t.check('the control build reports lossy-control', lossy.mode === 'lossy-control', lossy.mode), provider);
    await runCase(lossy, 'direct', 'lossy_probe_int', async (t) => {
      const r = await call(t.base(), '/admin/probe/int', t.acct('probe'), { value: '9007199254740995' });
      const exactPath = r.json.stored.find((s) => s.path === 'exact_text');
      t.check('the control binds through JS Number and stores 9007199254740996', exactPath.text === '9007199254740996', exactPath);
    }, provider);
    await runCase(lossy, 'direct', 'lossy_m1_fixtures', lossyFixtures(C.m1_fixtures), provider);
    await runCase(lossy, 'direct', 'lossy_last_credit_race', async (t) => {
      // Fixture 1 rounds the credit and the full-balance hold by the same picodollar, so
      // the race alone cannot see it. Fixture 3 rounds the credit only and denies both.
      const per = await C.last_credit_race(t);
      t.check('fixture 2 race stays exact through JS Number', per[1].pass, per[1].checks.filter((c) => !c.pass));
      t.check('fixture 3 race fails through JS Number', !per[2].pass, per[2].checks.filter((c) => !c.pass));
      t.note({ fixture_1_race_pass_under_lossy: per[0].pass });
      return per.map((f) => ({ credit: f.credit, pass: f.pass, failed: f.checks.filter((c) => !c.pass) }));
    }, provider);
    await runCase(lossy, 'direct', 'lossy_gateway_vectors', lossyFixtures(C.gateway_vectors), provider);
    await runCase(lossy, 'direct', 'lossy_sequence_past_2_53', async (t) => {
      const inner = [];
      await C.sequence_past_2_53({ ...t, check: (label, ok, observed) => inner.push({ label, ok: !!ok, observed }) });
      t.check('the control loses the sequence past 2^53', inner.some((c) => !c.ok), inner);
      return inner;
    }, provider);
    await runCase(lossy, 'direct', 'lossy_t6_reroute', lossyGateway, provider);
    lossy.kill();
  }
} finally {
  for (const rt of runtimes) rt.kill();
  await provider.close();
}

const summary = {
  finished_at: new Date().toISOString(),
  cases: results.length,
  passed: results.filter((r) => r.pass).length,
  failed: results.filter((r) => !r.pass).map((r) => `${r.runtime}/${r.route}/${r.case}`),
  checks: results.reduce((n, r) => n + r.checks.length, 0),
};
fs.writeFileSync(path.join(OUT, 'results.json'), JSON.stringify({ summary, results }, null, 1));
fs.writeFileSync(path.join(OUT, 'provider-log.json'), JSON.stringify(provider.log));
console.log(JSON.stringify(summary));
process.exit(summary.failed.length ? 1 : 0);
