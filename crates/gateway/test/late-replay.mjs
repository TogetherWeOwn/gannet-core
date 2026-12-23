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

function replay(name, ...options) {
  const out = path.join(ROOT, 'target', name);
  const { status, stdout, stderr } = spawnSync(process.execPath, [path.join(ROOT, 'replay/replay.mjs'), '--late', '--shards', '1', '--out', out, ...options], { encoding: 'utf8' });
  return { status, text: stdout.slice(-4000) + stderr, ...JSON.parse(fs.readFileSync(path.join(out, 'report.json'), 'utf8')) };
}

test('a lease lost in any operation leaves no difference', () => {
  for (let left = 2; ; left--) {
    const { status, text, count, failed } = replay('late-replay');
    // On a machine that stands still a request can lose its lease before the operation to hold. That run proves nothing.
    if (left && !failed && !count.differences && count['lost before its hold']) continue;
    assert.equal(status, 0, text);
    assert.deepEqual(count.held, wanted);
    return;
  }
});

// Only the reply is wrong, so each account must differ there and nowhere else. `crash.js` lists the wrong replies. The first is
// `503 {"reason":"lease_lost"}` instead of `409 stale_lease`, which the replay once accepted.
test('a wrong reply to a lost lease is a difference in every account', () => {
  for (let left = 2; ; left--) {
    const { status, text, count, failed } = replay('late-wrong-replies', '--wrong-replies');
    if (left && !failed && count['lost before its hold']) continue;
    assert.equal(status, 1, text);
    assert.deepEqual(count.held, wanted);
    const races = late().filter(({ steps }) => steps.some((s) => s.op === 'race')).length;
    assert.deepEqual(count['kinds of difference'], { 'chat: reply after a lost lease': late().length - races, 'race: reply after a lost lease': races }, text);
    assert.equal(count['accounts with a difference'], late().length);
    return;
  }
});
