//! What the pools left after an upstream loss can serve together.
//!
//! A call takes its request, its tokens and its stream from one pool, and a machine takes its
//! starts and its slot from one pool. Spare requests in one pool never help spare tokens in
//! another, so each pool serves one share of all the work: the share its scarcest limit allows.
//!
//! When the shares add up to the whole, giving each pool its share of every kind of call stays
//! inside every limit of every pool, whatever mix the customers send. When they do not, equal
//! calls at the full limits have no split at all.
use crate::money::Overflow;
use crate::quantity::{Quantities, Resource};
use crate::supply::Service;

pub(crate) enum Failover {
    /// The pools serve any work within these limits. The requirement is within them.
    Serves(Quantities),
    /// The pools serve only `usable` of `required` calls or starts.
    Stranded { required: u64, usable: u64 },
}

/// `required` is `booked` with its reserve, and `totals`, the sum of `pools`, already reaches it.
/// Every pool has some of every resource that `service` uses.
pub(crate) fn assess(
    service: &Service,
    pools: &[&Quantities],
    totals: Quantities,
    booked: &Quantities,
    required: &Quantities,
) -> Result<Failover, Overflow> {
    if pools.len() < 2 {
        return Ok(Failover::Serves(totals));
    }
    let (resources, unit) = (service.resources(), service.unit());
    // Every pool has at least one of a resource nobody booked, so one of it never binds.
    let [booked, required] = [booked, required].map(|work| Quantities(work.0.map(|q| q.max(1))));

    // The least common multiple of the limits cuts every one of them without a remainder.
    let parts = resources.iter().try_fold(1, |parts, &r| {
        scale(required[r], parts, gcd(parts, required[r].into()))
    })?;
    let shares = served(pools, resources, &required, parts)?;
    let total = sum(&shares)?;
    let whole_units = |work: &Quantities| sum(&served(pools, resources, work, work[unit].into())?);

    let reserve_fits = total >= parts;
    let booked_fits = whole_units(&booked)? >= booked[unit].into();
    if !(reserve_fits && booked_fits) {
        let work = if reserve_fits { &booked } else { &required };
        return Ok(Failover::Stranded {
            required: work[unit],
            usable: u64::try_from(whole_units(work)?).map_err(|_| Overflow)?,
        });
    }

    // A share cut to 64 bits and rounded up cannot overflow below, and only lowers a limit.
    let cut = 1 << (128 - total.leading_zeros()).saturating_sub(64);
    let mut limits = totals;
    for (pool, share) in pools.iter().zip(&shares) {
        for &r in resources {
            let limit = scale(pool[r], total / cut, share.div_ceil(cut))?;
            limits[r] = limits[r].min(u64::try_from(limit).unwrap_or(u64::MAX));
        }
    }
    Ok(Failover::Serves(limits))
}

/// How many of `parts` equal parts of `work` each pool serves alone, rounded down.
fn served(
    pools: &[&Quantities],
    resources: &[Resource],
    work: &Quantities,
    parts: u128,
) -> Result<Vec<u128>, Overflow> {
    let most = |pool: &&Quantities| {
        resources.iter().try_fold(u128::MAX, |most, &r| {
            Ok(most.min(scale(pool[r], parts, work[r].into())?))
        })
    };
    pools.iter().map(most).collect()
}

fn sum(shares: &[u128]) -> Result<u128, Overflow> {
    shares
        .iter()
        .try_fold(0_u128, |sum, &share| sum.checked_add(share))
        .ok_or(Overflow)
}

/// `amount * numerator / denominator`, rounded down.
fn scale(amount: u64, numerator: u128, denominator: u128) -> Result<u128, Overflow> {
    let common = gcd(numerator, denominator);
    let product = u128::from(amount).checked_mul(numerator / common);
    Ok(product.ok_or(Overflow)? / (denominator / common))
}

fn gcd(a: u128, b: u128) -> u128 {
    if b == 0 { a } else { gcd(b, a % b) }
}
