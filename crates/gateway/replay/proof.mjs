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
/// supplier last said something, `timer` when it first answered this attempt, or was asked if it has not, `gone` when the runtime found that the client had left, `held` when a hold of `--late` ended,
/// `pot` whether the request had to ask for burst capacity, and `stalls` how long the supplier was told to stay silent.
export function due(beats, { op, from, renewed, attempts, supplier = 0, timer = 0, gone, held, pot = false, stalls = 0 }, now = Date.now()) {
  let at = from;
  const calls = (n) => {
    for (let left = n * PER_CALL; left > 0; left--) {
      const next = beats.find((b) => b.from >= at);
      at = Math.max(at, next ? (next.to ?? now) : now);
    }
  };
  if (!renewed) {
    // Each attempt is stored, sent, and stored as refused before the next one.
    const before = { attempt: 3 * attempts, 'attempt/refused': 3 * attempts - 1, release: 3 * attempts }[op] ?? 3 * attempts - 1;
    calls(before + (pot ? 1 : 0));
    at += stalls;
  }
  if (op === 'renew') {
    // The writer waits from the first answer of the supplier, or from the renewal before this one. After a renewal that came
    // before that answer, the stream starts to wait again.
    at = renewed ? Math.max(at, timer) : Math.min(at, supplier);
    calls(1);
    at += RENEW_MS;
  }
  if (gone) at = Math.max(at, gone);
  else if (renewed && op !== 'renew') {
    at = Math.max(at, supplier);
    // The refusal is stored first.
    if (op === 'attempt' || op === 'release') calls(1);
  }
  if (held) at = Math.max(at, held);
  calls(1);
  return at;
}
