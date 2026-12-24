// Decides whether the machine is why an operation came after its lease had ended. A slow Worker is late as well, so the time
// that passed proves nothing. A correct writer has a known number of calls to make and a known time to wait. This follows them
// through the answers that a request without any work got at that time. If they end within the lease, the Worker is to blame.

/// How long a writer waits before it renews its lease, for the first byte of a supplier and again in the stream.
export const RENEW_MS = 1_000;
/// So many empty requests, one after the other, take at least as long as one call of the writer.
const PER_CALL = 2;

/// When a correct writer would have finished this operation, at the latest. `beats` are the empty requests in the order in which
/// they were sent, each with `from` and `to`. `to` is null while no answer has come.
///
/// The lease started at `from`, with `reserve` or with a renewal. `attempts` is how many are stored. `supplier` is when the
/// supplier last said something, and `timers` when each attempt was sent and when it was first answered, in that order. `gone` is
/// when the runtime found that the client had left, `held` when a hold of `--late` ended, `pot` whether the request had to ask for
/// burst capacity, and `stalls` how long the supplier was told to stay silent.
export function due(beats, { op, from, renewed, attempts, supplier = 0, timers = [], gone, held, pot = false, stalls = 0 }, now = Date.now()) {
  let at = from;
  const beat = () => {
    const next = beats.find((b) => b.from >= at);
    at = Math.max(at, next ? (next.to ?? now) : now);
  };
  const calls = (n) => {
    for (let left = n * PER_CALL; left > 0; left--) beat();
  };
  // The `timers` of a correct writer. Before the first renewal, they start with the lease: each supplier takes as long to answer as
  // it did, but a slow Worker sends the attempts later than a correct one.
  let waited = timers;
  let heard = Math.max(from, gone || supplier);
  if (!renewed) {
    waited = [];
    calls(pot ? 1 : 0);
    for (let i = 0; i < attempts; i++) {
      // Each attempt is stored, sent, and stored as refused before the next one.
      calls(i ? 3 : 2);
      const [sent = at, answer = sent] = timers.slice(2 * i, 2 * i + 2);
      const early = Math.max(0, sent - at);
      waited.push(sent - early, answer - early);
      at = (i === attempts - 1 ? Math.max(answer, supplier) : answer) - early;
    }
    heard = at;
    at = from;
    const before = { attempt: 3 * attempts, 'attempt/refused': 3 * attempts - 1, release: 3 * attempts }[op] ?? 3 * attempts - 1;
    calls(before + (pot ? 1 : 0));
    at += stalls;
  }
  // When the second of a correct writer is over at the latest, and when it has surely sent its next renewal: an empty request that
  // began after `due` was answered. The list is the start of the lease and then `timers`. `waits` is only the `timers`, in pairs: when
  // an attempt was sent, and its first answer.
  const renewal = ([start, ...waits]) => {
    let next;
    const wait = (t) => {
      at = t;
      calls(1);
      const due = at + RENEW_MS;
      at = due;
      beat();
      next = { due, sent: at };
    };
    wait(start);
    for (let i = 0; i < waits.length; i += 2) {
      const [sent, answer] = [waits[i], waits[i + 1]];
      if (sent > start) {
        // Nothing is renewed between a refusal and the next attempt. A slow Worker sends that later than a correct one.
        at = Math.max(start, waits[i - 1] ?? start);
        calls(3);
        wait(Math.min(sent, at));
      }
      // An answer that comes after the renewal can't put it off any more, and neither can what follows.
      if (answer > next.sent) break;
      if (answer > start) wait(answer);
    }
    return next;
  };
  if (op === 'renew') {
    at = renewal([renewed ? at : Math.min(at, supplier), ...timers]).due;
    if (gone) at = Math.max(at, gone);
  } else if (renewed || !gone) {
    // Without a renewal, the calls since `reserve` alone can take longer than the last answer and what follows it.
    const least = renewed ? from : at;
    const next = renewal([from, ...waited]);
    // A writer that still waited by then would have renewed the lease first.
    at = heard <= next.sent ? heard : next.due;
    // The refusal is stored first.
    if (!gone && (op === 'attempt' || op === 'release')) calls(1);
    at = Math.max(at, least);
  } else at = Math.max(at, gone);
  if (held) at = Math.max(at, held);
  calls(1);
  return at;
}
