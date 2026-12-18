// T5 owner controls on the Worker with M4's policy (aef129d src/access/policy.rs): an
// owner sets each member's concurrent job limit, and a job keeps its slot until its end is
// confirmed. An unknown stop, a lost lease included, keeps the slot and the full exposure
// against the member and account caps until the supplier's record settles it. A confirmed
// end (the supplier's stop record, or a stream that finished without usage) frees the
// slot and leaves the money pending.
import { CHARGE, HOLD, MODEL, USAGE, ZERO, eventKey, last, state, until } from './cases.mjs';
import { ledgerCount } from './burst.mjs';
import { crew, issue } from './members.mjs';
import { call, chat, sleep, system } from './runtime.mjs';

const ok = async (p, what) => {
  const r = await p;
  if (r.status !== 200) throw new Error(`${what}: ${r.status} ${r.text}`);
  return r.json;
};
const jobs = (t, c, by, user, n) => system(t.base(), 'members/jobs', c.acct, { by, user, jobs: n });
const report = async (t, c) => {
  const r = await ok(system(t.base(), 'spend', c.acct, { by: 'olivia' }), 'spend');
  return Object.fromEntries(r.members.map((m) => [m.user, { jobs: m.jobs, running: m.running, may_burst: m.may_burst, spent: m.spent }]));
};
const status = async (t, acct, req) => (await call(t.base(), `/v1/requests/${req}`, acct, null, 'GET')).json;
/// Each call gets its own minute on the controlled clock, so the rate window never decides.
let tick = 130_000_000;
const go = (t, c, who, request, scenario, opts = {}) =>
  chat(t.base(), c.acct, { request, model: MODEL, input_tokens: 4000, max_output_tokens: 2000 }, { token: opts.token ?? c.keys[who], scenario, clock: (tick += 61_000), ...opts });
const STD = { '*': { usage: USAGE, chunks: 1 } };
const LONG = { '*': { usage: USAGE, chunks: 6, pause_ms: 300 } };
const refusedFor = (r, reason) => r.status === 429 && r.body?.outcome === 'refused' && r.body?.reason === reason && r.body?.refusal?.refusal === reason;
const jobsRefusal = (r, limit, running) => refusedFor(r, 'jobs') && r.body.refusal.limit === limit && r.body.refusal.running === running;
const brief = (r) => ({ status: r.status, reason: r.body?.reason ?? null, refusal: r.body?.refusal ?? null, receipt: last(r, 'receipt')?.receipt?.status ?? null });
const started = (t, from, acct, reqs) => t.provider.since(from).filter((e) => e.ev === 'start' && reqs.some((q) => e.attempt.startsWith(`${acct}/${q}#`)));
const ledgerRows = (s, reqs) => reqs.reduce((n, q) => n + ['hold', 'release', 'settle', 'pending'].reduce((m, k) => m + ledgerCount(s, k, q), 0), 0);

/// Owner-only job limits, applied per member under concurrency, beside the account's own
/// stream limit. Refusals start no supplier and write nothing.
export async function t5_member_jobs(t) {
  const c = await crew(t, 'jobs', { plan: {} });
  const ops = {
    by_member: (await jobs(t, c, 'mia', 'max', 0)).status,
    ghost: (await jobs(t, c, 'olivia', 'ghost', 1)).status,
    negative: (await jobs(t, c, 'olivia', 'mia', -1)).status,
    mia: (await jobs(t, c, 'olivia', 'mia', 1)).status,
    mia_again: (await jobs(t, c, 'olivia', 'mia', 1)).status,
    max: (await jobs(t, c, 'olivia', 'max', 0)).status,
  };
  const from = t.provider.log.length;
  const a = go(t, c, 'mia', 'jobs-a', LONG);
  await sleep(500);
  const b = await go(t, c, 'mia', 'jobs-b', STD);
  const x = await go(t, c, 'max', 'jobs-x', STD);
  const during = await report(t, c);
  const o = await go(t, c, 'olivia', 'jobs-o', STD);
  const ra = await a;
  const after = await go(t, c, 'mia', 'jobs-c', STD);
  // Three at once for a member limited to one: exactly one starts.
  const race = await Promise.all(['r1', 'r2', 'r3'].map((n) => go(t, c, 'mia', `jobs-${n}`, LONG)));
  // The account's stream limit is the aggregate: two running, a third member is refused for it.
  await ok(jobs(t, c, 'olivia', 'max', null), 'clear max');
  const s1 = go(t, c, 'olivia', 'jobs-s1', LONG);
  const s2 = go(t, c, 'mia', 'jobs-s2', LONG);
  await sleep(500);
  const s3 = await go(t, c, 'max', 'jobs-s3', STD);
  await Promise.all([s1, s2]);
  const x2 = await go(t, c, 'max', 'jobs-x2', STD);
  const end = await report(t, c);
  const refused = ['jobs-b', 'jobs-x', 'jobs-s3', ...['r1', 'r2', 'r3'].filter((_, i) => race[i].status === 429).map((n) => `jobs-${n}`)];
  const s = await state(t, c.acct);
  const summary = { ops, b: brief(b), x: brief(x), o: brief(o), a: brief(ra), after: brief(after), race: race.map(brief), s3: brief(s3), x2: brief(x2), during, end };
  t.note(summary);
  t.check('only an owner sets a job limit: a member is forbidden, an unknown user is not found, a negative limit is invalid', ops.by_member === 403 && ops.ghost === 404 && ops.negative === 400 && ops.mia === 200 && ops.mia_again === 200 && ops.max === 200, ops);
  t.check('a member at its limit is refused with M4\'s jobs refusal: limit 1, running 1', jobsRefusal(b, 1, 1), brief(b));
  t.check('a limit of 0 refuses every new job', jobsRefusal(x, 0, 0), brief(x));
  t.check('another member and the owner are unaffected', o.status === 200 && last(o, 'receipt')?.receipt?.status === 'settled' && last(ra, 'receipt')?.receipt?.status === 'settled', [brief(o), brief(ra)]);
  t.check('the spend report shows each limit and running job while one runs', during.mia.jobs === 1 && during.mia.running === 1 && during.max.jobs === 0 && during.max.running === 0 && during.olivia.jobs === null, during);
  t.check('a settled job frees its slot', after.status === 200 && last(after, 'receipt')?.receipt?.status === 'settled', brief(after));
  t.check('three at once for a limit of one: exactly one starts, two are refused for jobs', race.filter((r) => r.status === 200).length === 1 && race.filter((r) => jobsRefusal(r, 1, 1)).length === 2, race.map(brief));
  t.check('the account\'s stream limit still bounds the total: a third concurrent stream is refused', refusedFor(s3, 'streams') || (s3.status === 429 && s3.body?.reason === 'streams'), brief(s3));
  t.check('clearing the limit lets max start again', x2.status === 200 && end.max.jobs === null, [brief(x2), end.max]);
  t.check('refusals start no supplier and write nothing to the ledger', started(t, from, c.acct, refused).length === 0 && ledgerRows(s, refused) === 0, refused);
  t.check('nothing runs once everything settled', Object.values(end).every((m) => m.running === 0), end);
  return summary;
}

/// An unknown stop keeps the job's slot and full exposure until proof; restart, a new key
/// and a lost lease change nothing. Only a confirmed end frees the slot, and it leaves the
/// pending money held.
export async function t5_unknown_stop_keeps_slot(t) {
  const c = await crew(t, 'stop', { plan: {} });
  const base = () => t.base();
  await ok(jobs(t, c, 'olivia', 'mia', 1), 'mia jobs');
  await ok(jobs(t, c, 'olivia', 'max', 1), 'max jobs');
  const from = t.provider.log.length;

  // 1. The supplier does not answer in time: pending, cause upstream_uncertain.
  const u1 = await go(t, c, 'mia', 'stop-u1', { 'syn-a': { hang_ms: 2500, on_close: 'finish', chunks: 2, usage: USAGE } });
  const pending = await until(async () => {
    const s = await status(t, c.acct, 'stop-u1');
    return s?.state === 'pending' ? s : null;
  });
  const u2 = await go(t, c, 'mia', 'stop-u2', STD);
  const held = await report(t, c);

  // 2. Full exposure counts against both caps until proof.
  await ok(jobs(t, c, 'olivia', 'mia', null), 'lift mia jobs');
  await ok(system(base(), 'caps/member', c.acct, { by: 'olivia', user: 'mia', cap: '0.002000000000' }), 'mia cap');
  const memberCap = await go(t, c, 'mia', 'stop-mcap', STD);
  await ok(system(base(), 'caps/account', c.acct, { by: 'olivia', cap: '0.002000000000' }), 'account cap');
  const accountCap = await go(t, c, 'olivia', 'stop-acap', STD);
  await ok(system(base(), 'caps/account', c.acct, { by: 'olivia', cap: null }), 'clear account cap');
  await ok(jobs(t, c, 'olivia', 'mia', 1), 'mia jobs again');

  // 3. Restart and a new key: still one running job.
  await t.rt.restart();
  const afterRestart = await go(t, c, 'mia', 'stop-u4', STD);
  const keyId = c.keys.mia.split('.')[2];
  await ok(system(base(), 'keys/revoke', c.acct, { by: 'olivia', key: keyId }), 'revoke mia');
  const oldKey = await go(t, c, 'mia', 'stop-u5-old', STD);
  const mia2 = await issue(t, c.acct, 'mia');
  const newKey = await go(t, c, 'mia', 'stop-u5', STD, { token: mia2 });

  // 4. Proof: the supplier's record settles it; exposure drops to the charge and the slot frees.
  await until(() => t.provider.attempts.get(`${c.acct}/stop-u1#1`)?.evidence().state === 'completed', 6000);
  const rec1 = await call(base(), '/system/reconcile', c.acct, {});
  const proven = await report(t, c);
  const u6 = await go(t, c, 'mia', 'stop-u6', STD, { token: mia2 });
  await ok(system(base(), 'caps/member', c.acct, { by: 'olivia', user: 'mia', cap: null }), 'clear mia cap');

  // 5. A lost lease is not an end: the writer dies mid-stream; the supplier stops and says so.
  await go(t, c, 'max', 'stop-l1', { '*': { usage: USAGE, chunks: 10, pause_ms: 300, stop_evidence: true } }, {
    onLine: (l, out) => l.type === 'chunk' && out.chunks === 3 && t.rt.kill(),
  }).catch(() => null);
  await sleep(300);
  await t.rt.start();
  const lost = await until(async () => {
    const s = await status(t, c.acct, 'stop-l1');
    return s?.state === 'pending' ? s : null;
  }, 10000);
  const l2 = await go(t, c, 'max', 'stop-l2', STD);
  const lostReport = await report(t, c);
  await until(() => t.provider.attempts.get(`${c.acct}/stop-l1#1`)?.evidence().state === 'stopped', 4000);
  const rec2 = await call(base(), '/system/reconcile', c.acct, {});
  const rec3 = await call(base(), '/system/reconcile', c.acct, {});
  const ended = await status(t, c.acct, 'stop-l1');
  const endedReport = await report(t, c);
  const l3 = await go(t, c, 'max', 'stop-l3', STD);

  // 6. A stream that finished without usage is a confirmed end: the slot frees at once.
  const n1 = await go(t, c, 'mia', 'stop-n1', { '*': { usage: USAGE, chunks: 2, no_usage: true } }, { token: mia2 });
  const n1s = await status(t, c.acct, 'stop-n1');
  const n2 = await go(t, c, 'mia', 'stop-n2', STD, { token: mia2 });
  const st = await state(t, c.acct);

  const summary = {
    u1: { status: u1.status, pending: pending?.cause }, u2: brief(u2), held: held.mia,
    caps: { member: brief(memberCap), account: brief(accountCap) },
    restart: brief(afterRestart), old_key: oldKey.status, new_key: brief(newKey),
    reconcile: rec1.json?.find?.((x) => x.request === 'stop-u1')?.result ?? rec1.json, proven: proven.mia, u6: brief(u6),
    lost: { cause: lost?.cause, l2: brief(l2), running: lostReport.max.running },
    stopped: { first: rec2.json?.find?.((x) => x.request === 'stop-l1')?.result ?? rec2.json, again: rec3.json?.find?.((x) => x.request === 'stop-l1')?.result ?? rec3.json, state: ended?.state, disputed: ended?.disputed, debited: ended?.debited, running: endedReport.max.running, spent: endedReport.max.spent, l3: brief(l3) },
    missing_usage: { n1: n1s?.state, cause: n1s?.cause, disputed: n1s?.disputed, debited: n1s?.debited, n2: brief(n2) },
  };
  t.note(summary);
  t.check('the uncertain call is pending with its full hold', u1.status === 502 && pending?.cause === 'upstream_uncertain' && pending.debited === ZERO && pending.balance.held === HOLD, summary.u1);
  t.check('an unknown stop keeps the slot: mia is refused for jobs, running 1', jobsRefusal(u2, 1, 1) && held.mia.running === 1, [brief(u2), held.mia]);
  t.check('full exposure counts against mia\'s cap until proof', held.mia.spent === HOLD && memberCap.status === 403 && memberCap.body?.error === 'member_cap_reached', [held.mia.spent, brief(memberCap), memberCap.body]);
  t.check('and against the account cap for everyone', accountCap.status === 403 && accountCap.body?.error === 'account_cap_reached', [brief(accountCap), accountCap.body]);
  t.check('the slot survives a restart', jobsRefusal(afterRestart, 1, 1), brief(afterRestart));
  t.check('the slot belongs to the member, not the key: the revoked key is refused and the new key still waits', oldKey.status === 401 && jobsRefusal(newKey, 1, 1), [oldKey.status, brief(newKey)]);
  t.check('the supplier\'s record settles it once and frees the slot', rec1.json?.find?.((x) => x.request === 'stop-u1')?.result?.applied === true && proven.mia.running === 0 && proven.mia.spent === CHARGE, summary.reconcile);
  t.check('with exposure down to the charge, the next job fits mia\'s cap', u6.status === 200 && last(u6, 'receipt')?.receipt?.status === 'settled', brief(u6));
  t.check('a lost lease is not an end: pending lease_expired, max still refused for jobs', lost?.cause === 'lease_expired' && jobsRefusal(l2, 1, 1) && lostReport.max.running === 1, summary.lost);
  t.check('the supplier\'s stop record frees the slot and leaves the money pending', ended?.state === 'pending' && ended.disputed === HOLD && ended.debited === ZERO && endedReport.max.running === 0 && endedReport.max.spent === HOLD, summary.stopped);
  t.check('a second reconciliation changes nothing', !(rec3.json?.find?.((x) => x.request === 'stop-l1')?.result?.applied), summary.stopped.again);
  t.check('with its slot free, max starts again', l3.status === 200 && last(l3, 'receipt')?.receipt?.status === 'settled', brief(l3));
  t.check('a stream that ended without usage frees the slot at once, its money pending', n1s?.state === 'pending' && n1s.cause === 'missing_usage' && n1s.disputed === HOLD && n1s.debited === ZERO && n2.status === 200, summary.missing_usage);
  // A reconciliation settles under its own event key.
  const settleCount = (q) => st.entries.filter((e) => e.kind === 'settle' && [eventKey('settle', q), eventKey('reconcile', q)].includes(e.event_key)).length;
  const settles = Object.fromEntries(['stop-u1', 'stop-u6', 'stop-l3', 'stop-n2', 'stop-l1', 'stop-n1'].map((q) => [q, settleCount(q)]));
  t.check('one settlement for each settled request, none for the pending ones', ['stop-u1', 'stop-u6', 'stop-l3', 'stop-n2'].every((q) => settles[q] === 1) && settles['stop-l1'] === 0 && settles['stop-n1'] === 0, settles);
  const refused = ['stop-u2', 'stop-mcap', 'stop-acap', 'stop-u4', 'stop-u5-old', 'stop-u5', 'stop-l2'];
  t.check('refused calls start no supplier and write nothing to the ledger', started(t, from, c.acct, refused).length === 0 && ledgerRows(st, refused) === 0, refused);
  return summary;
}
