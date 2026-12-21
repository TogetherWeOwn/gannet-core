use gannet_core::money::Amount;
use gannet_core::plan::Starts;

/// Quote one new allocation against confirmed starts, in seconds. A refusal
/// carries the first instant when every rolling window has room again. `since`
/// counts the starts after a time, and `newest` gives the nth newest one.
pub(super) fn quote<E>(
    starts: Starts,
    now: i64,
    paid: bool,
    since: impl Fn(i64) -> Result<u64, E>,
    newest: impl Fn(u64) -> Result<i64, E>,
) -> Result<(Option<Amount>, Option<i64>), E> {
    let mut retry = None;
    let mut cents = 0;
    for (seconds, limit, multiplier) in [
        (60, starts.per_minute.get(), 3),
        (3_600, starts.per_hour.get(), 6),
        (86_400, starts.per_day.get(), 6),
    ] {
        if limit == 0 {
            return Ok((None, None));
        }
        let count = since(now - seconds)? + 1;
        // The plan uses SafeUint limits. Even six times the largest fits in u64.
        let cap = if paid { limit * multiplier } else { limit };
        if count > cap {
            // After a downgrade several starts may need to expire. Wait for
            // the cap-th newest one even if the oldest expires sooner.
            retry = retry.max(Some(newest(cap)?.saturating_add(seconds)));
        } else if count > limit {
            cents = cents.max(if 2 * count <= 3 * limit {
                12
            } else if count <= 2 * limit {
                15
            } else {
                20
            });
        }
    }
    if retry.is_some() {
        return Ok((None, retry));
    }
    let fee = Amount::from_pico(cents * 10_000_000_000).expect("at most 20 cents");
    Ok((Some(fee), None))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gannet_core::plan::TierId;
    use serde::Deserialize;

    fn quote(
        starts: Starts,
        history: &[i64],
        now: i64,
        paid: bool,
    ) -> (Option<Amount>, Option<i64>) {
        let mut newest = history.to_vec();
        newest.sort_unstable_by_key(|at| std::cmp::Reverse(*at));
        let since = |time| Ok(newest.iter().filter(|&&at| at > time).count() as u64);
        let nth = |n: u64| Ok::<_, std::convert::Infallible>(newest[n as usize - 1]);
        super::quote(starts, now, paid, since, nth).unwrap()
    }

    // ComputeProof inputs.jsonl and expected.jsonl, *-w* and *-expiry*.
    // Counts hold [incoming ordinal, off, on]. Expiry holds [limit, before,
    // at, after] for off and on. Results are cents or negated retry seconds.
    #[derive(Deserialize)]
    struct Vectors {
        tier: TierId,
        window: i64,
        counts: Vec<[i64; 3]>,
        expiry: [[i64; 4]; 2],
    }

    #[test]
    fn compute_proof_start_windows() {
        const NOW: i64 = 90_000;
        let vectors: Vec<Vectors> =
            serde_json::from_str(include_str!("start-vectors.json")).unwrap();
        let mut cases = 0;
        for v in vectors {
            let starts = v.tier.single_seat().starts;
            let prior = |n: i64| (1..n).map(|i| NOW - i * v.window / n).collect::<Vec<_>>();
            let mut check = |history: &[i64], paid, result: i64| {
                let expected = if result < 0 {
                    (None, Some(NOW - result))
                } else {
                    (
                        Some(Amount::from_pico(result as u64 * 10_000_000_000).unwrap()),
                        None,
                    )
                };
                assert_eq!(
                    quote(starts, history, NOW, paid),
                    expected,
                    "{:?} {}s with {} previous starts, paid={paid}",
                    v.tier,
                    v.window,
                    history.len()
                );
                cases += 1;
            };
            for [n, off, on] in v.counts {
                let history = prior(n);
                check(&history, false, off);
                check(&history, true, on);
            }
            for (paid, [n, before, at, after]) in [false, true].into_iter().zip(v.expiry) {
                for (delta, result) in [(-1, before), (0, at), (1, after)] {
                    let mut history = prior(n);
                    history.push(NOW - v.window - delta);
                    check(&history, paid, result);
                }
            }
        }
        assert_eq!(cases, 680);
    }

    #[test]
    fn highest_once_and_mixed_retry() {
        let starts = TierId::Usd20.single_seat().starts;
        let prior = [-3000, -2600, -2200, -1800, -1400, -1000, -600, -120, -10];
        let fee = Amount::parse("0.200000000000").unwrap();
        assert_eq!(quote(starts, &prior, 0, true), (Some(fee), None));

        let mut prior = vec![-40, -30, -20];
        prior.extend((0..15).map(|i| -3400 + i * 190));
        for now in [0, 20, 199] {
            assert_eq!(quote(starts, &prior, now, true), (None, Some(200)));
        }
        assert_eq!(quote(starts, &prior, 200, true), (Some(fee), None));
    }
}
