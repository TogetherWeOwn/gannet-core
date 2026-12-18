#[path = "../../tests/common/mod.rs"]
mod common;

mod authorized;
mod regressions;
mod topology;

use std::collections::BTreeSet;

use crate::book::{Sale, SalesBook, Snapshot};
use crate::evidence::Basis;
use crate::record::{Authority, DecisionId, Record, Registry, SourceId, Verdict};

pub(crate) const NOW: u64 = 1_797_600_000;
const DAY: u64 = 86_400;

pub(crate) fn approved() -> DecisionId {
    DecisionId::parse("syn-decision-1").unwrap()
}

pub(crate) fn trusted_source() -> SourceId {
    SourceId::parse("syn-source-trusted").unwrap()
}

/// Trusted, current, measured records for every claim `sale` consults, bound to `approved()`.
pub(crate) fn proven(book: &SalesBook, sale: &Sale, world: &Snapshot) -> Vec<Record> {
    book.claims(sale, world)
        .into_iter()
        .map(|claim| Record {
            claim,
            source: trusted_source(),
            decision: approved(),
            basis: Basis::Measured,
            valid_from: NOW - DAY,
            valid_until: NOW + DAY,
            verdict: Verdict::Supports,
        })
        .collect()
}

pub(crate) struct Live {
    decision: DecisionId,
    registry: Registry,
}

impl Live {
    pub(crate) fn new(records: Vec<Record>) -> Live {
        Live::deciding(approved(), records)
    }

    pub(crate) fn deciding(decision: DecisionId, records: Vec<Record>) -> Live {
        Live {
            decision,
            registry: Registry::new(BTreeSet::from([trusted_source()]), NOW, records),
        }
    }

    pub(crate) fn authority(&self) -> Authority<'_> {
        Authority {
            decision: &self.decision,
            registry: &self.registry,
        }
    }
}
