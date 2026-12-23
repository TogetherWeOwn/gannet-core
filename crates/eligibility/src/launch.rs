use crate::tier::Phase;

/// Launch evidence (T13). `Reliability` refuted models a failed failover drill or blocked
/// base requests. `PilotResults` stands for M12 live evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LaunchCheck {
    AdvertisedModels,
    PriceDisclosure,
    ProcessingApproval,
    SalesTerms,
    /// Verified by evidence that the published text describes what the product does with data,
    /// that promised deletion works and that platform terms are met. No named person has to pass
    /// it. The same evidence serves every sale it covers, and missing or refuted evidence holds
    /// each of them.
    Privacy,
    Support,
    Rollback,
    Reliability,
    AmbiguousChargePolicy,
    PilotResults,
}

impl LaunchCheck {
    pub const ALL: [LaunchCheck; 10] = [
        LaunchCheck::AdvertisedModels,
        LaunchCheck::PriceDisclosure,
        LaunchCheck::ProcessingApproval,
        LaunchCheck::SalesTerms,
        LaunchCheck::Privacy,
        LaunchCheck::Support,
        LaunchCheck::Rollback,
        LaunchCheck::Reliability,
        LaunchCheck::AmbiguousChargePolicy,
        LaunchCheck::PilotResults,
    ];
    const INITIAL: [LaunchCheck; 9] = [
        LaunchCheck::AdvertisedModels,
        LaunchCheck::PriceDisclosure,
        LaunchCheck::ProcessingApproval,
        LaunchCheck::SalesTerms,
        LaunchCheck::Privacy,
        LaunchCheck::Support,
        LaunchCheck::Rollback,
        LaunchCheck::Reliability,
        LaunchCheck::AmbiguousChargePolicy,
    ];

    pub fn required(phase: Phase) -> &'static [LaunchCheck] {
        match phase {
            Phase::Initial => &LaunchCheck::INITIAL,
            Phase::Expansion => &LaunchCheck::ALL,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            LaunchCheck::AdvertisedModels => "advertised_models",
            LaunchCheck::PriceDisclosure => "price_disclosure",
            LaunchCheck::ProcessingApproval => "processing_approval",
            LaunchCheck::SalesTerms => "sales_terms",
            LaunchCheck::Privacy => "privacy",
            LaunchCheck::Support => "support",
            LaunchCheck::Rollback => "rollback",
            LaunchCheck::Reliability => "reliability",
            LaunchCheck::AmbiguousChargePolicy => "ambiguous_charge_policy",
            LaunchCheck::PilotResults => "pilot_results",
        }
    }
}
