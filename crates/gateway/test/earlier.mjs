// Builds an earlier Core from this repository's history and returns its wrangler.toml. A shallow clone lacks the commit.
import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import path from 'node:path';
import { ROOT } from './runtime.mjs';

/// Each commit has its own folder and Cargo target. In a shared one, Cargo can take newer code for the earlier build.
/// `tar -m` dates the sources now, so what a second call unpacks is newer than any build in that folder.
export function earlier(commit) {
  const dir = path.join(ROOT, 'target/earlier', commit), gateway = path.join(dir, 'crates/gateway');
  const sources = execFileSync('git', ['archive', commit], { cwd: path.join(ROOT, '../..'), maxBuffer: 2 ** 28 });
  fs.mkdirSync(dir, { recursive: true });
  execFileSync('tar', ['-xm', '-C', dir], { input: sources });
  execFileSync('worker-build', ['--release'], { cwd: gateway, stdio: 'inherit', env: { ...process.env, CARGO_TARGET_DIR: path.join(gateway, 'target') } });
  return path.join(gateway, 'wrangler.toml');
}
