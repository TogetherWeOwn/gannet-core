mod common;

use common::{ample, sale, two_group_pools, two_route_world, world};
use gannet_eligibility::book::{Decision, SalesBook};
use gannet_eligibility::evidence::Basis;
use gannet_eligibility::reason::Reason;
use gannet_eligibility::tier::Tier;

#[test]
fn authorization_synthetic_evidence_without_authority_qualifies_but_is_withheld() {
    let decision = SalesBook::default().preview(
        &sale("syn-buyer-1", Tier::Usd20, 1),
        &two_route_world(Basis::Synthetic),
        None,
    );
    assert_eq!(
        decision,
        Decision::Qualified {
            weakest: Basis::Synthetic,
            withheld: vec![
                Reason::EvidenceNotLiveGrade {
                    weakest: Basis::Synthetic
                },
                Reason::LiveAuthorityAbsent,
            ],
        }
    );
}

#[test]
fn authorization_outside_this_crate_live_grade_evidence_at_most_qualifies() {
    for tier in Tier::ALL {
        let decision = SalesBook::default().preview(
            &sale("syn-buyer-1", tier, 1),
            &world(two_group_pools(ample(), Basis::Measured), Basis::Measured),
            None,
        );
        assert_eq!(
            decision,
            Decision::Qualified {
                weakest: Basis::Measured,
                withheld: vec![Reason::LiveAuthorityAbsent],
            },
            "{tier}"
        );
    }
}
