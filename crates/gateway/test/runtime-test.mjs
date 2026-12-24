// Tests runtime.mjs itself: a failed reply that nobody reads fails the program, and a read waits for a locked file.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import { text } from 'node:stream/consumers';
import { test } from 'node:test';
import { Runtime, chat } from './runtime.mjs';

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

test('a read waits for a locked file', async (t) => {
  const persist = fs.mkdtempSync(path.join(os.tmpdir(), 'gannet-lock-'));
  t.after(() => fs.rmSync(persist, { recursive: true, force: true }));
  const file = path.join(persist, 'v3', 'do', 'object.sqlite');
  fs.mkdirSync(path.dirname(file), { recursive: true });
  const db = new DatabaseSync(file);
  db.exec('CREATE TABLE entry (seq INTEGER); INSERT INTO entry VALUES (1)');
  db.close();
  const writer = spawn(process.execPath, ['-e', `
    const db = new (require('node:sqlite').DatabaseSync)(${JSON.stringify(file)});
    db.exec('BEGIN EXCLUSIVE; INSERT INTO entry VALUES (2)');
    console.log('locked');
    process.stdin.once('data', () => setTimeout(() => db.exec('COMMIT'), 500));`]);
  await once(writer.stdout, 'data');
  // The writer holds the lock until half a second after this, however late this process is.
  writer.stdin.end('commit');
  const began = performance.now();
  assert.deepEqual(new Runtime({ persist }).persisted('SELECT seq FROM entry').map((r) => r.seq), [1n, 2n]);
  assert.ok(performance.now() - began > 250, 'the read did not have to wait');
});

test('a reset ends an open request and nothing else', async (t) => {
  const asked = Promise.withResolvers();
  const broken = Promise.withResolvers();
  const server = http.createServer((req, res) => {
    req.resume();
    if (req.headers.authorization === 'Bearer answered') res.end('{}');
    if (req.headers.authorization !== 'Bearer open') return;
    req.socket.on('error', (e) => broken.resolve(e.code));
    asked.resolve();
  });
  await once(server.listen(0, '127.0.0.1'), 'listening');
  t.after(() => server.close());
  const base = `http://127.0.0.1:${server.address().port}`;

  // Before the request has a socket.
  const early = await chat(base, 'acct', {}, { token: 'early', reset: Promise.resolve() });
  assert.deepEqual([early.dropped_ts > 0, early.status], [true, undefined]);

  const open = await chat(base, 'acct', {}, { token: 'open', reset: asked.promise });
  assert.ok(open.dropped_ts > 0);
  assert.equal(await broken.promise, 'ECONNRESET');

  const late = Promise.withResolvers();
  const answered = await chat(base, 'acct', {}, { token: 'answered', reset: late.promise });
  late.resolve();
  await new Promise(setImmediate);
  assert.deepEqual([answered.status, answered.dropped_ts], [200, undefined]);

  const closed = http.createServer();
  await once(closed.listen(0, '127.0.0.1'), 'listening');
  const { port } = closed.address();
  await once(closed.close(), 'close');
  await assert.rejects(chat(`http://127.0.0.1:${port}`, 'acct', {}, { token: 'early', reset: Promise.resolve() }), { code: 'ECONNREFUSED' });
});
