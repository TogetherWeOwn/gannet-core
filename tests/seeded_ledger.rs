#![allow(clippy::unwrap_used)]

mod common;

use common::*;
use gannet_core::catalog::Usage;
use gannet_core::ledger::{Correction, Credit, Ledger, LedgerError, Source};
use gannet_core::money::Amount;
use gannet_core::receipt::{CorrectionReason, PendingReason, Receipt, ReleaseReason, Status};

const SEEDS: std::ops::RangeInclusive<u64> = 1..=12;
const STEPS: usize = 150;

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) % n
    }

    fn between(&mut self, low: u64, high: u64) -> u64 {
        low + self.below(high - low + 1)
    }
}

#[derive(Clone, Copy, Debug)]
enum Op {
    Credit {
        event: u64,
        wallet: bool,
        pico: u64,
    },
    Hold {
        request: u64,
        pico: u64,
    },
    Settle {
        request: u64,
        event: u64,
        input: u64,
        output: u64,
    },
    Release {
        request: u64,
        event: u64,
    },
    Pending {
        request: u64,
        event: u64,
    },
    Correct {
        request: u64,
        event: u64,
        pico: u64,
    },
}

impl Op {
    fn request(self) -> Option<u64> {
        match self {
            Op::Credit { .. } => None,
            Op::Hold { request, .. }
            | Op::Settle { request, .. }
            | Op::Release { request, .. }
            | Op::Pending { request, .. }
            | Op::Correct { request, .. } => Some(request),
        }
    }

    fn with_request(self, other: u64) -> Op {
        match self {
            Op::Credit { .. } => self,
            Op::Hold { pico, .. } => Op::Hold {
                request: other,
                pico: pico + 1,
            },
            Op::Settle {
                event,
                input,
                output,
                ..
            } => Op::Settle {
                request: other,
                event,
                input,
                output,
            },
            Op::Release { event, .. } => Op::Release {
                request: other,
                event,
            },
            Op::Pending { event, .. } => Op::Pending {
                request: other,
                event,
            },
            Op::Correct { event, pico, .. } => Op::Correct {
                request: other,
                event,
                pico,
            },
        }
    }

    fn records_as(self) -> String {
        match self {
            Op::Hold { request, .. } => format!("req-{request}"),
            Op::Credit { event, .. }
            | Op::Settle { event, .. }
            | Op::Release { event, .. }
            | Op::Pending { event, .. }
            | Op::Correct { event, .. } => format!("e-{event}"),
        }
    }

    fn apply(self, ledger: &mut Ledger) -> Result<Option<Receipt>, LedgerError> {
        let pico = |p: u64| Amount::from_pico(p).unwrap();
        let request = |r: u64| req(&format!("req-{r}"));
        let event = |e: u64| evt(&format!("e-{e}"));
        match self {
            Op::Credit {
                event: e,
                wallet,
                pico: p,
            } => {
                let source = if wallet {
                    Source::Wallet
                } else {
                    Source::Monthly
                };
                let credit = Credit {
                    source,
                    amount: pico(p),
                };
                ledger.credit(&event(e), &credit).map(|_| None)
            }
            Op::Hold {
                request: r,
                pico: p,
            } => ledger
                .hold(&request(r), &model_hold(&pico(p).to_string()))
                .map(Some),
            Op::Settle {
                request: r,
                event: e,
                input,
                output,
            } => {
                let usage = Usage::Tokens {
                    input,
                    output,
                    cached: 0,
                };
                ledger.settle(&request(r), &event(e), &usage).map(Some)
            }
            Op::Release {
                request: r,
                event: e,
            } => {
                let reason = if e % 2 == 0 {
                    ReleaseReason::NotDispatched
                } else {
                    ReleaseReason::ReconciledNoCharge
                };
                ledger.release(&request(r), &event(e), reason).map(Some)
            }
            Op::Pending {
                request: r,
                event: e,
            } => ledger
                .mark_pending(&request(r), &event(e), PendingReason::UsageUnknown)
                .map(Some),
            Op::Correct {
                request: r,
                event: e,
                pico: p,
            } => {
                let correction = Correction {
                    refund: pico(p),
                    reason: CorrectionReason::BillingError,
                };
                ledger
                    .correct(&request(r), &event(e), &correction)
                    .map(Some)
            }
        }
    }
}

struct Run {
    rng: Rng,
    requests: Vec<u64>,
    events: u64,
    credited: u64,
    answered: Vec<(Op, String)>,
}

impl Run {
    fn fresh_op(&mut self) -> Op {
        self.events += 1;
        let event = self.events;
        let kind = self.rng.below(18);
        if kind < 2 {
            return Op::Credit {
                event,
                wallet: self.rng.below(2) == 0,
                pico: self.rng.between(1_000_000_000, 50_000_000_000),
            };
        }
        if kind < 6 || self.requests.is_empty() {
            return Op::Hold {
                request: event,
                pico: self.rng.between(100_000_000, 20_000_000_000),
            };
        }
        let request = self.requests[self.rng.below(self.requests.len() as u64) as usize];
        match kind {
            6..=9 => Op::Settle {
                request,
                event,
                input: self.rng.below(20_000),
                output: self.rng.below(20_000),
            },
            10..=11 => Op::Release { request, event },
            12..=14 => Op::Pending { request, event },
            _ => Op::Correct {
                request,
                event,
                pico: self.rng.between(1, 10_000_000_000),
            },
        }
    }

    fn snapshot(&self, ledger: &Ledger) -> (String, usize) {
        let receipts: usize = self
            .requests
            .iter()
            .map(|r| ledger.receipts(&req(&format!("req-{r}"))).unwrap().len())
            .sum();
        (format!("{:?}", ledger.balance().unwrap()), receipts)
    }

    fn check_conservation(&self, ledger: &Ledger, at: &str) {
        let balance = ledger.balance().unwrap();
        let (mut charged, mut refunded, mut open) = (0, 0, 0);
        for r in &self.requests {
            let (mut held, mut resolved) = (0, false);
            for receipt in ledger.receipts(&req(&format!("req-{r}"))).unwrap() {
                match receipt.status {
                    Status::Held { held: h } => held = h.total.pico(),
                    Status::Settled { charged: c, .. } => {
                        charged += c.total.pico();
                        resolved = true;
                    }
                    Status::Released { .. } => resolved = true,
                    Status::Corrected { refunded: x, .. } => refunded += x.total.pico(),
                    Status::Pending { .. } | Status::Denied { .. } => {}
                }
            }
            if !resolved {
                open += held;
            }
        }
        assert_eq!(balance.held.pico(), open, "{at}: held is the open holds");
        assert_eq!(
            self.credited,
            balance.spendable.pico() + balance.held.pico() + charged - refunded,
            "{at}: every credited picodollar is spendable, held or charged"
        );
    }
}

#[test]
fn seeded_operations_conserve_money_and_replay_through_reopen() {
    let mut covered = std::collections::BTreeSet::new();
    let mut pending_replays_after_resolution = 0;
    for seed in SEEDS {
        let t = TestStore::new(&format!("seeded_{seed}"));
        let mut ledger = t.open("acct_a");
        let mut run = Run {
            rng: Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1),
            requests: Vec::new(),
            events: 0,
            credited: 0,
            answered: Vec::new(),
        };
        for step in 0..STEPS {
            let at = format!("seed {seed} step {step}");
            match run.rng.below(20) {
                0 => {
                    let before = ledger.balance().unwrap();
                    drop(ledger);
                    ledger = t.open("acct_a");
                    assert_eq!(ledger.balance().unwrap(), before, "{at}: reopen");
                }
                1..=3 if !run.answered.is_empty() => {
                    let pick = run.rng.below(run.answered.len() as u64) as usize;
                    let (op, first) = run.answered[pick].clone();
                    if let Op::Pending { request, .. } = op {
                        let resolved = ledger
                            .receipts(&req(&format!("req-{request}")))
                            .unwrap()
                            .iter()
                            .any(|r| {
                                matches!(r.status, Status::Settled { .. } | Status::Released { .. })
                            });
                        pending_replays_after_resolution += usize::from(resolved);
                    }
                    let before = run.snapshot(&ledger);
                    let again = op.apply(&mut ledger).unwrap().unwrap();
                    assert_eq!(json(&again), first, "{at}: replay {op:?}");
                    assert_eq!(run.snapshot(&ledger), before, "{at}: replay wrote");
                }
                4 if run.answered.len() > 1 && run.requests.len() > 1 => {
                    let pick = run.rng.below(run.answered.len() as u64) as usize;
                    let (op, _) = run.answered[pick];
                    let other = run
                        .requests
                        .iter()
                        .copied()
                        .find(|r| Some(*r) != op.request())
                        .unwrap();
                    let reused = op.with_request(other);
                    let before = run.snapshot(&ledger);
                    let answer = op_answer(reused.apply(&mut ledger));
                    assert_eq!(answer, "Conflict", "{at}: {reused:?} reuses a key");
                    assert_eq!(run.snapshot(&ledger), before, "{at}: conflict wrote");
                }
                _ => {
                    let op = run.fresh_op();
                    match op.apply(&mut ledger) {
                        Ok(None) => {
                            if let Op::Credit { pico, .. } = op {
                                run.credited += pico;
                            }
                        }
                        Ok(Some(receipt)) => {
                            if let Op::Hold { request, .. } = op {
                                run.requests.push(request);
                            }
                            if receipt.event.as_str() == op.records_as() {
                                run.answered.push((op, json(&receipt)));
                            }
                        }
                        Err(
                            LedgerError::UsageExceedsHold
                            | LedgerError::NotSettled
                            | LedgerError::CorrectionExceedsCharge,
                        ) => {}
                        Err(e) => panic!("{at}: {op:?}: {e:?}"),
                    }
                }
            }
            run.check_conservation(&ledger, &at);
        }
        drop(ledger);
        let mut ledger = t.open("acct_a");
        run.check_conservation(&ledger, &format!("seed {seed} after reopen"));
        for (op, first) in &run.answered {
            let again = op.apply(&mut ledger).unwrap().unwrap();
            assert_eq!(&json(&again), first, "seed {seed} after reopen: {op:?}");
        }
        for (_, first) in &run.answered {
            let receipt: serde_json::Value = serde_json::from_str(first).unwrap();
            covered.insert(receipt["status"].as_str().unwrap().to_owned());
        }
    }
    let all = [
        "corrected",
        "denied",
        "held",
        "pending",
        "released",
        "settled",
    ];
    assert_eq!(covered.iter().map(String::as_str).collect::<Vec<_>>(), all);
    assert!(pending_replays_after_resolution > 0);
}

fn op_answer(answer: Result<Option<Receipt>, LedgerError>) -> String {
    match answer {
        Ok(receipt) => format!("{receipt:?}"),
        Err(e) => format!("{e:?}"),
    }
}
