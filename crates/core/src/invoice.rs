//! Spec 01, Invoices and sends: an invoice is open until it is paid or it expires.

use std::time::Duration;

use crate::amount::Msat;

/// How long an invoice stays payable when its maker names no expiry, in seconds.
pub const DEFAULT_EXPIRY_SECS: u32 = 3_600;

/// A claimed payment to an invoice.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Paid {
    pub received: Msat,
    /// What the LSP kept for the channel it opened.
    pub withheld: Msat,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InvoiceState {
    Expired,
    Open,
    Paid(Paid),
}

/// How long past an invoice's expiry LDK may still claim a payment to it: the two hours it
/// adds, and two more for the block-header time it counts from running ahead of the clock.
pub const LATE_CLAIM: Duration = Duration::from_hours(4);

/// The state, at `now`, of an invoice expiring at `expires_at` (never, if `None`), given its
/// claimed payment; both times since the Unix epoch. It is expired only once no payment to it
/// can still be claimed, so that end, like paid, is final.
pub fn state(expires_at: Option<Duration>, now: Duration, paid: Option<Paid>) -> InvoiceState {
    let ended = expires_at
        .and_then(|expires_at| expires_at.checked_add(LATE_CLAIM))
        .is_some_and(|ended| now > ended);
    match (paid, ended) {
        (None, false) => InvoiceState::Open,
        (None, true) => InvoiceState::Expired,
        (Some(paid), _) => InvoiceState::Paid(paid),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAID: Paid = Paid {
        received: Msat(49_000_000),
        withheld: Msat(1_000_000),
    };

    fn secs(secs: u64) -> Duration {
        Duration::from_secs(secs)
    }

    #[test]
    fn an_invoice_stays_open_past_its_expiry_while_ldk_may_still_claim_a_payment() {
        let late = LATE_CLAIM.as_secs();
        assert_eq!(state(Some(secs(100)), secs(101), None), InvoiceState::Open);
        assert_eq!(
            state(Some(secs(100)), secs(100 + late), None),
            InvoiceState::Open
        );
        assert_eq!(
            state(Some(secs(100)), secs(101 + late), None),
            InvoiceState::Expired
        );
    }

    #[test]
    fn a_claimed_payment_ends_it_paid_even_once_its_expiry_has_passed() {
        assert_eq!(
            state(Some(secs(100)), secs(50), Some(PAID)),
            InvoiceState::Paid(PAID)
        );
        assert_eq!(
            state(Some(secs(100)), secs(500), Some(PAID)),
            InvoiceState::Paid(PAID)
        );
    }

    #[test]
    fn an_invoice_whose_expiry_overflows_never_expires() {
        assert_eq!(state(None, secs(u64::MAX), None), InvoiceState::Open);
    }
}
