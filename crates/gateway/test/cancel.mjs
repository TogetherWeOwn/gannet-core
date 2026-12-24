import { isDeepStrictEqual } from 'node:util';
import { body, CHARGE, fund, HOLD, last, minus, state, std, until, USAGE, ZERO } from './cases.mjs';
import { call, chat, sleep } from './runtime.mjs';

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

/// The client cancels, or its connection breaks, while a supplier still owes its answer. The answer comes within the
/// first 3 s lease or after it. Only the direct path passes a broken connection on: the proxy of `wrangler dev` hides it.
export async function t6_leave_in_wait(t) {
  const credit = '1.000000000000';
  const { vars } = t.rt;
  t.rt.vars = { ...vars, FIRST_BYTE_TIMEOUT_MS: '10000' };
  await t.rt.restart();
  const from = t.provider.log.length;
  const run = async (how, name, scenario) => {
    const request = `${how}-${name}`;
    const acct = t.acct(request);
    await fund(t, acct, 'wallet', credit);
    const leave = Promise.withResolvers();
    const running = chat(t.base(), acct, body(request), { scenario, reset: how === 'gone' ? leave.promise : undefined });
    await sleep(700);
    const ack = how === 'cancel' ? await call(t.base(), '/v1/cancel', acct, { request }) : leave.resolve();
    const reply = await running;
    const read = async () => (await call(t.base(), `/v1/requests/${request}`, acct, null, 'GET')).json;
    const s = await until(async () => {
      const s = await read();
      return s.state === 'active' ? null : s;
    }, 12_000) ?? await read();
    const { entries } = await state(t, acct);
    const log = t.provider.since(from).filter((e) => e.attempt?.startsWith(`${acct}/`));
    const seen = {
      state: s.state, cause: s.cause, ledger: entries.map((e) => e.kind).join(), outcomes: s.attempts.map((a) => a.outcome).join(),
      sent: log.filter((e) => e.ev === 'start').map((e) => e.route).join(), debited: s.debited, held: s.balance.held, wallet: s.balance.wallet,
    };
    console.log('leave', t.route, request, JSON.stringify(seen));
    return { acct, request, ack, reply, read, log, seen };
  };
  const released = (outcomes, sent) => ({ state: 'released', cause: null, ledger: 'credit,hold,release', outcomes, sent, debited: ZERO, held: ZERO, wallet: credit });
  const pending = (cause) => ({ state: 'pending', cause, ledger: 'credit,hold,pending', outcomes: 'uncertain', sent: 'syn-a', debited: ZERO, held: HOLD, wallet: minus(credit, HOLD) });
  const same = (what, x, expected) => t.check(what, isDeepStrictEqual(x.seen, expected), x.seen);
  const waits = [['within the first lease', 1500], ['after it', 4500]];
  try {
    await Promise.all(waits.flatMap(([when, hang_ms]) => [
      run('cancel', `short-${hang_ms}`, std({ hang_ms, chunks: 2 })).then(async (x) => {
        t.check(`a cancel is acknowledged before a short answer ${when}`, x.ack.status === 200 && x.ack.json.state === 'active', x.ack.json?.state);
        same(`it is not debited, and its hold waits for reconciliation, for an answer ${when}`, x, pending('cancelled'));
        t.check(`the client hears that it was cancelled, for an answer ${when}`, last(x.reply, 'pending')?.cause === 'cancelled' && !last(x.reply, 'receipt'), x.reply.lines.at(-1));
        for (let i = 0; i < 2; i++) await call(t.base(), '/system/reconcile', x.acct, {});
        const s = await x.read();
        t.check(`the supplier's own record then settles it once, for an answer ${when}`, s.state === 'settled' && s.debited === CHARGE
          && (await state(t, x.acct)).entries.map((e) => e.kind).join() === 'credit,hold,pending,settle', [s.state, s.debited]);
      }),
      ...t.route === 'direct' ? [
        run('gone', `refused-${hang_ms}`, { ...std(), 'syn-a': { reject: true, hang_ms } })
          .then((x) => same(`nobody else is asked for a client that left, and its hold returns, for a refusal ${when}`, x, released('refused', 'syn-a'))),
        run('gone', `answer-${hang_ms}`, std({ hang_ms, chunks: 40, pause_ms: 100 })).then((x) => {
          same(`an answer ${when} for a client that left stays pending without a debit`, x, pending('client_gone'));
          const close = x.log.find((e) => e.ev === 'close');
          t.check(`that supplier is stopped, for an answer ${when}`, close?.after < 5, close);
        }),
      ] : [],
    ]).concat(t.route === 'direct' ? [
      run('gone', 'second', { 'syn-a': { reject: true }, 'syn-b': { reject: true, hang_ms: 1500 } })
        .then((x) => same('a client that left during the second refusal gets its hold back', x, released('refused,refused', 'syn-a,syn-b'))),
      run('gone', 'silent', { '*': { hang_ms: 11_000, on_close: 'finish', usage: USAGE } })
        .then((x) => same('a silent supplier keeps the hold of a client that left', x, pending('upstream_uncertain'))),
    ] : []));
  } finally {
    t.rt.vars = vars;
    await t.rt.restart();
  }
}
