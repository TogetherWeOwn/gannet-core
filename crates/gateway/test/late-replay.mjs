// Replays requests that lose their lease in each operation, as on a machine that stands still. Core's answer and every
// later receipt, balance and stored row must still be the ones that the independent ledger works out. See ../REPLAY.md.
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import test from 'node:test';
import { late } from '../replay/trace.mjs';
import { ROOT } from './runtime.mjs';

test('a lease lost in any operation leaves no difference', () => {
  const out = path.join(ROOT, 'target/late-replay');
  const run = spawnSync(process.execPath, [path.join(ROOT, 'replay/replay.mjs'), '--late', '--shards', '1', '--out', out], { encoding: 'utf8' });
  assert.equal(run.status, 0, run.stdout.slice(-4000) + run.stderr);
  const { count } = JSON.parse(fs.readFileSync(path.join(out, 'report.json'), 'utf8'));
  // Not the number of all lost leases: on a slow machine a request that nobody held can lose its own.
  const held = {};
  for (const { steps } of late()) for (const crash of new Set(steps.flatMap((s) => s.chats ?? s).map((s) => s.crash).filter(Boolean))) held[crash] = (held[crash] ?? 0) + 1;
  assert.deepEqual(count['held past the lease'], held);
});
