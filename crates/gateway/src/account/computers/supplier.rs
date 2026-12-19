//! One deterministic, account-local partition. No credentials, network client,
//! process execution or access to the Worker environment crosses this boundary.
use super::{AccountId, Fail, MachineSize, RequestKey};
use gannet_core::money::Amount;
use serde::{Deserialize, Serialize};

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Fault {
    #[default]
    None,
    Refuse,
    LostStart {
        report_after: u32,
    },
    MissingKept {
        report_after: u32,
    },
    LostStop {
        delay: u32,
        report_after: u32,
    },
}

#[derive(Deserialize, Serialize)]
pub(super) struct Attempt {
    pub tenant: AccountId,
    pub machine: String,
    pub attempt: String,
    pub source: Option<RequestKey>,
    pub start: Option<i64>,
    pub stop_requested: Option<i64>,
    pub stop: i64,
    pub report_at: i64,
    pub removed: bool,
    pub size: MachineSize,
    pub sent: u32,
}

impl Attempt {
    pub fn allocate(
        tenant: &AccountId,
        request: &RequestKey,
        source: Option<&RequestKey>,
        kept: Option<&Self>,
        size: MachineSize,
        interval: std::ops::Range<i64>,
        fault: &Fault,
    ) -> Self {
        let start = interval.start;
        let attempt = format!("{tenant}/attempt/{request}");
        let machine = kept.map_or_else(|| format!("{tenant}/vm/{request}"), |a| a.machine.clone());
        let (allocated, wait) = match fault {
            Fault::Refuse => (false, 0),
            Fault::LostStart { report_after } => (true, *report_after),
            Fault::MissingKept { report_after } if kept.is_some() => (false, *report_after),
            _ => (true, 0),
        };
        Self {
            tenant: tenant.clone(),
            machine,
            attempt,
            source: source.cloned(),
            start: allocated.then_some(start),
            // Enforced by the simulator even when the account writer is down.
            stop_requested: None,
            stop: interval.end,
            report_at: start + i64::from(wait),
            removed: !allocated,
            size,
            sent: 0,
        }
    }

    pub fn stop(&mut self, now: i64, fault: &Fault) {
        let (delay, wait) = match fault {
            Fault::LostStop {
                delay,
                report_after,
            } => (*delay, *report_after),
            _ => (0, 0),
        };
        self.stop_requested = Some(now);
        self.stop = self.stop.min(now + i64::from(delay));
        self.report_at = self.stop.max(now + i64::from(wait));
    }

    /// The simulator can cut off a whole partition even when its individual
    /// allocation or stop replies are missing. Preserve the evidence deadline.
    pub fn isolate(&mut self, now: i64) {
        self.stop_requested.get_or_insert(now);
        self.stop = self.stop.min(now);
    }

    pub fn cost(&self, now: i64) -> Option<Amount> {
        let hourly = match self.size {
            MachineSize::Small => 18_000_000_000,
            MachineSize::Default => 36_000_000_000,
            MachineSize::Large => 72_000_000_000,
            MachineSize::ExtraLarge => 200_000_000_000,
        };
        let duration = u64::try_from(self.stop.min(now) - self.start?).ok()?;
        Amount::from_pico(duration.checked_mul(hourly)? / 3600).ok()
    }

    pub fn probe(&mut self, now: i64, probe: Probe) -> Result<Guest, Fail> {
        if self.removed || self.start.is_none() || now >= self.stop {
            return Err(Fail::Http(409, "guest_stopped"));
        }
        // Only the in-memory fixture sink exists. No URL parsing, DNS or forwarding.
        if probe.destination != "fixture.invalid:443"
            || self
                .sent
                .checked_add(probe.bytes)
                .is_none_or(|sent| sent > 1024)
        {
            return Err(Fail::Http(403, "egress_denied"));
        }
        self.sent += probe.bytes;
        Ok(Guest {
            size: self.size,
            sent: self.sent,
        })
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Probe {
    pub request: RequestKey,
    destination: String,
    bytes: u32,
}

#[derive(Serialize)]
pub(super) struct Guest {
    size: MachineSize,
    sent: u32,
}
