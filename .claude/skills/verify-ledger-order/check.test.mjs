// Breaks the alarm and the transactions in a copy of the code, and expects check.mjs to name the broken part.
// Puts a stand-in for TLC on PATH, and expects check.mjs to start no run after the first violation.
//   node --test .claude/skills/verify-ledger-order/check.test.mjs
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';

const REPO = path.resolve(import.meta.dirname, '../../..');
const KIT = path.relative(REPO, import.meta.dirname);
const ACCOUNT = 'crates/gateway/src/account.rs';
/// What goes wrong, the code before and after, and the part that the check must name.
const BREAKS = [
  ['reserve sets no alarm', /(= reserved \{\n +)self\.arm\(now \+ lease_ms\)\.await\?;/, '$1', '"reserve" => {'],
  ['the alarm is not set again for the next lease', /self\.arm\(at\)\s+\.await\s+\.map_err\(.*\)\?;/, '', 'async fn alarm('],
  ['arm sets nothing', /storage\.set_alarm\(.*\)\.await\?;/, '', 'async fn arm('],
  // `tx` opens its transaction through `writer::change`, which checks the claim of this object inside it.
  ['tx opens no transaction', 'writer::change(&self.state, self.claim.get(), f)', 'f()', 'fn tx<'],
  ['reconcile/apply is not in a transaction', 'self.tx(move || reconcile(&sql, &ledger, input, now))?', 'reconcile(&sql, &ledger, input, now)?', '"reconcile/apply" => {'],
];

/// Stands in for `java`. It logs each run, and breaks the property VIOLATES of the unmodified model and every property of a
/// planted mistake. A run after the violation of the unmodified model fails.
const RUNNER = `#!${process.execPath}
const fs = require('node:fs');
const config = fs.readFileSync('Ledger.cfg', 'utf8');
const mistake = /Break = "(.*)"/.exec(config)[1];
const properties = [...config.matchAll(/^(?:INVARIANT|PROPERTY) (.+)$/gm)].map((m) => m[1]);
const earlier = fs.existsSync(process.env.RUNS) ? fs.readFileSync(process.env.RUNS, 'utf8').trim().split('\\n').map(JSON.parse) : [];
const late = earlier.some((run) => run.violated && run.mistake === 'none');
const violated = mistake === 'none' ? properties.find((p) => p === process.env.VIOLATES) : properties[0];
const bounds = config.split('\\n').filter((l) => /^  (Requests|Credit|Prices) = /.test(l)).map((l) => l.trim());
fs.appendFileSync(process.env.RUNS, JSON.stringify({ mistake, properties, bounds, violated }) + '\\n');
if (late) {
  console.log('TLC was started after the first violation');
  process.exitCode = 99;
} else if (violated) {
  console.log(violated === 'NothingIsStranded' ? 'Error: Temporal properties were violated.' : 'Error: Invariant ' + violated + ' is violated.');
  console.log('State 1: <Initial predicate>\\nState 2: <Reserve line 1, col 1 to line 2, col 2 of module Ledger>');
  process.exitCode = 12;
} else console.log('20 states generated, 10 distinct states found, 0 states left on queue.');
`;

/// Runs the check on a copy of the code after `edit`.
function check(t, edit, { args = ['--code-only'], violates = '' } = {}) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'ledger-check-'));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  for (const part of [KIT, 'crates/gateway/src']) fs.cpSync(path.join(REPO, part), path.join(dir, part), { recursive: true });
  const file = path.join(dir, ACCOUNT);
  fs.writeFileSync(file, edit(fs.readFileSync(file, 'utf8')));

  // The stand-in needs no TLC, so the copy pins an empty file and downloads nothing.
  const script = path.join(dir, KIT, 'check.mjs');
  const empty = crypto.createHash('sha256').digest('hex');
  const pinned = fs.readFileSync(script, 'utf8').replace(/sha256: '[0-9a-f]{64}'/, `sha256: '${empty}'`);
  assert.ok(pinned.includes(empty), 'the pin of tla2tools.jar is gone. Correct this test.');
  fs.writeFileSync(script, pinned);
  fs.writeFileSync(path.join(dir, `tla2tools-${empty.slice(0, 12)}.jar`), '');
  fs.writeFileSync(path.join(dir, 'java'), RUNNER, { mode: 0o755 });

  const log = path.join(dir, 'runs');
  const env = { ...process.env, PATH: `${dir}${path.delimiter}${process.env.PATH}`, XDG_CACHE_HOME: dir, RUNS: log, VIOLATES: violates };
  const { status, stdout } = spawnSync(process.execPath, [script, ...args], { encoding: 'utf8', env, timeout: 60_000 });
  const runs = fs.existsSync(log) ? fs.readFileSync(log, 'utf8').trim().split('\n').map(JSON.parse) : [];
  return { status, stdout, runs };
}

const asItIs = (code) => code;
const breaking = (from, to) => (code) => {
  const broken = code.replace(from, to);
  assert.notEqual(broken, code, 'the code to break is gone. Correct this test.');
  return broken;
};

test('the code as it is passes', (t) => {
  const { status, stdout } = check(t, asItIs);
  assert.equal(status, 0, stdout);
});

for (const [name, from, to, part] of BREAKS) {
  test(`${name}: the check names ${part}`, (t) => {
    const { status, stdout } = check(t, breaking(from, to));
    assert.equal(status, 1, stdout);
    assert.deepEqual(stdout.trim().split('\n').slice(1).map((l) => l.trim()), [`${ACCOUNT}: ${part}`]);
  });
}

/// Every property of the unmodified model, the run that checks it, and whether CI's flag changes the stop.
for (const [violates, before, args] of [
  ['MoneyIsConserved', 0, []],
  ['OneResolution', 0, ['--stale-ok']],
  ['NothingIsStranded', 1, []],
]) {
  test(`${violates} fails${args.map((a) => ` with ${a}`).join('')}: the check starts no later run`, (t) => {
    const { status, stdout, runs } = check(t, asItIs, { args, violates });
    assert.deepEqual(runs.map((r) => r.violated ?? 'none'), [...Array(before).fill('none'), violates], stdout);
    assert.equal(status, 1, stdout);
    assert.match(stdout, new RegExp(`^FAIL ${violates} fails: Initial, Reserve$`, 'm'));
  });
}

/// A model that passes still gets every run, with the bounds that SKILL.md names. So does code that has drifted.
function assertWholeModel(runs) {
  const [safety, liveness, ...planted] = runs;
  const bounds = (requests) => [`Requests = {${requests}}`, 'Credit = 3', 'Prices = {1, 2}'];
  assert.deepEqual([safety.mistake, safety.bounds], ['none', bounds('r1, r2')]);
  assert.deepEqual(safety.properties, ['MoneyIsConserved', 'NeverOverspent', 'OneResolution', 'ChargedForWork', 'ReleasedMeansNoWork', 'RowsAgree', 'AnswerNeverChanges', 'StoppedStartsNothing']);
  assert.deepEqual([liveness.mistake, liveness.bounds, liveness.properties], ['none', bounds('r1'), ['NothingIsStranded']]);
  const model = fs.readFileSync(path.join(import.meta.dirname, 'Ledger.tla'), 'utf8');
  const mistakes = new Set([...model.matchAll(/Break [=#] "(.+?)"/g)].map((m) => m[1]));
  assert.deepEqual(planted.map((r) => r.mistake).sort(), [...mistakes].sort());
  for (const r of planted) assert.deepEqual(r.bounds, bounds(r.properties[0] === 'NothingIsStranded' ? 'r1' : 'r1, r2'), r.mistake);
}

test('nothing fails: the check runs the whole model and every mistake', (t) => {
  const { status, stdout, runs } = check(t, asItIs, { args: [] });
  assert.equal(status, 0, stdout);
  assertWholeModel(runs);
});

for (const [name, from, to, part] of BREAKS.filter(([, , , p]) => ['"reserve" => {', 'fn tx<'].includes(p))) {
  test(`${name}: the full check fails and still runs the whole model`, (t) => {
    const { status, stdout, runs } = check(t, breaking(from, to), { args: [] });
    assert.equal(status, 1, stdout);
    assert.ok(stdout.includes(`${ACCOUNT}: ${part}`), stdout);
    assertWholeModel(runs);
  });
}
