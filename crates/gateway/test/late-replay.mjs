// Replays requests that lose their lease in each operation, as on a machine that stands still. Core's answer and every
// later receipt, balance and stored row must still be the ones that the independent ledger works out. See ../REPLAY.md.
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import test from 'node:test';
import { late, slow } from '../replay/trace.mjs';
import { ROOT } from './runtime.mjs';

const NAMES = { late: 'before', later: 'after' };
const cases = late().map(({ name, steps }) => {
  const { key, ending, crash } = steps.flatMap((s) => s.chats ?? s).find((s) => s.key === 'r1');
  return { name, key, crash, gone: ending === 'gone', race: steps.some((s) => s.op === 'race') };
});
/// What each account must have held, by the account object's own report. One client only leaves, and nothing is held.
const wanted = Object.fromEntries(cases.filter((c) => c.crash).map(({ name, crash }) => {
  const [, op, order, n] = /^(.+)\.(late|later)(\d?)$/.exec(crash);
  const attempt = op === 'settle' ? 1 : n;
  return [`${name}: ${op}${attempt ? ` ${attempt}` : ''} ${NAMES[order]} the alarm`, 1];
}));

function replay(name, ...options) {
  const out = path.join(ROOT, 'target', name);
  const { status, stdout, stderr } = spawnSync(process.execPath, [path.join(ROOT, 'replay/replay.mjs'), '--shards', '1', '--out', out, ...options], { encoding: 'utf8' });
  return { status, text: stdout.slice(-4000) + stderr, ...JSON.parse(fs.readFileSync(path.join(out, 'report.json'), 'utf8')) };
}

test('a lease lost in any operation leaves no difference', () => {
  for (let left = 2; ; left--) {
    const { status, text, count, failed } = replay('late-replay', '--late');
    // On a machine that stands still a request can lose its lease before the operation to hold. That run proves nothing.
    if (left && !failed && !count.differences && count['lost before its hold']) continue;
    assert.equal(status, 0, text);
    assert.deepEqual(count.held, wanted);
    return;
  }
});

// Only the reply is wrong, so each account must differ there and nowhere else. A client that left sees no reply, and
// Core takes an `abandon` before the alarm, so those have none. `crash.js` lists the wrong replies. The first is
// `503 {"reason":"lease_lost"}` instead of `409 stale_lease`, which the replay once accepted.
test('a wrong reply to a lost lease is a difference in every account', () => {
  const replies = cases.filter((c) => !c.gone && c.crash !== 'abandon.late');
  const races = replies.filter((c) => c.race).length;
  for (let left = 2; ; left--) {
    const { status, text, count, failed } = replay('late-wrong-replies', '--late', '--wrong-replies');
    if (left && !failed && count['lost before its hold']) continue;
    assert.equal(status, 1, text);
    assert.deepEqual(count.held, wanted);
    assert.deepEqual(count['kinds of difference'], { 'chat: reply after a lost lease': replies.length - races, 'race: reply after a lost lease': races }, text);
    assert.equal(count['accounts with a difference'], replies.length);
    return;
  }
});

// The Worker must tell Core that a client left. If it does not, the lease ends on a healthy machine too, and that is no lost lease.
test('a client that left and that the Worker forgot is a difference', () => {
  const gone = cases.filter((c) => c.gone).map((c) => c.name);
  const healthy = cases.find((c) => c.gone && !c.crash).name;
  for (let left = 2; ; left--) {
    const { status, text, count, failed, differences } = replay('late-missing-abandon', '--late', '--missing-abandon');
    // A machine that stands still can really lose the lease before the client leaves.
    if (left && !failed && count['standstills in ms']) continue;
    assert.equal(status, 1, text);
    assert.deepEqual([...new Set(differences.map((d) => d.account))].sort(), gone.sort(), text);
    assert.equal(count['accounts with a difference'], gone.length);
    const [first] = differences.filter((d) => d.account === healthy);
    assert.deepEqual([first.what, first.differences[0]], ['status', { path: '$.1.cause', expected: '"client_gone"', got: '"lease_expired"' }]);
    return;
  }
});

// The replay must not pass, and must not count as a catch, if a step dropped a failed reply. Each account drops one when it
// opens. `--first` stops at a wrong reply later on. It excuses only the replies that the accounts still wait for then.
test('a dropped failed reply fails the replay, also before a stop at the first difference', () => {
  const stop = ['--late', '--wrong-replies', '--first'];
  const [dropped, mixed, stopped] = [['--requests', '20', '--dropped-reply'], [...stop, '--dropped-reply'], stop].map((options) => replay('dropped-reply', ...options));
  assert.deepEqual([dropped.status, dropped.failed, dropped.count.differences], [1, 1, 0], dropped.text);
  assert.match(dropped.text, /never read.*leases\/recover\/none: 404/);
  assert.deepEqual([mixed.status, mixed.failed, mixed.count.differences > 0], [1, 1, true], mixed.text);
  assert.deepEqual([stopped.status, stopped.failed, stopped.count.differences > 0], [1, 0, true], stopped.text);
});

// A Worker that waits 3.5 s before an operation loses its lease on a healthy machine. That is its own fault, in each operation.
// A stop of 1.7 s at the same time is too short to be the reason, also together with the second that a stream waits to renew. A
// client that left once was excused by that second, although its `abandon` has nothing to wait for. `lease-proof.mjs` has exact times.
for (const [name, ...options] of [['a slow Worker is a difference in every account'], ['a stop of the machine does not hide a slow Worker', '--stop', '1700']]) {
  test(name, () => {
    const accounts = slow();
    const races = accounts.filter((a) => a.steps.some((s) => s.op === 'race')).length;
    for (let left = 2; ; left--) {
      const { status, text, count, failed } = replay('slow-worker', '--slow', ...options);
      // The machine itself stood still for long enough to lose one of the leases. That run proves nothing.
      if (left && !failed && count.answers['lease lost on a slow machine']) continue;
      assert.equal(status, 1, text);
      const { 'chat: lost lease': chats, 'race: lost lease': raced } = count['kinds of difference'];
      assert.deepEqual([chats, raced, count['accounts with a difference']], [accounts.length - races, races, accounts.length], text);
      return;
    }
  });
}

// The other side of the same rule. These stops are longer than a lease, so a correct Worker loses some, and that is no difference.
test('a machine that stands still leaves no difference', () => {
  const { status, text, count } = replay('real-stops', '--requests', '400', '--stop', '3500');
  assert.equal(status, 0, text);
  assert.ok(count.answers['lease lost on a slow machine'] > 0, text);
});
