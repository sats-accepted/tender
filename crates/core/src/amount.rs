//! Spec 00, Constraints: amounts and rates are integers, the unit in the type. Spec 01, The
//! API: an amount on the wire is a string of decimal digits.

use std::fmt;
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

impl From<Sat> for Msat {
    /// Saturates, though every bitcoin there will be fits in a `u64` of millisatoshis.
    fn from(sat: Sat) -> Self {
        Msat(sat.0.saturating_mul(1_000))
    }
}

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
    use super::*;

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
}
