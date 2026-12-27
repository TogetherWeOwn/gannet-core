// Tests how replay/planted.mjs judges its runs on a machine that stands still. It runs the real program with a stand-in for
// replay.mjs that only writes the reports below, so it needs no Worker. See ../REPLAY.md.
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import { STOPPED } from '../replay/life.mjs';
import { ROOT } from './runtime.mjs';

const FEE = 'a computer start fee is not charged';
const OTHER = 'a retry hides the charge';
/// Exits like replay.mjs, and writes the next report of its case, or none if it `died`. The last one repeats.
const STAND_IN = `
import fs from 'node:fs';
import path from 'node:path';
const out = process.argv[process.argv.indexOf('--out') + 1];
const root = path.join(import.meta.dirname, '..');
const name = path.basename(out);
fs.appendFileSync(path.join(root, 'order'), name + '\\n');
const tries = JSON.parse(fs.readFileSync(path.join(root, 'tries.json'), 'utf8'))[name];
const run = fs.readFileSync(path.join(root, 'order'), 'utf8').split('\\n').filter((n) => n === name).length;
const { stood, failed = 0, first, died } = tries[Math.min(tries.length, run) - 1];
if (died) process.exit(1);
fs.mkdirSync(out, { recursive: true });
fs.writeFileSync(path.join(out, 'report.json'), JSON.stringify({ failed, count: { differences: first ? 1 : 0, ...(stood && { 'standstills in ms': { 'shard 0 at 19:15:00': 1600 } }) }, differences: first ? [first] : [] }));
process.exitCode = first || failed ? 1 : 0;
`;

function planted(t, cases) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), 'gannet-planted-'));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  for (const dir of ['replay', 'test']) fs.cpSync(path.join(ROOT, dir), path.join(root, dir), { recursive: true });
  fs.writeFileSync(path.join(root, 'replay/replay.mjs'), STAND_IN);
  const all = { 'no error': [{}], ...cases };
  fs.writeFileSync(path.join(root, 'tries.json'), JSON.stringify(Object.fromEntries(Object.entries(all).map(([name, tries]) => [name.replaceAll(/\W+/g, '-'), tries]))));
  const { status, stdout, stderr } = spawnSync(process.execPath, [path.join(root, 'replay/planted.mjs'), '--reuse', '--together', '1', ...Object.keys(all).flatMap((name) => ['--only', name])], { encoding: 'utf8' });
  assert.equal(stderr, '');
  return { status, stdout, order: fs.readFileSync(path.join(root, 'order'), 'utf8').trim().split('\n') };
}

const at = (what, ...paths) => ({ op: 'computer', what, differences: paths.map((p) => ({ path: p, expected: '"0.120000000000"', got: '"0.000000000000"' })) });
/// The difference that failed main at 9044e0e in all three tries.
const charge = at('computer', '$.1.1.charged.wallet', '$.1.1.charged.total', '$.1.1.released.wallet', '$.1.1.released.total', '$.1.1.balance.wallet', '$.1.1.balance.spendable');
const receipt = at('retry', '$.1.receipts.1');

test('a wrong charge is a catch on a machine that stood still', (t) => {
  const { status, stdout, order } = planted(t, { [FEE]: [{ stood: true, first: charge }] });
  assert.equal(status, 0, stdout);
  assert.match(stdout, new RegExp(`^ok     ${FEE}`, 'm'));
  assert.equal(order.length, 2, 'it needs no other try');
});

test('unrelated differences or stopped drivers cannot verify the planted fee error', (t) => {
  // A lease that ended can explain each of these: no receipt, another status, another split between credit and wallet, or a driver that gave up.
  for (const first of [receipt, at('computer', '$.1.1.status', '$.1.1.charged.wallet', '$.1.1.charged.total'), at('computer', '$.1.1.charged.monthly', '$.1.1.charged.wallet'), { op: 'chat', what: STOPPED, got: 'Error' }]) {
    const { status, stdout, order } = planted(t, { [FEE]: [{ stood: true, first }] });
    assert.equal(status, 1, stdout);
    assert.match(stdout, new RegExp(`^::warning::${FEE}: not measured, the machine stood still$`, 'm'));
    assert.match(stdout, /^FAIL 1 of 2 cases$/m);
    assert.doesNotMatch(stdout, /MISSED|PASS/);
    assert.equal(order.length, 4);
  }
});

test('a wrong charge on the last try verifies the planted fee error', (t) => {
  const { status, stdout, order } = planted(t, { [FEE]: [
    { stood: true, first: receipt },
    { stood: true, first: { op: 'chat', what: STOPPED, got: 'Error' } },
    { stood: true, first: charge },
  ] });
  assert.equal(order.length, 4);
  assert.equal(status, 0, stdout);
  assert.match(stdout, /^PASS the replay catches all 1 planted errors$/m);
  assert.doesNotMatch(stdout, /not measured/);
});

test('an error that the replay does not notice still fails', (t) => {
  const noise = { stood: true, first: receipt };
  for (const tries of [[{}], [{ stood: true }], [{ stood: true }, noise, noise], [noise, noise, { stood: true }], [noise, {}], [noise, { first: { op: 'chat', what: STOPPED, got: 'Error' } }], [{ stood: true, failed: 1, first: charge }], [noise, { died: true }], [{ died: true }]]) {
    const { status, stdout } = planted(t, { [FEE]: tries });
    assert.equal(status, 1, stdout);
    assert.match(stdout, new RegExp(`^MISSED ${FEE}`, 'm'));
    assert.match(stdout, /^FAIL 1 of 2 cases$/m);
  }
});

test('the replay without an error must end without a difference, also on a machine that stood still', (t) => {
  const noise = { stood: true, first: receipt };
  const failed = planted(t, { 'no error': [noise], [FEE]: [{ first: charge }] });
  assert.equal(failed.status, 1, failed.stdout);
  assert.match(failed.stdout, /^MISSED no error: 1 differences$/m);
  const passed = planted(t, { 'no error': [noise, { stood: true }], [FEE]: [{ first: charge }] });
  assert.equal(passed.status, 0, passed.stdout);
});

test('a try after a standstill waits for the other cases', (t) => {
  // The cases run in the order of the list in planted.mjs, so the one to repeat is the first of the two.
  const { status, stdout, order } = planted(t, { [OTHER]: [{ stood: true, first: receipt }, { first: receipt }], [FEE]: [{ first: charge }] });
  assert.equal(status, 0, stdout);
  const [fee, other] = [FEE, OTHER].map((name) => name.replaceAll(/\W+/g, '-'));
  assert.deepEqual(order, ['no-error', other, fee, other]);
});
