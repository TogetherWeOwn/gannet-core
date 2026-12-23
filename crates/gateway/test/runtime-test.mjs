// Tests runtime.mjs itself: a failed reply that nobody reads fails the program.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import http from 'node:http';
import { text } from 'node:stream/consumers';
import { test } from 'node:test';

const program = async (source) => {
  const child = spawn(process.execPath, ['--input-type=module', '-e', source], { cwd: import.meta.dirname, env: { ...process.env, NODE_TEST_CONTEXT: '' } });
  const [err, [code]] = await Promise.all([text(child.stderr), once(child, 'exit')]);
  return { code, err };
};

test('a failed reply must be read', async (t) => {
  const server = http.createServer((req, res) => res.writeHead(req.url.endsWith('/good') ? 200 : 409).end('{}'));
  await once(server.listen(0, '127.0.0.1'), 'listening');
  t.after(() => server.close());
  const run = (line) => program(`import { chat, system, user } from './runtime.mjs'; const base = 'http://127.0.0.1:${server.address().port}'; ${line}`);
  const [system, user, chat, all, good, read, thrown] = await Promise.all([
    "await system(base, 'plan', 'acct');",
    "await user(base, '/v1/cancel', null, {});",
    "await chat(base, 'acct', {}, { token: null });",
    "await Promise.all([system(base, 'good', 'acct'), system(base, 'plan', 'acct')]);",
    "await system(base, 'good', 'acct');",
    "const r = await system(base, 'plan', 'acct'); if (r.status !== 409) throw new Error();",
    "const r = await system(base, 'plan', 'acct'); if (r.status !== 200) throw new Error(r.text);",
  ].map(run));
  for (const [dropped, call] of [[system, '/system/plan: 409'], [user, '/v1/cancel: 409'], [chat, '/v1/chat: 409'], [all, '/system/plan: 409']]) {
    assert.equal(dropped.code, 1, dropped.err);
    assert.match(dropped.err, new RegExp(`never read.*${call}`));
  }
  assert.deepEqual([good, read], [{ code: 0, err: '' }, { code: 0, err: '' }]);
  assert.equal(thrown.code, 1);
  assert.doesNotMatch(thrown.err, /never read/);
});
