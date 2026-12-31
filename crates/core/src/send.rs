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

/// What a send of everything pays.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SendAllPlan {
    /// Whole satoshis, and with `max_fee` within the limit it was sized against.
    pub amount: Msat,
    pub max_fee: MaxRoutingFee,
    /// Whether the payee's maximum cut the amount short of everything.
    pub clamped: bool,
}

/// Why nothing can be sent as everything.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum SendAllError {
    /// `available` is what could be sent now. `required_balance` is the least limit that sends
    /// `min`, `None` past a `u64`.
    #[error("{available} can be sent, under the payee's minimum of {min}")]
    BelowMinimum {
        available: Msat,
        min: Msat,
        required_balance: Option<Msat>,
    },
    #[error("{limit} cannot be sent with {required_fee} held back")]
    InsufficientForFee {
        limit: Msat,
        required_fee: MaxRoutingFee,
    },
    #[error("no whole satoshi lies between {min} and {max}")]
    NoWholeSatInRange { min: Msat, max: Msat },
    #[error("less than one satoshi can be sent")]
    NothingToSend,
}

/// The largest whole-satoshi amount that, with its routing-fee limit, is within `limit`, the most
/// one payment can carry with its routing fees. The fee limit is `effective_max_fee` (the send's
/// own, else the configured one), else [`MaxRoutingFee::default_for`] the amount. `bounds` is the
/// least and most the payee takes.
///
/// # Errors
///
/// The fee limit leaves nothing, or what it leaves is under a satoshi or the payee's minimum, or
/// the payee's range holds no whole satoshi.
pub fn send_all_amount(
    limit: Msat,
    effective_max_fee: Option<MaxRoutingFee>,
    bounds: Option<(Msat, Msat)>,
) -> Result<SendAllPlan, SendAllError> {
    let least_fee = effective_max_fee.unwrap_or_else(|| MaxRoutingFee::default_for(Msat(0)));
    let left = limit
        .0
        .checked_sub(least_fee.0.0)
        .filter(|&left| left > 0)
        .ok_or(SendAllError::InsufficientForFee {
            limit,
            required_fee: least_fee,
        })?;
    // The default fee is 1% of the amount rounded down, so this is the most `amount` with
    // `amount + amount / 100 <= left`.
    let most = match effective_max_fee {
        None => left - (left + 1) / 101,
        Some(_) => left,
    };
    let whole = most - most % 1_000;
    let (amount, clamped) = match bounds {
        None => (whole, false),
        Some((min, max)) => {
            let max_whole = max.0 - max.0 % 1_000;
            if max_whole == 0 || max_whole < min.0 {
                return Err(SendAllError::NoWholeSatInRange { min, max });
            }
            let amount = whole.min(max_whole);
            if amount < min.0 {
                let required_balance = min.0.checked_next_multiple_of(1_000).and_then(|least| {
                    let fee = MaxRoutingFee::resolve(None, effective_max_fee, Msat(least));
                    least.checked_add(fee.0.0).map(Msat)
                });
                return Err(SendAllError::BelowMinimum {
                    available: Msat(amount),
                    min,
                    required_balance,
                });
            }
            (amount, whole > max_whole)
        }
    };
    if amount == 0 {
        return Err(SendAllError::NothingToSend);
    }
    Ok(SendAllPlan {
        amount: Msat(amount),
        max_fee: MaxRoutingFee::resolve(None, effective_max_fee, Msat(amount)),
        clamped,
    })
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

    fn plan(amount: u64, max_fee: u64, clamped: bool) -> SendAllPlan {
        SendAllPlan {
            amount: Msat(amount),
            max_fee: MaxRoutingFee(Msat(max_fee)),
            clamped,
        }
    }

    fn all(
        limit: u64,
        fee: Option<u64>,
        bounds: Option<(u64, u64)>,
    ) -> Result<SendAllPlan, SendAllError> {
        send_all_amount(
            Msat(limit),
            fee.map(|fee| MaxRoutingFee(Msat(fee))),
            bounds.map(|(min, max)| (Msat(min), Msat(max))),
        )
    }

    #[test]
    fn everything_leaves_the_default_fee_limit_of_what_is_sent() {
        // 1 000 000 sat sent holds back 10 050 sat.
        assert_eq!(
            all(1_010_050_000, None, None),
            Ok(plan(1_000_000_000, 10_050_000, false))
        );
    }

    #[test]
    fn a_configured_fee_limit_under_the_default_holds_back_only_itself() {
        assert_eq!(
            all(1_000_000, Some(1_000), None),
            Ok(plan(999_000, 1_000, false))
        );
        assert_eq!(all(1_000_999, Some(0), None), Ok(plan(1_000_000, 0, false)));
    }

    #[test]
    fn a_limit_the_fee_limit_takes_whole_sends_nothing() {
        for (limit, fee, required) in [(50_000, None, 50_000), (7, Some(7), 7)] {
            assert_eq!(
                all(limit, fee, None),
                Err(SendAllError::InsufficientForFee {
                    limit: Msat(limit),
                    required_fee: MaxRoutingFee(Msat(required)),
                })
            );
        }
        assert_eq!(all(50_999, None, None), Err(SendAllError::NothingToSend));
        assert_eq!(all(1_006, Some(7), None), Err(SendAllError::NothingToSend));
    }

    #[test]
    fn the_payees_maximum_clamps_to_a_whole_satoshi() {
        assert_eq!(
            all(100_000, Some(0), Some((1, 5_999))),
            Ok(plan(5_000, 0, true))
        );
        assert_eq!(
            all(5_000, Some(0), Some((1, 5_999))),
            Ok(plan(5_000, 0, false))
        );
    }

    #[test]
    fn a_range_holding_no_whole_satoshi_is_refused() {
        assert_eq!(
            all(100_000, Some(0), Some((0, 999))),
            Err(SendAllError::NoWholeSatInRange {
                min: Msat(0),
                max: Msat(999),
            })
        );
        assert_eq!(
            all(100_000, Some(0), Some((1_001, 1_999))),
            Err(SendAllError::NoWholeSatInRange {
                min: Msat(1_001),
                max: Msat(1_999),
            })
        );
    }

    #[test]
    fn a_balance_under_the_minimum_names_the_balance_that_would_do() {
        assert_eq!(
            all(100_000, None, Some((200_500, 900_000))),
            Err(SendAllError::BelowMinimum {
                available: Msat(49_000),
                min: Msat(200_500),
                required_balance: Some(Msat(253_010)),
            })
        );
        assert_eq!(
            all(253_010, None, Some((200_500, 900_000))),
            Ok(plan(201_000, 52_010, false))
        );
    }

    #[test]
    fn a_minimum_past_what_a_u64_holds_names_no_balance() {
        let max = u64::MAX - u64::MAX % 1_000;
        for min in [max, max - 1] {
            assert!(matches!(
                all(100_000, None, Some((min, u64::MAX))),
                Err(SendAllError::BelowMinimum {
                    required_balance: None,
                    ..
                })
            ));
        }
    }

    fn any_msat() -> impl Strategy<Value = u64> {
        prop_oneof![0..3_000_000u64, any::<u64>(), u64::MAX - 100_000..=u64::MAX]
    }

    proptest! {
        #[test]
        fn everything_is_the_most_whole_satoshis_that_fit(
            limit in any_msat(),
            fee in proptest::option::of(any_msat()),
        ) {
            let held = |amount: u64| {
                fee.map_or_else(
                    || u128::from(amount / 100) + 50_000,
                    u128::from,
                )
            };
            let together = |amount: u64| u128::from(amount) + held(amount);
            match all(limit, fee, None) {
                Ok(SendAllPlan { amount: Msat(amount), max_fee, clamped }) => {
                    prop_assert!(amount > 0 && amount % 1_000 == 0 && !clamped);
                    prop_assert_eq!(u128::from(max_fee.0.0), held(amount));
                    prop_assert!(together(amount) <= u128::from(limit));
                    if let Some(more) = amount.checked_add(1_000) {
                        prop_assert!(together(more) > u128::from(limit));
                    }
                }
                Err(SendAllError::InsufficientForFee { .. }) => {
                    prop_assert!(u128::from(limit) <= held(0));
                }
                Err(SendAllError::NothingToSend) => {
                    prop_assert!(together(1_000) > u128::from(limit));
                }
                Err(other) => prop_assert!(false, "{other:?} with no bounds"),
            }
        }

        #[test]
        fn everything_stays_in_the_payees_range_and_the_named_balance_suffices(
            limit in any_msat(),
            fee in proptest::option::of(any_msat()),
            min in prop_oneof![1..3_000_000u64, 1..=u64::MAX],
            width in any_msat(),
        ) {
            let bounds = Some((min, min.saturating_add(width)));
            let max = min.saturating_add(width);
            match all(limit, fee, bounds) {
                Ok(SendAllPlan { amount: Msat(amount), max_fee, .. }) => {
                    prop_assert!(min <= amount && amount <= max && amount % 1_000 == 0);
                    prop_assert!(
                        u128::from(amount) + u128::from(max_fee.0.0) <= u128::from(limit)
                    );
                }
                Err(SendAllError::BelowMinimum { required_balance: Some(required), .. }) => {
                    prop_assert!(required.0 > limit);
                    let enough = all(required.0, fee, bounds);
                    prop_assert!(enough.is_ok(), "{enough:?} at {required}");
                }
                Err(_) => {}
            }
        }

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
