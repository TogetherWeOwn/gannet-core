// Synthetic supplier. One HTTP server, one path prefix per route id. The gateway forwards
// the client's x-synthetic-scenario header: {"<route>": {...}, "*": {...}}.
//
// Scenario keys: reject, status, hang_ms, chunks, pause_ms, gaps {seq: ms}, bytes,
// tool_call_at, die_after, model, usage {input, output, cached}, usage_twice
// ("same" | "different" | "truncated"), usage_model and duplicate_model (null omits the field),
// no_usage, drop_before_start, on_close ("stop" | "finish"), pool {key, rpm}: the
// routes naming one key share a quota that accepts at most rpm calls per rolling 60 s.
// stop_evidence: once the gateway closed an unfinished attempt, its evidence confirms the
// stop (state "stopped") without a final usage record.
import http from 'node:http';

export const now = () => performance.timeOrigin + performance.now();
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

export function startProvider(port, scenarios = new Map()) {
  const log = [];
  const attempts = new Map();
  const beforeResponse = new Map();
  const sockets = new WeakSet();
  const record = (ev) => log.push({ t: now(), ...ev });
  const pools = new Map();
  const admit = ({ key, rpm }) => {
    const t = now();
    const recent = (pools.get(key) ?? []).filter((at) => t - at < 60_000);
    const ok = recent.length < rpm;
    if (ok) recent.push(t);
    pools.set(key, recent);
    return ok;
  };

  const server = http.createServer(async (req, res) => {
    // Don't advertise a reusable socket and then race the next POST with idle close.
    // Each concurrent dispatch gets its own connection, including evidence lookups.
    res.setHeader('connection', 'close');
    const reused = sockets.has(req.socket);
    sockets.add(req.socket);
    const url = new URL(req.url, 'http://x');
    if (req.method === 'GET' && url.pathname.endsWith('/evidence')) {
      const id = url.searchParams.get('attempt');
      const a = attempts.get(id);
      const evidence = a ? a.evidence() : { state: 'not_received' };
      record({ ev: 'evidence', attempt: id, state: evidence.state, reused });
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ attempt: id, ...evidence }));
      return;
    }
    const m = url.pathname.match(/^\/([^/]+)\/v1\/stream$/);
    if (req.method !== 'POST' || !m) {
      res.writeHead(404).end();
      return;
    }
    const route = m[1];
    let body = '';
    for await (const c of req) body += c;
    const input = JSON.parse(body);
    const attempt = input.attempt;
    // Private web runs configure the simulator out of band. Only strip the
    // account prefix and final attempt number. Request IDs may contain / and #.
    const request = attempt.slice(attempt.indexOf('/') + 1, attempt.lastIndexOf('#'));
    const all = scenarios.get(request) ?? JSON.parse(req.headers['x-synthetic-scenario'] ?? '{}');
    const s = { ...(all['*'] ?? {}), ...(all[route] ?? {}) };
    if (s.drop_before_start) {
      record({ ev: 'drop_before_start', route, attempt, reused });
      req.socket.destroy();
      return;
    }
    record({ ev: 'start', route, attempt, model: input.model, reused });
    // The evidence endpoint can be queried while the first byte is still delayed.
    attempts.set(attempt, { evidence: () => ({ state: 'started' }) });
    const state = { produced: 0, closed: false, done: false };
    res.on('close', () => {
      if (!state.done && !state.closed && !state.ended) {
        state.closed = true;
        record({ ev: 'close', route, attempt, after: state.produced });
      }
    });

    const pause = beforeResponse.get(attempt);
    if (pause) await pause();
    if (s.hang_ms) await sleep(s.hang_ms);
    const full = !s.reject && s.pool && !admit(s.pool);
    if (s.reject || full) {
      attempts.set(attempt, { evidence: () => ({ state: 'not_started' }) });
      record({ ev: full ? 'pool_full' : 'reject', route, attempt });
      state.ended = true;
      res.writeHead(503, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ error: { type: 'capacity', work_started: false } }));
      return;
    }
    const chunks = s.chunks ?? 4;
    const usage = s.usage ?? { input: input.input_tokens, output: Math.min(chunks * 10, input.max_output_tokens), cached: 0 };
    const model = s.model ?? input.model;
    attempts.set(attempt, {
      evidence: () =>
        state.done
          ? { state: 'completed', model, usage }
          : s.stop_evidence && state.closed
            ? { state: 'stopped', model, chunks: state.produced }
            : state.produced > 0
            ? { state: 'partial', model, chunks: state.produced }
            : { state: 'started', model },
    });
    if (s.status) {
      if (state.closed) return;
      record({ ev: 'status', route, attempt, status: s.status });
      state.ended = true;
      res.writeHead(s.status, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ error: { type: 'internal' } }));
      if (s.on_close === 'finish') state.done = true;
      return;
    }
    if (!state.closed) res.writeHead(200, { 'content-type': 'application/x-ndjson' });
    const write = async (obj) => {
      if (state.closed || res.destroyed) return;
      if (!res.write(JSON.stringify(obj) + '\n')) {
        record({ ev: 'drain_wait', attempt });
        await new Promise((r) => {
          const done = () => {
            res.off('drain', done);
            res.off('close', done);
            r();
          };
          res.on('drain', done);
          res.on('close', done);
        });
      }
    };
    const pad = 'x'.repeat(s.bytes ?? 16);
    for (let seq = 1; seq <= chunks; seq++) {
      const wait = (seq > 1 ? (s.pause_ms ?? 0) : 0) + (s.gaps?.[seq] ?? 0);
      if (wait) await sleep(wait);
      if (state.closed && s.on_close !== 'finish') return;
      const p_ts = now();
      state.produced = seq;
      record({ ev: 'chunk', route, attempt, seq, p_ts });
      await write({ type: 'chunk', seq, model, p_ts, data: pad });
      if (s.tool_call_at === seq) {
        record({ ev: 'tool_call', route, attempt, id: `call-${attempt}-1` });
        await write({ type: 'tool_call', id: `call-${attempt}-1`, model, name: 'lookup', arguments: { q: 'synthetic' } });
      }
      if (s.die_after === seq) {
        record({ ev: 'die', route, attempt, after: seq });
        res.socket.destroy();
        state.closed = true;
        return;
      }
    }
    state.done = true;
    record({ ev: 'finish', route, attempt, usage });
    if (!s.no_usage) {
      const event = (identity = model) => ({ type: 'usage', ...usage, model: identity ?? undefined });
      await write(event(s.usage_model));
      if (s.usage_twice === 'same') await write(event(s.duplicate_model));
      if (s.usage_twice === 'different') await write({ ...event(s.duplicate_model), output: usage.output - 1 });
      if (s.usage_twice === 'truncated' && !state.closed) return res.end('{"type":"usage","mod');
    }
    if (!state.closed) res.end();
  });
  return new Promise((resolve) =>
    server.listen(port, '127.0.0.1', () =>
      resolve({
        port: server.address().port,
        log,
        attempts,
        scenarios,
        beforeResponse,
        confirmNotStarted(id) {
          if (attempts.has(id) || !log.some((e) => e.attempt === id && e.ev === 'drop_before_start')) {
            throw new Error('no confirmed pre-start drop');
          }
          attempts.set(id, { evidence: () => ({ state: 'not_started' }) });
        },
        close: () => new Promise((r) => { server.closeAllConnections(); server.close(r); }),
        since: (i) => log.slice(i),
      }),
    ),
  );
}
