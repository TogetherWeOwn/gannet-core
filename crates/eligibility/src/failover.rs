//! Proves that booked work still fits after the loss of any one upstream.
//!
//! No input limits a single call, so a customer may use a whole minute of tokens in one call. It
//! may also hold every stream open, or restart one saved computer all day. None of these can be
//! split between pools, and a router cannot know what comes next.
//!
//! So each customer gets a home pool and a backup pool behind another upstream. Both have room
//! for everything that customer may use. Whatever customers send, it fits. When an upstream is
//! lost only its own customers move, so running and saved computers elsewhere stay where they are.
//!
//! The reserve is spare capacity, not work that someone may send. Pools can share it by amount.
//! Burst headroom is offered as one more customer would be, whole in a home and in a backup.
use std::cmp::Reverse;

use crate::quantity::{Quantities, Resource};
use crate::supply::UpstreamId;

/// Steps the search may take beyond one for each customer and service. A book that needs more to
/// be proven is held.
const EXTRA_STEPS: usize = 1_000;

pub(crate) struct Pool<'a> {
    pub upstream: &'a UpstreamId,
    /// Some of every resource that the services use.
    pub capacity: Quantities,
    /// Whether it serves each service, in the caller's order.
    pub serves: Vec<bool>,
}

pub(crate) enum Failover {
    Covered {
        burst: Quantities,
    },
    /// The most customers, largest first, that found both pools beside the reserve, and the service
    /// that then had no room for the next customer or for the reserve.
    Stranded {
        service: usize,
        placed: usize,
    },
}

#[derive(Clone, Copy)]
struct Place {
    home: usize,
    backup: usize,
}

struct Plan<'a> {
    resources: &'static [Resource],
    pools: &'a [Pool<'a>],
    losses: Vec<&'a UpstreamId>,
    /// Every home and backup for each service.
    places: Vec<Vec<Place>>,
    /// Largest first, because large customers have the fewest places.
    customers: Vec<Quantities>,
    reserve: Quantities,
    /// What each pool has left after each loss, by loss and then pool.
    room: Vec<Vec<Quantities>>,
    /// One place for each service of each customer in turn, with its rank among the options.
    chosen: Vec<(usize, Place)>,
}

/// `reserve` is the part of `required` that is not booked. A customer uses every service within
/// one set of limits, and any two of `pools` that are not lost together may serve it.
pub(crate) fn assess(
    resources: &'static [Resource],
    customers: &[Quantities],
    pools: &[Pool<'_>],
    reserve: &Quantities,
    required: &Quantities,
) -> Failover {
    let mut plan = Plan::new(resources, customers, pools, reserve);
    let services = plan.places.len();
    let needs = plan.customers.len() * services;
    let (mut deepest, mut stuck) = (0, 0);
    let mut rank = 0;
    for _ in 0..needs + EXTRA_STEPS {
        let step = plan.chosen.len();
        if step == needs {
            let burst = plan.burst(required);
            return Failover::Covered { burst };
        }
        if let Some(&place) = plan.options(step).get(rank) {
            plan.take(step, place);
            plan.chosen.push((rank, place));
            match plan.lacks_reserve() {
                None => {
                    rank = 0;
                    continue;
                }
                Some(service) if step >= deepest => (deepest, stuck) = (step, service),
                Some(_) => {}
            }
        } else if rank == 0 && step >= deepest {
            (deepest, stuck) = (step, step % services);
        }
        let Some((last, place)) = plan.chosen.pop() else {
            break;
        };
        plan.give_back(plan.chosen.len(), place);
        rank = last + 1;
    }
    Failover::Stranded {
        service: stuck,
        placed: deepest / services,
    }
}

impl<'a> Plan<'a> {
    fn new(
        resources: &'static [Resource],
        customers: &[Quantities],
        pools: &'a [Pool<'a>],
        reserve: &Quantities,
    ) -> Plan<'a> {
        let mut losses: Vec<_> = pools.iter().map(|p| p.upstream).collect();
        losses.sort();
        losses.dedup();
        let services = pools.first().map_or(0, |p| p.serves.len());
        let places = (0..services).map(|service| {
            let serving = || (0..pools.len()).filter(move |&p| pools[p].serves[service]);
            serving()
                .flat_map(|home| serving().map(move |backup| Place { home, backup }))
                .filter(|p| pools[p.home].upstream != pools[p.backup].upstream)
                .collect()
        });
        let mut customers = customers.to_vec();
        customers.sort_by_key(|c| Reverse(c.0));
        Plan {
            resources,
            pools,
            places: places.collect(),
            customers,
            reserve: *reserve,
            room: vec![pools.iter().map(|p| p.capacity).collect(); losses.len()],
            losses,
            chosen: Vec::new(),
        }
    }

    fn pool_after(&self, loss: usize, place: Place) -> usize {
        if self.pools[place.home].upstream == self.losses[loss] {
            place.backup
        } else {
            place.home
        }
    }

    /// Where `place` takes new room, as loss and pool. A customer's services share one set of
    /// limits, so room that an earlier service took in a pool covers this one too.
    fn takes(&self, step: usize, place: Place) -> Vec<(usize, usize)> {
        let earlier = &self.chosen[step - step % self.places.len()..step];
        (0..self.losses.len())
            .map(|loss| (loss, self.pool_after(loss, place)))
            .filter(|&(loss, pool)| {
                earlier
                    .iter()
                    .all(|&(_, other)| self.pool_after(loss, other) != pool)
            })
            .collect()
    }

    /// The places with room for the customer, the one that leaves its fullest pool emptiest first.
    fn options(&self, step: usize) -> Vec<Place> {
        let services = self.places.len();
        let customer = &self.customers[step / services];
        let spare_after = |&place: &Place| {
            let mut least = u128::MAX;
            for (loss, pool) in self.takes(step, place) {
                for &r in self.resources {
                    let left = self.room[loss][pool][r].checked_sub(customer[r])?;
                    least = least.min(rank(left, self.pools[pool].capacity[r]));
                }
            }
            Some((least, place))
        };
        let mut fitting: Vec<_> = self.places[step % services]
            .iter()
            .filter_map(spare_after)
            .collect();
        fitting.sort_by_key(|&(least, _)| Reverse(least));
        fitting.into_iter().map(|(_, place)| place).collect()
    }

    fn take(&mut self, step: usize, place: Place) {
        let customer = self.customers[step / self.places.len()];
        for (loss, pool) in self.takes(step, place) {
            for &r in self.resources {
                self.room[loss][pool][r] -= customer[r];
            }
        }
    }

    fn give_back(&mut self, step: usize, place: Place) {
        let customer = self.customers[step / self.places.len()];
        for (loss, pool) in self.takes(step, place) {
            for &r in self.resources {
                self.room[loss][pool][r] += customer[r];
            }
        }
    }

    /// A service whose pools can no longer hold the whole reserve together after some loss.
    fn lacks_reserve(&self) -> Option<usize> {
        (0..self.places.len()).find(|&service| {
            let mut after = self.room.iter().enumerate();
            after.any(|(loss, room)| !reaches(self.held(loss, room, service, None), 1))
        })
    }

    /// The burst that fits beside every customer and the reserve.
    fn burst(&self, required: &Quantities) -> Quantities {
        // An extra call or machine start takes some of everything but saved slots.
        let scarcest = |room: &Quantities| {
            let taken = self
                .resources
                .iter()
                .filter(|&&r| r != Resource::SavedSlots);
            taken.map(|&r| rank(room[r], required[r].max(1))).min()
        };
        let mut left = self.room.clone();
        let mut burst = Quantities([u64::MAX; 8]);
        for places in &self.places {
            let after = left.iter().enumerate();
            let must_keep: Vec<_> = after
                .map(|(loss, room)| self.must_keep(loss, room))
                .collect();
            let rooms = places.iter().map(|&p| (p, self.beside(p, &must_keep)));
            let Some((place, room)) = rooms.max_by_key(|(_, room)| scarcest(room)) else {
                return Quantities::ZERO;
            };
            for (loss, left) in left.iter_mut().enumerate() {
                let pool = self.pool_after(loss, place);
                left[pool] = must_keep[loss][pool];
            }
            burst = burst.least(&room);
        }
        if scarcest(&burst) == Some(0) {
            burst = Quantities::ZERO;
        }
        burst
    }

    /// The parts of the reserve that fit in `room` after `loss`, in the pools for `service` other
    /// than `except`. A pool's scarcest limit sets its part, so the parts add up in one fraction
    /// for each limit.
    fn held(
        &self,
        loss: usize,
        room: &[Quantities],
        service: usize,
        except: Option<usize>,
    ) -> Vec<Fraction> {
        let reserved = self.resources.iter().filter(|&&r| self.reserve[r] > 0);
        let limits: Vec<Resource> = reserved.copied().collect();
        let mut held: Vec<Fraction> = limits.iter().map(|&r| (0, self.reserve[r])).collect();
        for (p, pool) in self.pools.iter().enumerate() {
            if !pool.serves[service] || pool.upstream == self.losses[loss] || Some(p) == except {
                continue;
            }
            let amount = |limit: usize| u128::from(room[p][limits[limit]]);
            let scarcest = (0..limits.len()).min_by(|&a, &b| {
                let [of_a, of_b] = [a, b].map(|limit| u128::from(held[limit].1));
                (amount(a) * of_b).cmp(&(amount(b) * of_a))
            });
            if let Some(limit) = scarcest {
                held[limit].0 += amount(limit);
            }
        }
        held
    }

    /// The least of each limit that each pool must keep for the reserve, beside what the other
    /// pools can hold in `room` after `loss`.
    fn must_keep(&self, loss: usize, room: &[Quantities]) -> Vec<Quantities> {
        let least = |pool: usize| {
            let mut keep = Quantities::ZERO;
            for service in (0..self.places.len()).filter(|&s| self.pools[pool].serves[s]) {
                let held = self.held(loss, room, service, Some(pool));
                for &r in self.resources {
                    let reserve = u128::from(self.reserve[r]);
                    let units = |&(n, of): &Fraction| (n.min(of.into()) * reserve, of);
                    let others = whole_units(held.iter().map(units).collect());
                    keep[r] = keep[r].max(reserve.saturating_sub(others) as u64);
                }
            }
            keep
        };
        (0..self.pools.len()).map(least).collect()
    }

    /// The room in `place` after any loss, beside the customers and what each pool must keep.
    fn beside(&self, place: Place, must_keep: &[Vec<Quantities>]) -> Quantities {
        let after = (0..self.losses.len()).map(|loss| {
            let pool = self.pool_after(loss, place);
            let mut room = Quantities::ZERO;
            for &r in self.resources {
                room[r] = self.room[loss][pool][r].saturating_sub(must_keep[loss][pool][r]);
            }
            room
        });
        after.reduce(|a, b| a.least(&b)).unwrap_or(Quantities::ZERO)
    }
}

/// An amount over the limit it is a part of.
type Fraction = (u128, u64);

/// Whether the sum of `fractions` is `target` or more, without any rounding.
///
/// This is long division in digits of 64 bits. A sum below `target` misses it by at least one over
/// the product of the limits, so the gap shows after one digit for each limit. The last round makes
/// it larger than what the fractions left can fill. A tie that lasts longer is exact.
fn reaches(mut fractions: Vec<Fraction>, mut target: u128) -> bool {
    let count = fractions.len() as u128;
    for _ in 0..count + 2 {
        for (amount, of) in &mut fractions {
            target = target.saturating_sub(*amount / u128::from(*of));
            *amount %= u128::from(*of);
        }
        // Each fraction left is less than one.
        if target == 0 || target >= count {
            return target == 0;
        }
        target <<= 64;
        for (amount, _) in &mut fractions {
            *amount <<= 64;
        }
    }
    true
}

/// The sum of `fractions`, rounded down.
fn whole_units(fractions: Vec<Fraction>) -> u128 {
    let whole = |&(amount, of): &Fraction| amount / u128::from(of);
    let least: u128 = fractions.iter().map(whole).sum();
    let carried = |&more: &u128| reaches(fractions.clone(), least + more);
    least + (1..fractions.len() as u128).filter(carried).count() as u128
}

/// Orders choices by how large `amount` is against `of`. It is rounded down, but it is zero only
/// for nothing.
fn rank(amount: u64, of: u64) -> u128 {
    (u128::from(amount) << 64) / u128::from(of)
}
