//! Spec 00, Constraints: amounts and rates are integers, the unit in the type. Spec 01, The
//! API: an amount on the wire is a string of decimal digits.

use std::fmt;
use std::num::NonZeroU64;
use std::str::FromStr;

/// An amount in millisatoshis, LSPS0's unit for amounts on the wire.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Msat(pub u64);

impl fmt::Display for Msat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} msat", self.0)
    }
}

/// A string that is not a count of millisatoshis.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NotMsat {
    /// Holds something besides decimal digits, or nothing.
    NotDigits(String),
    /// Counts more than a `u64` holds.
    TooLarge(String),
}

impl fmt::Display for NotMsat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotDigits(text) => write!(f, "{text:?} is not a string of decimal digits"),
            Self::TooLarge(text) => write!(f, "{text:?} millisatoshis is more than a u64 holds"),
        }
    }
}

impl std::error::Error for NotMsat {}

impl FromStr for Msat {
    type Err = NotMsat;

    /// Takes only decimal digits; `u64`'s parser alone would take a leading `+`.
    fn from_str(digits: &str) -> Result<Self, NotMsat> {
        if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(NotMsat::NotDigits(digits.to_string()));
        }
        // All digits, so only overflow fails the parse.
        digits
            .parse()
            .map(Msat)
            .map_err(|_| NotMsat::TooLarge(digits.to_string()))
    }
}

/// An amount in satoshis, the unit of on-chain amounts and channel values.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Sat(pub u64);

impl fmt::Display for Sat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} sat", self.0)
    }
}

impl From<Sat> for Msat {
    /// Saturates, though every bitcoin there will be fits in a `u64` of millisatoshis.
    fn from(sat: Sat) -> Self {
        Msat(sat.0.saturating_mul(1_000))
    }
}

/// An amount in satoshis that is not zero.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct NonZeroSat(pub NonZeroU64);

/// A rate in parts per million.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Ppm(pub u32);

impl Ppm {
    /// This share of `amount`, rounded up as bLIP-52 rounds a fee; saturates.
    pub fn of(self, amount: Msat) -> Msat {
        let share = (u128::from(amount.0) * u128::from(self.0)).div_ceil(1_000_000);
        Msat(u64::try_from(share).unwrap_or(u64::MAX))
    }
}

impl fmt::Display for Ppm {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ppm", self.0)
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn a_satoshi_displays_with_its_unit() {
        assert_eq!(Sat(0).to_string(), "0 sat");
        assert_eq!(Sat(435).to_string(), "435 sat");
    }

    #[test]
    fn an_amount_parses_from_decimal_digits_only() {
        assert_eq!("1000".parse(), Ok(Msat(1_000)));
        for refused in ["", "+1000", "-1", "1e3", " 1"] {
            assert_eq!(
                refused.parse::<Msat>(),
                Err(NotMsat::NotDigits(refused.to_string()))
            );
        }
    }

    #[test]
    fn a_share_rounds_up_and_saturates() {
        assert_eq!(Ppm(10_000).of(Msat(500_000)), Msat(5_000));
        assert_eq!(Ppm(10_000).of(Msat(500_001)), Msat(5_001));
        assert_eq!(Ppm(u32::MAX).of(Msat(u64::MAX)), Msat(u64::MAX));
    }

    #[test]
    fn an_amount_past_a_u64_is_too_large() {
        let text = "18446744073709551616";
        assert_eq!(
            text.parse::<Msat>(),
            Err(NotMsat::TooLarge(text.to_string()))
        );
    }

    /// Weighted toward rates up to 110%, whose share of any real amount fits a `u64`.
    fn any_rate() -> impl Strategy<Value = u32> {
        prop_oneof![3 => 0..=1_100_000_u32, 1 => any::<u32>()]
    }

    /// Weighted toward amounts up to every bitcoin there will be.
    fn any_msat() -> impl Strategy<Value = u64> {
        prop_oneof![3 => 0..=2_100_000_000_000_000_000_u64, 1 => any::<u64>()]
    }

    proptest! {
        #[test]
        fn every_count_of_millisatoshis_parses_back_from_its_digits(msat: u64) {
            prop_assert_eq!(msat.to_string().parse(), Ok(Msat(msat)));
        }

        #[test]
        fn digits_parse_to_their_value_or_are_too_large(digits in "[0-9]{1,38}") {
            let expected = u64::try_from(digits.parse::<u128>().unwrap())
                .map(Msat)
                .map_err(|_| NotMsat::TooLarge(digits.clone()));
            prop_assert_eq!(digits.parse::<Msat>(), expected);
        }

        #[test]
        fn text_with_anything_but_a_digit_is_refused(text in "[0-9]{0,4}[^0-9].{0,4}") {
            prop_assert_eq!(text.parse::<Msat>(), Err(NotMsat::NotDigits(text.clone())));
        }

        #[test]
        fn a_satoshi_is_a_thousand_millisatoshis_up_to_saturation(
            sat in prop_oneof![0..=u64::MAX / 1_000, any::<u64>()],
        ) {
            let exact = u128::from(sat) * 1_000;
            let msat = Msat::from(Sat(sat));
            prop_assert_eq!(u128::from(msat.0), exact.min(u128::from(u64::MAX)));
        }

        #[test]
        fn a_share_is_the_least_amount_covering_its_part_per_million(
            rate in any_rate(),
            amount in any_msat(),
        ) {
            let share = Ppm(rate).of(Msat(amount)).0;
            let part = u128::from(amount) * u128::from(rate);
            if share < u64::MAX {
                prop_assert!(u128::from(share) * 1_000_000 >= part);
            }
            prop_assert!(share == 0 || u128::from(share - 1) * 1_000_000 < part);
        }

        #[test]
        fn a_share_grows_with_its_rate_and_its_amount(
            rates in (any_rate(), any_rate()),
            amounts in (any_msat(), any_msat()),
        ) {
            let (rate, higher) = (Ppm(rates.0.min(rates.1)), Ppm(rates.0.max(rates.1)));
            let (amount, larger) = (Msat(amounts.0.min(amounts.1)), Msat(amounts.0.max(amounts.1)));
            prop_assert!(rate.of(amount) <= higher.of(amount));
            prop_assert!(rate.of(amount) <= rate.of(larger));
        }

        #[test]
        fn a_share_of_at_most_a_million_ppm_is_at_most_the_amount(
            rate in 0..=1_000_000_u32,
            amount in any_msat(),
        ) {
            prop_assert!(Ppm(rate).of(Msat(amount)) <= Msat(amount));
            prop_assert_eq!(Ppm(1_000_000).of(Msat(amount)), Msat(amount));
        }
    }
}
