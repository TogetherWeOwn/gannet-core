// Starts, kills and restarts `wrangler dev --local`, and speaks to it on both paths:
// "proxy" is wrangler's public dev port, "direct" is the entry socket of the workerd
// process that runs the Worker and the Durable Object.
import { spawn, execFileSync } from 'node:child_process';
import fs from 'node:fs';
import http from 'node:http';
import path from 'node:path';
import { DatabaseSync } from 'node:sqlite';
import { now } from './provider.mjs';

export const ROOT = path.resolve(import.meta.dirname, '..');
const WRANGLER = path.join(ROOT, 'node_modules/.bin/wrangler');
export const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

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
    for (let i = 0; i < 200; i++) {
      const ok = await get(`http://127.0.0.1:${this.port}/healthz`).catch(() => null);
      if (ok?.status === 200) {
        this.mode = JSON.parse(ok.text).mode;
        this.direct = await this.findDirect();
        this.ready_ms = now() - t0;
        return this;
      }
      await sleep(100);
    }
    throw new Error(`${this.name}: wrangler dev did not become ready`);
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
    throw new Error(`${this.name}: no direct entry port among ${[...ports]}`);
  }

  /// SIGKILL of the whole process group: both workerd processes and wrangler.
  kill() {
    try { process.kill(-this.child.pid, 'SIGKILL'); } catch {}
    this.killed_at = now();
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
      const db = new DatabaseSync(f, { readOnly: true, readBigInts: true });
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
}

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

export async function call(base, pathname, account, body, method = 'POST') {
  const r = await request(method, base + pathname, { 'content-type': 'application/json', 'x-gannet-account': account },
    body == null ? null : typeof body === 'string' ? body : JSON.stringify(body));
  let json = null;
  try { json = JSON.parse(r.text); } catch {}
  return { ...r, json };
}

/// One streamed chat request. Records each NDJSON line with its receive time. Can drop
/// the socket after N chunks, cancel after N chunks, or read slowly.
export function chat(base, account, body, opts = {}) {
  const headers = { 'content-type': 'application/json', 'x-gannet-account': account };
  if (opts.scenario) headers['x-synthetic-scenario'] = JSON.stringify(opts.scenario);
  if (opts.fault) headers['x-gannet-fault'] = opts.fault;
  if (opts.clock != null) headers['x-gannet-clock-ms'] = String(opts.clock);
  return new Promise((resolve, reject) => {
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
      function handle(c) {
        out.bytes += c.length;
        buf += c.toString('utf8');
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
  });
}
