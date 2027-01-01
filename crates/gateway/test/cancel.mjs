import { isDeepStrictEqual } from 'node:util';
import { body, CHARGE, eventKey, fund, HOLD, last, leaseEnd, minus, settleRows, state, std, until, USAGE, ZERO } from './cases.mjs';
import { call, chat, get, request, sleep, wrapped } from './runtime.mjs';

// Hold the supplier response until the caller has the cancellation acknowledgement.
// B would succeed while A waits. When B waits, it already won admission.
export async function t6_cancel_admission(t) {
  const credit = '1.000000000000';
  const saved = [];
  for (const [request, n, response] of [
    ['before-b', 1, { reject: true }],
    ['unknown-a', 1, { status: 503 }],
    ['after-b', 2, { reject: true }],
    ['unknown-b', 2, { status: 503 }],
  ]) {
    const acct = t.acct(request);
    await fund(t, acct, 'wallet', credit);
    const start = t.provider.log.length;
    const id = `${acct}/${request}#${n}`;
    const arrived = Promise.withResolvers();
    const resume = Promise.withResolvers();
    t.provider.beforeResponse.set(id, () => {
      arrived.resolve();
      return resume.promise;
    });
    const scenario = n === 1 ? { 'syn-a': response } : { 'syn-a': { reject: true }, 'syn-b': response };
    const running = chat(t.base(), acct, body(request), { scenario });
    try {
      await Promise.race([arrived.promise, running]);
      const ack = await call(t.base(), '/v1/cancel', acct, { request });
      const attempts = ack.json?.attempts;
      t.check(`${request} acknowledged during attempt ${n} before the supplier replied`,
        ack.status === 200 && ack.json.state === 'active' && ack.json.balance.held === HOLD
        && attempts?.length === n && attempts.at(-1).outcome === 'dispatched'
        && t.provider.since(start).filter((e) => e.attempt === id).map((e) => e.ev).join() === 'start');
    } finally {
      t.provider.beforeResponse.delete(id);
      resume.resolve();
    }
    const reply = await running;
    const pending = !!response.status;
    const read = async () => (await call(t.base(), `/v1/requests/${request}`, acct, null, 'GET')).json;
    const first = await read();
    const { entries } = await state(t, acct);
    const kinds = entries.map((e) => e.kind);
    const held = pending ? HOLD : ZERO;
    const expected = ['syn-a', 'syn-b'].slice(0, n).map((route, i) =>
      `${route}:${pending && i + 1 === n ? 'uncertain' : 'refused'}`);
    const attempts = first.attempts.map((a) => `${a.route}:${a.outcome}`);
    const events = t.provider.since(start).filter((e) => e.attempt === id).map((e) => e.ev);
    if (request === 'before-b') {
      // The old admission gate considered only active state, epoch and expiry.
      // Read the persisted lease after release so the check cannot delay the race.
      const refusal = t.provider.since(start).find(e => e.attempt === id && e.ev === 'reject');
      const [row] = t.rt.persisted(`SELECT cancel_requested, lease_epoch, lease_expires_ms
        FROM request r, account a WHERE a.account = ? AND r.request = ?`, acct, request);
      t.check('cancellation blocked B while the original lease was still valid at refusal',
        row?.cancel_requested === 1n && row.lease_epoch === 1n && row.lease_expires_ms >= refusal?.t);
    }
    t.check(`${request} admits no further attempts`, isDeepStrictEqual(attempts, expected)
      && events.join() === (pending ? 'start,status' : 'start,reject'), [attempts, events]);
    t.check(`${request} releases once only on proof of non-start`, pending
      ? reply.status === 502 && reply.body?.type === 'pending' && first.state === 'pending'
        && first.disputed === HOLD && kinds.join() === 'credit,hold,pending'
      : reply.status === 409 && reply.body?.type === 'cancelled' && first.state === 'released'
        && reply.body.receipt?.reason === 'not_dispatched' && kinds.join() === 'credit,hold,release'
        && isDeepStrictEqual(reply.body.receipt, first.receipts.at(-1)), [reply.status, kinds]);
    t.check(`${request} conserves the wallet with no debit`, first.debited === ZERO
      && first.balance.held === held && first.balance.wallet === minus(credit, held)
      && first.balance.spendable === first.balance.wallet, first.balance);
    saved.push({ acct, request, first, entries, read, start, n });
  }

  await t.rt.restart();
  for (const { acct, request, first, entries, read, start, n } of saved) {
    const again = await call(t.base(), '/v1/cancel', acct, { request });
    const rec = await call(t.base(), '/system/reconcile', acct, {});
    const retry = await chat(t.base(), acct, body(request));
    const starts = t.provider.since(start).filter((e) => e.ev === 'start' && e.attempt.startsWith(`${acct}/`));
    t.check(`${request} survives restart, repeat cancel, reconciliation and retry unchanged`,
      again.status === 200 && isDeepStrictEqual(again.json, first) && rec.status === 200
      && (first.state === 'released' ? rec.json.length === 0 : rec.json[0]?.result?.applied === false)
      && retry.status === 200 && retry.body?.type === 'known' && isDeepStrictEqual(retry.body.receipts, first.receipts)
      && isDeepStrictEqual(await read(), first) && isDeepStrictEqual((await state(t, acct)).entries, entries));
    t.check(`${request} supplier received only the admitted attempts once each`,
      starts.length === n && starts.every((e, i) => e.route === ['syn-a', 'syn-b'][i]
        && e.attempt === `${acct}/${request}#${i + 1}`), starts.map((e) => e.route));
    console.log('cancel', t.route, request, JSON.stringify({
      starts: starts.map((e) => e.route), ledger: entries.map((e) => e.kind),
      wallet: first.balance.wallet, held: first.balance.held, debited: first.debited,
    }));
  }
}

const CREDIT = '1.000000000000';
/// How a request looks after its client left. `sent` names the suppliers that were asked.
const RETURNED = { state: 'released', cause: null, ledger: 'credit,hold,release', debited: ZERO, held: ZERO, wallet: CREDIT };
const PENDING = { state: 'pending', ledger: 'credit,hold,pending', outcomes: 'uncertain', sent: 'syn-a', debited: ZERO, held: HOLD, wallet: minus(CREDIT, HOLD) };

/// One request whose client leaves once `moment` is over: `cancel` asks to cancel, `gone` resets the connection, `both`
/// does one after the other, and `stay` does nothing. Reconciliation then runs twice.
async function leaver(t, how, name, scenario, moment = () => sleep(700)) {
  const request = `${how}-${name}`;
  const acct = t.acct(request.replace('!', '-'));
  const from = t.provider.log.length;
  await fund(t, acct, 'wallet', CREDIT);
  const leave = Promise.withResolvers();
  const running = chat(t.base(), acct, body(request), { scenario, reset: leave.promise });
  await moment(request);
  const ack = ['cancel', 'both'].includes(how) ? (await call(t.base(), '/v1/cancel', acct, { request })).json?.state : null;
  if (['gone', 'both'].includes(how)) leave.resolve();
  const reply = await running;
  const read = async () => {
    const s = (await call(t.base(), `/v1/requests/${request}`, acct, null, 'GET')).json;
    const { entries } = await state(t, acct);
    return {
      state: s.state, cause: s.cause, ledger: entries.map((e) => e.kind).join(), outcomes: s.attempts.map((a) => a.outcome).join(),
      sent: log().filter((e) => e.ev === 'start').map((e) => e.route).join(), debited: s.debited, held: s.balance.held, wallet: s.balance.wallet,
    };
  };
  const log = () => t.provider.since(from).filter((e) => e.attempt?.startsWith(`${acct}/`));
  const seen = await until(async () => {
    const s = await read();
    return s.state === 'active' ? null : s;
  }, 12_000) ?? await read();
  const reconciled = async () => {
    for (let i = 0; i < 2; i++) await call(t.base(), '/system/reconcile', acct, {});
    return read();
  };
  console.log('leave', t.route, request, JSON.stringify(seen));
  return { ack, reply, log: log(), seen, ends: leaseEnd(t, acct, request), after: await reconciled() };
}

/// The client leaves while a supplier still owes its answer. The answer comes within the first 3 s lease or after it. Only
/// the direct path passes a broken connection on: the proxy of `wrangler dev` hides it.
export async function t6_leave_in_wait(t) {
  const { vars } = t.rt;
  t.rt.vars = { ...vars, FIRST_BYTE_TIMEOUT_MS: '10000' };
  await t.rt.restart();
  const same = (what, seen, expected) => t.check(what, isDeepStrictEqual(seen, expected), seen);
  const settled = { ...PENDING, state: 'settled', ledger: 'credit,hold,pending,settle', outcomes: 'completed', debited: CHARGE, held: ZERO, wallet: minus(CREDIT, CHARGE) };
  const silent = { '*': { hang_ms: 11_000, on_close: 'finish', usage: USAGE } };
  const waits = [['within the first lease', 1500], ['after it', 4500]];
  try {
    await Promise.all([
      ...waits.map(([when, hang_ms]) => leaver(t, 'cancel', `short-${hang_ms}`, std({ hang_ms, chunks: 2 })).then((x) => {
        t.check(`a cancel is acknowledged before a short answer ${when}`, x.ack === 'active', x.ack);
        same(`it is not debited, and its hold waits for reconciliation, for an answer ${when}`, x.seen, { ...PENDING, cause: 'cancelled' });
        t.check(`the client hears that it was cancelled, for an answer ${when}`, last(x.reply, 'pending')?.cause === 'cancelled' && !last(x.reply, 'receipt'), x.reply.lines.at(-1));
        same(`the supplier's own record then settles it once, for an answer ${when}`, x.after, { ...settled, cause: 'cancelled' });
      })),
      leaver(t, 'cancel', 'silent', silent)
        .then((x) => {
          same('a supplier that stays silent after a cancel is still what is uncertain', x.seen, { ...PENDING, cause: 'upstream_uncertain' });
          t.check('and the client hears so', x.reply.status === 502 && x.reply.body?.status?.cause === 'upstream_uncertain', [x.reply.status, x.reply.body?.status?.cause]);
        }),
      ...t.route === 'direct' ? [
        ...waits.flatMap(([when, hang_ms]) => [
          leaver(t, 'gone', `refused-${hang_ms}`, { ...std(), 'syn-a': { reject: true, hang_ms } })
            .then((x) => same(`nobody else is asked for a client that left, and its hold returns, for a refusal ${when}`, x.seen, { ...RETURNED, outcomes: 'refused', sent: 'syn-a' })),
          ...[['gone', 'client_gone'], ['both', 'cancelled']].map(([how, cause]) => leaver(t, how, `answer-${hang_ms}`, std({ hang_ms, chunks: 40, pause_ms: 100 })).then((x) => {
            same(`an answer ${when} for a client that left (${how}) stays pending as ${cause} without a debit`, x.seen, { ...PENDING, cause });
            const close = x.log.find((e) => e.ev === 'close');
            t.check(`that supplier is stopped, for an answer ${when} (${how})`, close?.after < 5, close);
          })),
        ]),
        leaver(t, 'gone', 'second', { 'syn-a': { reject: true }, 'syn-b': { reject: true, hang_ms: 1500 } })
          .then((x) => same('a client that left during the second refusal gets its hold back', x.seen, { ...RETURNED, outcomes: 'refused,refused', sent: 'syn-a,syn-b' })),
        leaver(t, 'gone', 'silent', silent)
          .then((x) => same('a silent supplier keeps the hold of a client that left', x.seen, { ...PENDING, cause: 'upstream_uncertain' })),
        leaver(t, 'both', 'stream', std({ chunks: 40, pause_ms: 100 }))
          .then((x) => same('a client that cancels a stream and then leaves is stored as cancelled', x.seen, { ...PENDING, cause: 'cancelled' })),
      ] : [],
    ]);
  } finally {
    t.rt.vars = vars;
    await t.rt.restart();
  }
}

/// The client leaves while the account object admits an attempt: that attempt is stored, but no supplier has it yet.
/// held.js lets the Worker go on only when the runtime has reported the loss, so the Worker can know it before it sends.
export const t6_leave_in_admission = (t) => wrapped(t, 'admission', 'held.js', async (t) => {
  const admitted = (request) => until(async () => JSON.parse((await get(`${t.base()}/held`)).text).includes(request), 5_000, 10);
  const refusing = { ...std(), 'syn-a': { reject: true } };
  const [first, second, stays] = await Promise.all([
    leaver(t, 'gone', 'first!1', std(), admitted),
    leaver(t, 'gone', 'second!2', refusing, admitted),
    leaver(t, 'stay', 'second!2', refusing, admitted),
  ]);
  for (const [what, x, expected] of [
    ['a client that left during the first admission: nobody is asked', first, { ...RETURNED, outcomes: 'refused', sent: '' }],
    ['a client that left after a refusal, during the second admission: the second supplier is not asked', second, { ...RETURNED, outcomes: 'refused,refused', sent: 'syn-a' }],
  ]) {
    t.check(`${what}, and the whole hold returns`, isDeepStrictEqual(x.seen, expected), x.seen);
    t.check(`${what}, and reconciliation changes nothing`, isDeepStrictEqual(x.after, x.seen), x.after);
  }
  t.check('a client that stays through the same admission gets the second answer', stays.seen.state === 'settled' && stays.seen.sent === 'syn-a,syn-b'
    && last(stays.reply, 'receipt')?.receipt.charged.total === CHARGE, stays.seen);
});

/// The account object stops answering renewals, settle, or abandon (silent.js). A stale-lease renewal waits for one
/// lease before ending the stream; settle and abandon wait for at most two leases so a silent object never leaves the
/// client waiting without end.
export async function t6_silent_renewal(t) {
  const LEASE = 3_000;
  const DEADLINE = 2 * LEASE;
  const vars = { ...t.rt.vars, FIRST_BYTE_TIMEOUT_MS: '10000' };
  const wait = std({ hang_ms: 4_200, chunks: 200, pause_ms: 100 });
  const stream = std({ chunks: 200, pause_ms: 100 });
  const toolcall = std({ chunks: 200, pause_ms: 100, tool_call_at: 1, tool_call_delay_ms: 4_800 });
  const expired = { ...PENDING, cause: 'lease_expired' };
  const settled = { ...PENDING, state: 'settled', cause: null, ledger: 'credit,hold,settle', outcomes: 'completed', debited: CHARGE, held: ZERO, wallet: minus(CREDIT, CHARGE) };
  const reconciled = { ...PENDING, state: 'settled', ledger: 'credit,hold,pending,settle', outcomes: 'completed', debited: CHARGE, held: ZERO, wallet: minus(CREDIT, CHARGE) };
  await wrapped({ ...t, rt: { ...t.rt, vars } }, 'silent', 'silent.js', async (t) => {
    const renewed = async (request) => {
      const end = () => leaseEnd(t, t.acct(request.replace('!', '-')), request);
      const first = await until(end, 5_000, 10);
      return until(() => end() > first, 5_000, 10);
    };
    const lost = (how, name, scenario, moment) => leaver(t, how, name, scenario, moment).then((x) => {
      const what = `${how} ${name}`;
      const { lines, end_ts } = x.reply;
      const output = lines.filter((l) => ['accepted', 'chunk', 'tool_call'].includes(l.type));
      const kept = lines.filter((l) => l.type === 'keepalive');
      const close = x.log.find((e) => e.ev === 'close');
      const tc = x.log.find((e) => e.ev === 'tool_call');
      const trigger = scenario === toolcall ? tc.t : (output.at(-1)?.recv_ts ?? x.log.find((e) => e.ev === 'chunk').t);
      const waited = end_ts - trigger;
      const keptAfter = scenario === toolcall ? kept.filter((l) => l.recv_ts >= tc.t) : kept;
      t.check(`${what}: the stream ends within a lease of the output that found it stale`, waited < LEASE + 1_000, waited);
      t.check(`${what}: its last line is lease_lost, after few keepalives`, lines.at(-1)?.type === 'stopped' && lines.at(-1).reason === 'lease_lost'
        && lines.filter((l) => l.type === 'stopped').length === 1 && keptAfter.length <= 4, [keptAfter.length, lines.at(-1)]);
      t.check(`${what}: there is output only while the stored lease holds`, (scenario !== wait) === output.length > 0
        && lines.filter((l) => l.type === 'tool_call').length === 0 && output.every((l) => l.g_ts <= x.ends), [output.length, output.at(-1)?.g_ts - x.ends]);
      t.check(`${what}: the supplier is stopped with the stream`, close && Math.abs(close.t - end_ts) < 1_000, close && close.t - end_ts);
      t.check(`${what}: the hold stays without a debit`, isDeepStrictEqual(x.seen, expired), x.seen);
      t.check(`${what}: reconciliation changes nothing`, isDeepStrictEqual(x.after, x.seen), x.after);
    });
    const settles = (name, scenario) => leaver(t, 'stay', name, scenario, () => {}).then((x) => {
      t.check(`${name}: settles once with all its output`, x.seen.state === 'settled' && x.seen.debited === CHARGE && x.seen.ledger === 'credit,hold,settle'
        && x.reply.chunks === scenario['*'].chunks && x.reply.lines.at(-1)?.type === 'receipt', [x.seen, x.reply.lines.at(-1)]);
    });
    const bounded = (name, scenario, limit, maxKeepalives, checkReply, seen, after) => leaver(t, 'stay', name, scenario, () => {}).then((x) => {
      const { lines, end_ts } = x.reply;
      const trigger = x.log.find((e) => e.ev === 'finish' || e.ev === 'status').t;
      const waited = end_ts - trigger;
      const kept = lines.filter((l) => l.type === 'keepalive');
      t.check(`${name}: ends within the account-call deadline`, waited < limit + 1_500 && kept.length <= maxKeepalives, [waited, kept.length]);
      t.check(`${name}: sends the bounded fallback reply`, checkReply(x.reply), [x.reply.status, x.reply.lines.at(-1) ?? x.reply.body]);
      t.check(`${name}: leaves the expected stored state`, isDeepStrictEqual(x.seen, seen), x.seen);
      t.check(`${name}: reconciles to the expected state`, isDeepStrictEqual(x.after, after), x.after);
    });
    await Promise.all([
      lost('stay', 'wait!lost-1', wait),
      lost('stay', 'wait!mute-1', wait),
      lost('stay', 'stream!lost-2', stream),
      lost('stay', 'stream!mute-2', stream),
      lost('stay', 'tc!lost-2', toolcall),
      lost('stay', 'tc!mute-2', toolcall),
      lost('cancel', 'wait!lost-1', wait),
      lost('cancel', 'stream!lost-2', stream, renewed),
      bounded('st!settle-lost-1', std({ chunks: 2 }), DEADLINE, 7,
        (r) => r.status === 200 && r.lines.at(-1)?.type === 'pending' && r.lines.at(-1).cause === 'stream_broken',
        { ...PENDING, cause: 'stream_broken' }, { ...reconciled, cause: 'stream_broken' }),
      bounded('st!settle-mute-1', std({ chunks: 2 }), DEADLINE, 7,
        (r) => r.status === 200 && r.lines.at(-1)?.type === 'pending' && r.lines.at(-1).status?.state === 'settled',
        settled, settled),
      bounded('dup!settle-lost-2', std({ chunks: 2, usage_twice: 'same' }), DEADLINE, 7,
        (r) => r.status === 200 && last(r, 'receipt')?.receipt.charged.total === CHARGE
          && r.lines.at(-1)?.type === 'duplicate_usage' && r.lines.at(-1).result === 'rejected' && r.lines.at(-1).status === 504,
        settled, settled),
      bounded('ab!abandon-lost-1', std({ chunks: 2, no_usage: true }), DEADLINE, 7,
        (r) => r.status === 200 && r.lines.at(-1)?.type === 'pending' && r.lines.at(-1).cause === 'missing_usage' && r.lines.at(-1).status === null,
        expired, { ...reconciled, cause: 'lease_expired' }),
      bounded('ab!abandon-mute-1', std({ chunks: 2, no_usage: true }), DEADLINE, 7,
        (r) => r.status === 200 && r.lines.at(-1)?.type === 'pending' && r.lines.at(-1).cause === 'missing_usage' && r.lines.at(-1).status === null,
        { ...PENDING, cause: 'missing_usage' }, { ...reconciled, cause: 'missing_usage' }),
      bounded('unc!abandon-lost-1', { '*': { status: 500 } }, DEADLINE, 0,
        (r) => r.status === 502 && r.body?.type === 'pending' && r.body?.status === null,
        expired, expired),
      bounded('unc!abandon-mute-1', { '*': { status: 500 } }, DEADLINE, 0,
        (r) => r.status === 502 && r.body?.type === 'pending' && r.body?.status === null,
        { ...PENDING, cause: 'upstream_uncertain' }, { ...PENDING, cause: 'upstream_uncertain' }),
      bounded('all!both-lost-1', std({ chunks: 2 }), 2 * DEADLINE, 13,
        (r) => r.status === 200 && r.lines.at(-1)?.type === 'pending' && r.lines.at(-1).cause === 'stream_broken' && r.lines.at(-1).status === null,
        expired, { ...reconciled, cause: 'lease_expired' }),
      settles('wait!slow-1', std({ hang_ms: 4_200, chunks: 4 })),
      settles('st!settle-slow-1', std({ chunks: 2 })),
      settles('wait', std({ hang_ms: 4_200, chunks: 4 })),
      settles('stream', std({ chunks: 60, pause_ms: 100 })),
      bounded('ab!abandon-slow-1', std({ chunks: 2, no_usage: true }), DEADLINE, 3,
        (r) => r.status === 200 && r.lines.at(-1)?.type === 'pending' && r.lines.at(-1).status?.cause === 'missing_usage',
        { ...PENDING, cause: 'missing_usage' }, { ...reconciled, cause: 'missing_usage' }),
      bounded('unc!abandon-slow-1', { '*': { status: 500 } }, DEADLINE, 0,
        (r) => r.status === 502 && r.body?.type === 'pending' && r.body?.status?.cause === 'upstream_uncertain',
        { ...PENDING, cause: 'upstream_uncertain' }, { ...PENDING, cause: 'upstream_uncertain' }),
      leaver(t, 'cancel', 'stream', stream, renewed).then((x) => {
        t.check('a cancel with healthy renewals ends the stream as cancelled without a debit', last(x.reply, 'pending')?.cause === 'cancelled'
          && isDeepStrictEqual(x.seen, { ...PENDING, cause: 'cancelled' }), [x.reply.lines.at(-1), x.seen]);
      }),
      ...t.route === 'direct' ? [leaver(t, 'gone', 'stream!lost-2', stream, (request) => renewed(request).then(() => sleep(3_500))).then((x) => {
        const close = x.log.find((e) => e.ev === 'close');
        t.check('a client that leaves during the silence stops the supplier at once', close && close.t - x.reply.dropped_ts < 1_000, close && close.t - x.reply.dropped_ts);
        t.check('and its hold stays without a debit', isDeepStrictEqual(x.seen, expired), x.seen);
      })] : [],
    ]);
  });
}

export async function t6_late_settle(t) {
  const maxLiveAttempts = 3;
  const settled = { ...PENDING, state: 'settled', ledger: 'credit,hold,pending,settle', outcomes: 'completed', debited: CHARGE, held: ZERO, wallet: minus(CREDIT, CHARGE) };
  await wrapped(t, 'late-settle', 'late-settle.js', async (t) => {
    const probe = async () => JSON.parse((await get(`${t.base()}/late-settle`)).text);
    const release = async (id) => {
      const r = await request('POST', `${t.base()}/late-settle/release`, { 'content-type': 'application/json' }, JSON.stringify({ id }));
      if (r.status !== 200) throw new Error(`release ${id}: ${r.status} ${r.text}`);
    };
    const attempt = async (name, afterReconcile, waitExpired) => {
      const req = `${name}!late-settle`;
      const acct = t.acct(name);
      const id = `${acct}/${req}`;
      const from = t.provider.log.length;
      let failed = false;
      const check = (label, ok, observed) => {
        failed ||= !ok;
        t.check(`${name}: ${label}`, ok, observed);
      };
      await fund(t, acct, 'wallet', CREDIT);
      const read = async () => {
        const s = (await call(t.base(), `/v1/requests/${req}`, acct, null, 'GET')).json;
        const st = await state(t, acct);
        return {
          status: s,
          entries: st.entries,
          settles: settleRows(st),
          view: {
            state: s.state, cause: s.cause, ledger: st.entries.map((e) => e.kind).join(),
            outcomes: s.attempts.map((a) => a.outcome).join(),
            sent: t.provider.since(from).filter((e) => e.ev === 'start' && e.attempt.startsWith(`${acct}/`)).map((e) => e.route).join(),
            debited: s.debited, held: s.balance.held, wallet: s.balance.wallet,
          },
        };
      };
      const reply = await chat(t.base(), acct, body(req), { scenario: std({ chunks: 2 }) });
      const heldNow = (await probe()).held.includes(id);
      const abandoned = await read();
      check('timed-out settle falls back to pending while settle stays held',
        reply.status === 200 && reply.chunks === 2 && reply.lines.at(-1)?.type === 'pending'
        && reply.lines.at(-1).cause === 'stream_broken' && reply.lines.at(-1).status?.state === 'pending'
        && heldNow && isDeepStrictEqual(abandoned.view, { ...PENDING, cause: 'stream_broken' }),
        [reply.status, reply.lines.at(-1), heldNow, abandoned.view]);

      const ends = leaseEnd(t, acct, req);
      if (waitExpired) await sleep(Math.max(0, ends - Date.now() + 200));
      const releaseAndRead = async () => {
        await release(id);
        return until(async () => (await probe()).results[id], 5_000, 10);
      };

      let res;
      if (!afterReconcile) {
        res = await releaseAndRead();
        check('late settle after abandon returns 409 stale_lease',
          res?.status === 409 && res.json?.error === 'stale_lease', res && [res.status, res.json]);
        const stillPending = await read();
        check('rejected late settle leaves pending state and no debit',
          isDeepStrictEqual(stillPending.view, { ...PENDING, cause: 'stream_broken' }) && stillPending.settles === 0, stillPending.view);
        const rec = await call(t.base(), '/system/reconcile', acct, {});
        const mine = rec.json?.find((x) => x.request === req);
        check('reconciliation settles once after rejected late settle',
          rec.status === 200 && mine?.result?.applied === true && mine.result.state === 'settled'
          && mine.result.receipt?.charged?.total === CHARGE, mine);
      } else {
        const rec = await call(t.base(), '/system/reconcile', acct, {});
        const mine = rec.json?.find((x) => x.request === req);
        const recReceipt = mine?.result?.receipt;
        const before = await read();
        check('reconciliation settles while late settle is still held',
          rec.status === 200 && mine?.result?.applied === true && mine.result.state === 'settled'
          && recReceipt?.charged?.total === CHARGE && before.settles === 1, mine);
        res = await releaseAndRead();
        check('late settle after reconciliation returns the existing receipt',
          res?.status === 200 && res.json?.event === eventKey('reconcile', req) && isDeepStrictEqual(res.json, recReceipt),
          res && [res.status, res.json?.event, res.json?.sequence, recReceipt?.sequence]);
        const after = await read();
        check('late settle after reconciliation writes nothing',
          isDeepStrictEqual(after.entries, before.entries) && after.settles === 1, [before.entries.length, after.entries.length]);
      }

      const final = await read();
      check('ends settled with one debit and no hold',
        isDeepStrictEqual(final.view, { ...settled, cause: 'stream_broken' }) && final.settles === 1, final.view);
      const recAgain = await call(t.base(), '/system/reconcile', acct, {});
      const retry = await chat(t.base(), acct, body(req), { scenario: std({ chunks: 2 }) });
      const afterRetry = await read();
      const starts = t.provider.since(from).filter((e) => e.ev === 'start' && e.attempt.startsWith(`${acct}/`));
      check('repeat reconciliation and retry change nothing',
        recAgain.status === 200 && recAgain.json.length === 0
        && retry.status === 200 && retry.body?.type === 'known' && retry.body.state === 'settled'
        && isDeepStrictEqual(retry.body.receipts, final.status.receipts)
        && isDeepStrictEqual(afterRetry.entries, final.entries)
        && starts.length === 1 && starts[0].attempt === `${acct}/${req}#1`,
        [recAgain.json, retry.status, retry.body?.state, starts.length]);

      const matchingLease = res?.before_state === (afterReconcile ? 'settled' : 'pending')
        && res.before_lease_expires_ms === ends;
      const timing = res && {
        before_state: res.before_state, before_lease_expires_ms: res.before_lease_expires_ms,
        ran_at: res.ran_at, finished_at: res.finished_at, ends,
      };
      // Only a missed live window can be retried. Complete the other checks first.
      if (!failed && !waitExpired && matchingLease && Number.isSafeInteger(ends)
        && Number.isSafeInteger(res.ran_at) && Number.isSafeInteger(res.finished_at)
        && res.ran_at <= res.finished_at && res.finished_at >= ends) {
        t.note({ attempt: name, id, ...timing });
        return timing;
      }
      check(`stored lease ${waitExpired ? 'had expired' : 'still had time left'} when late settle ran${afterReconcile ? ' after reconciliation' : ''}`,
        matchingLease && (waitExpired ? res.ran_at > ends : res.finished_at < ends), timing);
    };
    const run = async (name, afterReconcile, waitExpired) => {
      const limit = waitExpired ? 1 : maxLiveAttempts;
      const missed = [];
      for (let n = 1; n <= limit; n++) {
        const timing = await attempt(n === 1 ? name : `${name}-${n}`, afterReconcile, waitExpired);
        if (!timing) return;
        missed.push(timing);
      }
      t.check(`${name}: late settle did not finish before the stored lease expired in any of ${limit} attempts`, false, missed);
    };
    await Promise.all([
      run('abandon-live', false, false),
      run('abandon-expired', false, true),
      run('reconcile-live', true, false),
      run('reconcile-expired', true, true),
    ]);
  });
}
