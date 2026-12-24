// The rule that decides whether a machine or a slow Worker lost a lease, on the same stops and with exact times. A healthy
// writer with the same stops shows what is right. See ../REPLAY.md.
import assert from 'node:assert/strict';
import test from 'node:test';
import { due } from '../replay/proof.mjs';

const LEASE = 3_000;
/// The empty requests of a machine that answers in `ms`, with stops of `[from, to]`.
const machine = (stops = [], ms = 3) => Array.from({ length: 480 }, (_, i) => i * 25 - 2_000).map((from) => {
  const stop = stops.find(([a, b]) => from + ms > a && from < b);
  return { from, to: stop ? stop[1] + ms : from + ms };
});
/// When a writer ends an operation that it starts at `at`. A stop holds it back.
const ends = (at, stops) => stops.reduce((t, [a, b]) => (t >= a && t < b ? b + 3 : t), at);
const lost = (beats, facts) => due(beats, { from: 0, attempts: 1, renewed: false, supplier: 10, ...facts }, 20_000) >= LEASE;

// Each case has the moment from which its writer could act. A renewal has to wait a second first.
const CASES = {
  'the abandon of a client that left': [30, { op: 'abandon', renewed: true, supplier: -1_000, gone: 30 }],
  'the abandon of an unclear answer': [40, { op: 'abandon' }],
  'the abandon after a cancel': [5, { op: 'abandon', renewed: true, supplier: -1_000 }],
  'a refusal': [40, { op: 'attempt/refused' }],
  'a second refusal': [90, { op: 'attempt/refused', attempts: 2, supplier: 80 }],
  'an attempt': [5, { op: 'attempt', attempts: 0, supplier: 0 }],
  'a release': [100, { op: 'release', attempts: 2 }],
  'a settlement': [40, { op: 'settle' }],
  'a first renewal': [1_020, { op: 'renew' }],
  'a later renewal': [1_005, { op: 'renew', renewed: true, supplier: -500, timers: [-600, -500] }],
};

for (const [name, [ready, facts]] of Object.entries(CASES)) {
  test(`${name}: a stop excuses it only if a correct Worker comes too late as well`, () => {
    let [excused, blamed] = [0, 0];
    // At each moment of the lease, and for so long that it covers a part of it, or all.
    for (let from = 0; from < LEASE; from += 50) {
      for (let length = 0; length <= 4_000; length += 50) {
        const stops = length ? [[from, from + length]] : [];
        const healthy = ends(ready, stops);
        const verdict = lost(machine(stops), facts);
        // Where the stop starts within a few calls of the writer, or ends that close to the lease, either answer is right.
        if (Math.abs(from - ready) <= 250 || (facts.op === 'renew' && from <= 250) || Math.abs(from + length - LEASE) <= 250) continue;
        assert.equal(verdict, healthy > LEASE, `a stop from ${from} to ${from + length} ms, and a healthy writer ends at ${healthy} ms`);
        if (verdict) excused += 1; else blamed += 1;
      }
    }
    assert.ok(blamed > 0 && (excused > 0 || ready < 250), `${excused} excused, ${blamed} blamed`);
  });
}

// The lease was renewed while the supplier was silent. Its answer then starts the wait of the stream, up to a second later.
test('the first renewal of a stream after one before the first byte: a stop excuses it only if a correct Worker is late too', () => {
  let [excused, blamed] = [0, 0];
  for (const answer of [100, 500, 900]) for (let from = 0; from < LEASE; from += 50) for (let length = 50; length <= 4_000; length += 50) {
    const stops = [[from, from + length]];
    const heard = ends(answer, stops);
    const healthy = ends(heard + 1_000, stops);
    if ([answer, answer + 1_000].some((t) => Math.abs(from - t) <= 250) || [healthy, from + length].some((t) => Math.abs(t - LEASE) <= 250)) continue;
    const verdict = lost(machine(stops), { op: 'renew', renewed: true, supplier: heard, timers: [-100, heard] });
    assert.equal(verdict, healthy > LEASE, `an answer at ${answer} ms, a stop from ${from} to ${from + length} ms, and a healthy writer ends at ${healthy} ms`);
    if (verdict) excused += 1; else blamed += 1;
  }
  assert.ok(excused > 0 && blamed > 0, `${excused} excused, ${blamed} blamed`);
});

// The case from the review of 27ac284. The lease is renewed at 0, and then a Worker forgets it while the supplier is still silent.
// The answer comes too late to excuse that, as a correct one renews a second after the last renewal.
test('a late answer: a stop excuses the operation after it only if it also held back the renewal before it', () => {
  for (const op of ['renew', 'attempt/refused', 'attempt', 'release', 'settle', 'abandon']) for (const answer of [1_300, 2_500, 4_500]) {
    let [excused, blamed] = [0, 0];
    for (let from = 0; from < LEASE; from += 50) for (let length = 0; length <= 4_000; length += 50) {
      const stops = length ? [[from, from + length]] : [];
      const renews = ends(1_000, stops);
      if (Math.abs(from - 1_000) <= 250 || from <= 250 || Math.abs(from + length - LEASE) <= 250) continue;
      const verdict = lost(machine(stops), { op, renewed: true, supplier: answer, timers: [-100, answer] });
      // While the machine stands still, the answer can come first. The operation then waits for the end of the stop.
      if (renews < LEASE && answer > renews + 100) {
        assert.equal(verdict, false, `${op}: an answer at ${answer} ms, a stop from ${from} to ${from + length} ms`);
        blamed += 1;
      } else if (renews > LEASE) {
        assert.equal(verdict, true, `${op}: an answer at ${answer} ms, a stop from ${from} to ${from + length} ms`);
        excused += 1;
      }
    }
    assert.ok(excused > 0 && blamed > 0, `${op}: ${excused} excused, ${blamed} blamed`);
  }
});

test('a replaced attempt: its wait starts when it is sent, not with the renewal before the refusal', () => {
  // Renewed at 0, refused at 900, sent again at 920. The next renewal is due at 1,920, and a stop holds it back.
  const facts = { attempts: 2, renewed: true, supplier: 2_400, timers: [-1_500, 900, 920, 2_400] };
  for (const op of ['renew', 'settle']) {
    assert.equal(lost(machine([[1_300, LEASE + 100]]), { op, ...facts }), true, op);
    assert.equal(lost(machine([[1_300, 2_000]]), { op, ...facts }), false, op);
    assert.equal(lost(machine(), { op, ...facts }), false, op);
  }
});

test('a refusal after a renewal: the writer stores it before the next attempt or the release', () => {
  // Two calls of two empty requests each, on a machine that takes 800 ms for one.
  for (const op of ['attempt', 'release']) {
    assert.equal(lost(machine([], 800), { op, renewed: true, supplier: 100 }), true, op);
    assert.equal(lost(machine([], 250), { op, renewed: true, supplier: 100 }), false, op);
  }
  assert.equal(lost(machine([], 800), { op: 'attempt/refused', renewed: true, supplier: 100 }), false);
});

// The case from the review of 0b9f06c. The client leaves as the lease is renewed, so the writer has nothing to wait for. The
// allowance for a renewal excused a Worker that waited 3.1 s, with a stop of 1.25 s that costs a healthy one nothing.
test('a client that left: a short stop at any moment does not excuse a slow Worker', () => {
  const [, facts] = CASES['the abandon of a client that left'];
  for (const length of [1_250, 2_200, 2_600]) for (let from = 100; from < LEASE; from += 25) {
    assert.equal(lost(machine([[from, from + length]]), facts), false, `a stop of ${length} ms at ${from} ms`);
  }
});

test('a client that left: the writer can act only when the runtime has noticed it', () => {
  const [, facts] = CASES['the abandon of a client that left'];
  const beats = machine([[500, LEASE + 100]]);
  assert.equal(lost(beats, { ...facts, gone: LEASE + 103 }), true);
  assert.equal(lost(beats, { ...facts, gone: 30 }), false);
});

test('a busy machine that still answers does not excuse a slow Worker, and one that hardly answers does', () => {
  for (const ms of [120, 250, 450]) assert.equal(lost(machine([], ms), { op: 'attempt/refused' }), false, `${ms} ms`);
  for (const ms of [600, 1_500]) assert.equal(lost(machine([], ms), { op: 'attempt/refused' }), true, `${ms} ms`);
});

test('a hold, a silent supplier and an answer that has not come count for as long as they last', () => {
  assert.equal(lost(machine(), { op: 'release', held: LEASE + 1 }), true);
  assert.equal(lost(machine(), { op: 'settle', stalls: LEASE + 700 }), true);
  assert.equal(due([{ from: 0, to: null }], { op: 'attempt', from: 0, attempts: 0 }, 9_000), 9_000);
});
