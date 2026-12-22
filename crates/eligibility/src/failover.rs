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

/// All of an amount, counted in parts of 2^-64.
const WHOLE: u128 = 1 << 64;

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
    /// The part of the reserve that this room can hold, by its scarcest limit.
    kept: Vec<Vec<u128>>,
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
        let mut plan = Plan {
            resources,
            pools,
            places: places.collect(),
            customers,
            reserve: *reserve,
            room: vec![pools.iter().map(|p| p.capacity).collect(); losses.len()],
            kept: vec![vec![0; pools.len()]; losses.len()],
            losses,
            chosen: Vec::new(),
        };
        for loss in 0..plan.losses.len() {
            for pool in 0..pools.len() {
                plan.kept[loss][pool] = plan.keeps(loss, pool);
            }
        }
        plan
    }

    fn keeps(&self, loss: usize, pool: usize) -> u128 {
        if self.pools[pool].upstream == self.losses[loss] {
            return 0;
        }
        let reserved = self.resources.iter().filter(|&&r| self.reserve[r] > 0);
        let parts = reserved.map(|&r| part(self.room[loss][pool][r], self.reserve[r]));
        parts.min().unwrap_or(0)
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
            let mut least = WHOLE;
            for (loss, pool) in self.takes(step, place) {
                for &r in self.resources {
                    let left = self.room[loss][pool][r].checked_sub(customer[r])?;
                    least = least.min(part(left, self.pools[pool].capacity[r]));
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
            self.kept[loss][pool] = self.keeps(loss, pool);
        }
    }

    fn give_back(&mut self, step: usize, place: Place) {
        let customer = self.customers[step / self.places.len()];
        for (loss, pool) in self.takes(step, place) {
            for &r in self.resources {
                self.room[loss][pool][r] += customer[r];
            }
            self.kept[loss][pool] = self.keeps(loss, pool);
        }
    }

    /// A service whose pools can no longer hold the whole reserve together after some loss.
    fn lacks_reserve(&self) -> Option<usize> {
        // Each part is rounded down, so a whole reserve may lack one part for each pool. One part
        // is less than one unit of any resource.
        let rounding = self.pools.len() as u128;
        (0..self.places.len()).find(|&service| {
            let missing = |kept: &Vec<u128>| self.missing(kept, service, None);
            self.kept.iter().any(|kept| missing(kept) > rounding)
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
            taken.map(|&r| part(room[r], required[r].max(1))).min()
        };
        let mut kept = self.kept.clone();
        let mut burst = Quantities([u64::MAX; 8]);
        for places in &self.places {
            let rooms = places.iter().map(|&p| (p, self.beside(p, &kept)));
            let Some((place, room)) = rooms.max_by_key(|(_, room)| scarcest(room)) else {
                return Quantities::ZERO;
            };
            for (loss, kept) in kept.iter_mut().enumerate() {
                let pool = self.pool_after(loss, place);
                kept[pool] = self.must_keep(kept, pool);
            }
            burst = burst.least(&room);
        }
        if scarcest(&burst) == Some(0) {
            burst = Quantities::ZERO;
        }
        burst
    }

    /// The part of the reserve that no pool serving `service` keeps, other than `except`.
    fn missing(&self, kept: &[u128], service: usize, except: Option<usize>) -> u128 {
        let others = (0..self.pools.len()).filter(|&p| Some(p) != except);
        others
            .filter(|&p| self.pools[p].serves[service])
            .fold(WHOLE, |missing, p| missing.saturating_sub(kept[p]))
    }

    fn must_keep(&self, kept: &[u128], pool: usize) -> u128 {
        (0..self.places.len())
            .filter(|&service| self.pools[pool].serves[service])
            .map(|service| self.missing(kept, service, Some(pool)))
            .max()
            .unwrap_or(0)
    }

    /// The room in `place` after any loss, beside the customers and the reserve it must keep.
    fn beside(&self, place: Place, kept: &[Vec<u128>]) -> Quantities {
        let after = (0..self.losses.len()).map(|loss| {
            let pool = self.pool_after(loss, place);
            let must_keep = self.must_keep(&kept[loss], pool);
            let mut room = Quantities::ZERO;
            for &r in self.resources {
                let kept = (must_keep * u128::from(self.reserve[r])).div_ceil(WHOLE);
                room[r] = u128::from(self.room[loss][pool][r]).saturating_sub(kept) as u64;
            }
            room
        });
        after.reduce(|a, b| a.least(&b)).unwrap_or(Quantities::ZERO)
    }
}

/// `amount` out of `of`, in parts of `WHOLE`, rounded down.
fn part(amount: u64, of: u64) -> u128 {
    u128::from(amount) * WHOLE / u128::from(of)
}
