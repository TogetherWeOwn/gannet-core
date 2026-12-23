// Replays requests that lose their lease in each operation, as on a machine that stands still. Core's answer and every
// later receipt, balance and stored row must still be the ones that the independent ledger works out. See ../REPLAY.md.
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import test from 'node:test';
import { late } from '../replay/trace.mjs';
import { ROOT } from './runtime.mjs';

const NAMES = { late: 'before', later: 'after' };
/// What each account must have held, by the account object's own report.
const wanted = Object.fromEntries(late().map(({ name, steps }) => {
  const { crash } = steps.flatMap((s) => s.chats ?? s).find((s) => s.crash);
  const [, op, order, n] = /^(.+)\.(late|later)(\d?)$/.exec(crash);
  const attempt = op === 'settle' ? 1 : n;
  return [`${name}: ${op}${attempt ? ` ${attempt}` : ''} ${NAMES[order]} the alarm`, 1];
}));

test('a lease lost in any operation leaves no difference', () => {
  const out = path.join(ROOT, 'target/late-replay');
  for (let left = 2; ; left--) {
    const run = spawnSync(process.execPath, [path.join(ROOT, 'replay/replay.mjs'), '--late', '--shards', '1', '--out', out], { encoding: 'utf8' });
    const { count, failed } = JSON.parse(fs.readFileSync(path.join(out, 'report.json'), 'utf8'));
    // On a machine that stands still a request can lose its lease before the operation to hold. That run proves nothing.
    if (left && !failed && !count.differences && count['lost before its hold']) continue;
    assert.equal(run.status, 0, run.stdout.slice(-4000) + run.stderr);
    assert.deepEqual(count.held, wanted);
    return;
  }
});
