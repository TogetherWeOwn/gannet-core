use std::ops::{Index, IndexMut};

use crate::money::Overflow;
use crate::{BP, RESERVE_BP};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Resource {
    AiRequestsPerMinute,
    AiTokensPerMinute,
    AiStreams,
    Machines,
    StartsPerMinute,
    StartsPerHour,
    StartsPerDay,
    SavedSlots,
}

impl Resource {
    pub const ALL: [Resource; 8] = [
        Resource::AiRequestsPerMinute,
        Resource::AiTokensPerMinute,
        Resource::AiStreams,
        Resource::Machines,
        Resource::StartsPerMinute,
        Resource::StartsPerHour,
        Resource::StartsPerDay,
        Resource::SavedSlots,
    ];
    pub const AI: [Resource; 3] = [
        Resource::AiRequestsPerMinute,
        Resource::AiTokensPerMinute,
        Resource::AiStreams,
    ];
    pub const COMPUTE: [Resource; 5] = [
        Resource::Machines,
        Resource::StartsPerMinute,
        Resource::StartsPerHour,
        Resource::StartsPerDay,
        Resource::SavedSlots,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Resource::AiRequestsPerMinute => "ai_requests_per_minute",
            Resource::AiTokensPerMinute => "ai_tokens_per_minute",
            Resource::AiStreams => "ai_streams",
            Resource::Machines => "machines",
            Resource::StartsPerMinute => "starts_per_minute",
            Resource::StartsPerHour => "starts_per_hour",
            Resource::StartsPerDay => "starts_per_day",
            Resource::SavedSlots => "saved_slots",
        }
    }
}

/// One amount per `Resource`, in `Resource::ALL` order.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Quantities(pub [u64; 8]);

impl Quantities {
    pub const ZERO: Quantities = Quantities([0; 8]);

    pub fn checked_add(&self, other: &Quantities) -> Result<Quantities, Overflow> {
        let mut out = Quantities::ZERO;
        for r in Resource::ALL {
            out[r] = self[r].checked_add(other[r]).ok_or(Overflow)?;
        }
        Ok(out)
    }

    /// The smaller amount of each resource.
    pub(crate) fn least(&self, other: &Quantities) -> Quantities {
        let mut out = *self;
        for r in Resource::ALL {
            out[r] = out[r].min(other[r]);
        }
        out
    }

    /// Per resource `ceil(q * 10_000 / (10_000 - RESERVE_BP))`.
    pub fn required_with_reserve(&self) -> Result<Quantities, Overflow> {
        let mut out = Quantities::ZERO;
        for r in Resource::ALL {
            let scaled =
                (u128::from(self[r]) * u128::from(BP)).div_ceil(u128::from(BP - RESERVE_BP));
            out[r] = u64::try_from(scaled).map_err(|_| Overflow)?;
        }
        Ok(out)
    }
}

impl Index<Resource> for Quantities {
    type Output = u64;

    fn index(&self, r: Resource) -> &u64 {
        &self.0[r as usize]
    }
}

impl IndexMut<Resource> for Quantities {
    fn index_mut(&mut self, r: Resource) -> &mut u64 {
        &mut self.0[r as usize]
    }
}
