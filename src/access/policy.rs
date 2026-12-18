use serde::{Deserialize, Serialize};

use super::Role;
use crate::money::Amount;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[serde(tag = "refusal", rename_all = "snake_case")]
pub enum Refusal {
    #[error("the member already runs {running} of {limit} concurrent jobs")]
    Jobs { limit: u32, running: u32 },
    #[error("an owner has not let this member burst")]
    BurstNotPermitted,
    #[error("bursts are disabled for this account")]
    BurstDisabled,
    #[error("the wallet cannot pay the burst premium")]
    BurstNeedsWallet,
    #[error("the burst cap is reached")]
    BurstCap,
    #[error("no spare capacity for a burst")]
    BurstNoCapacity,
}

/// A new job starts only while fewer than `limit` of the member's jobs run. `None`: only plan limits apply.
pub fn job(limit: Option<u32>, running: u32) -> Result<(), Refusal> {
    match limit {
        Some(limit) if running >= limit => Err(Refusal::Jobs { limit, running }),
        _ => Ok(()),
    }
}

/// Owners always may; a member only with an owner's grant.
pub fn may_burst(role: Role, granted: bool) -> bool {
    role == Role::Owner || granted
}

/// Everything a paid burst depends on, read by the caller from its own storage.
/// Ask only for a request above the base band: a base-band request never pays a premium.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BurstAsk {
    /// `may_burst` for the authenticated member.
    pub permitted: bool,
    /// The account's paid consent and cap; `None` until an owner enables bursts.
    pub allowance: Option<Amount>,
    /// Premiums already held or charged against the allowance.
    pub used: Amount,
    /// This request's premium over the catalog price at its band.
    pub surcharge: Amount,
    /// Wallet funds available for the premium.
    pub wallet: Amount,
    /// The capacity owner has room beyond the reserve.
    pub spare: bool,
}

/// Checks in this order: permitted, allowance, wallet, cap, spare.
pub fn burst(ask: &BurstAsk) -> Result<(), Refusal> {
    if !ask.permitted {
        return Err(Refusal::BurstNotPermitted);
    }
    let allowance = ask.allowance.ok_or(Refusal::BurstDisabled)?;
    if ask.surcharge > ask.wallet {
        return Err(Refusal::BurstNeedsWallet);
    }
    let used = ask
        .used
        .checked_add(ask.surcharge)
        .map_err(|_| Refusal::BurstCap)?;
    if used > allowance {
        return Err(Refusal::BurstCap);
    }
    if !ask.spare {
        return Err(Refusal::BurstNoCapacity);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn pico(n: u64) -> Amount {
        match Amount::from_pico(n) {
            Ok(amount) => amount,
            Err(_) => panic!("in range"),
        }
    }

    fn ready() -> BurstAsk {
        BurstAsk {
            permitted: true,
            allowance: Some(pico(10_000)),
            used: pico(4_000),
            surcharge: pico(1_000),
            wallet: pico(2_000),
            spare: true,
        }
    }

    #[test]
    fn a_job_starts_only_below_the_limit() {
        assert_eq!(job(None, u32::MAX), Ok(()));
        assert_eq!(job(Some(3), 2), Ok(()));
        assert_eq!(
            job(Some(3), 3),
            Err(Refusal::Jobs {
                limit: 3,
                running: 3
            })
        );
        assert_eq!(
            job(Some(0), 0),
            Err(Refusal::Jobs {
                limit: 0,
                running: 0
            })
        );
        assert_eq!(
            job(Some(1), 4),
            Err(Refusal::Jobs {
                limit: 1,
                running: 4
            })
        );
    }

    #[test]
    fn owners_always_may_burst_and_members_only_with_a_grant() {
        assert!(may_burst(Role::Owner, false));
        assert!(may_burst(Role::Owner, true));
        assert!(may_burst(Role::Member, true));
        assert!(!may_burst(Role::Member, false));
    }

    #[test]
    fn each_burst_precondition_refuses_alone() {
        assert_eq!(burst(&ready()), Ok(()));
        let flips = [
            (
                BurstAsk {
                    permitted: false,
                    ..ready()
                },
                Refusal::BurstNotPermitted,
            ),
            (
                BurstAsk {
                    allowance: None,
                    ..ready()
                },
                Refusal::BurstDisabled,
            ),
            (
                BurstAsk {
                    wallet: pico(999),
                    ..ready()
                },
                Refusal::BurstNeedsWallet,
            ),
            (
                BurstAsk {
                    used: pico(9_001),
                    ..ready()
                },
                Refusal::BurstCap,
            ),
            (
                BurstAsk {
                    spare: false,
                    ..ready()
                },
                Refusal::BurstNoCapacity,
            ),
        ];
        for (ask, refusal) in flips {
            assert_eq!(burst(&ask), Err(refusal), "{ask:?}");
        }
    }

    #[test]
    fn burst_boundaries_are_exact() {
        let at_cap = BurstAsk {
            used: pico(9_000),
            ..ready()
        };
        assert_eq!(burst(&at_cap), Ok(()));
        let over = BurstAsk {
            surcharge: pico(1_001),
            wallet: pico(5_000),
            ..at_cap
        };
        assert_eq!(burst(&over), Err(Refusal::BurstCap));
        let whole_wallet = BurstAsk {
            wallet: pico(1_000),
            ..ready()
        };
        assert_eq!(burst(&whole_wallet), Ok(()));
        let overflow = BurstAsk {
            used: Amount::MAX,
            ..ready()
        };
        assert_eq!(burst(&overflow), Err(Refusal::BurstCap));
    }
}
