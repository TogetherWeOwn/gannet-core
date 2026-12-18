use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::cash::{self, CashPosition};
use crate::evidence::{self, Basis, Evidence, Gap};
use crate::launch::LaunchCheck;
use crate::money::{Overflow, Usd};
use crate::projection::Projection;
use crate::quantity::{Quantities, Resource};
use crate::reason::Reason;
use crate::record::{Authority, Claim, RecordProblem};
use crate::supply::{ModelId, PoolId, Service, Supply};
use crate::tier::{Contract, Feature, Seats, Tier};

id!(ContractId);

/// A new contract, or an increase to an existing one under the same id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sale {
    pub contract: ContractId,
    pub tier: Tier,
    pub seats: Seats,
}

/// Everything a decision may consult. Absent evidence is missing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    pub catalog: BTreeSet<ModelId>,
    pub supply: Supply,
    pub launch: BTreeMap<LaunchCheck, Evidence>,
    pub features: BTreeMap<Feature, Evidence>,
    pub cash: CashPosition,
    pub projection: Projection,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    Held {
        reasons: Vec<Reason>,
    },
    /// Every rule passes on the evidence given, but the sale is not permitted.
    Qualified {
        weakest: Basis,
        withheld: Vec<Reason>,
    },
    Authorized,
}

impl fmt::Display for Decision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (word, reasons) = match self {
            Decision::Held { reasons } => ("HELD", reasons.as_slice()),
            Decision::Qualified { withheld, .. } => ("QUALIFIED", withheld.as_slice()),
            Decision::Authorized => ("AUTHORIZED", [].as_slice()),
        };
        f.write_str(word)?;
        for reason in reasons {
            write!(f, "\n{reason}")?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SupplyStatus {
    pub pause: Vec<Reason>,
    /// One pot for every service, because services that share a pool share its capacity. Each
    /// resource holds the smallest headroom of any service that uses it, so a burst on any
    /// service spends it for all and the base and reserve stay whole.
    pub burst_headroom: Quantities,
}

/// Accepted contracts. Nothing reduces or removes one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SalesBook {
    contracts: BTreeMap<ContractId, Contract>,
    committed_credit: Usd,
}

impl SalesBook {
    /// `existing` must already be in the cash position's open credit. Credit this book commits
    /// later is added to every snapshot's open credit, so one close never funds two sales.
    pub fn new(existing: BTreeMap<ContractId, Contract>) -> SalesBook {
        SalesBook {
            contracts: existing,
            committed_credit: Usd::ZERO,
        }
    }

    pub fn contracts(&self) -> &BTreeMap<ContractId, Contract> {
        &self.contracts
    }

    pub fn demand(&self) -> Result<Quantities, Overflow> {
        demand(self.contracts.values())
    }

    /// Evaluates every gate without short circuit. Pure. Only `Authority` can authorize, and
    /// only for claims its registry's records prove.
    pub fn preview(
        &self,
        sale: &Sale,
        snapshot: &Snapshot,
        authority: Option<&Authority<'_>>,
    ) -> Decision {
        self.gate(sale, snapshot).decide(authority)
    }

    #[cfg(test)]
    pub(crate) fn claims(&self, sale: &Sale, snapshot: &Snapshot) -> Vec<Claim> {
        self.gate(sale, snapshot).claims
    }

    fn gate(&self, sale: &Sale, snapshot: &Snapshot) -> Gate {
        let contract = Contract {
            tier: sale.tier,
            seats: sale.seats,
        };
        let replaced = self.contracts.get(&sale.contract);
        let mut gate = Gate::default();
        gate.claims.push(Claim::Tier(sale.tier));
        gate.claims.push(Claim::Catalog(snapshot.catalog.clone()));

        if let Some(old) = replaced
            && !is_increase(old, &contract)
        {
            gate.reasons.push(Reason::NotAnIncrease {
                contract: sale.contract.clone(),
            });
        }
        for &check in LaunchCheck::required(sale.tier.phase()) {
            gate.evidence(snapshot.launch.get(&check), Claim::Launch(check), |gap| {
                Reason::launch_gap(check, gap)
            });
        }
        for feature in sale.tier.features() {
            gate.evidence(
                snapshot.features.get(&feature),
                Claim::Feature(feature),
                |gap| Reason::feature_gap(feature, gap),
            );
        }

        let post_sale: Vec<&Contract> = self
            .contracts
            .iter()
            .filter(|(id, _)| **id != sale.contract)
            .map(|(_, c)| c)
            .chain([&contract])
            .collect();
        gate.assess_services_at_full_demand(snapshot, demand(post_sale.iter().copied()));

        gate.hold(
            added_credit(&contract, replaced)
                .and_then(|credit| credit.checked_add(self.committed_credit).ok_or(Overflow))
                .and_then(|credit| cash::shortfall(&snapshot.cash, credit))
                .map(|gap| gap.map(|shortfall| Reason::CashShortfall { shortfall })),
        );
        gate.consulted.push(snapshot.cash.basis);
        gate.claims.push(Claim::Cash(snapshot.cash.clone()));

        for (tier, booked, projected) in snapshot.projection.uncovered(post_sale.iter().copied()) {
            gate.reasons.push(Reason::ProjectionShortOfBook {
                tier,
                booked,
                projected,
            });
        }
        gate.hold(
            snapshot
                .projection
                .margin()
                .and_then(|margin| margin.deficit())
                .map(|gap| gap.map(|deficit| Reason::StressMarginInsufficient { deficit })),
        );
        gate.consulted.push(snapshot.projection.basis);
        gate.claims
            .push(Claim::Projection(snapshot.projection.clone()));
        gate
    }

    /// Re-evaluates against the current book and records the contract only when authorized.
    pub fn commit(
        &mut self,
        sale: &Sale,
        snapshot: &Snapshot,
        authority: Option<&Authority<'_>>,
    ) -> Decision {
        let decision = self.preview(sale, snapshot, authority);
        if decision != Decision::Authorized {
            return decision;
        }
        let contract = Contract {
            tier: sale.tier,
            seats: sale.seats,
        };
        let committed = added_credit(&contract, self.contracts.get(&sale.contract))
            .and_then(|credit| credit.checked_add(self.committed_credit).ok_or(Overflow));
        match committed {
            Ok(total) => {
                self.committed_credit = total;
                self.contracts.insert(sale.contract.clone(), contract);
                decision
            }
            Err(overflow) => Decision::Held {
                reasons: vec![overflow.into()],
            },
        }
    }

    /// Assesses the existing book only. Any pause reason drops the burst headroom to zero.
    pub fn status(&self, snapshot: &Snapshot) -> SupplyStatus {
        let mut gate = Gate::default();
        let headroom = gate.assess_services_at_full_demand(snapshot, self.demand());
        gate.reasons.sort();
        gate.reasons.dedup();
        let mut burst_headroom = Quantities::ZERO;
        if gate.reasons.is_empty() {
            for resource in Resource::ALL {
                burst_headroom[resource] = headroom
                    .iter()
                    .filter(|(service, _)| service.resources().contains(&resource))
                    .map(|(_, room)| room[resource])
                    .min()
                    .unwrap_or(0);
            }
        }
        SupplyStatus {
            pause: gate.reasons,
            burst_headroom,
        }
    }
}

fn demand<'a>(contracts: impl IntoIterator<Item = &'a Contract>) -> Result<Quantities, Overflow> {
    contracts
        .into_iter()
        .try_fold(Quantities::ZERO, |sum, contract| {
            sum.checked_add(&contract.entitlement()?)
        })
}

fn is_increase(old: &Contract, new: &Contract) -> bool {
    new.tier >= old.tier && new.seats >= old.seats && new != old
}

fn added_credit(contract: &Contract, replaced: Option<&Contract>) -> Result<Usd, Overflow> {
    let credit = contract.credit()?;
    match replaced {
        None => Ok(credit),
        Some(old) => Ok(credit.checked_sub(old.credit()?).unwrap_or(Usd::ZERO)),
    }
}

#[derive(Default)]
struct Gate {
    reasons: Vec<Reason>,
    consulted: Vec<Basis>,
    claims: Vec<Claim>,
    counted: Vec<(PoolId, Service)>,
}

impl Gate {
    fn evidence(
        &mut self,
        evidence: Option<&Evidence>,
        claim: Claim,
        on_gap: impl FnOnce(Gap) -> Reason,
    ) {
        match evidence::verify(evidence) {
            Ok(basis) => {
                self.consulted.push(basis);
                self.claims.push(claim);
            }
            Err(gap) => self.reasons.push(on_gap(gap)),
        }
    }

    fn hold(&mut self, outcome: Result<Option<Reason>, Overflow>) {
        match outcome {
            Ok(reason) => self.reasons.extend(reason),
            Err(overflow) => self.reasons.push(overflow.into()),
        }
    }

    fn assess_services_at_full_demand(
        &mut self,
        snapshot: &Snapshot,
        demand: Result<Quantities, Overflow>,
    ) -> BTreeMap<Service, Quantities> {
        if snapshot.catalog.is_empty() {
            self.reasons.push(Reason::CatalogEmpty);
        }
        let services = snapshot
            .catalog
            .iter()
            .cloned()
            .map(Service::Model)
            .chain([Service::Compute]);
        let mut headroom = BTreeMap::new();
        for service in services {
            let room = match demand.and_then(|d| snapshot.supply.assess(&service, &d)) {
                Ok(assessment) => {
                    self.reasons.extend(assessment.reasons);
                    self.consulted.extend(assessment.consulted);
                    self.claims.extend(assessment.claims);
                    self.counted.extend(
                        assessment
                            .pools
                            .into_iter()
                            .map(|pool| (pool, service.clone())),
                    );
                    assessment.burst_headroom
                }
                Err(overflow) => {
                    self.reasons.push(overflow.into());
                    Quantities::ZERO
                }
            };
            headroom.insert(service, room);
        }
        headroom
    }

    /// Trusted records that stand against the caller hold the sale. Claims they merely fail to
    /// prove are withheld.
    fn decide(mut self, authority: Option<&Authority<'_>>) -> Decision {
        let mut withheld = Vec::new();
        match authority {
            None => withheld.push(Reason::LiveAuthorityAbsent),
            Some(Authority { decision, registry }) => {
                for (pool, service) in &self.counted {
                    for claim in registry.refuted_routes(pool, service) {
                        self.reasons.push(Reason::Record {
                            claim: claim.to_string(),
                            problem: RecordProblem::Refuted,
                        });
                    }
                }
                for claim in &self.claims {
                    if let Err(problem) = registry.check(claim, decision) {
                        let reason = Reason::Record {
                            claim: claim.to_string(),
                            problem,
                        };
                        if problem.holds() {
                            self.reasons.push(reason);
                        } else {
                            withheld.push(reason);
                        }
                    }
                }
            }
        }
        self.reasons.sort();
        self.reasons.dedup();
        if !self.reasons.is_empty() {
            return Decision::Held {
                reasons: self.reasons,
            };
        }
        let weakest = self.consulted.into_iter().min().unwrap_or(Basis::Synthetic);
        if !weakest.is_live_grade() {
            withheld.push(Reason::EvidenceNotLiveGrade { weakest });
        }
        withheld.sort();
        withheld.dedup();
        if withheld.is_empty() {
            Decision::Authorized
        } else {
            Decision::Qualified { weakest, withheld }
        }
    }
}
