// Synthetic supplier. One HTTP server, one path prefix per route id. The gateway forwards
// the client's x-synthetic-scenario header: {"<route>": {...}, "*": {...}}.
//
// Scenario keys: reject, body_ms (the refusal's body follows its head this much later), status, hang_ms, chunks, pause_ms, gaps {seq: ms}, bytes,
// tool_call_at, tool_call_delay_ms, die_after, model, usage {input, output, cached}, usage_twice
// ("same" | "different" | "truncated"), usage_model and duplicate_model (null omits the field),
// no_usage, usage_ms (the usage follows the last chunk this much later), drop_before_start, on_close ("stop" | "finish"), pool {key, rpm}: the
// routes naming one key share a quota that accepts at most rpm calls per rolling 60 s.
// stop_evidence: once the gateway closed an unfinished attempt, its evidence confirms the
// stop (state "stopped") without a final usage record. redirect: answer 307 to that route.
//
// With `keys` ({route: key}) every route demands its own bearer key, as a real supplier
// would. A request with `messages` gets a reply that quotes its last question, metered by
// the simulator itself. `received` keeps what arrived in memory only: `log` is written to
// disk, so no prompt, reply or credential may enter it.
import http from 'node:http';

export const now = () => performance.timeOrigin + performance.now();
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));

const tokens = (text) => Math.ceil(Buffer.byteLength(text) / 4);
/// The simulated reply. Not a model: it only shows which question this stream answers.
export const reply = (messages) => `Simulated answer, not a model. You asked: ${messages.at(-1).content}`;

function answer({ messages, max_output_tokens }, chunks) {
  const bytes = Buffer.from(reply(messages)).subarray(0, max_output_tokens * 4);
  const points = Array.from(new TextDecoder().decode(bytes, { stream: true }));
  const cut = (i) => Math.floor((i * points.length) / chunks);
  return {
    piece: (seq) => points.slice(cut(seq - 1), cut(seq)).join(''),
    usage: { input: messages.reduce((n, m) => n + 4 + tokens(m.content), 3), output: tokens(points.join('')), cached: 0 },
  };
}

export function startProvider(port, scenarios = new Map(), keys = null) {
  const log = [];
  const attempts = new Map();
  const received = new Map();
  const auth = { keys };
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
    const route = url.pathname.split('/')[1];
    if (auth.keys && (!auth.keys[route] || req.headers.authorization !== `Bearer ${auth.keys[route]}`)) {
      req.resume();
      record({ ev: 'unauthorized', route, path: url.pathname });
      res.writeHead(401, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ error: { type: 'authentication', work_started: false } }));
      return;
    }
    if (req.method === 'GET' && url.pathname.endsWith('/evidence')) {
      const id = url.searchParams.get('attempt');
      const a = attempts.get(id);
      const evidence = a ? a.evidence() : { state: 'not_received' };
      record({ ev: 'evidence', attempt: id, state: evidence.state, reused });
      const pause = beforeResponse.get(id);
      if (typeof pause === 'function') await pause();
      res.writeHead(200, { 'content-type': 'application/json' });
      res.end(JSON.stringify({ attempt: id, ...evidence }));
      return;
    }
    if (req.method !== 'POST' || url.pathname !== `/${route}/v1/stream`) {
      res.writeHead(404).end();
      return;
    }
    const input = JSON.parse(Buffer.concat(await Array.fromAsync(req)).toString());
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
    received.set(attempt, { route, headers: req.headers, input });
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
      if (s.body_ms) {
        res.flushHeaders();
        await sleep(s.body_ms);
      }
      res.end(JSON.stringify({ error: { type: 'capacity', work_started: false } }));
      return;
    }
    if (s.redirect) {
      record({ ev: 'redirect', route, attempt });
      state.ended = true;
      res.writeHead(307, { location: `/${s.redirect}/v1/stream` }).end();
      return;
    }
    const chunks = s.chunks ?? 4;
    const answered = input.messages && answer(input, chunks);
    const usage = s.usage ?? answered?.usage ?? { input: input.input_tokens, output: Math.min(chunks * 10, input.max_output_tokens), cached: 0 };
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
      await write({ type: 'chunk', seq, model, p_ts, data: answered ? answered.piece(seq) : pad });
      if (s.tool_call_at === seq) {
        if (s.tool_call_delay_ms) await sleep(s.tool_call_delay_ms);
        if (state.closed && s.on_close !== 'finish') return;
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
      if (s.usage_ms) await sleep(s.usage_ms);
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
        received,
        auth,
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
