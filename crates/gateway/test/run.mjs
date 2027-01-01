// Runs every M5 acceptance case against `wrangler dev --local`: the real Rust Worker,
// its SQLite Durable Object and the JS binding between them. Exits non-zero on failure.
//
//   node test/run.mjs [--out DIR] [--only name,name] [--routes direct,proxy] [--shard 2/4] [--no-lossy]
import fs from 'node:fs';
import path from 'node:path';
import { parseArgs } from 'node:util';
import * as C from './cases.mjs';
import * as Computers from './computers.mjs';
import { t6_cancel_admission, t6_late_settle, t6_leave_in_admission, t6_leave_in_wait, t6_silent_renewal } from './cancel.mjs';
import { t6_model_proof } from './identity.mjs';
import { t5_entry_points, t5_entry_points_outside_synthetic_mode, t5_former_owner, t5_isolation } from './isolation.mjs';
import { storageCompatibility } from './compatibility.mjs';
import { takeUnread } from './runtime.mjs';
import * as T5 from './access.mjs';
import { t5_web, t5_web_work } from './web.mjs';
import * as T10 from './burst.mjs';
import * as T7M from './members.mjs';
import * as T5O from './owner.mjs';
import * as Prompt from './prompt.mjs';
import { startProvider, now } from './provider.mjs';
import { billing } from './billing.mjs';
import { BILLING_OWNER_KEY, CANARY, PROMPT_KEY, ROOT, Runtime, SUPPLIER_KEYS, SUPPLIER_VARS, SYSTEM_KEY, WEB_KEY, call, sharded, system, web } from './runtime.mjs';

const { values: opt } = parseArgs({
  options: {
    out: { type: 'string', default: path.join(ROOT, '.test-run') },
    only: { type: 'string' },
    routes: { type: 'string', default: 'direct,proxy' },
    shard: { type: 'string', default: '1/1' },
    'no-lossy': { type: 'boolean', default: false },
  },
});
const OUT = path.resolve(opt.out);
fs.rmSync(OUT, { recursive: true, force: true });
fs.mkdirSync(OUT, { recursive: true });
const PROVIDER_PORT = 18788;
const BARE = { FIRST_BYTE_TIMEOUT_MS: '1500', CLOCK: 'controlled', SYSTEM_KEY, WEB_KEY, BILLING_OWNER_KEY };
const VARS = { ...BARE, PROMPT_KEY, ...SUPPLIER_VARS };
const only = opt.only ? new Set(opt.only.split(',')) : null;
const want = (name) => !only || only.has(name);

/// Cases that run once per path, in order. T3 replays on both paths; so does everything
/// else that is cheap enough.
const PER_ROUTE = [
  'probe_int', 'm1_fixtures', 'sequence_past_2_53', 'numeric_wire_rejected', 'last_credit_race', 'gateway_last_credit_race',
  'gateway_vectors', 't3_incremental', 't3_slow_reader', 't3_disconnect', 'abort_signals', 't3_silence_keepalive', 't3_cancel',
  't3_reload_after_settlement', 't3_crash_mid_stream',
  't6_ledger_names',
  't6_reroute', 't6_all_refuse', 't6_one_replacement', 't6_timeout_then_reconcile', 't6_uncertain_status', 't6_partial_stream',
  't6_tool_call_failure', 't6_missing_usage', 't6_duplicate_usage', 't6_substitution', 't6_client_retry',
  't6_silent_evidence', 't6_stuck_evidence',
  'lease_timer_renewal', 'lease_slow_first_byte', 'lease_chunk_renewal_control', 'stale_completion', 'kill_writer_recover',
  'streams_third_refused',
  't6_status_encoded_key',
  't7_twenty_bands', 't7_clock_boundaries', 't7_tokens', 't7_wallet_and_disabled', 't7_plan_change',
  't6_silent_mid_answer',
];
/// Worker T5: M4 access in the account object.
const T5_CASES = ['t5_credentials', 't5_valid_controls', 't5_same_name_teams', 't5_concurrent_caps',
  't5_revoked_in_flight_settles_once', 't5_removed_restart_settles_once', 't5_system_path', 't5_same_request_key_reconcile'];
/// Worker T10: paid bursts share one pot across accounts and models.
const T10_CASES = ['t10_burst_pot_loss', 't10_burst_pot_race', 't10_burst_pot_limits', 't10_burst_pot_retry_release_restart', 't10_burst_pot_events',
  't10_rr5_estimate_alone_is_not_permission', 't10_rr5_capacity_proof', 't10_uncertain_burst'];
/// Worker T7, member side: a burst needs the member's own permission (M4 716dc04 semantics).
const T7M_CASES = ['t7_member_burst_grant', 't7_member_burst_preconditions', 't7_member_burst_failover_retry'];
/// Worker T5, owner side: job limits and job slots (M4 aef129d policy::job, confirm_end).
const T5O_CASES = ['t5_member_jobs', 't5_unknown_stop_keeps_slot'];
/// Real questions, metered by Gannet and sent with the supplier's own credential.
const PROMPT_CASES = ['prompt_two_questions', 'prompt_refused_before_hold', 'prompt_plan_and_funds', 'prompt_false_usage',
  'prompt_same_id', 'prompt_wrong_credentials', 'prompt_failover', 'prompt_interrupted'];
/// Long sweeps whose subject is pricing, not transport: direct path only.
const ONCE = ['t7_all_tiers'];

const results = [];
const mine = sharded(opt.shard);
let turn = 0;

async function runCase(rt, route, name, fn, provider) {
  if (!mine(turn++)) return;
  const checks = [];
  const notes = [];
  const t = {
    rt, route, provider,
    base: () => rt.base(route),
    acct: (n) => `acct_${rt.name}_${route}_${n}`.toLowerCase(),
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
  for (const call of takeUnread()) t.check('every failed reply is read where the call is made', false, call);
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

const provider = await startProvider(PROVIDER_PORT, undefined, SUPPLIER_KEYS);
const runtimes = [];
try {
  const exact = new Runtime({ name: 'exact', config: 'wrangler.toml', persist: path.join(OUT, 'state-exact'), port: 18797, vars: VARS, logDir: OUT });
  runtimes.push(exact);
  await exact.start();
  console.log(`exact runtime ready in ${Math.round(exact.ready_ms)} ms, mode ${exact.mode}, proxy :${exact.port}, direct :${exact.direct}`);
  if (exact.mode !== 'exact') throw new Error(`exact build reports mode ${exact.mode}`);
  // T7 measures each account's own bands, so the deployment pot is sized and given a
  // synthetic proof past any of them. T10 gives each case its own pot at #3's 37 rpm.
  const sized = await system(exact.base('direct'), 'capacity/headroom', 'burst', {
    version: 1, burst_headroom: { ai_requests_per_minute: 1_000_000, ai_tokens_per_minute: 1_000_000_000_000 }, pause: [],
  });
  if (sized.status !== 200) throw new Error(`sizing the burst pot: ${sized.status} ${sized.text}`);
  const proven = await system(exact.base('direct'), 'capacity/proof', 'burst', T10.proofBody({ id: 'syn-proof-deploy', rpm: 1_000_000, tpm: 1_000_000_000_000 }));
  if (proven.status !== 200) throw new Error(`proving the burst pot: ${proven.status} ${proven.text}`);

  if (want('storage_compatibility')) await runCase(exact, 'direct', 'storage_compatibility', storageCompatibility, provider);
  for (const [name, test] of Object.entries(Computers)) {
    if (!want(name)) continue;
    await runCase(exact, 'direct', name, test, provider);
    if (name !== 't9_lost_stop' && opt.routes.split(',').includes('proxy')) {
      await runCase(exact, 'proxy', name, test, provider);
    }
  }
  for (const route of opt.routes.split(',')) {
    for (const name of PER_ROUTE.filter(want)) {
      const fn = ['m1_fixtures', 'last_credit_race', 'gateway_vectors'].includes(name) ? fixtureCase(C[name]) : C[name];
      await runCase(exact, route, name, fn, provider);
    }
    for (const fn of [t6_model_proof, t6_cancel_admission, t6_leave_in_wait, t6_silent_renewal, t6_late_settle, T10.t7_actual_premium, t5_web, t5_web_work]) {
      if (want(fn.name)) await runCase(exact, route, fn.name, fn, provider);
    }
    for (const name of T5_CASES.filter(want)) await runCase(exact, route, name, T5[name], provider);
    for (const name of T10_CASES.filter(want)) await runCase(exact, route, name, T10[name], provider);
    for (const name of T7M_CASES.filter(want)) await runCase(exact, route, name, T7M[name], provider);
    for (const name of T5O_CASES.filter(want)) await runCase(exact, route, name, T5O[name], provider);
    for (const name of PROMPT_CASES.filter(want)) await runCase(exact, route, name, Prompt[name], provider);
    if (route === 'direct') for (const name of ONCE.filter(want)) await runCase(exact, route, name, C[name], provider);
  }
  for (const fn of [t5_entry_points, t5_former_owner, t5_isolation, t6_leave_in_admission]) if (want(fn.name)) await runCase(exact, 'direct', fn.name, fn, provider);
  // rr5 outside synthetic mode: the same build and storage, GANNET_MODE no longer "synthetic".
  if (['t10_rr5_outside_synthetic_mode', 't5_entry_points_outside_synthetic_mode'].some(want)) {
    exact.vars = { ...VARS, GANNET_MODE: 'non-synthetic' };
    await exact.restart();
    if (want('t10_rr5_outside_synthetic_mode')) await runCase(exact, 'direct', 't10_rr5_outside_synthetic_mode', T10.t10_rr5_outside_synthetic_mode, provider);
    await runCase(exact, 'direct', 'web_outside_synthetic_mode', async (t) => {
      const r = await web(t.base(), 'dashboard', t.acct('web'), { by: 'alice', generation: '0' });
      t.check('web routes are synthetic only', r.status === 404 && r.json?.error === 'no_route', r.status);
    }, provider);
    await runCase(exact, 'direct', 't5_entry_points_outside_synthetic_mode', t5_entry_points_outside_synthetic_mode, provider);
    exact.vars = VARS;
    await exact.restart();
  }
  // Prompts need both kinds of key, and nothing outside synthetic mode may rely on a bare count.
  for (const [name, vars] of [['prompt_unconfigured', { ...BARE, PROMPT_KEY }], ['prompt_unconfigured', { ...BARE, ...SUPPLIER_VARS }],
    ['prompt_outside_synthetic_mode', { ...VARS, GANNET_MODE: 'non-synthetic' }]]) {
    if (!want(name)) continue;
    exact.vars = vars;
    await exact.restart();
    await runCase(exact, 'direct', name, Prompt[name], provider);
    exact.vars = VARS;
    await exact.restart();
  }
  if (want('t8_billing')) await runCase(exact, 'direct', 't8_billing', billing, provider);
  if (want('storage_rollback')) await runCase(exact, 'direct', 'storage_rollback', (t) => C.storage_rollback(t, fs), provider);
  exact.kill();

  if (!opt['no-lossy'] && (want('lossy_control') || !only)) {
    const lossy = new Runtime({ name: 'lossy', config: 'wrangler.lossy.toml', persist: path.join(OUT, 'state-lossy'), port: 18807, vars: VARS, logDir: OUT });
    runtimes.push(lossy);
    await lossy.start();
    console.log(`lossy runtime ready, mode ${lossy.mode}, direct :${lossy.direct}`);
    await runCase(lossy, 'direct', 'lossy_mode', async (t) => t.check('the control build reports lossy-control', lossy.mode === 'lossy-control', lossy.mode), provider);
    await runCase(lossy, 'direct', 'lossy_probe_int', async (t) => {
      const r = await call(t.base(), '/system/probe/int', t.acct('probe'), { value: '9007199254740995' });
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
      // #7: no receipt passes 2^53 - 1, so even the control reads every sequence exactly.
      t.check('the control keeps every sequence exact: none passes 2^53 - 1', inner.every((c) => c.ok), inner);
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

// Credentials and prompts stay out of evidence: no key this run made, no API key token and
// no prompt may appear in a file this run wrote, the persisted SQLite files included.
const SECRETS = [SYSTEM_KEY, WEB_KEY, BILLING_OWNER_KEY, PROMPT_KEY, ...Object.values(SUPPLIER_KEYS), CANARY];
const TOKEN = /gnt\.[a-z0-9_-]{1,64}\.[0-9a-f]{24}\.[0-9a-f]{64}/;
const PIECE = 2 ** 26;
const leaks = [];
for (const f of fs.readdirSync(OUT, { recursive: true })) {
  const file = path.join(OUT, f);
  if (!fs.statSync(file).isFile()) continue;
  const bytes = fs.readFileSync(file);
  // A trace store can be longer than the longest string. The pieces overlap by more than one token.
  for (let at = 0; at < bytes.length; at += PIECE) {
    const piece = bytes.toString('latin1', at, at + PIECE + 256);
    if (SECRETS.some((s) => piece.includes(s)) || TOKEN.test(piece)) {
      leaks.push(f);
      break;
    }
  }
}
summary.credential_scan = { files: fs.readdirSync(OUT, { recursive: true }).length, leaks };
if (leaks.length) summary.failed.push('credential_scan');
fs.writeFileSync(path.join(OUT, 'summary.json'), JSON.stringify(summary, null, 1));
console.log(JSON.stringify(summary));
process.exit(summary.failed.length ? 1 : 0);
