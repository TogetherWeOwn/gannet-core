use std::collections::BTreeSet;

use super::common::*;
use super::{Live, NOW, proven, trusted};
use crate::book::{Decision, Sale, SalesBook, Snapshot};
use crate::evidence::{Basis, Evidence};
use crate::launch::LaunchCheck;
use crate::quantity::Resource;
use crate::reason::Reason;
use crate::record::{Claim, DecisionId, Record, RecordProblem, SourceId, Verdict};
use crate::supply::{ModelId, PoolId, RouteCheck, Supply, UpstreamId};
use crate::tier::{Feature, Tier};

const LIVE: Basis = Basis::Measured;

fn usd20() -> Sale {
    sale("syn-buyer-1", Tier::Usd20, 1)
}

fn usd100() -> Sale {
    sale("syn-buyer-1", Tier::Usd100, 1)
}

fn proven_preview(book: &SalesBook, sale: &Sale, world: &Snapshot) -> Decision {
    let live = Live::new(proven(book, sale, world));
    book.preview(sale, world, Some(&live.authority()))
}

fn preview_with(records: Vec<Record>, sale: &Sale, world: &Snapshot) -> Decision {
    let live = Live::new(records);
    SalesBook::default().preview(sale, world, Some(&live.authority()))
}

fn withheld(decision: &Decision) -> &[Reason] {
    match decision {
        Decision::Qualified { withheld, .. } => withheld,
        other => panic!("expected QUALIFIED, got {other}"),
    }
}

fn record_reason(claim: &Claim, problem: RecordProblem) -> Reason {
    Reason::Record {
        claim: claim.to_string(),
        problem,
    }
}

/// Held when trusted records stand against the claim, otherwise withheld.
#[track_caller]
fn assert_record_problem(decision: &Decision, claim: &Claim, problem: RecordProblem) {
    let reasons = if problem.holds() {
        held_reasons(decision)
    } else {
        withheld(decision)
    };
    assert_eq!(reasons, [record_reason(claim, problem)], "{claim}");
}

#[test]
fn authorization_trusted_live_records_for_every_claim_authorize() {
    let book = SalesBook::default();
    let world = two_route_world(LIVE);
    assert_eq!(
        proven_preview(&book, &usd20(), &world),
        Decision::Authorized
    );
    let mut mixed = two_route_world(LIVE);
    mixed.cash.basis = Basis::SupplierWritten;
    assert_eq!(
        proven_preview(&book, &usd20(), &mixed),
        Decision::Authorized
    );
    assert_eq!(
        book.preview(&usd20(), &world, None),
        Decision::Qualified {
            weakest: LIVE,
            withheld: vec![Reason::LiveAuthorityAbsent],
        }
    );
}

#[test]
fn authorization_every_consulted_claim_needs_its_own_record() {
    let world = two_route_world(LIVE);
    let records = proven(&SalesBook::default(), &usd100(), &world);
    let kinds: [fn(&Claim) -> bool; 11] = [
        |c| matches!(c, Claim::Tier(Tier::Usd100)),
        |c| matches!(c, Claim::Catalog(_)),
        |c| matches!(c, Claim::Launch(_)),
        |c| matches!(c, Claim::Feature(_)),
        |c| matches!(c, Claim::Route { .. }),
        |c| matches!(c, Claim::RouteCost { .. }),
        |c| matches!(c, Claim::PoolRoutes { .. }),
        |c| matches!(c, Claim::PoolUpstream { .. }),
        |c| matches!(c, Claim::PoolCapacity { .. }),
        |c| matches!(c, Claim::Cash(_)),
        |c| matches!(c, Claim::Projection(_)),
    ];
    for kind in kinds {
        assert!(records.iter().any(|r| kind(&r.claim)));
    }
    for (i, record) in records.iter().enumerate() {
        let mut without = records.clone();
        without.remove(i);
        let decision = preview_with(without, &usd100(), &world);
        assert_eq!(
            withheld(&decision),
            [record_reason(&record.claim, RecordProblem::Absent)],
            "{}",
            record.claim
        );
    }
}

#[test]
fn authorization_a_record_must_be_trusted_current_live_grade_supporting_and_for_this_decision() {
    type Spoil = fn(&mut Record);
    let spoils: [(&str, Spoil, RecordProblem); 8] = [
        (
            "untrusted source",
            |r| r.source = SourceId::parse("syn-source-research").unwrap(),
            RecordProblem::Unverifiable,
        ),
        ("expired", |r| r.valid_until = NOW, RecordProblem::Expired),
        (
            "not yet valid",
            |r| r.valid_from = NOW + 1,
            RecordProblem::Expired,
        ),
        (
            "refuting",
            |r| r.verdict = Verdict::Refutes,
            RecordProblem::Refuted,
        ),
        (
            "research",
            |r| r.basis = Basis::Research,
            RecordProblem::NotLiveGrade,
        ),
        (
            "simulation",
            |r| r.basis = Basis::Simulation,
            RecordProblem::NotLiveGrade,
        ),
        (
            "synthetic",
            |r| r.basis = Basis::Synthetic,
            RecordProblem::NotLiveGrade,
        ),
        (
            "another decision",
            |r| r.decision = DecisionId::parse("syn-decision-2").unwrap(),
            RecordProblem::WrongDecision,
        ),
    ];
    let world = two_route_world(LIVE);
    let records = proven(&SalesBook::default(), &usd100(), &world);
    for (i, record) in records.iter().enumerate() {
        for (name, spoil, problem) in spoils {
            let mut spoiled = records.clone();
            spoil(&mut spoiled[i]);
            let decision = preview_with(spoiled, &usd100(), &world);
            let reasons = if problem.holds() {
                held_reasons(&decision)
            } else {
                withheld(&decision)
            };
            assert_eq!(
                reasons,
                [record_reason(&record.claim, problem)],
                "{name} {}",
                record.claim
            );
        }
    }
}

fn other_value(claim: &Claim) -> Option<Claim> {
    let mut other = claim.clone();
    match &mut other {
        Claim::Catalog(models) => {
            models.insert(ModelId::parse(MODEL_B).unwrap());
        }
        Claim::Route { pool, .. } => *pool = PoolId::parse("syn-pool-other").unwrap(),
        Claim::RouteCost { cost_bp, .. } => *cost_bp -= 1,
        Claim::PoolRoutes { routes, .. } => {
            routes.pop_last();
        }
        Claim::PoolUpstream { upstream, .. } => {
            *upstream = UpstreamId::parse("syn-up-other").unwrap();
        }
        Claim::PoolCapacity { capacity, .. } => capacity.0[0] += 1,
        Claim::Cash(position) => position.available = position.available.checked_add(dollars(1))?,
        Claim::Projection(projection) => projection.fixed_cost = dollars(1),
        Claim::Tier(_) | Claim::Launch(_) | Claim::Feature(_) => return None,
    }
    Some(other)
}

/// Held with `claim` contradicted. A record that moves a route contradicts every consulted claim
/// that places that route: its checks, its cost and its pool's route list.
#[track_caller]
fn assert_contradicted(decision: &Decision, claim: &Claim, consulted: &[Record]) {
    let moved = match claim {
        Claim::Route { route, .. } => Some(route),
        _ => None,
    };
    let places_moved = |c: &Claim| match (c, moved) {
        (Claim::Route { route, .. } | Claim::RouteCost { route, .. }, Some(moved)) => {
            route == moved
        }
        (Claim::PoolRoutes { routes, .. }, Some(moved)) => routes.contains_key(moved),
        (c, _) => c == claim,
    };
    let mut expected: Vec<Reason> = consulted
        .iter()
        .filter(|r| places_moved(&r.claim))
        .map(|r| record_reason(&r.claim, RecordProblem::Contradicted))
        .collect();
    expected.sort();
    assert_eq!(held_reasons(decision), expected, "{claim}");
}

#[test]
fn authorization_a_trusted_record_of_different_values_contradicts_the_claim() {
    let world = two_route_world(LIVE);
    let records = proven(&SalesBook::default(), &usd100(), &world);
    let mut checked = std::collections::HashSet::new();
    for (i, record) in records.iter().enumerate() {
        let Some(other) = other_value(&record.claim) else {
            continue;
        };
        let mut instead = records.clone();
        instead[i].claim = other.clone();
        let decision = preview_with(instead.clone(), &usd100(), &world);
        assert_contradicted(&decision, &record.claim, &records);

        let mut alongside = records.clone();
        alongside.push(instead[i].clone());
        let decision = preview_with(alongside, &usd100(), &world);
        assert_contradicted(&decision, &record.claim, &records);

        for silent in [
            |r: &mut Record| r.source = SourceId::parse("syn-source-research").unwrap(),
            |r: &mut Record| r.valid_until = NOW,
        ] {
            let mut unheard = instead.clone();
            silent(&mut unheard[i]);
            let decision = preview_with(unheard.clone(), &usd100(), &world);
            assert_record_problem(&decision, &record.claim, RecordProblem::WrongValue);

            unheard.push(records[i].clone());
            assert_eq!(
                preview_with(unheard, &usd100(), &world),
                Decision::Authorized
            );
        }

        // Refuting another value says nothing of this one, unless it puts the route elsewhere.
        let moves_the_route = matches!(record.claim, Claim::Route { .. });
        let mut refuting = instead.clone();
        refuting[i].verdict = Verdict::Refutes;
        refuting.push(records[i].clone());
        let decision = preview_with(refuting, &usd100(), &world);
        if moves_the_route {
            assert_contradicted(&decision, &record.claim, &records);
        } else {
            assert_eq!(decision, Decision::Authorized, "{}", record.claim);
        }
        checked.insert(std::mem::discriminant(&record.claim));
    }
    assert_eq!(checked.len(), 8);
}

#[test]
fn authorization_records_cannot_split_one_upstream_into_two_groups() {
    let world = two_route_world(LIVE);
    let mut records = proven(&SalesBook::default(), &usd20(), &world);
    let pool_b = PoolId::parse("syn-pool-b").unwrap();
    let b_group = records
        .iter_mut()
        .find(|r| matches!(&r.claim, Claim::PoolUpstream { pool, .. } if *pool == pool_b))
        .unwrap();
    let claimed = b_group.claim.clone();
    b_group.claim = Claim::PoolUpstream {
        pool: pool_b,
        upstream: UpstreamId::parse("syn-up-a").unwrap(),
    };
    let decision = preview_with(records, &usd20(), &world);
    assert_record_problem(&decision, &claimed, RecordProblem::Contradicted);
}

#[test]
fn authorization_a_trusted_refutation_outweighs_a_supporting_record() {
    let world = two_route_world(LIVE);
    let mut records = proven(&SalesBook::default(), &usd20(), &world);
    let cash = records
        .iter()
        .find(|r| matches!(r.claim, Claim::Cash(_)))
        .unwrap()
        .clone();
    records.push(Record {
        verdict: Verdict::Refutes,
        basis: Basis::Research,
        decision: DecisionId::parse("syn-decision-2").unwrap(),
        ..cash.clone()
    });
    let decision = preview_with(records.clone(), &usd20(), &world);
    assert_record_problem(&decision, &cash.claim, RecordProblem::Refuted);

    let untrusted = records.last_mut().unwrap();
    untrusted.source = SourceId::parse("syn-source-research").unwrap();
    assert_eq!(
        preview_with(records, &usd20(), &world),
        Decision::Authorized
    );
}

/// One set of records decides two sales. Each privacy record serves both, and only for its scope.
#[test]
fn authorization_the_same_privacy_records_serve_every_sale_in_their_scope() {
    let world = two_route_world(LIVE);
    let mut records = proven(&SalesBook::default(), &usd100(), &world);
    records.push(trusted(Claim::Tier(Tier::Usd20), Verdict::Supports));
    let sales = [usd20(), sale("syn-buyer-2", Tier::Usd100, 1)];
    for sale in &sales {
        let decision = preview_with(records.clone(), sale, &world);
        assert_eq!(decision, Decision::Authorized, "{}", sale.tier);
    }

    let privacy: Vec<usize> = (0..records.len())
        .filter(|&i| {
            matches!(
                records[i].claim,
                Claim::Launch(LaunchCheck::Privacy)
                    | Claim::Route {
                        check: RouteCheck::Privacy,
                        ..
                    }
            )
        })
        .collect();
    assert_eq!(privacy.len(), 5, "the launch and four routes");
    for &i in &privacy {
        let claim = &records[i].claim;
        // The records for the other routes and the launch stay, and none of them stands in.
        let mut missing = records.clone();
        missing.remove(i);
        let mut refuted = records.clone();
        refuted[i].verdict = Verdict::Refutes;
        for sale in &sales {
            let decision = preview_with(missing.clone(), sale, &world);
            assert_record_problem(&decision, claim, RecordProblem::Absent);
            let decision = preview_with(refuted.clone(), sale, &world);
            assert_record_problem(&decision, claim, RecordProblem::Refuted);
        }
    }
}

#[test]
fn authorization_a_decision_that_does_not_open_the_tier_is_withheld() {
    let world = two_route_world(LIVE);
    let usd250 = sale("syn-buyer-1", Tier::Usd250, 1);
    let mut records = proven(&SalesBook::default(), &usd250, &world);
    records.retain(|r| r.claim != Claim::Tier(Tier::Usd250));
    let decision = preview_with(records, &usd250, &world);
    assert_eq!(
        withheld(&decision),
        [record_reason(
            &Claim::Tier(Tier::Usd250),
            RecordProblem::Absent
        )]
    );
}

#[test]
fn authorization_research_or_simulation_anywhere_consulted_is_never_authorized() {
    let buyer = usd100();
    type Weaken = fn(&mut Snapshot, Basis);
    let places: [(&str, Weaken); 7] = [
        ("launch check", |w, b| {
            w.launch.insert(LaunchCheck::Privacy, Evidence::Verified(b));
        }),
        ("feature", |w, b| {
            w.features
                .insert(Feature::NamedSnapshots, Evidence::Verified(b));
        }),
        ("cash", |w, b| w.cash.basis = b),
        ("projection", |w, b| w.projection.basis = b),
        ("model route", |w, b| {
            let mut pools = two_group_pools(ai(100, 10_000_000, 50), LIVE);
            pools[1].routes[0]
                .evidence
                .insert(RouteCheck::Region, Evidence::Verified(b));
            w.supply = Supply::new(pools).unwrap();
        }),
        ("upstream identity", |w, b| {
            let mut pools = two_group_pools(ai(100, 10_000_000, 50), LIVE);
            pools[0].routes[0]
                .evidence
                .insert(RouteCheck::Upstream, Evidence::Verified(b));
            w.supply = Supply::new(pools).unwrap();
        }),
        ("compute route", |w, b| {
            let mut pools = two_group_pools(ai(100, 10_000_000, 50), LIVE);
            pools[3].routes[0]
                .evidence
                .insert(RouteCheck::Funding, Evidence::Verified(b));
            w.supply = Supply::new(pools).unwrap();
        }),
    ];
    for basis in [Basis::Synthetic, Basis::Simulation, Basis::Research] {
        for (place, weaken) in places {
            let mut world = two_route_world(LIVE);
            weaken(&mut world, basis);
            assert_eq!(
                proven_preview(&SalesBook::default(), &buyer, &world),
                Decision::Qualified {
                    weakest: basis,
                    withheld: vec![Reason::EvidenceNotLiveGrade { weakest: basis }],
                },
                "{place} on {basis:?}"
            );
        }
    }
}

#[test]
fn authorization_an_extra_research_pool_counted_for_the_model_blocks_authorization() {
    let mut pools = two_group_pools(ai(100, 10_000_000, 50), LIVE);
    pools.push(model_pool(
        "syn-pool-r",
        "syn-up-r",
        ai(1, 1, 1),
        Basis::Research,
    ));
    let mut world = two_route_world(LIVE);
    world.supply = Supply::new(pools).unwrap();
    assert_eq!(
        proven_preview(&SalesBook::default(), &usd20(), &world),
        Decision::Qualified {
            weakest: Basis::Research,
            withheld: vec![Reason::EvidenceNotLiveGrade {
                weakest: Basis::Research
            }],
        }
    );
}

#[test]
fn authorization_commit_records_only_authorized_sales() {
    let existing = book(vec![singles("syn-existing", Tier::Usd20, 2)]);
    let buyer = usd20();
    let commit = |book: &mut SalesBook, world: &Snapshot| {
        let live = Live::new(proven(book, &buyer, world));
        book.commit(&buyer, world, Some(&live.authority()))
    };

    let mut qualified = existing.clone();
    let decision = commit(&mut qualified, &two_route_world(Basis::Synthetic));
    assert!(matches!(decision, Decision::Qualified { .. }));
    assert_eq!(qualified, existing);

    let mut held = existing.clone();
    let mut empty = two_route_world(LIVE);
    empty.catalog.clear();
    let decision = commit(&mut held, &empty);
    assert!(held_reasons(&decision).contains(&Reason::CatalogEmpty));
    assert_eq!(held, existing);

    let mut authorized = existing.clone();
    let decision = commit(&mut authorized, &two_route_world(LIVE));
    assert_eq!(decision, Decision::Authorized);
    assert_eq!(authorized.contracts().len(), 3);
    assert_eq!(
        authorized.contracts()[&buyer.contract],
        contract(Tier::Usd20, 1)
    );
}

#[test]
fn authorization_blank_upstream_ids_never_count_as_independent_groups() {
    let decide = |a: &str, b: &str| {
        let mut pools = two_group_pools(ai(100, 10_000_000, 50), LIVE);
        pools[0].upstream = upstream(a);
        pools[1].upstream = upstream(b);
        let mut world = two_route_world(LIVE);
        world.supply = Supply::new(pools).unwrap();
        proven_preview(&SalesBook::default(), &usd20(), &world)
    };
    assert_eq!(decide("syn-up-x", "syn-up-y"), Decision::Authorized);

    let decision = decide("", " ");
    let reasons = held_reasons(&decision);
    for pool in ["syn-pool-a", "syn-pool-b"] {
        assert!(
            reasons.contains(&Reason::PoolUpstreamUnknown {
                pool: PoolId::parse(pool).unwrap()
            }),
            "{decision}"
        );
    }
}

#[test]
fn t10_the_second_of_two_previewed_buyers_is_held_at_commit() {
    let mut pools = vec![
        model_pool("syn-pool-a", "syn-up-a", ai(7, 625_000, 3), LIVE),
        model_pool("syn-pool-b", "syn-up-b", ai(7, 625_000, 3), LIVE),
    ];
    pools.extend(compute_pools(LIVE));
    let snapshot = world(pools, LIVE);
    let first = sale("syn-buyer-1", Tier::Usd20, 1);
    let second = sale("syn-buyer-2", Tier::Usd20, 1);
    let mut book = SalesBook::default();
    let live = Live::new(proven(&book, &first, &snapshot));

    assert_eq!(
        book.preview(&first, &snapshot, Some(&live.authority())),
        Decision::Authorized
    );
    assert_eq!(
        book.preview(&second, &snapshot, Some(&live.authority())),
        Decision::Authorized
    );

    assert_eq!(
        book.commit(&first, &snapshot, Some(&live.authority())),
        Decision::Authorized
    );
    let late = book.commit(&second, &snapshot, Some(&live.authority()));
    assert_eq!(codes(&late), BTreeSet::from(["CAPACITY_SHORTFALL"]));
    assert_eq!(
        book.contracts().keys().cloned().collect::<Vec<_>>(),
        [first.contract]
    );
}

#[test]
fn t10_accepting_a_base_sale_lowers_burst_headroom() {
    let snapshot = world(two_group_pools(ai(150, 15_000_000, 60), LIVE), LIVE);
    let mut accepted = book(vec![
        singles("syn-t10-a", Tier::Usd20, 10),
        singles("syn-t10-b", Tier::Usd100, 4),
    ]);
    let ai_headroom = |book: &SalesBook| {
        let room = book.status(&snapshot).burst_headroom;
        Resource::AI.map(|resource| room[resource])
    };
    assert_eq!(ai_headroom(&accepted), [12, 1_250_000, 10]);

    let buyer = usd20();
    let live = Live::new(proven(&accepted, &buyer, &snapshot));
    let decision = accepted.commit(&buyer, &snapshot, Some(&live.authority()));
    assert_eq!(decision, Decision::Authorized);
    assert_eq!(ai_headroom(&accepted), [6, 625_000, 7]);
    assert_eq!(accepted.contracts().len(), 15);
}
