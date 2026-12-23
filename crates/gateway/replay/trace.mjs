// What the customers and suppliers of one replay do. It depends on the seed alone, never on an answer, so two builds
// of Core get the same input. A request counts once however often it is sent.
import crypto from 'node:crypto';
import { MACHINES, MODELS } from './oracle.mjs';

const usd = (pico) => `${Math.floor(pico / 1e12)}.${String(pico % 1e12).padStart(12, '0')}`;
const START = 1_800_000_000_000;

/// One kind of customer in each hundred accounts: what it buys and how often it does what.
const PROFILES = [
  { name: 'steady', share: 32, tier: 500, monthly: 5e12, wallet: 1e12, gap: [50_000, 90_000] },
  { name: 'poor', share: 16, tier: 500, monthly: 2e9, wallet: 1e9, gap: [40_000, 90_000], topUp: 3e9, race: 0.05 },
  { name: 'burst', share: 18, tier: 20, monthly: 1e11, wallet: 2e10, gap: [0, 22_000], burst: true },
  { name: 'tight', share: 6, tier: 20, monthly: 1e9, wallet: 1e9, gap: [0, 25_000], topUp: 2e9, burst: true },
  { name: 'race', share: 10, tier: 500, monthly: 4e9, wallet: 2e9, gap: [61_000, 90_000], topUp: 6e9, race: 0.5 },
  { name: 'large', share: 6, tier: 2000, seats: 1000, monthly: 3e18, wallet: 2e18, gap: [20_000, 70_000], tokens: 2e9 },
  { name: 'meter', share: 9, tier: 500, monthly: 2e14, wallet: 1e14, topUp: 5e13 },
  { name: 'computer', share: 3, tier: 100, monthly: 1e13, wallet: 6e12, topUp: 1e12, limit: 60 },
];
/// How a supplier can end an attempt, and what its record says when Core asks later.
const ENDINGS = [
  ['ok', 600], ['reroute', 60], ['refuse', 50], ['silent', 60], ['died', 45], ['error', 40], ['dropped', 40], ['twice_same', 25],
  ['twice_different', 25], ['over', 20], ['wrong_model', 6], ['gone', 3], ['cancel', 3], ['stall', 2],
];
const RECORDS = { silent: ['completed'], died: ['completed', 'completed', 'completed', 'completed', 'completed', 'completed', 'stopped', 'partial'], error: ['completed', 'not_started'], dropped: ['not_started'],
  over: ['completed', 'completed', 'completed', 'completed', 'over'], wrong_model: ['other_model'], gone: ['completed'], cancel: ['stopped', 'completed'], stall: ['completed'] };
/// The account operations that each ending passes, so a crash in one of them always happens.
const PASSES = { ok: ['reserve', 'attempt', 'settle'], reroute: ['reserve', 'attempt', 'attempt/refused', 'settle'], refuse: ['reserve', 'attempt/refused', 'release'],
  silent: ['reserve', 'attempt', 'abandon', 'reconcile/apply'], error: ['reserve', 'abandon', 'reconcile/apply'], dropped: ['abandon', 'reconcile/apply'] };
const POINTS = ['pre', 'mid', 'post'];

function random(seed) {
  let state = crypto.createHash('sha256').update(seed).digest().readUInt32LE();
  const next = () => {
    state = (state + 0x9e3779b9) | 0;
    let z = state;
    z = Math.imul(z ^ (z >>> 16), 0x21f0aaad);
    z = Math.imul(z ^ (z >>> 15), 0x735a2d97);
    return ((z ^ (z >>> 15)) >>> 0) / 2 ** 32;
  };
  const int = (low, high) => low + Math.floor(next() * (high - low + 1));
  return { chance: (p) => next() < p, int, pick: (list) => list[int(0, list.length - 1)] };
}

function weighted(rng, list) {
  let at = rng.int(1, list.reduce((n, [, weight]) => n + weight, 0));
  return list.find(([, weight]) => (at -= weight) <= 0)[0];
}

/// Account `index` of the replay: its plan and up to `requests` distinct requests in steps.
export function account(seed, index, requests) {
  const rng = random(`${seed}/${index}`);
  let at = (index * 37) % 100; // Any few accounts in a row have most profiles among them.
  const profile = PROFILES.find((p) => (at -= p.share) < 0);
  const steps = [];
  let used = 0;
  let clock = START + rng.int(0, 1e6);
  const id = (kind) => `${kind}${(used += 1)}`;
  const { tier, seats = 1, monthly, wallet } = profile;
  const plan = { tier, seats };
  if (profile.burst) {
    plan.burst = rng.chance(0.1) ? null : usd(rng.pick([4e7, 4e8, 1e12]));
    plan.pot = rng.chance(0.3) ? [rng.int(1, 6), rng.int(2_000, 60_000)] : [1000, 1e9];
  }
  if (profile.name === 'steady' && rng.chance(0.3)) plan.cap = usd(rng.int(5e9, 8e10));
  const credit = (source, pico) => {
    const crash = rng.chance(0.1) ? `ledger/credit.${rng.pick(POINTS)}` : null;
    steps.push({ op: 'credit', event: `credit-${steps.length}`, source, amount: usd(pico), crash, copies: rng.chance(0.15) ? rng.int(2, 5) : 1, changed: rng.chance(0.1) });
  };
  credit('monthly', monthly);
  credit('wallet', wallet);

  const usage = (input, output) => {
    const cached = rng.chance(0.4) ? rng.int(0, input) : 0;
    return [input - cached, rng.int(0, output), cached];
  };
  const chat = (calm = false) => {
    const model = rng.pick(Object.keys(MODELS));
    const huge = profile.burst && rng.chance(0.06);
    const most = profile.tokens ?? (huge ? 250_000 : 2_000);
    const words = !profile.tokens && !huge && rng.chance(0.25) ? 'x'.repeat(rng.int(1, 900)) : null;
    const input = words ? 64 + 16 + words.length : rng.int(1, most);
    const output = rng.int(1, most);
    let ending = calm ? 'ok' : weighted(rng, ENDINGS);
    let crash = null;
    if (!calm && PASSES[ending] && rng.chance(0.045)) {
      const op = rng.pick(PASSES[ending]);
      crash = `${op}.${rng.pick(POINTS)}`;
      if (crash === 'attempt.post' && rng.chance(0.3)) crash += `!recover.${rng.pick(POINTS)}`;
    }
    const spent = usage(input, output);
    if (ending === 'twice_different') spent[1] = Math.min(spent[1], output - 1);
    let record = rng.pick(RECORDS[ending] ?? ['completed']);
    // Two streams would soon be full of requests that nobody can settle.
    if (tier === 20 && ['partial', 'other_model', 'over'].includes(record)) record = record === 'other_model' ? 'stopped' : 'completed';
    const copies = !calm && PASSES[ending] && rng.chance(0.08) ? rng.int(2, 5) : 1;
    return { key: id('r'), model, words, input, output, clock, ending, usage: spent, record, crash, copies };
  };

  const names = [];
  const later = () => {
    if (profile.name !== 'meter' && rng.chance(0.07)) steps.push({ op: 'retry', key: rng.pick(names), changed: rng.chance(0.25), clock });
    // A small plan's customer soon asks again, often in a dearer band than the first time.
    if (profile.burst && rng.chance(0.2)) steps.push({ op: 'retry', key: rng.pick(names.slice(-6)), changed: rng.chance(0.25), clock });
    if (rng.chance(0.06)) steps.push({ op: 'read', key: rng.pick(names), what: rng.pick(['requests', 'receipts', 'balance']) });
    if (profile.topUp && rng.chance(0.12)) credit(rng.pick(['monthly', 'wallet']), rng.int(1, profile.topUp));
  };

  const most = Math.min(requests, profile.limit ?? requests);
  let cut = false;
  while (used < most) {
    if (!cut && used >= most / 2) {
      cut = true;
      clock += 61_000;
      const phase = profile.name === 'computer' || profile.name === 'meter' ? null : [null, null, 'sent', 'streaming', 'sent', 'commit', null, null][index % 8];
      steps.push({ op: 'cut', chat: phase && { ...chat(true), ending: phase } });
      continue;
    }
    if (profile.name === 'meter') {
      const item = rng.chance(0.8) ? { kind: 'machine', size: rng.pick(Object.keys(MACHINES)) } : { kind: 'model', model: rng.pick(Object.keys(MODELS)) };
      const machine = item.kind === 'machine';
      const seconds = rng.pick([rng.int(1, 60), rng.int(1, 3_600), rng.int(1, 604_800)]);
      const bound = machine ? [seconds] : [rng.int(1, 5_000), rng.int(1, 5_000), 0];
      const key = id('m');
      names.push(key);
      const ends = weighted(rng, [['settle', 80], ['release', 12], ['over', 8]]);
      const crash = rng.chance(0.045) ? `${rng.pick(['ledger/hold', { settle: 'ledger/settle', release: 'ledger/release', over: 'ledger/hold' }[ends]])}.${rng.pick(POINTS)}` : null;
      steps.push({ op: 'meter', key, item, bound, ends, usage: machine ? [rng.int(0, seconds)] : usage(bound[0], bound[1]), crash, copies: rng.chance(0.08) ? rng.int(2, 6) : 1 });
      later();
      continue;
    }
    if (profile.name === 'computer') {
      const rush = Math.floor(used / 12) % 2 === 1; // Many starts in one minute pass every start limit.
      const seconds = rush ? rng.int(1, 6) : rng.pick([rng.int(1, 20), rng.int(1, 60), rng.int(1, 7_200), rng.int(1, 200_000)]);
      steps.push({ op: 'computer', key: id('vm'), size: rng.pick(['small', 'default']), seconds, runs: rng.int(0, Math.floor(seconds * 1.3)), idle: rush ? 0 : rng.pick([0, 5, 60, 600, 4_000, 90_000]), copies: rng.chance(0.2) ? 2 : 1 });
      if (rng.chance(0.12)) credit('monthly', rng.int(1, profile.topUp));
      continue;
    }
    // Every third stretch of a small plan is a rush that passes even the last burst band.
    clock += profile.burst && Math.floor(used / 20) % 3 === 2 ? rng.int(0, 5_000) : rng.int(...profile.gap);
    if (most - used > 1 && rng.chance(profile.race ?? 0)) {
      const mode = rng.pick(['distinct', 'distinct', 'same', 'changed']);
      const first = chat(true);
      const copies = rng.int(2, mode === 'distinct' ? Math.min(8, 1 + most - used) : 8);
      const chats = [first];
      for (let i = 1; i < copies; i++) chats.push(mode === 'distinct' ? chat(true) : { ...first, output: mode === 'changed' && i % 2 ? first.output + 1 : first.output });
      steps.push({ op: 'race', mode, chats });
      names.push(...new Set(chats.map((c) => c.key)));
    } else {
      const one = chat();
      steps.push({ op: 'chat', ...one });
      names.push(one.key);
    }
    later();
    // A plan with two streams would stop at the second unresolved request.
    if (profile.tier === 20 || rng.chance(0.1)) steps.push({ op: 'reconcile', copies: rng.chance(0.15) ? 2 : 1 });
  }
  if (!cut) steps.push({ op: 'cut', chat: null });
  steps.push({ op: 'reconcile', copies: 1 });
  return { name: `a${index}`, profile: profile.name, plan, steps, requests: used };
}

/// One account for each operation that can come after its lease ended, before and after the alarm noticed. A healthy request
/// follows, so that a wrong sequence or balance shows.
export function late() {
  const cases = [
    ['ok', 'attempt.late1'], ['refuse', 'attempt/refused.late1'], ['refuse', 'attempt.late2'], ['refuse', 'attempt/refused.late2'], ['refuse', 'release.late'],
    ['reroute', 'attempt/refused.late1'], ['reroute', 'attempt.late2'], ['error', 'abandon.late'], ['dropped', 'abandon.late'], ['ok', 'settle.late'], ['ok', 'renew.late'], ['burst', 'release.late'], ['race', 'attempt.late1'], ['copies', 'attempt.late1'],
  ];
  // Core still takes an `abandon` that comes before the alarm, so no lease is lost there. The last account has a client that just leaves.
  const taken = [['error', 'abandon.late'], ['dropped', 'abandon.late'], ['gone', 'abandon.late'], ['gone', 'abandon.later'], ['gone', null]];
  const orders = ([kind, crash]) => [crash, crash.replace('.late', '.later')].filter((crash) => crash !== 'abandon.late').map((crash) => [kind, crash]);
  return [...cases.flatMap(orders), ...taken].map(one('late'));
}

/// One account for each operation before which a slow Worker waits longer than a lease. The machine is healthy, so each must differ.
export function slow() {
  return [
    ['ok', 'attempt.slow1'], ['refuse', 'attempt/refused.slow1'], ['refuse', 'attempt.slow2'], ['refuse', 'attempt/refused.slow2'], ['refuse', 'release.slow'], ['reroute', 'attempt/refused.slow1'], ['reroute', 'attempt.slow2'],
    ['burst', 'release.slow'], ['error', 'abandon.slow'], ['dropped', 'abandon.slow'], ['cancel', 'abandon.slow'], ['gone', 'abandon.slow'], ['ok', 'renew.slow'], ['race', 'attempt.slow1'], ['copies', 'attempt.slow1'],
  ].map(one('slow'));
}

/// An account with this one request, and with a healthy request after it.
const one = (profile) => ([kind, crash], i) => {
  let clock = START;
  const chat = (key, more = {}) => ({ key, model: 'qwen3.8-27b', words: null, input: 900, output: 700, clock: (clock += 1_000), ending: 'ok', usage: [500, 300, 400], record: 'completed', crash: null, copies: 1, ...more });
  const steps = [['monthly', 1e12], ['wallet', 1e12]].map(([source, pico], n) => ({ op: 'credit', event: `credit-${n}`, source, amount: usd(pico), crash: null, copies: 1, changed: false }));
  const burst = kind === 'burst';
  if (burst) for (let n = 1; n <= 5; n++) steps.push({ op: 'chat', ...chat(`b${n}`) });
  if (kind === 'race' || kind === 'copies') {
    const first = chat('r1', { crash });
    steps.push({ op: 'race', mode: kind === 'race' ? 'distinct' : 'same', chats: [first, ...[2, 3].map((n) => (kind === 'race' ? chat(`r${n}`) : first))] });
  } else steps.push({ op: 'chat', ...chat('r1', { ending: burst ? 'ok' : kind, crash, record: kind === 'dropped' ? 'not_started' : 'completed' }) });
  steps.push({ op: 'reconcile', copies: 1 }, { op: 'chat', ...chat('after') }, { op: 'reconcile', copies: 1 });
  const plan = burst ? { tier: 20, seats: 1, burst: usd(1e12), pot: [0, 0] } : { tier: 500, seats: 1 };
  const keys = new Set(steps.flatMap((s) => s.chats ?? (s.op === 'chat' ? [s] : [])).map((c) => c.key));
  return { name: `${profile}${i}-${kind}`, profile, plan, steps, requests: keys.size };
};

export const digest = (accounts) => accounts.reduce((hash, a) => hash.update(JSON.stringify(a) + '\n'), crypto.createHash('sha256')).digest('hex');
