#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Basis {
    Synthetic,
    Simulation,
    Research,
    SupplierWritten,
    Measured,
}

impl Basis {
    /// Research and simulation never qualify a live supplier.
    pub fn is_live_grade(self) -> bool {
        matches!(self, Basis::SupplierWritten | Basis::Measured)
    }

    pub fn name(self) -> &'static str {
        match self {
            Basis::Synthetic => "synthetic",
            Basis::Simulation => "simulation",
            Basis::Research => "research",
            Basis::SupplierWritten => "supplier_written",
            Basis::Measured => "measured",
        }
    }
}

/// An item absent from its evidence map is missing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Evidence {
    Verified(Basis),
    Refuted,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Gap {
    Missing,
    Refuted,
}

/// The only way to read evidence. Refuted is never verified and there is no partial credit.
pub fn verify(evidence: Option<&Evidence>) -> Result<Basis, Gap> {
    match evidence {
        Some(Evidence::Verified(basis)) => Ok(*basis),
        Some(Evidence::Refuted) => Err(Gap::Refuted),
        None => Err(Gap::Missing),
    }
}
