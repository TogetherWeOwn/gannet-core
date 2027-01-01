#!/usr/bin/env node
// Checks the replay itself. Builds one copy of the Worker that holds every accounting error below, each behind a
// number, and replays the same customers against each error. The replay must fail each time. See ../REPLAY.md.
//
//   node replay/planted.mjs [--requests 8000] [--together N] [--only NAME]... [--shard 2/5] [--out DIR] [--reuse]
import { execFile, execFileSync, spawn } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { parseArgs } from 'node:util';
import { ROOT, sharded } from '../test/runtime.mjs';
import { STOPPED } from './life.mjs';

const [CATALOG, LEDGER, ACCOUNT, COMPUTERS, ACCESS, RELAY, LIB] = ['src/catalog.rs', 'crates/gateway/src/ledger.rs', 'crates/gateway/src/account.rs', 'crates/gateway/src/account/computers.rs', 'crates/gateway/src/access.rs', 'crates/gateway/src/relay.rs', 'crates/gateway/src/lib.rs'];
/// Longer than a lease, on a machine that works normally.
const SLOW = 'worker::Delay::from(std::time::Duration::from_millis(4_000)).await;';

/// Core binds integers as text, so SQL has to cast them. In the new text `$P` asks whether this error is on, and `$0` is the old text. The old text must be in the file once.
const ERRORS = {
  'a line is rounded to the nearest picodollar': [[CATALOG, '        let amount = Amount::from_pico(u64::try_from(pico)',
    '        let pico = if $P { (u128::from(quantity.get()) * u128::from(unit_price.pico()) + per.quantity() / 2) / per.quantity() } else { pico };\n$0']],
  'a line is rounded up': [[CATALOG, '        let amount = Amount::from_pico(u64::try_from(pico)',
    '        let pico = if $P { (u128::from(quantity.get()) * u128::from(unit_price.pico())).div_ceil(per.quantity()) } else { pico };\n$0']],
  'cached tokens cost as much as input': [[CATALOG, '(Meter::CachedTokens, cached, m.cached)', '(Meter::CachedTokens, cached, if $P { m.input } else { m.cached })']],
  'a settlement loses one picodollar': [[LEDGER, 'monthly_available: signed(released.monthly),', 'monthly_available: signed(released.monthly) - i64::from($P),']],
  'monthly credit pays the burst surcharge': [
    [LEDGER, 'let monthly = base_total.min(held.monthly);', 'let monthly = (if $P { total } else { base_total }).min(held.monthly);'],
    [LEDGER, 'wallet > held.wallet || surcharge > wallet', 'wallet > held.wallet || (surcharge > wallet && !$P)']],
  'a release keeps the wallet part': [[LEDGER, 'wallet_available: signed(held.wallet),', 'wallet_available: if $P { 0 } else { signed(held.wallet) },']],
  'a settlement keeps the unused wallet part': [[LEDGER, 'wallet_available: signed(released.wallet),', 'wallet_available: if $P { 0 } else { signed(released.wallet) },']],
  'reconciliation forgets the burst price': [[ACCOUNT, 'ledger.settle(&input.request, &key, &usage, band_of(&row)?)?', 'ledger.settle(&input.request, &key, &usage, if $P { Band::Base } else { band_of(&row)? })?']],
  'unknown usage gives the money back': [[ACCOUNT, '    ledger.mark_pending(\n        request,\n        &event("pending", request),',
    '    if $P {\n        ledger.release(request, &event("release", request), ReleaseReason::NotDispatched)?;\n        set_state(sql, request, ReqState::Released, None)?;\n        return spend_sync(sql, ledger, request, now);\n    }\n$0']],
  'a request that lost its lease still settles': [
    [ACCOUNT, '                    if !replay {\n                        live(', '                    if !replay && !$P {\n                        live('],
    [ACCOUNT, 'a.attempt == input.attempt && a.outcome == expected', 'a.attempt == input.attempt && (a.outcome == expected || $P)']],
  'a repeated credit counts again': [[LEDGER, '        if credit.amount == Amount::ZERO {', '        let again = EventKey::parse(format!("{}+{}", event.as_str(), self.balance()?.spendable)).expect("a key");\n        let event = if $P { &again } else { event };\n$0']],
  'a retry hides the charge': [[ACCOUNT, '            receipts: ledger.receipts(&input.request)?,\n        });\n    }\n    // A denial',
    '            receipts: ledger.receipts(&input.request)?.into_iter().take(if $P { 1 } else { 9 }).collect(),\n        });\n    }\n    // A denial']],
  'a denied request is priced again': [[ACCOUNT, 'denied_fingerprint(sql, &input.request)? {', 'denied_fingerprint(sql, &input.request)?.filter(|_| !$P) {']],
  'a balance counts the newest entry twice': [[LEDGER, '                vec![int(seq)],\n            )?\n            .one()?;\n        let add', '                vec![int(seq - i64::from($P))],\n            )?\n            .one()?;\n        let add']],
  'a settlement and its request row are two writes': [
    [ACCOUNT, '            "settle" => {\n                let input: SettleIn = serde_json::from_str(body)?;\n',
      '$0                let late = (sql.clone(), ledger.clone(), input.request.clone(), input.attempt.clone());\n'],
    [ACCOUNT, '                    if replay {\n                        return Ok(receipt);', '                    if replay || $P {\n                        return Ok(receipt);'],
    [ACCOUNT, '                })?;\n                Ok(json(200, &receipt)?)\n            }\n            "abandon"',
      '                })?;\n                if $P {\n                    self.tx(move || {\n                        let (sql, ledger, request, attempt) = late;\n                        set_outcome(&sql, &attempt, "completed")?;\n                        set_state(&sql, &request, ReqState::Settled, None)?;\n                        spend_sync(&sql, &ledger, &request, now)\n                    })?;\n                }\n                Ok(json(200, &receipt)?)\n            }\n            "abandon"']],
  'a computer start fee is not charged': [[LEDGER, 'if let Some(extra) = fee {', 'if let Some(extra) = fee.filter(|_| !$P) {']],
  'monthly credit pays a computer start fee': [[COMPUTERS, '                max,\n                surcharge: fee,', '                max,\n                surcharge: if $P { Amount::ZERO } else { fee },']],
  'a computer pays for the time it reserved': [[COMPUTERS, 'Usage::MachineSeconds((a.stop - start) as u64)', 'Usage::MachineSeconds(((if $P { run.expires } else { a.stop }) - start) as u64)']],
  'a settled burst still counts its whole reservation': [[ACCOUNT, '                settled_premium(receipt, band)?', '                if $P { Amount::from_pico(max).map_err(LedgerError::from)? } else { settled_premium(receipt, band)? }']],
  'a released request still counts in the rate window': [
    [ACCOUNT, "FROM request WHERE window_at_ms > ?1 AND state != 'released'\"", "FROM request WHERE window_at_ms > ?1 AND (state != 'released' OR CAST(?2 AS INTEGER) = 1)\""],
    [ACCOUNT, '            vec![int(window_now - WINDOW_MS)],', '            vec![int(window_now - WINDOW_MS), int(i64::from($P))],']],
  'an account cap ignores open holds': [[ACCESS, 'AS spent FROM spend WHERE period = ?1",\n            vec![period.into()],', "AS spent FROM spend WHERE period = ?1 AND (CAST(?2 AS INTEGER) = 0 OR state = 'closed')\",\n            vec![period.into(), int(i64::from($P))],"]],
  'a client that left is forgotten': [[RELAY, '            End::Settled => {}\n', '$0            End::Pending(_) if $P && self.shared.client_gone.get() => {}\n']],
  'output is sent after the lease ended': [[RELAY, '            if !renewer.holds_lease().await {\n', '            if !$P && !renewer.holds_lease().await {\n']],
  'a refusal is stored too late': [[LIB, '    gate.call::<_, serde_json::Value>("attempt/refused"', `    if $P { ${SLOW} }\n$0`]],
  'an unclear answer is stored too late': [[LIB, '    let status = match gate\n        .call_within::<_, RequestStatus>(\n            account_deadline(&gate.env),\n            "abandon",', `    if $P { ${SLOW} }\n$0`]],
  'a client that left is stored too late': [[RELAY, '                let status: Option<RequestStatus> = self\n                    .gate\n                    .call_within(\n                        account_deadline(&self.gate.env),\n                        "abandon",', `                if $P && self.shared.client_gone.get() { ${SLOW} }\n$0`]],
  'a second usage that got no answer counts as refused': [[RELAY, 'status: Some(e.status),', 'status: Some(if $P { 504 } else { e.status }),']],
};
/// The drill `test/billing-stop.mjs` has to catch these. Three change the same condition and keep its text for the next. 'a stop comes before the first answer' adds that text a second time, so it comes after them.
const NEW = 'matches!(entry.kind, Kind::Hold | Kind::Deny)';
const ATTEMPT = '                    // Cancellation and admission serialize here, including on failover.\n';
const STOP_ERRORS = {
  'an unsure answer calls stopped credit spendable': [[ACCOUNT, '        balance: billing::usable(sql, ledger, now)?,\n        disputed,', '        balance: if $P { ledger.balance()? } else { billing::usable(sql, ledger, now)? },\n        disputed,']],
  'a stop refuses every entry': [[LEDGER, NEW, '($P || $0)']],
  'a stop refuses nothing': [[LEDGER, NEW, '(!$P && $0)']],
  'a stop lets a denial in': [[LEDGER, NEW, '($0 && !($P && entry.kind == Kind::Deny))']],
  'a stop comes before the first answer': [[LEDGER, "    fn insert(&self, entry: &Entry<'_>) -> Result<Inserted, LedgerError> {\n", `$0        if $P && ${NEW} {\n            crate::billing::check_spend(&self.sql, self.now_ms)?;\n        }\n`]],
  'a stop holds back an accepted request': [[ACCOUNT, ATTEMPT, '                    if $P {\n                        billing::check_spend(&sql, now)?;\n                    }\n$0']],
  'a stop holds back the second supplier': [[ACCOUNT, ATTEMPT, '                    if $P && input.n > 1 {\n                        billing::check_spend(&sql, now)?;\n                    }\n$0']],
  'an unclear refusal goes to a second supplier': [[LIB, '        if !definitive {', '        if !definitive && !$P {']],
};
/// These two need no change to the source.
const EXACT = 'integers above 2^53 lose their last digits';
const TAMPER = 'one stored row is one picodollar off';

const SWITCH = `
static PLANTED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
pub fn plant(error: usize) {
    PLANTED.store(error, std::sync::atomic::Ordering::Relaxed);
}
pub fn planted(error: usize) -> bool {
    PLANTED.load(std::sync::atomic::Ordering::Relaxed) == error
}
`;

const { values: opt } = parseArgs({
  options: {
    requests: { type: 'string', default: '8000' }, together: { type: 'string', default: String(Math.max(1, Math.floor(os.availableParallelism() / 4))) }, only: { type: 'string', multiple: true }, shard: { type: 'string', default: '1/1' },
    out: { type: 'string', default: path.join(ROOT, 'target/planted') }, reuse: { type: 'boolean', default: false },
  },
});

function build() {
  const copy = path.join(opt.out, 'source');
  const repo = path.resolve(ROOT, '../..');
  fs.rmSync(copy, { recursive: true, force: true });
  for (const file of execFileSync('git', ['-C', repo, 'ls-files', '-z', '--', '*.rs', '*.sql', '*.toml', '*.lock'], { encoding: 'utf8' }).split('\0').filter(Boolean)) {
    fs.mkdirSync(path.dirname(path.join(copy, file)), { recursive: true });
    fs.copyFileSync(path.join(repo, file), path.join(copy, file));
  }
  const edit = (file, old, text) => {
    const at = path.join(copy, file);
    const source = fs.readFileSync(at, 'utf8');
    if (source.split(old).length !== 2) throw new Error(`${file} must have this text once, for a planted error:\n${old}`);
    fs.writeFileSync(at, source.replace(old, () => text));
  };
  Object.values({ ...ERRORS, ...STOP_ERRORS }).forEach((edits, i) => {
    for (const [file, old, text] of edits) edit(file, old, text.replaceAll('$0', () => old).replaceAll('$P', `${file.startsWith('src/') ? 'crate' : 'gannet_core'}::planted(${i + 1})`));
  });
  fs.appendFileSync(path.join(copy, 'src/lib.rs'), SWITCH);
  edit(ACCOUNT, '    fn new(state: State, env: Env) -> Self {\n', '    fn new(state: State, env: Env) -> Self {\n        gannet_core::plant(var_i64(&env, "PLANTED", 0) as usize);\n');
  const run = (...args) => execFileSync('worker-build', ['--release', ...args], { cwd: path.join(copy, 'crates/gateway'), stdio: 'inherit', env: { CARGO_TARGET_DIR: path.join(copy, 'target'), ...process.env } });
  run();
  run('-d', 'build-lossy', '--', '--features', 'lossy-control');
}

const mine = sharded(opt.shard);
const built = (dir) => path.join(opt.out, 'source/crates/gateway', dir);
/// Every shard replays without an error first. An error counts as caught only on a build and a machine where that passes.
const cases = [
  { name: 'no error', args: [], clean: true },
  ...Object.keys(ERRORS).map((name, i) => ({ name, args: ['--first', '--plant', String(i + 1)] })),
  { name: EXACT, args: ['--first'], build: 'build-lossy' },
  { name: TAMPER, args: ['--tamper'] },
  { name: 'no error while billing stops an account', drill: 0, clean: true },
  ...Object.keys(STOP_ERRORS).map((name, i) => ({ name, drill: Object.keys(ERRORS).length + i + 1 })),
].filter((c) => !opt.only || opt.only.includes(c.name)).filter((c, i) => c.clean || mine(i));

/// Whether a receipt has the right event, status and lines, but the wrong total. A machine that stands still can't cause that:
/// `leaves` lists the fields in the receipt's order, and the total follows from the lines and the start fee alone.
const wrongCharge = ({ differences: [first, ...rest] = [] }) => /\.charged\.\w+$/.test(first?.path) && [first, ...rest].some((d) => d.path.endsWith('.charged.total'));

function replay({ name, args, build: dir = 'build', clean }, lane) {
  const out = path.join(opt.out, 'reports', name.replaceAll(/\W+/g, '-'));
  const file = path.join(out, 'report.json');
  // Each try needs a report of its own.
  fs.rmSync(file, { force: true });
  const began = performance.now();
  return new Promise((resolve) => {
    const child = spawn(process.execPath, [path.join(import.meta.dirname, 'replay.mjs'), '--requests', opt.requests, '--each', '100', '--shards', '4', '--port', String(25000 + lane * 20), '--build', built(dir), '--out', out, ...args], { stdio: 'ignore' });
    child.on('exit', (code) => {
      const report = fs.existsSync(file) ? JSON.parse(fs.readFileSync(file, 'utf8')) : { failed: 1, count: {}, differences: [] };
      const [first] = report.differences;
      const stood = !report.failed && !!report.count['standstills in ms'];
      // Such a run proves nothing about the ledger, except by a wrong charge.
      const broken = report.failed ? 'a runtime did not finish, or a failed reply was never read' : stood && 'the machine stood still';
      const caught = first && first.what !== STOPPED && (!broken || (stood && wrongCharge(first)));
      // The replay did find something, but the machine may be the reason. Without any difference it missed the error. The run
      // without an error gets no such excuse, or a replay that always differs would seem to catch everything.
      const unsure = !clean && stood && !!first;
      resolve({ name, ok: clean ? code === 0 : code === 1 && !!caught, broken, unsure, differences: report.count.differences, seconds: Math.round((performance.now() - began) / 1000), first });
    });
  });
}

/// Only a failed comparison after the stop began is a catch.
function drill({ name, drill: error, clean }, lane) {
  const began = performance.now();
  return new Promise((resolve) => {
    execFile(process.execPath, [path.join(ROOT, 'test/billing-stop.mjs'), built('build'), String(error), String(25000 + lane * 20)], { timeout: 120_000 }, (failed, stdout, stderr) => {
      const steps = stdout.split('\n').filter((line) => line.startsWith('ok  '));
      const caught = steps.length > 0 && /AssertionError.*:\s+([^]*?)\n\s+at /.exec(stderr)?.[1];
      const first = caught ? { op: 'billing-stop', what: `after "${steps.at(-1).slice(4)}"`, got: caught } : undefined;
      resolve({ name, ok: clean ? !failed : !!caught, broken: failed && !caught && 'the drill did not reach the stop', differences: failed ? 1 : 0, seconds: Math.round((performance.now() - began) / 1000), first });
    });
  });
}

if (!cases.length) throw new Error(`no case has the name ${opt.only}`);
if (!opt.reuse) build();
const results = [];
const queue = cases.map((c) => ({ ...c, tries: [] }));
await Promise.all(Array.from({ length: Number(opt.together) }, async (_, lane) => {
  for (let next; (next = queue.shift());) {
    const run = 'drill' in next ? drill : replay;
    const result = await run(next, lane);
    next.tries.push(result);
    if (!result.ok && result.broken && next.tries.length < 3) {
      console.log(`again  ${next.name}: ${result.broken}`);
      // After all others, when the machine may work again.
      queue.push(next);
      continue;
    }
    result.unmeasured = !result.ok && next.tries.every((t) => t.unsure);
    results.push(result);
    const d = result.first;
    if (result.unmeasured) console.log(`::warning::${result.name}: not measured, the machine stood still`);
    else console.log(`${result.ok ? 'ok    ' : 'MISSED'} ${result.name}: ${next.clean ? `${result.differences} differences` : d ? `${d.op ?? 'audit'}, ${d.what}, ${JSON.stringify(d.differences?.[0] ?? d.got)}` : (result.broken ?? 'no difference')}`);
  }
}));
fs.writeFileSync(path.join(opt.out, 'planted.json'), `${JSON.stringify(results, null, 2)}\n`);
const failed = results.filter((r) => !r.ok).length;
console.log(failed ? `FAIL ${failed} of ${results.length} cases` : `PASS the replay catches all ${results.filter((r) => !cases.find((c) => c.name === r.name).clean).length} planted errors`);
process.exitCode = failed ? 1 : 0;
