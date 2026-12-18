use crate::money::Amount;
use crate::receipt::{Receipt, Status};

/// What one request still exposes, reduced from its persisted ledger receipts alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exposure {
    Open(Amount),
    Closed(Amount),
}

/// The receipts are not a sequence the ledger can write.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("receipts do not reduce to an exposure")]
pub struct Unreducible;

pub fn exposure(receipts: &[Receipt]) -> Result<Option<Exposure>, Unreducible> {
    use Exposure::{Closed, Open};
    receipts
        .iter()
        .try_fold(None, |state, receipt| match (state, &receipt.status) {
            (None, Status::Held { held }) => Ok(Some(Open(held.total))),
            (None, Status::Denied { .. }) => Ok(Some(Closed(Amount::ZERO))),
            (Some(Open(held)), Status::Pending { .. }) => Ok(Some(Open(held))),
            (Some(Open(_)), Status::Released { .. }) => Ok(Some(Closed(Amount::ZERO))),
            (Some(Open(_)), Status::Settled { charged, .. }) => Ok(Some(Closed(charged.total))),
            (Some(Closed(charged)), Status::Corrected { refunded, .. }) => charged
                .checked_sub(refunded.total)
                .map(|left| Some(Closed(left)))
                .ok_or(Unreducible),
            _ => Err(Unreducible),
        })
}

/// The UTC calendar month of a millisecond timestamp, as "YYYY-MM".
pub fn period(at_ms: i64) -> String {
    let z = at_ms.div_euclid(86_400_000) + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}")
}

#[cfg(test)]
mod tests {
    use super::period;

    #[test]
    fn period_is_the_utc_month() {
        assert_eq!(period(0), "1970-01");
        assert_eq!(period(-1), "1969-12");
        assert_eq!(period(951_782_400_000), "2000-02");
        assert_eq!(period(951_868_799_999), "2000-02");
        assert_eq!(period(951_868_800_000), "2000-03");
        assert_eq!(period(1_798_761_599_999), "2026-12");
        assert_eq!(period(1_798_761_600_000), "2027-01");
    }
}
