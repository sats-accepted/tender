//! Spec 00, Liquidity and Fee limits: which of the LSP's quotes a receive buys, or why none.

use std::collections::BTreeSet;
use std::fmt;
use std::time::Duration;

use crate::amount::{Msat, Ppm};
use crate::fee_limit::MaxLiquidityFee;

/// The payment sizes a quote serves, both ends included.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct PaymentSizes {
    pub min: Msat,
    pub max: Msat,
}

impl PaymentSizes {
    fn contain(self, amount: Msat) -> bool {
        (self.min..=self.max).contains(&amount)
    }
}

impl fmt::Display for PaymentSizes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} to {}", self.min, self.max)
    }
}

/// What the LSP asks for inbound capacity: one entry of its `opening_fee_params_menu`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Quote {
    pub min_fee: Msat,
    pub proportional: Ppm,
    pub sizes: PaymentSizes,
    /// The longest an invoice it backs may last.
    pub longest_expiry: Duration,
}

impl Quote {
    /// bLIP-52's `opening_fee` for a payment of `amount`, which no `u64` overflow makes cheap.
    fn opening_fee(&self, amount: Msat) -> Msat {
        self.proportional.of(amount).max(self.min_fee)
    }
}

/// Why no quote is bought.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Refusal {
    /// No quote serves the amount.
    AmountOutsideSizes { sizes: BTreeSet<PaymentSizes> },
    /// No quote that serves the amount lasts as long as the invoice would.
    ExpiryTooLong { expiry: Duration, longest: Duration },
    /// The cheapest quote that serves the amount and lasts asks `fee`, over the receive's `limit`.
    FeeOverLimit {
        fee: Msat,
        limit: Msat,
        sizes: BTreeSet<PaymentSizes>,
    },
    /// The LSP quotes nothing that can back an invoice.
    NoQuotes,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AmountOutsideSizes { sizes } => {
                write!(f, "the LSP serves payments of {}", listed(sizes))
            }
            Self::ExpiryTooLong { expiry, longest } => write!(
                f,
                "the invoice would last {expiry:?}, and the LSP's quotes allow {longest:?}"
            ),
            Self::FeeOverLimit { fee, limit, sizes } => write!(
                f,
                "the LSP asks {fee}, over the limit of {limit}; it serves payments of {}",
                listed(sizes)
            ),
            Self::NoQuotes => write!(f, "the LSP quotes nothing that can back an invoice"),
        }
    }
}

impl std::error::Error for Refusal {}

fn listed(sizes: &BTreeSet<PaymentSizes>) -> String {
    sizes
        .iter()
        .map(PaymentSizes::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// The offer whose quote is the cheapest for a receive of `amount` on an invoice lasting
/// `expiry`.
///
/// # Errors
///
/// There is no offer, none serves the amount or lasts as long as the invoice, or the cheapest
/// asks more than `limit` allows.
pub fn choose<T>(
    amount: Msat,
    expiry: Duration,
    limit: MaxLiquidityFee,
    offers: Vec<(Quote, T)>,
) -> Result<T, Refusal> {
    if offers.is_empty() {
        return Err(Refusal::NoQuotes);
    }
    let sizes: BTreeSet<_> = offers.iter().map(|(quote, _)| quote.sizes).collect();
    let serving: Vec<_> = offers
        .into_iter()
        .filter(|(quote, _)| quote.sizes.contain(amount))
        .collect();
    let Some(longest) = serving.iter().map(|(quote, _)| quote.longest_expiry).max() else {
        return Err(Refusal::AmountOutsideSizes { sizes });
    };
    let (fee, offer) = serving
        .into_iter()
        .filter(|(quote, _)| quote.longest_expiry >= expiry)
        .map(|(quote, offer)| (quote.opening_fee(amount), offer))
        .min_by_key(|(fee, _)| *fee)
        .ok_or(Refusal::ExpiryTooLong { expiry, longest })?;
    let limit = limit.cap(amount);
    if fee > limit {
        Err(Refusal::FeeOverLimit { fee, limit, sizes })
    } else {
        Ok(offer)
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    const HOUR: Duration = Duration::from_secs(3_600);

    /// 1%, at least 1,000 msat, for payments of 10,000 to 1,000,000 msat, for an hour.
    const QUOTE: Quote = Quote {
        min_fee: Msat(1_000),
        proportional: Ppm(10_000),
        sizes: PaymentSizes {
            min: Msat(10_000),
            max: Msat(1_000_000),
        },
        longest_expiry: HOUR,
    };

    const LARGE: PaymentSizes = PaymentSizes {
        min: Msat(1_000_001),
        max: Msat(u64::MAX),
    };

    fn chosen(amount: u64, limit: u64, quotes: &[Quote]) -> Result<usize, Refusal> {
        let offers = quotes.iter().copied().zip(0..).collect();
        let limit = MaxLiquidityFee {
            proportional: Ppm(1_000_000),
            total: Some(Msat(limit)),
        };
        choose(Msat(amount), HOUR, limit, offers)
    }

    #[test]
    fn the_opening_fee_rounds_up_and_is_at_least_the_minimum() {
        assert_eq!(QUOTE.opening_fee(Msat(500_000)), Msat(5_000));
        assert_eq!(QUOTE.opening_fee(Msat(500_001)), Msat(5_001));
        assert_eq!(QUOTE.opening_fee(Msat(10_000)), Msat(1_000));
    }

    #[test]
    fn the_cheapest_quote_for_the_amount_is_chosen() {
        let flat = Quote {
            min_fee: Msat(3_000),
            proportional: Ppm(0),
            ..QUOTE
        };
        assert_eq!(chosen(200_000, 5_000, &[flat, QUOTE]), Ok(1));
        assert_eq!(chosen(500_000, 5_000, &[flat, QUOTE]), Ok(0));
    }

    #[test]
    fn a_fee_at_the_limit_is_paid_and_one_over_it_names_the_cheapest() {
        let dearer = Quote {
            proportional: Ppm(30_000),
            sizes: PaymentSizes {
                min: Msat(1),
                ..QUOTE.sizes
            },
            ..QUOTE
        };
        assert_eq!(chosen(500_000, 5_000, &[dearer, QUOTE]), Ok(1));
        assert_eq!(
            chosen(500_000, 4_999, &[dearer, QUOTE]),
            Err(Refusal::FeeOverLimit {
                fee: Msat(5_000),
                limit: Msat(4_999),
                sizes: [dearer.sizes, QUOTE.sizes].into(),
            })
        );
    }

    #[test]
    fn a_quote_at_the_default_2_percent_is_bought_at_any_rounding() {
        let quote = |proportional| Quote {
            min_fee: Msat(0),
            proportional: Ppm(proportional),
            ..QUOTE
        };
        let chosen = |amount, proportional| {
            let offers = vec![(quote(proportional), ())];
            choose(Msat(amount), HOUR, MaxLiquidityFee::default(), offers)
        };
        for amount in 500_000..500_050 {
            assert_eq!(chosen(amount, 20_000), Ok(()), "{amount}");
        }
        assert!(matches!(
            chosen(500_000, 20_001),
            Err(Refusal::FeeOverLimit { .. })
        ));
    }

    #[test]
    fn a_fee_of_the_whole_amount_is_refused_within_the_limit() {
        let dear = Quote {
            min_fee: Msat(10_000),
            ..QUOTE
        };
        assert_eq!(
            chosen(10_000, 50_000, &[dear]),
            Err(Refusal::FeeOverLimit {
                fee: Msat(10_000),
                limit: Msat(9_999),
                sizes: [QUOTE.sizes].into(),
            })
        );
    }

    #[test]
    fn the_sizes_include_both_ends() {
        assert_eq!(chosen(10_000, 10_000, &[QUOTE]), Ok(0));
        assert_eq!(chosen(1_000_000, 10_000, &[QUOTE]), Ok(0));
    }

    #[test]
    fn an_amount_outside_every_quotes_sizes_names_them_each_once() {
        assert_eq!(
            chosen(9_999, 10_000, &[QUOTE, QUOTE]),
            Err(Refusal::AmountOutsideSizes {
                sizes: [QUOTE.sizes].into()
            })
        );
    }

    #[test]
    fn a_fee_past_a_u64_is_over_any_limit() {
        let large = Quote {
            proportional: Ppm(u32::MAX),
            sizes: LARGE,
            ..QUOTE
        };
        let amount = u64::MAX - 1;
        assert_eq!(
            chosen(amount, u64::MAX, &[large]),
            Err(Refusal::FeeOverLimit {
                fee: Msat(u64::MAX),
                limit: Msat(amount - 1),
                sizes: [LARGE].into(),
            })
        );
    }

    #[test]
    fn a_quote_the_invoice_outlasts_is_passed_over_for_a_dearer_one() {
        let short = Quote {
            min_fee: Msat(0),
            proportional: Ppm(0),
            longest_expiry: HOUR / 2,
            ..QUOTE
        };
        assert_eq!(chosen(500_000, 5_000, &[short, QUOTE]), Ok(1));
    }

    #[test]
    fn an_invoice_that_outlasts_every_quote_for_the_amount_names_the_longest() {
        let lasting = |longest_expiry| Quote {
            longest_expiry,
            ..QUOTE
        };
        let other_sizes = Quote {
            sizes: LARGE,
            ..QUOTE
        };
        let quotes = [lasting(HOUR / 3), lasting(HOUR / 2), other_sizes];
        assert_eq!(
            chosen(500_000, 5_000, &quotes),
            Err(Refusal::ExpiryTooLong {
                expiry: HOUR,
                longest: HOUR / 2,
            })
        );
    }

    #[test]
    fn an_empty_menu_quotes_nothing() {
        assert_eq!(chosen(500_000, 5_000, &[]), Err(Refusal::NoQuotes));
    }

    /// Amounts, sizes, fees and expiries in ranges that overlap, so every outcome is reached.
    fn any_quote() -> impl Strategy<Value = Quote> {
        (
            0..20_000_u64,
            0..50_000_u32,
            (0..2_000_000_u64, 0..2_000_000_u64),
            0..7_200_u64,
        )
            .prop_map(|(min_fee, proportional, (one, other), expiry)| Quote {
                min_fee: Msat(min_fee),
                proportional: Ppm(proportional),
                sizes: PaymentSizes {
                    min: Msat(one.min(other)),
                    max: Msat(one.max(other)),
                },
                longest_expiry: Duration::from_secs(expiry),
            })
    }

    fn any_limit() -> impl Strategy<Value = MaxLiquidityFee> {
        (0..50_000_u32, proptest::option::of(0..20_000_u64)).prop_map(|(proportional, total)| {
            MaxLiquidityFee {
                proportional: Ppm(proportional),
                total: total.map(Msat),
            }
        })
    }

    /// Whether `sizes` serves `amount`, both ends included.
    fn serves(sizes: PaymentSizes, amount: Msat) -> bool {
        sizes.min <= amount && amount <= sizes.max
    }

    /// bLIP-52's `opening_fee`, by its reference routine's `+ 999999` and `/ 1000000`, or the
    /// largest `u64` past one.
    #[expect(
        clippy::manual_div_ceil,
        reason = "the routine as bLIP-52 writes it, not Ppm::of's"
    )]
    fn blip52_fee(quote: &Quote, amount: Msat) -> Msat {
        let share = (u128::from(amount.0) * u128::from(quote.proportional.0) + 999_999) / 1_000_000;
        Msat(u64::try_from(share).map_or(u64::MAX, |share| share.max(quote.min_fee.0)))
    }

    /// `near` three times in seven, else either end of `T` or any.
    fn edgy<T>(near: impl Strategy<Value = T>, low: T, high: T) -> impl Strategy<Value = T>
    where
        T: Arbitrary + Clone + std::fmt::Debug,
    {
        prop_oneof![3 => near, 1 => Just(low), 1 => Just(high), 2 => any::<T>()]
    }

    fn any_sizes() -> impl Strategy<Value = PaymentSizes> {
        let end = || edgy(0..20_u64, 0, u64::MAX);
        (end(), end()).prop_map(|(min, max)| PaymentSizes {
            min: Msat(min),
            max: Msat(max),
        })
    }

    /// A receive, often at a quote's sizes' ends, longest expiry or fee; else small or wide.
    fn any_receive() -> impl Strategy<Value = (Msat, Duration, MaxLiquidityFee, Vec<Quote>)> {
        let quotes = |len| proptest::collection::vec(any_quote(), len);
        let near = || {
            (0..2_000_000_u64, 0..7_200_u64, any_limit()).prop_map(|(amount, expiry, limit)| {
                (Msat(amount), Duration::from_secs(expiry), limit)
            })
        };
        let edge = (
            near(),
            any::<proptest::sample::Index>(),
            0..3_u8,
            any::<bool>(),
            any::<bool>(),
            quotes(1..6),
        )
            .prop_map(
                |((amount, expiry, limit), index, end, lasting, at_fee, quotes)| {
                    let quote = quotes[index.index(quotes.len())];
                    let amount = match end {
                        0 => quote.sizes.min,
                        1 => quote.sizes.max,
                        _ => amount,
                    };
                    let expiry = if lasting {
                        quote.longest_expiry
                    } else {
                        expiry
                    };
                    let limit = if at_fee {
                        MaxLiquidityFee {
                            proportional: Ppm(1_000_000),
                            total: Some(blip52_fee(&quote, amount)),
                        }
                    } else {
                        limit
                    };
                    (amount, expiry, limit, quotes)
                },
            );
        let wide_quote = (any::<(u64, u32, Duration)>(), any_sizes()).prop_map(
            |((min_fee, proportional, longest_expiry), sizes)| Quote {
                min_fee: Msat(min_fee),
                proportional: Ppm(proportional),
                sizes,
                longest_expiry,
            },
        );
        let wide = (
            any::<(u64, Duration, u32, Option<u64>)>(),
            proptest::collection::vec(wide_quote, 0..6),
        )
            .prop_map(|((amount, expiry, proportional, total), quotes)| {
                let limit = MaxLiquidityFee {
                    proportional: Ppm(proportional),
                    total: total.map(Msat),
                };
                (Msat(amount), expiry, limit, quotes)
            });
        let near = (near(), quotes(0..6))
            .prop_map(|((amount, expiry, limit), quotes)| (amount, expiry, limit, quotes));
        prop_oneof![2 => near, 3 => edge, 1 => wide]
    }

    proptest! {
        #[test]
        fn a_quotes_sizes_serve_an_amount_from_its_min_to_its_max(
            sizes in any_sizes(),
            amount in edgy(0..20_u64, 0, u64::MAX),
        ) {
            let amount = Msat(amount);
            prop_assert_eq!(sizes.contain(amount), serves(sizes, amount));
            if sizes.min <= sizes.max {
                prop_assert!(sizes.contain(sizes.min) && sizes.contain(sizes.max));
            }
        }

        #[test]
        fn the_opening_fee_is_blip52s_or_past_any_limit(
            min_fee in edgy(0..20_000_u64, 0, u64::MAX),
            proportional in edgy(0..50_000_u32, 0, u32::MAX),
            amount in edgy(0..2_000_000_u64, 0, u64::MAX),
        ) {
            let quote = Quote { min_fee: Msat(min_fee), proportional: Ppm(proportional), ..QUOTE };
            prop_assert_eq!(quote.opening_fee(Msat(amount)), blip52_fee(&quote, Msat(amount)));
        }

        #[test]
        fn a_receive_buys_the_cheapest_quote_that_serves_and_lasts_or_says_why_none(
            (amount, expiry, limit, quotes) in any_receive(),
        ) {
            let offers = quotes.iter().copied().zip(0..).collect();
            let all_sizes: BTreeSet<_> = quotes.iter().map(|quote| quote.sizes).collect();
            let serving: Vec<_> =
                quotes.iter().filter(|quote| serves(quote.sizes, amount)).collect();
            let fees: Vec<_> = serving
                .iter()
                .filter(|quote| quote.longest_expiry >= expiry)
                .map(|quote| blip52_fee(quote, amount))
                .collect();
            let cheapest = fees.iter().min().copied();
            match choose(amount, expiry, limit, offers) {
                Err(Refusal::AmountOutsideSizes { sizes }) => {
                    prop_assert!(!quotes.is_empty() && serving.is_empty());
                    prop_assert_eq!(sizes, all_sizes);
                }
                Err(Refusal::ExpiryTooLong { expiry: refused, longest }) => {
                    prop_assert_eq!(refused, expiry);
                    prop_assert!(fees.is_empty());
                    let lasting = serving.iter().map(|quote| quote.longest_expiry).max();
                    prop_assert_eq!(Some(longest), lasting);
                    prop_assert!(longest < expiry);
                }
                Err(Refusal::FeeOverLimit { fee, limit: cap, sizes }) => {
                    prop_assert_eq!(Some(fee), cheapest);
                    prop_assert_eq!(cap, limit.cap(amount));
                    prop_assert!(fee > cap);
                    prop_assert_eq!(sizes, all_sizes);
                }
                Err(Refusal::NoQuotes) => prop_assert!(quotes.is_empty()),
                Ok(index) => {
                    let bought = quotes[index];
                    prop_assert!(serves(bought.sizes, amount));
                    prop_assert!(bought.longest_expiry >= expiry);
                    prop_assert_eq!(Some(blip52_fee(&bought, amount)), cheapest);
                    prop_assert!(blip52_fee(&bought, amount) <= limit.cap(amount));
                }
            }
        }

        #[test]
        fn a_looser_limit_buys_the_same_quote_a_tighter_one_buys(
            amount in 0..2_000_000_u64,
            expiry in 0..7_200_u64,
            limit in any_limit(),
            more in (0..50_000_u32, proptest::option::of(0..20_000_u64)),
            quotes in proptest::collection::vec(any_quote(), 0..6),
        ) {
            let (amount, expiry) = (Msat(amount), Duration::from_secs(expiry));
            let looser = MaxLiquidityFee {
                proportional: Ppm(limit.proportional.0 + more.0),
                total: limit.total.zip(more.1).map(|(total, more)| Msat(total.0 + more)),
            };
            let offers = || quotes.iter().copied().zip(0..).collect::<Vec<(Quote, usize)>>();
            if let Ok(bought) = choose(amount, expiry, limit, offers()) {
                prop_assert_eq!(choose(amount, expiry, looser, offers()), Ok(bought));
            }
        }
    }
}
