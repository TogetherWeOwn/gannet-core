// Unpacks one commit twice into the same folder, with a broken rule built in between. The second unpack has to win,
// although every file of the commit is older than that build. The stand-in for worker-build tests the eligibility crate.
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { earlier } from './earlier.mjs';
import { ROOT } from './runtime.mjs';

const bin = fs.mkdtempSync(path.join(os.tmpdir(), 'gannet-earlier-'));
const tree = path.join(ROOT, 'target/earlier/HEAD');
const rule = path.join(tree, 'crates/eligibility/src/lib.rs');
fs.writeFileSync(path.join(bin, 'worker-build'), '#!/bin/sh\nexec cargo test --quiet --locked --manifest-path ../eligibility/Cargo.toml\n', { mode: 0o755 });
process.env.PATH = `${bin}:${process.env.PATH}`;
fs.rmSync(tree, { recursive: true, force: true });
try {
  earlier('HEAD');
  const source = fs.readFileSync(rule, 'utf8');
  const broken = source.replace('RESERVE_BP: u64 = 2_000', 'RESERVE_BP: u64 = 0');
  assert.notEqual(broken, source);
  fs.writeFileSync(rule, broken);
  const gateway = path.join(tree, 'crates/gateway');
  const built = spawnSync('worker-build', { cwd: gateway, encoding: 'utf8', env: { ...process.env, CARGO_TARGET_DIR: path.join(gateway, 'target') } });
  assert.match(built.stdout, /test result: FAILED/, 'the broken rule must fail its tests');
  earlier('HEAD');
  assert.equal(fs.readFileSync(rule, 'utf8'), source);
} finally {
  fs.rmSync(tree, { recursive: true, force: true });
  fs.rmSync(bin, { recursive: true, force: true });
}
