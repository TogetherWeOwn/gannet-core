// Breaks the alarm and the transactions in a copy of the code, and expects check.mjs to name the broken part.
//   node --test .claude/skills/verify-ledger-order/check.test.mjs
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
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
  ['tx opens no transaction', 'transaction(&self.state, f)', 'f()', 'fn tx<'],
  ['reconcile/apply is not in a transaction', 'self.tx(move || reconcile(&sql, &ledger, input, now))?', 'reconcile(&sql, &ledger, input, now)?', '"reconcile/apply" => {'],
];

/// Runs the check on a copy of the code after `edit`.
function check(t, edit) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'ledger-check-'));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  for (const part of [KIT, 'crates/gateway/src']) fs.cpSync(path.join(REPO, part), path.join(dir, part), { recursive: true });
  const file = path.join(dir, ACCOUNT);
  fs.writeFileSync(file, edit(fs.readFileSync(file, 'utf8')));
  return spawnSync(process.execPath, [path.join(dir, KIT, 'check.mjs'), '--code-only'], { encoding: 'utf8' });
}

test('the code as it is passes', (t) => {
  const { status, stdout } = check(t, (code) => code);
  assert.equal(status, 0, stdout);
});

for (const [name, from, to, part] of BREAKS) {
  test(`${name}: the check names ${part}`, (t) => {
    const { status, stdout } = check(t, (code) => {
      const broken = code.replace(from, to);
      assert.notEqual(broken, code, 'the code to break is gone. Correct this test.');
      return broken;
    });
    assert.equal(status, 1, stdout);
    assert.deepEqual(stdout.trim().split('\n').slice(1).map((l) => l.trim()), [`${ACCOUNT}: ${part}`]);
  });
}
