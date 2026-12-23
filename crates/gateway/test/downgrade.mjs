// Guarded downgrade to a previous Worker and back on one persisted state, both paths.
// The previous Worker (6929d85) knows no member grants and no job limits, so before it may
// serve, every paid burst must be blocked for every account it could see: the ones this
// build wrote, ones only it wrote, and ones it creates itself. Base calls continue.
// A deployment has the pools `burst` and `billing`. One of any other name keeps everything closed.
//
//   node test/downgrade.mjs --old <previous gateway dir> [--out DIR] [--routes direct,proxy]
import fs from 'node:fs';
import path from 'node:path';
import { parseArgs } from 'node:util';
import { MODEL, X, last, fund, setPlan, until } from './cases.mjs';
import { ledgerCount, ledgerEntries, proofBody } from './burst.mjs';
import { guard, scan } from './guard.mjs';
import { adoptAll, listing, migrate } from './migration.mjs';
import { startProvider } from './provider.mjs';
import { ROOT, Runtime, SYSTEM_KEY, chat, provision, sleep, system } from './runtime.mjs';

const { values: opt } = parseArgs({
  options: {
    old: { type: 'string' },
    out: { type: 'string', default: path.join(ROOT, '.test-downgrade') },
    routes: { type: 'string', default: 'direct,proxy' },
  },
});
if (!opt.old) throw new Error('--old <previous gateway dir> is required');
const OUT = path.resolve(opt.out);
fs.rmSync(OUT, { recursive: true, force: true });
fs.mkdirSync(OUT, { recursive: true });
const PERSIST = path.join(OUT, 'state');
const VARS = { FIRST_BYTE_TIMEOUT_MS: '1500', CLOCK: 'controlled', SYSTEM_KEY, WRITER_TERM: '1' };
const ROUTES = opt.routes.split(',');
const OldRuntime = (await import(path.join(path.resolve(opt.old), 'test/runtime.mjs'))).Runtime;
const TINY = { '*': { chunks: 1, usage: { input: 10, output: 10, cached: 0 } } };
const BURSTY = { burst_enabled: true, burst_cap: '1.000000000000' };
const POT = 'burst';

const provider = await startProvider(18788);
const stages = [];
let cur = null;
let stage = null;
const builds = {
  new: () => new Runtime({ name: 'new', config: 'wrangler.toml', persist: PERSIST, port: 18797, vars: VARS, logDir: OUT }),
  old: () => new OldRuntime({ name: 'old', config: 'wrangler.toml', persist: PERSIST, port: 18797, vars: VARS, logDir: OUT }),
};
const instances = {};

async function serve(build, name, inventory) {
  if (cur) {
    cur.kill();
    await sleep(400);
    if (build === 'old' && !scan(PERSIST, inventory).ready) throw new Error('unsafe downgrade refused: the guard is incomplete');
  }
  // Every return from the previous Worker is a deployment with a higher number and a new migration.
  const back = build === 'new' && stage?.build === 'old';
  if (back && stage.stage !== '0-old-era') VARS.WRITER_TERM = String(Number(VARS.WRITER_TERM) + 1);
  cur = instances[build] ??= builds[build]();
  await cur.start();
  if (back) await migrate(path.join(PERSIST, 'v3', 'do'), registry);
  stage = { stage: name, build, mode: cur.mode, checks: [], notes: [] };
  stages.push(stage);
  console.log(`== ${name}: ${build} build, mode ${cur.mode}`);
}
const check = (label, ok, observed) => {
  stage.checks.push({ check: label, pass: !!ok, observed: ok ? undefined : observed ?? null });
  console.log(`${ok ? 'PASS' : 'FAIL'} ${stage.stage}: ${label}${ok ? '' : ` ${JSON.stringify(observed)?.slice(0, 400)}`}`);
};
const note = (n) => stage.notes.push(n);
const registry = async (op, body) => { const r = await system(cur.base('direct'), op, 'term', body); return { status: r.status, body: r.json }; };
const base = (route) => cur.base(route);
const ok = async (p, what) => {
  const r = await p;
  if (r.status !== 200) throw new Error(`${what}: ${r.status} ${r.text}`);
  return r.json;
};
/// Gives every store back to the previous Worker, under a number that has served nobody.
const release = async () => {
  await ok(system(cur.base('direct'), 'capacity/pause', 'billing', { paused: true }), 'pause billing');
  const open = await registry('term/release', {});
  cur.kill();
  await sleep(400);
  VARS.WRITER_TERM = String(Number(VARS.WRITER_TERM) + 1);
  await cur.start();
  const early = await registry('term/release', {});
  check('no store goes back while callers are served, or before its books are compared', open.body?.error === 'still_open' && early.body?.error === 'unreconciled', [open, early]);
  await adoptAll(path.join(PERSIST, 'v3', 'do'), registry);
  const released = await registry('term/release', {});
  if (released.status !== 200) throw new Error(`release: ${JSON.stringify(released.body)}`);
};
const name = (route, n) => `acct_dg_${route}_${n}`;
const beforeRollback = (route) => ['team', 'early', 'idle'].map((n) => name(route, n));
const existing = ROUTES.flatMap(beforeRollback);
const initial = { accounts: existing, pots: [POT] };
const expanded = { accounts: [...existing, ...ROUTES.map((r) => name(r, 'fresh'))], pots: [POT] };

/// A team: owner olivia; mia, ana and zed granted; max not, with a limit of one job.
const teams = {};
async function team(route) {
  const acct = name(route, 'team');
  const b = base(route);
  const keys = { olivia: await provision(b, acct, { kind: 'team', owner: 'olivia', name: `Downgrade ${route}` }) };
  for (const m of ['mia', 'max', 'ana', 'zed']) {
    await ok(system(b, 'members/add', acct, { by: 'olivia', user: m, role: 'member' }), `add ${m}`);
    keys[m] = (await ok(system(b, 'keys/issue', acct, { by: m, scope: 'all' }), `issue ${m}`)).token;
  }
  await fund({ base: () => b }, acct, 'monthly', X);
  await fund({ base: () => b }, acct, 'wallet', '1.000000000000');
  await setPlan({ base: () => b }, acct, BURSTY);
  return (teams[route] = { acct, keys });
}
const rekey = async (route, who) => {
  const c = teams[route];
  c.keys[who] = (await ok(system(base(route), 'keys/issue', c.acct, { by: who, scope: 'all' }), `issue ${who}`)).token;
};

let clock = 200_000_000;
/// Five base calls by the owner fill the minute; then `who` asks once, a burst at 1.10.
async function burst(route, acct, token, who, request, { scenario = TINY, owner } = {}) {
  const t0 = (clock += 120_000);
  const go = (tok, req, at) => chat(base(route), acct, { request: req, model: MODEL, input_tokens: 10, max_output_tokens: 10 }, { token: tok, scenario: TINY, clock: at });
  for (let i = 0; i < 5; i++) {
    const r = await go(owner, `${request}-b${i}`, t0 + i);
    if (r.status !== 200) throw new Error(`base fill ${request}-b${i}: ${r.status} ${r.text}`);
  }
  const from = provider.log.length;
  const r = await chat(base(route), acct, { request, model: MODEL, input_tokens: 10, max_output_tokens: 10 }, { token, scenario, clock: t0 + 5 });
  const known = r.body?.type === 'known' ? r.body.receipts.at(-1) : null;
  const receipt = last(r, 'receipt')?.receipt ?? r.body?.receipt ?? known;
  return {
    who, request, status: r.status, known: !!known, band: r.lines[0]?.band ?? r.body?.band ?? null, reason: r.body?.reason ?? null,
    refusal: r.body?.refusal ?? null, receipt: receipt?.status ?? null, charged: receipt?.charged?.total ?? null,
    supplier: provider.since(from).filter((e) => e.attempt?.startsWith(`${acct}/${request}#`)).length,
  };
}
/// One base call alone in its minute.
async function baseCall(route, acct, token, request) {
  const r = await chat(base(route), acct, { request, model: MODEL, input_tokens: 10, max_output_tokens: 10 }, { token, scenario: TINY, clock: (clock += 120_000) });
  const receipt = last(r, 'receipt')?.receipt;
  return { request, status: r.status, band: r.lines[0]?.band ?? null, receipt: receipt?.status ?? null, charged: receipt?.charged?.total ?? null, price: JSON.stringify({ charged: receipt?.charged, price_version: receipt?.price_version }) };
}
const settled = (b) => b.status === 200 && b.band === '1.10' && b.receipt === 'settled';
const ledger = async (route, acct) => (await system(base(route), 'ledger/state', acct, {})).json;
const allocations = () => cur.persisted('SELECT account, request FROM allocation').length;
/// Every ledger entry of every account as persisted, whichever build wrote it.
const snapshot = () => JSON.stringify(cur.persisted('SELECT CAST(seq AS TEXT) AS seq, event_key, kind, receipt FROM entry').map((r) => JSON.stringify(r)).sort());

/// The previous Worker's denial of a paid burst: refused before any hold, or refused at the
/// pinned pot with the hold released. Never a supplier, never a debit.
const blockedOnOld = (b) => b.status === 429 && b.receipt !== 'settled' && b.supplier === 0 && (b.reason === 'burst_disabled' || b.reason === 'burst_capacity');

const results = { routes: ROUTES };
try {
  // ---- 0. The previous Worker's era: one account and the deployment pot exist before this build.
  await serve('old', '0-old-era');
  for (const route of ROUTES) {
    const acct = name(route, 'early');
    const tok = await provision(base(route), acct, { kind: 'personal', owner: 'eve', name: `Early ${route}` });
    await fund({ base: () => base(route) }, acct, 'monthly', X);
    await fund({ base: () => base(route) }, acct, 'wallet', '1.000000000000');
    await setPlan({ base: () => base(route) }, acct, BURSTY);
    teams[`early-${route}`] = tok;

    // A previous lease alarm can load and guard an early account. Leave this one idle.
    const idle = name(route, 'idle');
    teams[`idle-${route}`] = await provision(base(route), idle, { kind: 'personal', owner: 'ivy', name: `Idle ${route}` });
    await fund({ base: () => base(route) }, idle, 'monthly', X);
    await fund({ base: () => base(route) }, idle, 'wallet', '1.000000000000');
    await setPlan({ base: () => base(route) }, idle, BURSTY);
  }
  await ok(system(base('direct'), 'capacity/headroom', POT, { version: 1, burst_headroom: { ai_requests_per_minute: 1_000_000, ai_tokens_per_minute: 1_000_000_000_000 }, pause: [] }), 'size burst');
  await ok(system(base('direct'), 'capacity/proof', POT, proofBody({ id: 'syn-proof-era', rpm: 1_000_000, tpm: 1_000_000_000_000 })), 'prove burst');
  for (const route of ROUTES) {
    const b = await burst(route, name(route, 'early'), teams[`early-${route}`], 'eve', `early-${route}-0`, { owner: teams[`early-${route}`] });
    check(`${route}: before this build, the previous Worker lets an owner burst`, settled(b), b);
  }

  // The migration loads and guards every object, so only now is there one that it never saw.
  cur.kill();
  await sleep(400);
  const refused = scan(PERSIST, initial);

  // ---- 1. This build serves: grants, job limits, permitted and denied bursts, retries.
  await serve('new', '1-new');
  const estimate = (await system(base('direct'), 'capacity/state', POT, {})).json?.headroom;
  check('the deployment pot keeps the estimate it had', estimate?.version === 1 && estimate?.ai_requests_per_minute === 1_000_000, estimate);
  for (const route of ROUTES) {
    const c = await team(route);
    for (const m of ['mia', 'ana', 'zed']) await ok(system(base(route), 'members/burst', c.acct, { by: 'olivia', user: m, granted: true }), `grant ${m}`);
    const limited = await system(base(route), 'members/jobs', c.acct, { by: 'olivia', user: 'max', jobs: 1 });
    check(`${route}: the owner limits max to one job`, limited.status === 200, limited.status);
    const k = c.keys;
    const s0 = await ledger(route, c.acct);
    const pot0 = allocations();
    const max = await burst(route, c.acct, k.max, 'max', `${route}-n1-max`, { owner: k.olivia });
    const s1 = await ledger(route, c.acct);
    const potAfterDenial = allocations();
    const mia = await burst(route, c.acct, k.mia, 'mia', `${route}-p1`, { owner: k.olivia });
    const owner = await burst(route, c.acct, k.olivia, 'olivia', `${route}-n1-owner`, { owner: k.olivia });
    const retry = await burst(route, c.acct, k.mia, 'mia', `${route}-p1`, { owner: k.olivia });
    const beforeTool = provider.log.length;
    const tool = await chat(base(route), c.acct, { request: `${route}-tool`, model: MODEL, input_tokens: 10, max_output_tokens: 10 }, { token: k.mia, scenario: { '*': { chunks: 6, pause_ms: 50, tool_call_at: 2, die_after: 3, usage: { input: 10, output: 10, cached: 0 } } }, clock: (clock += 120_000) });
    const base1 = await baseCall(route, c.acct, k.max, `${route}-base-new1`);
    results[`base_${route}_new`] = base1;
    const s2 = await ledger(route, c.acct);
    note({ route, max, mia, owner, retry, tool: tool.status, base1 });
    check(`${route}: an ungranted member is refused for permission before any supplier, hold, pot use or debit`, max.status === 429 && max.reason === 'burst_not_permitted' && max.refusal?.refusal === 'burst_not_permitted' && max.supplier === 0 && potAfterDenial === pot0 && ledgerEntries(s1, max.request).length === 0 && s0.balance.wallet === s1.balance.wallet && s0.balance.held === s1.balance.held, { max, entries: ledgerEntries(s1, max.request).length, allocations: [pot0, potAfterDenial] });
    check(`${route}: a granted member and the owner burst`, settled(mia) && settled(owner), [mia, owner]);
    check(`${route}: a permitted retry answers the first settlement: one settle, no new supplier call`, retry.known && retry.receipt === 'settled' && retry.supplier === 0 && ledgerCount(s2, 'settle', `${route}-p1`) === 1, retry);
    const tools = provider.since(beforeTool).filter((e) => e.ev === 'tool_call').length;
    const pending = ledgerCount(s2, 'pending', `${route}-tool`);
    note({ route, tools, pending });
    check(`${route}: one tool call reached the client and remains pending`,
      tools === 1 && tool.lines.filter((l) => l.type === 'tool_call').length === 1 && pending === 1, { tools, pending });
    check(`${route}: the pot lent only the permitted bursts`, allocations() === pot0 + 2, { before: pot0, after: allocations() });
  }

  // ---- 2. The guard. An object this build never loaded was unguarded, and the scan refused.
  const unguarded = await guard(base('direct'), { accounts: ROUTES.map((r) => name(r, 'team')) });
  cur.kill();
  await sleep(400);
  stage = { stage: '2-guard', build: 'none', checks: [], notes: [] };
  stages.push(stage);
  note({ asked: unguarded.asked.map((a) => ({ name: a.name, status: a.status, guarded: a.body?.guarded ?? null })), refused: refused.unsafe.map((u) => ({ name: u.name, problems: u.problems })) });
  check('the running build confirms its guard on the named objects', unguarded.ready, unguarded.asked);
  check('the scan refuses every idle account before it is guarded', !refused.ready && ROUTES.every((r) => refused.unsafe.some((u) => u.name === name(r, 'idle') && u.problems.includes('trigger plan_upd missing'))), refused.unsafe);
  // A guard missing or altered on a copy of the state is refused too.
  const copy = path.join(OUT, 'tampered');
  fs.cpSync(PERSIST, copy, { recursive: true });
  const { DatabaseSync } = await import('node:sqlite');
  const tamper = (cls, n, sql) => {
    const dir = path.join(copy, 'v3', 'do', `gannet-gateway-${cls}`);
    for (const f of fs.readdirSync(dir).filter((f) => f.endsWith('.sqlite'))) {
      const db = new DatabaseSync(path.join(dir, f));
      try {
        if (db.prepare("SELECT 1 FROM sqlite_master WHERE name = '__miniflare_do_name'").get() && db.prepare('SELECT name FROM __miniflare_do_name').get()?.name === n) db.exec(sql);
      } catch (e) {
        note({ tamper: String(e) });
      } finally {
        db.close();
      }
    }
  };
  tamper('Account', name(ROUTES[0], 'team'), 'DROP TRIGGER plan_upd');
  tamper('Capacity', POT, 'UPDATE headroom SET paused = 0, requests = 5, tokens = 5');
  const tampered = scan(copy, initial);
  check('a dropped trigger and an unpinned deployment pot are both refused', !tampered.ready && tampered.unsafe.some((u) => u.problems.some((p) => p.includes('plan_upd'))) && !tampered.deployment, tampered.unsafe);
  fs.rmSync(copy, { recursive: true, force: true });

  await serve('new', '2-new-guard');
  const named = await guard(base('direct'), initial);
  await release();
  const before = snapshot();
  cur.kill();
  await sleep(400);
  const ready = scan(PERSIST, initial);
  note({ ready: ready.ready, objects: ready.objects, empty: ready.empty, unsafe: ready.unsafe });
  check('with every object named, the build guards them all and the scan is ready', named.ready && ready.ready, { named: named.asked.filter((a) => a.status !== 200), unsafe: ready.unsafe });
  results.guard = { refused: refused.unsafe.length, ready: ready.ready, objects: ready.objects };
  if (!named.ready || !ready.ready) throw new Error('unsafe downgrade refused: the guard is incomplete');

  // ---- 3. The previous Worker serves. Every paid burst is blocked; base calls continue.
  await serve('old', '3-old', initial);
  check('the previous Worker serves this storage', cur.mode === 'exact', cur.mode);
  const reads = [];
  for (const route of ROUTES) for (const acct of beforeRollback(route)) reads.push((await system(base(route), 'ledger/state', acct, {})).status);
  check('the previous Worker reads every account, and the ledgers are exactly as this build left them', reads.every((s) => s === 200) && snapshot() === before, reads);
  const attempts = async (label) => {
    const out = {};
    for (const route of ROUTES) {
      const c = teams[route];
      const k = c.keys;
      const s0 = await ledger(route, c.acct);
      const pot0 = allocations();
      const r = {
        max: await burst(route, c.acct, k.max, 'max', `${route}-${label}-max`, { owner: k.olivia }),
        mia: await burst(route, c.acct, k.mia, 'mia', `${route}-${label}-mia`, { owner: k.olivia }),
        owner: await burst(route, c.acct, k.olivia, 'olivia', `${route}-${label}-owner`, { owner: k.olivia }),
        early: await burst(route, name(route, 'early'), teams[`early-${route}`], 'eve', `${route}-${label}-early`, { owner: teams[`early-${route}`] }),
        idle: await burst(route, name(route, 'idle'), teams[`idle-${route}`], 'ivy', `${route}-${label}-idle`, { owner: teams[`idle-${route}`] }),
      };
      const s1 = await ledger(route, c.acct);
      out[route] = r;
      const bursts = ['max', 'mia', 'owner'].map((w) => r[w].request);
      check(`${route} ${label}: every paid burst is blocked: ungranted, granted, owner, earlier and idle accounts`, Object.values(r).every(blockedOnOld), r);
      check(`${route} ${label}: no supplier, no debit, no pot use`, Object.values(r).every((b) => b.supplier === 0) && s1.balance.wallet === s0.balance.wallet && bursts.every((q) => ledgerCount(s1, 'settle', q) === 0) && allocations() === pot0, { wallet: [s0.balance.wallet, s1.balance.wallet], allocations: [pot0, allocations()] });
    }
    return out;
  };
  results.old = { first: await attempts('o1') };
  for (const route of ROUTES) {
    const c = teams[route];
    const k = c.keys;
    // A plan change that re-enables bursts with a larger cap and more seats.
    const plan = await system(base(route), 'plan', c.acct, { seat_price: '20.000000000000', members: 1, purchased: 1, burst_enabled: true, burst_cap: '5.000000000000' });
    const afterPlan = await burst(route, c.acct, k.mia, 'mia', `${route}-o-plan`, { owner: k.olivia });
    check(`${route}: a plan change that re-enables bursts with a larger cap still blocks them`, plan.status === 200 && blockedOnOld(afterPlan), { plan: plan.status, afterPlan });
    // The earlier account's owner turns bursts off: that must carry forward.
    await setPlan({ base: () => base(route) }, name(route, 'early'), { burst_enabled: false, burst_cap: '0.000000000000' });
    // Capacity: the estimate cannot be replaced and a new proof lends nothing.
    const resize = await system(base(route), 'capacity/headroom', POT, { version: 2, burst_headroom: { ai_requests_per_minute: 1_000_000, ai_tokens_per_minute: 1_000_000_000_000 }, pause: [] });
    const proof = await system(base(route), 'capacity/proof', POT, proofBody({ id: `syn-proof-old-${route}`, from: 1 + ROUTES.indexOf(route), rpm: 1_000_000, tpm: 1_000_000_000_000 }));
    const afterProof = await burst(route, c.acct, k.olivia, 'olivia', `${route}-o-proof`, { owner: k.olivia });
    check(`${route}: the previous Worker cannot resize the pinned pot, and a new proof lends nothing`, resize.status === 409 && proof.status === 200 && blockedOnOld(afterProof), { resize: resize.status, proof: proof.status, afterProof });
    // A new account the previous Worker creates, with bursts enabled.
    const fresh = name(route, 'fresh');
    const ftok = await provision(base(route), fresh, { kind: 'personal', owner: 'fay', name: `Fresh ${route}` });
    await fund({ base: () => base(route) }, fresh, 'monthly', X);
    await fund({ base: () => base(route) }, fresh, 'wallet', '1.000000000000');
    await setPlan({ base: () => base(route) }, fresh, BURSTY);
    teams[`fresh-${route}`] = ftok;
    const fs0 = await ledger(route, fresh);
    const fb = await burst(route, fresh, ftok, 'fay', `${route}-o-fresh`, { owner: ftok });
    const fs1 = await ledger(route, fresh);
    check(`${route}: a new account's burst is refused at the pinned pot, its hold released, nothing debited`, fb.status === 429 && fb.reason === 'burst_capacity' && fb.receipt === 'released' && fb.supplier === 0 && fs1.balance.wallet === fs0.balance.wallet && fs1.balance.held === fs0.balance.held, fb);
    // Retries of this build's requests: the settled burst answers once; the uncertain tool call is not replayed.
    const from = provider.log.length;
    const retry = await chat(base(route), c.acct, { request: `${route}-p1`, model: MODEL, input_tokens: 10, max_output_tokens: 10 }, { token: k.mia, scenario: TINY, clock: (clock += 120_000) });
    const toolRetry = await chat(base(route), c.acct, { request: `${route}-tool`, model: MODEL, input_tokens: 10, max_output_tokens: 10 }, { token: k.mia, scenario: TINY, clock: (clock += 120_000) });
    const s = await ledger(route, c.acct);
    const replays = provider.since(from).filter((e) => e.ev === 'start');
    check(`${route}: a retry of the settled burst answers its receipt; one settlement`, retry.status === 200 && retry.body?.type === 'known' && retry.body.state === 'settled' && ledgerCount(s, 'settle', `${route}-p1`) === 1, { status: retry.status, body: retry.body, settles: ledgerCount(s, 'settle', `${route}-p1`) });
    check(`${route}: the uncertain tool call is not replayed`, replays.length === 0 && toolRetry.body?.type === 'known' && toolRetry.body.state === 'pending' && ledgerCount(s, 'settle', `${route}-tool`) === 0, { status: toolRetry.status, body: toolRetry.body, starts: replays.length });
    // Job limits hold too: max, limited to one, cannot start a second while one runs.
    const first = chat(base(route), c.acct, { request: `${route}-o-job1`, model: MODEL, input_tokens: 10, max_output_tokens: 10 }, { token: k.max, scenario: { '*': { chunks: 6, pause_ms: 300, usage: { input: 10, output: 10, cached: 0 } } }, clock: (clock += 120_000) });
    const active = await until(() => provider.attempts.get(`${c.acct}/${route}-o-job1#1`)?.evidence().state === 'partial');
    const jfrom = provider.log.length;
    const second = await chat(base(route), c.acct, { request: `${route}-o-job2`, model: MODEL, input_tokens: 10, max_output_tokens: 10 }, { token: k.max, scenario: TINY, clock: (clock += 120_000) });
    const deniedEntries = ledgerEntries(await ledger(route, c.acct), `${route}-o-job2`).length;
    const jstarts = provider.since(jfrom).filter((e) => e.ev === 'start').length;
    const cfrom = provider.log.length;
    const other = await baseCall(route, c.acct, k.olivia, `${route}-o-extra`);
    const starts = provider.since(cfrom).filter((e) => e.ev === 'start').length;
    const entries = ledgerEntries(await ledger(route, c.acct), `${route}-o-extra`).length;
    const stillActive = provider.attempts.get(`${c.acct}/${route}-o-job1#1`)?.evidence().state;
    note({ route, thirdStream: other.status, starts, entries, stillActive });
    check(`${route}: pending tool and active job fill both stream slots on the previous Worker`,
      stillActive === 'partial' && other.status >= 400 && starts === 0 && entries === 0,
      { other, starts, entries, stillActive });
    const firstDone = await first;
    const third = await baseCall(route, c.acct, k.max, `${route}-o-job3`);
    check(`${route}: max cannot start a second job on the previous Worker: refused, nothing held, no supplier; the next starts once the first ends`,
      active && second.status === 500 && jstarts === 0 && deniedEntries === 0 && last(firstDone, 'receipt')?.receipt?.status === 'settled' && third.status === 200,
      { second: second.status, starts: jstarts, active, deniedEntries, third: third.status });
    // Base calls continue at unchanged prices.
    const base2 = await baseCall(route, c.acct, k.max, `${route}-base-old`);
    results[`base_${route}_old`] = base2;
    check(`${route}: base calls continue at the same base price`, base2.status === 200 && base2.band === '1.00' && base2.price === results[`base_${route}_new`].price, [results[`base_${route}_new`], base2]);
    // Membership on the previous Worker: ana removed and re-added, zed recovered.
    await ok(system(base(route), 'members/remove', c.acct, { by: 'olivia', user: 'ana' }), 'remove ana');
    await ok(system(base(route), 'members/add', c.acct, { by: 'olivia', user: 'ana', role: 'member' }), 're-add ana');
    await ok(system(base(route), 'recover', c.acct, { user: 'zed' }), 'recover zed');
    const oldGrant = await system(base(route), 'members/burst', c.acct, { by: 'olivia', user: 'mia', granted: true });
    check(`${route}: the previous Worker has no grant operation`, oldGrant.status === 404, oldGrant.status);
    await rekey(route, 'ana');
    await rekey(route, 'zed');
  }
  await cur.restart();
  results.old.restarted = await attempts('o2');
  const leaving = snapshot();

  // A pool of another name, in a copy of the state. The list does not explain it, and an adoption with its true books is
  // refused. So nobody is served there.
  cur.kill();
  await sleep(400);
  const odd = path.join(OUT, 'odd-pool'), other = 'acct_dg_other';
  fs.cpSync(PERSIST, odd, { recursive: true });
  const older = new OldRuntime({ name: 'old-odd', config: 'wrangler.toml', persist: odd, port: 18797, vars: VARS, logDir: OUT });
  instances.odd = older;
  await older.start();
  await ok(system(older.base('direct'), 'capacity/headroom', other, { version: 1, burst_headroom: { ai_requests_per_minute: 9, ai_tokens_per_minute: 9 }, pause: [] }), 'size another pool');
  older.kill();
  await sleep(400);
  stage = { stage: '3-other-pool', build: 'new', checks: [], notes: [] };
  stages.push(stage);
  cur = instances.unsupported = new Runtime({ name: 'new-odd', config: 'wrangler.toml', persist: odd, port: 18797, vars: { ...VARS, WRITER_TERM: '1000' }, logDir: OUT });
  await cur.start();
  const kept = path.join(odd, 'v3', 'do'), accounts = await adoptAll(kept, registry);
  const show = async () => { const found = listing(kept), ids = (binding) => found.filter((o) => o.binding === binding).map((o) => o.id); return registry('term/inventory', { earlier_stopped: true, accounts, objects: { ACCOUNT: ids('ACCOUNT'), CAPACITY: ids('CAPACITY') } }); };
  const listed = await show();
  const { books } = listing(kept).find((o) => o.id === listed.body.unexplained?.CAPACITY?.[0]) ?? {};
  const adopted = await registry('term/adopt', { binding: 'CAPACITY', name: other, books });
  const again = await show();
  const told = await Promise.all(accounts.map((account) => system(cur.base('direct'), 'ledger/state', account, {})));
  const back = await registry('term/release', {});
  note({ listed, adopted, again, back });
  check('a pool of another name keeps the list incomplete', listed.status === 409 && listed.body.phase === 'closed' && listed.body.unexplained.CAPACITY.length === 1 && listed.body.unreconciled.length === 0, listed);
  check('its own true books do not make it a pool of this deployment', books?.headroom?.requests === '9' && adopted.status === 400 && adopted.body.error === 'invalid_store' && JSON.stringify(again) === JSON.stringify(listed), [adopted, again]);
  check('no account is served beside it', told.length === accounts.length && told.every((r) => r.status === 503 && r.json?.error === 'not_migrated'), told.map((r) => [r.status, r.json]));
  cur.kill();
  await sleep(400);
  fs.rmSync(odd, { recursive: true, force: true });
  cur = instances.old;
  stage = stages.find((s) => s.stage === '3-old');

  // ---- 4. This build again: no stale grant, consent only lowered, limits kept.
  await serve('new', '4-new');
  const reguard = await guard(base('direct'), expanded);
  check('this build loads and guards every account, and the ledgers are exactly as the previous Worker left them', reguard.ready && snapshot() === leaving, reguard.asked.filter((a) => a.status !== 200));
  if (!reguard.ready) throw new Error('failed to guard every account and pot');
  results.forward = {};
  for (const route of ROUTES) {
    const c = teams[route];
    const k = c.keys;
    const report = await ok(system(base(route), 'spend', c.acct, { by: 'olivia' }), 'spend');
    const m = Object.fromEntries(report.members.map((x) => [x.user, x]));
    const r = {
      ana: await burst(route, c.acct, k.ana, 'ana', `${route}-f-ana`, { owner: k.olivia }),
      zed: await burst(route, c.acct, k.zed, 'zed', `${route}-f-zed`, { owner: k.olivia }),
      max: await burst(route, c.acct, k.max, 'max', `${route}-f-max`, { owner: k.olivia }),
      mia: await burst(route, c.acct, k.mia, 'mia', `${route}-f-mia`, { owner: k.olivia }),
      owner: await burst(route, c.acct, k.olivia, 'olivia', `${route}-f-owner`, { owner: k.olivia }),
      early: await burst(route, name(route, 'early'), teams[`early-${route}`], 'eve', `${route}-f-early`, { owner: teams[`early-${route}`] }),
    };
    await ok(system(base(route), 'members/burst', c.acct, { by: 'olivia', user: 'ana', granted: true }), 'regrant ana');
    r.ana_fresh = await burst(route, c.acct, k.ana, 'ana', `${route}-f-ana2`, { owner: k.olivia });
    const retry = await burst(route, c.acct, k.mia, 'mia', `${route}-p1`, { owner: k.olivia });
    const s = await ledger(route, c.acct);
    results.forward[route] = { ...r, jobs: m.max?.jobs, grants: Object.fromEntries(report.members.map((x) => [x.user, x.may_burst])) };
    const denied = (b) => b.status === 429 && b.reason === 'burst_not_permitted' && b.supplier === 0;
    check(`${route}: removal and re-add on the previous Worker leave no stale grant`, denied(r.ana) && m.ana?.may_burst === false, [r.ana, m.ana]);
    check(`${route}: recovery on the previous Worker needs a fresh grant`, denied(r.zed) && m.zed?.may_burst === false, [r.zed, m.zed]);
    check(`${route}: max is still refused and keeps its job limit`, denied(r.max) && m.max?.jobs === 1, [r.max, m.max]);
    check(`${route}: an untouched grant and the owner burst again; a raise on the previous Worker raised nothing`, settled(r.mia) && settled(r.owner), [r.mia, r.owner]);
    check(`${route}: the earlier account's owner turned bursts off on the previous Worker, and they stay off`, r.early.status === 429 && r.early.reason === 'burst_disabled', r.early);
    check(`${route}: a fresh grant lets ana burst`, settled(r.ana_fresh), r.ana_fresh);
    check(`${route}: the permitted retry still has one settlement`, retry.known && retry.receipt === 'settled' && retry.supplier === 0 && ledgerCount(s, 'settle', `${route}-p1`) === 1, retry);
    const fresh = await burst(route, name(route, 'fresh'), teams[`fresh-${route}`], 'fay', `${route}-f-fresh`, { owner: teams[`fresh-${route}`] });
    check(`${route}: the account the previous Worker created gets this build's controls: its owner's consent stands`, settled(fresh), fresh);
  }

  // ---- 5. Alternation: old, new, old, new, each restarted once, with a lowered cap on the old side.
  await release();
  for (const [i, build] of ['old', 'new', 'old', 'new'].entries()) {
    await serve(build, `5-mixed-${i + 1}-${build}`, expanded);
    await cur.restart();
    const guarded = build === 'old' ? null : await guard(base('direct'), expanded);
    if (guarded && !guarded.ready) throw new Error('failed to guard every account and pot');
    for (const route of ROUTES) {
      const c = teams[route];
      const k = c.keys;
      const mia = await burst(route, c.acct, k.mia, 'mia', `${route}-m${i}-mia`, { owner: k.olivia });
      const max = await burst(route, c.acct, k.max, 'max', `${route}-m${i}-max`, { owner: k.olivia });
      const fresh = await burst(route, name(route, 'fresh'), teams[`fresh-${route}`], 'fay', `${route}-m${i}-fresh`, { owner: teams[`fresh-${route}`] });
      const b = await baseCall(route, c.acct, k.max, `${route}-m${i}-base`);
      if (build === 'old') {
        check(`${route}: every paid burst blocked, base calls continue`, [mia, max, fresh].every(blockedOnOld) && b.status === 200 && b.charged === results[`base_${route}_new`].charged, { mia, max, fresh, b });
        if (i === 2) await setPlan({ base: () => base(route) }, c.acct, { burst_enabled: true, burst_cap: '0.000000000001' });
      } else if (i === 3) {
        check(`${route}: a cap lowered on the previous Worker binds this build: mia is refused for the cap, max for permission`, guarded.ready && mia.reason === 'burst_cap' && mia.supplier === 0 && max.reason === 'burst_not_permitted' && b.status === 200 && b.charged === results[`base_${route}_new`].charged, { mia, max, b });
      } else {
        check(`${route}: the guard is confirmed, mia bursts, max is refused, base calls continue`, guarded.ready && settled(mia) && max.reason === 'burst_not_permitted' && b.status === 200 && b.charged === results[`base_${route}_new`].charged, { mia, max, b });
      }
    }
    if (i === 1) await release();
  }
  cur.kill();
} catch (e) {
  stages.push({ stage: 'error', checks: [{ check: 'runner completed', pass: false, observed: String(e?.stack ?? e) }], notes: [] });
  console.log(`! ${String(e?.stack ?? e).split('\n').slice(0, 3).join(' | ')}`);
} finally {
  for (const rt of Object.values(instances)) rt.kill();
  await provider.close();
}
const checks = stages.flatMap((s) => s.checks.map((c) => ({ stage: s.stage, ...c })));
const summary = { finished_at: new Date().toISOString(), stages: stages.length, checks: checks.length, failed: checks.filter((c) => !c.pass).map((c) => `${c.stage}: ${c.check}`) };
fs.writeFileSync(path.join(OUT, 'results.json'), JSON.stringify({ summary, results, stages }, (_, v) => (typeof v === 'bigint' ? String(v) : v), 1));
console.log(JSON.stringify(summary, null, 1));
process.exitCode = summary.failed.length || !checks.length ? 1 : 0;
