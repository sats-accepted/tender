//! Spec 01, The API: what amount a send to an invoice pays. Spec 03, The balance: whether one
//! payment can carry it.

use crate::amount::Msat;
use crate::fee_limit::MaxRoutingFee;

/// Why a send's amount is refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AmountError {
    /// The invoice names its amount, and the request named another.
    Given { invoice: Msat, given: Msat },
    /// The invoice names no amount, and the request named none.
    Missing,
    /// The invoice names no amount, and the request named zero.
    Zero,
}

/// What a send pays, and whether the send names it or the invoice already does.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Amount {
    /// The invoice names none, so the send names this.
    Given(Msat),
    /// The invoice names this, so the send names none.
    Invoice(Msat),
}

impl From<Amount> for Msat {
    fn from(amount: Amount) -> Self {
        match amount {
            Amount::Given(msat) | Amount::Invoice(msat) => msat,
        }
    }
}

/// What a send to an invoice asking `invoice` pays, given the request's `given`.
///
/// # Errors
///
/// The request names an amount the invoice already names, or none or zero for one that names
/// none.
pub fn amount(invoice: Option<Msat>, given: Option<Msat>) -> Result<Amount, AmountError> {
    match (invoice, given) {
        (None, None) => Err(AmountError::Missing),
        (None, Some(Msat(0))) => Err(AmountError::Zero),
        (None, Some(given)) => Ok(Amount::Given(given)),
        (Some(invoice), None) => Ok(Amount::Invoice(invoice)),
        (Some(invoice), Some(given)) => Err(AmountError::Given { invoice, given }),
    }
}

/// How a send compares with the most one payment can carry.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Fit {
    /// Its amount and its routing-fee limit are within it together.
    Fits,
    /// Its amount alone is over it, so no route can carry the send.
    Over,
    /// Its amount is within it, but not with its routing-fee limit, so a route may carry the send
    /// if its fees are low enough.
    OverWithFee,
}

/// How a send of `amount`, with routing fees held to `max_fee`, compares with `limit`, the most
/// one payment can carry with its routing fees.
pub fn fit(amount: Msat, max_fee: MaxRoutingFee, limit: Msat) -> Fit {
    if amount > limit {
        Fit::Over
    } else if amount
        .0
        .checked_add(max_fee.0.0)
        .is_none_or(|together| together > limit.0)
    {
        Fit::OverWithFee
    } else {
        Fit::Fits
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn an_invoice_that_names_its_amount_is_paid_that_amount() {
        assert_eq!(amount(Some(Msat(5)), None), Ok(Amount::Invoice(Msat(5))));
        assert_eq!(
            amount(Some(Msat(5)), Some(Msat(5))),
            Err(AmountError::Given {
                invoice: Msat(5),
                given: Msat(5)
            })
        );
    }

    #[test]
    fn an_invoice_that_names_none_is_paid_the_requests() {
        assert_eq!(amount(None, Some(Msat(7))), Ok(Amount::Given(Msat(7))));
        assert_eq!(amount(None, None), Err(AmountError::Missing));
        assert_eq!(amount(None, Some(Msat(0))), Err(AmountError::Zero));
    }

    #[test]
    fn a_send_over_the_limit_is_told_from_one_only_its_fee_limit_takes_over_it() {
        let cases = [
            (1_000, 0, Fit::Fits),
            (1_001, 0, Fit::Over),
            (900, 100, Fit::Fits),
            (900, 101, Fit::OverWithFee),
            (1_000, 1, Fit::OverWithFee),
            (1_000, u64::MAX, Fit::OverWithFee),
            (1_001, u64::MAX, Fit::Over),
        ];
        for (amount, max_fee, expected) in cases {
            assert_eq!(
                fit(Msat(amount), MaxRoutingFee(Msat(max_fee)), Msat(1_000)),
                expected,
                "{amount} msat with {max_fee} msat of fees"
            );
        }
        let most = Msat(u64::MAX);
        assert_eq!(fit(Msat(1), MaxRoutingFee(most), most), Fit::OverWithFee);
    }

    proptest! {
        #[test]
        fn a_send_fits_exactly_when_its_amount_and_fee_limit_do(
            amount in any::<u64>(),
            max_fee in any::<u64>(),
            limit in any::<u64>(),
        ) {
            let together = u128::from(amount) + u128::from(max_fee);
            let expected = match (amount > limit, together > u128::from(limit)) {
                (true, _) => Fit::Over,
                (false, true) => Fit::OverWithFee,
                (false, false) => Fit::Fits,
            };
            prop_assert_eq!(fit(Msat(amount), MaxRoutingFee(Msat(max_fee)), Msat(limit)), expected);
        }

        #[test]
        fn a_send_pays_the_invoices_amount_or_a_nonzero_one_it_names_never_both(
            invoice in proptest::option::of(any::<u64>()),
            given in proptest::option::of(prop_oneof![Just(0), any::<u64>()]),
        ) {
            let (invoice, given) = (invoice.map(Msat), given.map(Msat));
            match amount(invoice, given) {
                Err(AmountError::Given { invoice: named, given: also }) => {
                    prop_assert!(invoice == Some(named) && given == Some(also));
                }
                Err(AmountError::Missing) => prop_assert!(invoice.is_none() && given.is_none()),
                Err(AmountError::Zero) => {
                    prop_assert!(invoice.is_none() && given == Some(Msat(0)));
                }
                Ok(Amount::Given(paid)) => {
                    prop_assert!(invoice.is_none() && given == Some(paid) && paid > Msat(0));
                }
                Ok(Amount::Invoice(paid)) => {
                    prop_assert!(given.is_none() && invoice == Some(paid));
                }
            }
        }
    }
}
