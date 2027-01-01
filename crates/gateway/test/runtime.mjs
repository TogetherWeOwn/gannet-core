// Starts, kills and restarts `wrangler dev --local`, and speaks to it on both paths:
// "proxy" is wrangler's public dev port, "direct" is the entry socket of the workerd
// process that runs the Worker and the Durable Object.
import { AsyncLocalStorage } from 'node:async_hooks';
import { spawn, execFileSync } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs';
import http from 'node:http';
import path from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import { now } from './provider.mjs';

export const ROOT = path.resolve(import.meta.dirname, '..');
const WRANGLER = path.join(ROOT, 'node_modules/.bin/wrangler');
export const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

// All three signing keys are ephemeral and excluded from evidence.
export const BILLING_OWNER_KEY = crypto.randomBytes(32).toString('hex');
export const SYSTEM_KEY = crypto.randomBytes(32).toString('hex');
export const WEB_KEY = crypto.randomBytes(32).toString('hex');
/// Throwaway keys for the simulated suppliers, one per route, and for prompt fingerprints.
/// None of them authorizes a user. Every test prompt carries CANARY. Also scanned for.
const secret = () => crypto.randomBytes(32).toString('hex');
export const PROMPT_KEY = secret();
export const SUPPLIER_KEYS = Object.fromEntries(['syn-a', 'syn-x', 'syn-b', 'syn-qa', 'syn-qb'].map((route) => [route, secret()]));
export const SUPPLIER_VARS = Object.fromEntries(Object.entries(SUPPLIER_KEYS)
  .map(([route, key]) => [`SUPPLIER_KEY_${route.toUpperCase().replaceAll('-', '_')}`, key]));
export const CANARY = `canary-${crypto.randomBytes(8).toString('hex')}`;

/// For `--shard 2/4`: says which items the second of four shards takes. Together the shards take each item once.
export function sharded(option) {
  const [, shard, shards] = (/^(\d+)\/(\d+)$/.exec(option) ?? []).map(Number);
  if (!(shard >= 1 && shard <= shards)) throw new Error(`--shard takes a value like 2/4, not ${option}`);
  return (i) => i % shards === shard - 1;
}

/// Opens a stored file, and waits while the runtime has it locked. Without a timeout SQLite throws "database is locked".
export const openStore = (file, options) => new DatabaseSync(file, { timeout: 5000, ...options });

/// Failed replies that no test has read. A test that drops one runs without the setup it asked for, and can pass for
/// another reason. The runner fails that case. Any other program fails at exit.
const unread = new Set();
/// The step that makes a call, for a program that can stop in the middle of one.
export const steps = new AsyncLocalStorage();
/// Takes the failed replies that nobody has read, or only those of the steps that `from` picks.
export function takeUnread(from = () => true) {
  const calls = [...unread].filter((e) => from(e.step));
  for (const e of calls) unread.delete(e);
  return calls.map((e) => e.stack);
}
process.on('exit', () => {
  for (const call of takeUnread()) {
    console.error(`A failed reply was never read. Check it where the call is made. ${call}`);
    process.exitCode ||= 1;
  }
});
/// Counts a failed reply as read once the test uses any part of it.
function watched(what, reply) {
  if (!(reply.status >= 400)) return reply;
  const failure = Object.assign(new Error(`${what}: ${reply.status}`), { step: steps.getStore() });
  unread.add(failure);
  return new Proxy(reply, {
    get(target, key) {
      if (key !== 'then') unread.delete(failure); // `await` asks every value for `then`.
      return target[key];
    },
  });
}

export class Runtime {
  constructor({ name, config, persist, port, vars, logDir }) {
    Object.assign(this, { name, config, persist, port, vars, logDir, starts: 0 });
  }

  async start() {
    this.starts += 1;
    const log = fs.openSync(path.join(this.logDir, `${this.name}-wrangler-${this.starts}.log`), 'w');
    const args = ['dev', '--local', '--config', this.config, '--ip', '127.0.0.1', '--port', String(this.port),
      '--inspector-port', String(this.port + 1000), '--persist-to', this.persist, '--log-level', 'warn',
      ...Object.entries(this.vars).flatMap(([k, v]) => ['--var', `${k}:${v}`])];
    const t0 = now();
    this.child = spawn(WRANGLER, args, {
      cwd: ROOT, detached: true, stdio: ['ignore', log, log],
      env: { ...process.env, WRANGLER_SEND_METRICS: 'false', CLOUDFLARE_API_TOKEN: '', CLOUDFLARE_ACCOUNT_ID: '' },
    });
    while (now() - t0 < 20_000) {
      const ok = await get(`http://127.0.0.1:${this.port}/healthz`).catch(() => null);
      const direct = ok?.status === 200 ? await this.findDirect() : null;
      if (direct !== null) {
        this.mode = JSON.parse(ok.text).mode;
        this.direct = direct;
        this.ready_ms = now() - t0;
        return this;
      }
      await sleep(100);
    }
    throw new Error(`${this.name}: wrangler dev did not become ready on both proxy and direct sockets`);
  }

  async findDirect() {
    const pids = execFileSync('ps', ['-eo', 'pid=,pgid=']).toString().split('\n')
      .map((l) => l.trim().split(/\s+/)).filter(([, g]) => g === String(this.child.pid)).map(([p]) => p);
    const ports = new Set();
    for (const line of execFileSync('ss', ['-ltnpH']).toString().split('\n')) {
      const m = line.match(/127\.0\.0\.1:(\d+)\s/);
      const owners = [...line.matchAll(/pid=(\d+)/g)].map((x) => x[1]);
      if (m && owners.some((p) => pids.includes(p)) && Number(m[1]) !== this.port && Number(m[1]) !== this.port + 1000) ports.add(Number(m[1]));
    }
    for (const p of ports) {
      const r = await get(`http://127.0.0.1:${p}/healthz`, 500).catch(() => null);
      if (r?.status === 200 && r.text.includes('"ok":true')) return p;
    }
    return null;
  }

  /// SIGKILL of the whole process group: both workerd processes and wrangler.
  kill() {
    try { process.kill(-this.child.pid, 'SIGKILL'); } catch {}
    this.killed_at = now();
  }

  /// Stops every process of the runtime for so long, as on a machine that stands still.
  async freeze(ms) {
    process.kill(-this.child.pid, 'SIGSTOP');
    await sleep(ms);
    process.kill(-this.child.pid, 'SIGCONT');
  }

  async restart() {
    this.kill();
    await sleep(300);
    return this.start();
  }

  base(route) {
    return `http://127.0.0.1:${route === 'proxy' ? this.port : this.direct}`;
  }

  /// The account's SQLite file as wrangler persisted it, opened read-only outside the
  /// runtime with BigInt reads: an independent view of what was stored.
  sqliteFiles() {
    const dir = path.join(this.persist, 'v3', 'do');
    if (!fs.existsSync(dir)) return [];
    return fs.readdirSync(dir, { recursive: true }).filter((f) => f.endsWith('.sqlite')).map((f) => path.join(dir, f));
  }

  persisted(sql, ...params) {
    const rows = [];
    for (const f of this.sqliteFiles()) {
      const db = openStore(f, { readOnly: true, readBigInts: true });
      try {
        rows.push(...db.prepare(sql).all(...params));
      } catch (e) {
        if (!String(e).includes('no such table')) throw e;
      } finally {
        db.close();
      }
    }
    return rows;
  }

  /// Changes each account's file. The runtime must be stopped.
  edit(change) {
    for (const file of this.sqliteFiles()) {
      const db = openStore(file);
      try {
        if (db.prepare("SELECT 1 FROM sqlite_master WHERE name = 'gateway_meta'").get()) change(db);
      } finally {
        db.close();
      }
    }
  }
}

/// Runs `work` against the same build inside `wrapper`, a module of this folder, in its own runtime.
export async function wrapped(t, name, wrapper, work) {
  const dir = path.join(t.rt.logDir, `${name}-${t.route}`);
  const config = path.join(dir, 'wrangler.toml');
  fs.mkdirSync(dir, { recursive: true });
  fs.writeFileSync(config, fs.readFileSync(path.join(ROOT, 'wrangler.toml'), 'utf8').replace('build/index.js', path.join(ROOT, 'test', wrapper)));
  const rt = new Runtime({ ...t.rt, name, config, persist: path.join(dir, 'state'), port: 18827, logDir: dir });
  try {
    await rt.start();
    await work({ ...t, rt, base: () => rt.base(t.route) });
  } finally {
    rt.kill();
  }
}

/// The same with a meter on SQLite (metered.js). `used` gives what one piece of work cost, and its result.
export const metered = (t, name, work) => wrapped(t, name, 'metered.js', (t) => work({
  ...t,
  used: async (piece) => {
    await get(t.base() + '/meter');
    const result = await piece();
    return [JSON.parse((await get(t.base() + '/meter')).text), result];
  },
}));

export function get(url, timeout = 2000) {
  return request('GET', url, {}, null, timeout);
}

export function request(method, url, headers, body, timeout = 30000) {
  return new Promise((resolve, reject) => {
    const req = http.request(url, { method, headers, timeout, agent: false }, (res) => {
      let text = '';
      res.setEncoding('utf8');
      res.on('data', (c) => (text += c));
      res.on('end', () => resolve({ status: res.statusCode, text, headers: res.headers }));
      res.on('error', reject);
    });
    req.on('timeout', () => req.destroy(new Error('timeout')));
    req.on('error', reject);
    if (body != null) req.write(body);
    req.end();
  });
}

const withJson = (r) => {
  let json = null;
  try { json = JSON.parse(r.text); } catch {}
  return { ...r, json };
};
const text = (body) => (body == null ? null : typeof body === 'string' ? body : JSON.stringify(body));
const sha256 = (s) => crypto.createHash('sha256').update(s).digest('hex');

/// `opts` can forge any part: key, time, nonce, signature.
export function system(base, op, account, body = {}, opts = {}) {
  return signed(base, `/system/${op}`, account, body, SYSTEM_KEY, opts);
}

export function web(base, op, account, body, opts = {}) {
  return signed(base, `/web/${op}`, account, body, WEB_KEY, opts);
}

async function signed(base, pathname, account, body, key, opts) {
  const payload = text(body) ?? '';
  const at = String(opts.at ?? Date.now());
  const nonce = opts.nonce ?? crypto.randomBytes(16).toString('hex');
  const message = ['gannet-system-v1', 'POST', pathname, opts.signedAccount ?? account, at, nonce, sha256(opts.signedBody ?? payload)].join('\n');
  const signature = opts.signature ?? crypto.createHmac('sha256', opts.key ?? key).update(message).digest('hex');
  const headers = { 'content-type': 'application/json', 'x-gannet-account': account, 'x-gannet-time': at, 'x-gannet-nonce': nonce, 'x-gannet-signature': signature };
  return watched(pathname, withJson(await request('POST', base + pathname, headers, payload)));
}

/// A `/v1` call with an API key, or with no `Authorization` header when `token` is null.
export async function user(base, pathname, token, body, method = 'POST', extra = {}) {
  const headers = { 'content-type': 'application/json', ...extra };
  if (token != null) headers.authorization = `Bearer ${token}`;
  return watched(pathname, withJson(await request(method, base + pathname, headers, text(body))));
}

/// Each account's default key: the owner's, scope `all`. Tokens stay in memory only.
const owners = new Map();

/// Creates `account` through the system path with one owner and returns the owner's key.
export async function provision(base, account, { kind = 'personal', owner = `o-${account}`.slice(0, 64), name = `Synthetic ${account}`, scope = 'all' } = {}) {
  const created = await system(base, 'create', account, { kind, owner, name });
  if (created.status !== 200) throw new Error(`create ${account}: ${created.status} ${created.text}`);
  const issued = await system(base, 'keys/issue', account, { by: owner, scope });
  if (issued.status !== 200) throw new Error(`issue ${account}: ${issued.status} ${issued.text}`);
  owners.set(account, issued.json.token);
  return issued.json.token;
}

export async function ownerToken(base, account) {
  if (!owners.has(account)) await provision(base, account);
  return owners.get(account);
}

/// The cases' door: `/system/*` signed, anything else with the account owner's key.
/// An account is provisioned on first use.
export async function call(base, pathname, account, body, method = 'POST') {
  const token = await ownerToken(base, account);
  if (pathname.startsWith('/system/')) return system(base, pathname.slice('/system/'.length), account, body ?? {});
  return user(base, pathname, token, body, method);
}

/// One streamed chat request. Records each NDJSON line with its receive time. Can drop
/// the socket after N chunks, cancel after N chunks, or read slowly. `opts.token`
/// replaces the owner's key; `null` sends none. `opts.reset`, a promise, resets the
/// connection once it is open. workerd notices that by itself, but a plain close only when
/// a write fails. A reply that is complete, or a request that can't connect, stays as it is.
export async function chat(base, account, body, opts = {}) {
  const token = opts.token !== undefined ? opts.token : await ownerToken(base, account);
  const headers = { 'content-type': 'application/json', ...opts.headers };
  if (token != null) headers.authorization = `Bearer ${token}`;
  if (opts.scenario) headers['x-synthetic-scenario'] = JSON.stringify(opts.scenario);
  if (opts.fault) headers['x-gannet-fault'] = opts.fault;
  if (opts.clock != null) headers['x-gannet-clock-ms'] = String(opts.clock);
  const reply = await new Promise((resolve, reject) => {
    const out = { lines: [], chunks: 0, bytes: 0, sent_ts: now() };
    const req = http.request(base + '/v1/chat', { method: 'POST', headers, agent: false }, (res) => {
      out.status = res.statusCode;
      out.headers = res.headers;
      let buf = '';
      const onLine = (raw) => {
        const recv_ts = now();
        let obj;
        try { obj = JSON.parse(raw); } catch { obj = { unparsed: raw.slice(0, 200) }; }
        if (obj.data && typeof obj.data === 'string' && obj.data.length > 64) obj.data = `<${obj.data.length} bytes>`;
        out.lines.push({ recv_ts, ...obj });
        if (obj.type === 'chunk') out.chunks += 1;
        opts.onLine?.(obj, out);
        if (opts.dropAfter != null && obj.type === 'chunk' && out.chunks === opts.dropAfter) {
          out.dropped_ts = now();
          res.destroy();
          req.destroy();
          resolve(out);
        }
      };
      if (opts.readRate) {
        res.pause();
        const tick = 20;
        const perTick = (opts.readRate * tick) / 1000;
        const timer = setInterval(() => {
          let budget = perTick;
          while (budget > 0) {
            const c = res.read();
            if (!c) break;
            if (c.length > budget) {
              res.unshift(c.subarray(budget));
              handle(c.subarray(0, budget));
              budget = 0;
            } else {
              handle(c);
              budget -= c.length;
            }
          }
        }, tick);
        res.on('end', () => clearInterval(timer));
        res.on('close', () => clearInterval(timer));
      } else {
        res.on('data', (c) => handle(c));
      }
      const utf8 = new TextDecoder();
      function handle(c) {
        out.bytes += c.length;
        buf += utf8.decode(c, { stream: true });
        let i;
        while ((i = buf.indexOf('\n')) >= 0) {
          const raw = buf.slice(0, i);
          buf = buf.slice(i + 1);
          if (raw) onLine(raw);
        }
      }
      res.on('end', () => {
        out.end_ts = now();
        if (buf.trim()) onLine(buf);
        if (String(res.headers['content-type']).includes('application/json')) out.body = out.lines[0];
        resolve(out);
      });
      res.on('error', () => resolve(out));
      res.on('close', () => resolve(out));
    });
    req.on('error', (e) => (out.dropped_ts ? resolve(out) : reject(e)));
    req.end(JSON.stringify(body));
    const reset = (socket) => {
      if (out.end_ts || socket.destroyed) return;
      if (socket.connecting) return socket.once('connect', () => reset(socket));
      out.dropped_ts = now();
      socket.resetAndDestroy();
      resolve(out);
    };
    opts.reset?.then(() => (req.socket ? reset(req.socket) : req.once('socket', reset)));
  });
  return watched('/v1/chat', reply);
}
