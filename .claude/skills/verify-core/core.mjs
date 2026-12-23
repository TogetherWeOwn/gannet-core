#!/usr/bin/env node
// Drives the built Worker on this machine, with a simulated supplier. SKILL.md explains each command.
//   core.mjs up [--port 18900]                       start one instance and make it the current one
//   core.mjs doctor                                  is it alive, and is it the code in this checkout?
//   core.mjs account NAME [--tier 20] [--monthly 5] [--wallet 1] [--burst CAP]
//   core.mjs call METHOD PATH NAME [BODY] [--scenario JSON] [--clock MS] [--no-key]
//   core.mjs system OP NAME [BODY]                   a signed system call, such as `system reconcile alice`
//   core.mjs rows NAME                               the stored ledger rows, read outside the Worker
//   core.mjs restart                                 SIGKILL, then start on the same files
//   core.mjs down                                    stop it and delete its state. The evidence stays.
import { spawn } from 'node:child_process';
import fs from 'node:fs';
import http from 'node:http';
import path from 'node:path';
import { parseArgs } from 'node:util';

const GATEWAY = path.resolve(import.meta.dirname, '../../../crates/gateway');
const RUNS = path.join(GATEWAY, 'target/verify-core');
const { values: opt, positionals: [command, ...args] } = parseArgs({
  allowPositionals: true,
  options: {
    port: { type: 'string', default: '18900' }, tier: { type: 'string', default: '20' }, monthly: { type: 'string', default: '5' }, wallet: { type: 'string', default: '1' }, burst: { type: 'string' },
    scenario: { type: 'string' }, clock: { type: 'string' }, 'no-key': { type: 'boolean', default: false },
  },
});
const usd = (dollars) => `${Number(dollars).toFixed(6)}000000`;
const newest = (dir) => (fs.existsSync(dir) ? fs.readdirSync(dir, { recursive: true, withFileTypes: true }).filter((f) => f.isFile()).reduce((at, f) => Math.max(at, fs.statSync(path.join(f.parentPath, f.name)).mtimeMs), 0) : 0);

async function serve(dir) {
  const { startProvider } = await import(path.join(GATEWAY, 'test/provider.mjs'));
  const t = await import(path.join(GATEWAY, 'test/runtime.mjs'));
  const port = Number(opt.port);
  await startProvider(port + 2000, new Map(), t.SUPPLIER_KEYS);
  const config = path.join(dir, 'wrangler.toml');
  fs.writeFileSync(config, fs.readFileSync(path.join(GATEWAY, 'wrangler.toml'), 'utf8').replace('build/index.js', path.join(GATEWAY, 'build/index.js')).replaceAll('18788', String(port + 2000)));
  const vars = { CLOCK: 'controlled', SYSTEM_KEY: t.SYSTEM_KEY, WEB_KEY: t.WEB_KEY, PROMPT_KEY: t.PROMPT_KEY, ...t.SUPPLIER_VARS };
  const rt = new t.Runtime({ name: 'core', config, persist: path.join(dir, 'state'), port, vars, logDir: dir });
  const tokens = new Map();
  const plain = ({ status, json, text }) => ({ status, body: json ?? text });
  const system = async (op, name, body = '{}') => plain(await t.system(rt.base('proxy'), op, name, JSON.parse(body)));
  const actions = {
    async doctor() {
      const { status, text } = await t.get(`${rt.base('proxy')}/healthz`);
      const stale = Math.max(newest(path.join(GATEWAY, 'src')), newest(path.resolve(GATEWAY, '../../src'))) > fs.statSync(path.join(GATEWAY, 'build/index_bg.wasm')).mtimeMs;
      const ok = status === 200 && !stale;
      return { ok, health: JSON.parse(text), build: stale ? 'older than the source: run worker-build --release in crates/gateway' : 'current', url: rt.base('proxy'), evidence: path.join(dir, 'evidence.jsonl') };
    },
    async account(name) {
      const base = rt.base('proxy');
      tokens.set(name, await t.provision(base, name));
      const steps = [
        ['plan', { seat_price: usd(opt.tier), members: 1, purchased: 1, burst_enabled: opt.burst !== undefined, burst_cap: usd(opt.burst ?? 0) }],
        ...['monthly', 'wallet'].filter((s) => Number(opt[s])).map((source) => ['ledger/credit', { event: `verify-${source}`, credit: { source, amount: usd(opt[source]) } }]),
      ];
      const results = [];
      for (const [op, body] of steps) results.push({ op, ...plain(await t.system(base, op, name, body)) });
      return { ok: results.every((r) => r.status === 200), results };
    },
    async call(method, pathname, name, body) {
      const token = opt['no-key'] ? null : tokens.get(name);
      if (token === undefined) throw new Error(`no account ${name} in this run: core.mjs account ${name}`);
      if (pathname !== '/v1/chat') return plain(await t.user(rt.base('proxy'), pathname, token, body ? JSON.parse(body) : null, method));
      const answer = await t.chat(rt.base('proxy'), name, JSON.parse(body), { token, clock: opt.clock, scenario: opt.scenario && JSON.parse(opt.scenario) });
      return { status: answer.status, lines: answer.lines.map(({ recv_ts: _, ...line }) => line) };
    },
    system,
    rows: (name) => rt.persisted("SELECT account, seq, event_key, kind, hold_seq, monthly_available, monthly_held, wallet_available, wallet_held FROM entry, account WHERE account = ? ORDER BY seq", name),
    async restart() {
      await rt.restart();
      return { ok: true, starts: rt.starts };
    },
    async down() {
      rt.kill();
      setTimeout(() => process.exit(0), 100);
      return { ok: true };
    },
  };
  process.on('SIGTERM', () => actions.down());
  await rt.start();
  http.createServer(async (req, res) => {
    let text = '';
    for await (const part of req) text += part;
    const { command, args, options } = JSON.parse(text);
    Object.assign(opt, { scenario: undefined, clock: undefined, burst: undefined }, options);
    let answer;
    try {
      answer = Object.hasOwn(actions, command) ? await actions[command](...args) : { ok: false, error: `no command ${command}` };
    } catch (error) {
      answer = { ok: false, error: String(error.message) };
    }
    const json = (value, space) => JSON.stringify(value, (_, v) => (typeof v === 'bigint' ? String(v) : v), space);
    fs.appendFileSync(path.join(dir, 'evidence.jsonl'), `${json({ at: new Date().toISOString(), command, args, answer })}\n`);
    res.end(json(answer, 2));
  }).listen(path.join(dir, 'socket'));
}

function ask(dir) {
  return new Promise((resolve, reject) => {
    const req = http.request({ socketPath: path.join(dir, 'socket'), method: 'POST' }, async (res) => {
      let text = '';
      for await (const part of res) text += part;
      resolve(text);
    });
    req.on('error', reject);
    req.end(JSON.stringify({ command, args, options: opt }));
  });
}

const current = path.join(RUNS, 'current');
if (command === 'serve') await serve(args[0]);
else if (command === 'up') {
  if (!fs.existsSync(path.join(GATEWAY, 'build/index.js'))) throw new Error('no build: run worker-build --release in crates/gateway');
  if (!fs.existsSync(path.join(GATEWAY, 'node_modules/.bin/wrangler'))) throw new Error('no wrangler: run npm ci in crates/gateway');
  const dir = path.join(RUNS, `${new Date().toISOString().replaceAll(/[:.]/g, '-')}-${opt.port}`);
  fs.mkdirSync(dir, { recursive: true });
  const log = fs.openSync(path.join(dir, 'serve.log'), 'w');
  const child = spawn(process.execPath, [import.meta.filename, 'serve', dir, '--port', opt.port], { detached: true, stdio: ['ignore', log, log] });
  child.unref();
  let gone = false;
  child.on('exit', () => (gone = true));
  while (!gone && !fs.existsSync(path.join(dir, 'socket'))) await new Promise((r) => setTimeout(r, 100));
  if (gone) throw new Error(fs.readFileSync(path.join(dir, 'serve.log'), 'utf8').slice(-1500));
  fs.writeFileSync(current, dir);
  console.log(`up at http://127.0.0.1:${opt.port}, evidence in ${dir}/evidence.jsonl`);
} else {
  const dir = process.env.VERIFY_CORE_RUN ?? (fs.existsSync(current) ? fs.readFileSync(current, 'utf8') : null);
  if (!dir || !fs.existsSync(path.join(dir, 'socket'))) throw new Error('no instance of this checkout is up: core.mjs up');
  const text = await ask(dir);
  console.log(text);
  if (JSON.parse(text).ok === false) process.exitCode = 1;
  if (command === 'down') for (const f of ['state', 'socket', 'wrangler.toml']) fs.rmSync(path.join(dir, f), { recursive: true, force: true });
}
