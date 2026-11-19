//! Spec 01, The API: what amount a send to an invoice pays.

use crate::amount::Msat;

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

/// The amount to name when sending to an invoice asking `invoice`, given the request's
/// `given`: none when the invoice names it, else the request's.
///
/// # Errors
///
/// The request names an amount the invoice already names, or none or zero for one that names
/// none.
pub fn amount(invoice: Option<Msat>, given: Option<Msat>) -> Result<Option<Msat>, AmountError> {
    match (invoice, given) {
        (None, None) => Err(AmountError::Missing),
        (None, Some(Msat(0))) => Err(AmountError::Zero),
        (None, Some(given)) => Ok(Some(given)),
        (Some(_), None) => Ok(None),
        (Some(invoice), Some(given)) => Err(AmountError::Given { invoice, given }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_invoice_that_names_its_amount_is_paid_that_amount() {
        assert_eq!(amount(Some(Msat(5)), None), Ok(None));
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
        assert_eq!(amount(None, Some(Msat(7))), Ok(Some(Msat(7))));
        assert_eq!(amount(None, None), Err(AmountError::Missing));
        assert_eq!(amount(None, Some(Msat(0))), Err(AmountError::Zero));
    }
}
