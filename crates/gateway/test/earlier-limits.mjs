// After a rollback, an earlier Worker serves the storage of this build. It counts only running streams, and it knows no
// job limit. The triggers in guard.sql must refuse what it would let through. The earlier Worker of downgrade.mjs is
// not on GitHub, so this runs the same statements from commits that are: d539b88 for requests, 2a348c8 for jobs.
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { MODEL, X, body, fund, setPlan, std } from './cases.mjs';
import { adoptAll } from './migration.mjs';
import { startProvider } from './provider.mjs';
import { PROMPT_KEY, Runtime, SUPPLIER_KEYS, SUPPLIER_VARS, SYSTEM_KEY, chat, provision, sleep, system } from './runtime.mjs';

const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'gannet-limits-'));
const account = 'acct_limits';
const rt = new Runtime({ name: 'limits', config: 'wrangler.toml', persist: path.join(dir, 'state'), port: 18847, vars: { CLOCK: 'controlled', SYSTEM_KEY, PROMPT_KEY, ...SUPPLIER_VARS }, logDir: dir });
const provider = await startProvider(18788, undefined, SUPPLIER_KEYS);
const t = { base: () => rt.base('direct') };
const signed = async (op, input) => {
  const r = await system(t.base(), op, account, input);
  assert.equal(r.status, 200, `${op}: ${r.text}`);
  return r.json;
};
try {
  await rt.start();
  await provision(t.base(), account, { kind: 'team', owner: 'olivia' });
  await signed('members/add', { by: 'olivia', user: 'max', role: 'member' });
  const key = (await signed('keys/issue', { by: 'max', scope: 'all' })).id;
  await signed('members/jobs', { by: 'olivia', user: 'max', jobs: 1 });
  await fund(t, account, 'monthly', X);
  await setPlan(t, account, {});
  // The supplier dies at once. Core answers 502, or a stream if it has read the first byte by then. Both end as pending.
  const cut = await chat(t.base(), account, body('cut'), { scenario: std({ chunks: 6, tool_call_at: 2, die_after: 3 }) });
  assert.equal(cut.lines.at(-1)?.type, 'pending');
  // An earlier Worker may write only to stores that this build has given back.
  assert.equal((await system(t.base(), 'capacity/pause', 'billing', { paused: true })).status, 200);
  rt.kill();
  await sleep(450);
  rt.vars.WRITER_TERM = '2';
  await rt.start();
  const registry = async (op, input) => { const r = await system(t.base(), op, 'term', input); return { status: r.status, body: r.json }; };
  await adoptAll(path.join(rt.persist, 'v3', 'do'), registry);
  assert.deepEqual(await registry('term/release', {}), { status: 200, body: { phase: 'released', left: 0, refused: [] } });
  rt.kill();
  await sleep(450);

  let accounts = 0;
  rt.edit((db) => {
    accounts += 1;
    const { seq } = db.prepare('SELECT MAX(seq) AS seq FROM journal').get();
    const stream = (request) => db.prepare(`INSERT INTO request (request, fingerprint, model, state, band, surcharge_max, window_at_ms, window_tokens, lease_epoch, lease_expires_ms)
      VALUES (?1, ?2, ?3, 'active', ?4, ?5, ?6, ?7, ?8, ?9)`).run(request, 'fp', MODEL, '1.00', 0, 0, 0, 1, 0);
    const job = (request) => db.prepare(`INSERT INTO spend (request, user, key, period, fingerprint, exposure, state, seq)
      VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)`).run(request, 'max', key, '2026-12', 'fp', 0, 'reserved', seq);

    // The $20 plan has two streams. `cut` holds one until its cost is known.
    assert.equal(db.prepare("SELECT state FROM request WHERE request = 'cut'").get().state, 'pending');
    stream('second');
    assert.throws(() => stream('third'), /streams/, 'the unconfirmed stream left the account limit');
    db.exec("UPDATE request SET state = 'settled' WHERE request = 'cut'");
    stream('third');

    job('first');
    assert.throws(() => job('next'), /jobs/, 'the member got past the job limit');
    db.exec("UPDATE spend SET state = 'closed' WHERE request = 'first'");
    job('next');
  });
  assert.equal(accounts, 1);
  console.log('An earlier Worker stays within the stream limit and the job limit');
} finally {
  rt.kill();
  await provider.close();
  fs.rmSync(dir, { recursive: true, force: true });
}
