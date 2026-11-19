//! Spec 01, The API: an amount in millisatoshis, written as a decimal string.

use std::fmt;

use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use utoipa::ToSchema;
use wallet_core::amount::Msat;

/// Integer millisatoshis as a decimal string: a JSON number is exact only to 2^53.
#[derive(ToSchema)]
#[schema(as = Msat, value_type = String, pattern = "^[0-9]+$", example = "1000")]
pub struct MsatString(pub Msat);

impl Serialize for MsatString {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&self.0.0)
    }
}

impl<'de> Deserialize<'de> for MsatString {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_str(Digits)
    }
}

/// Takes only a string of decimal digits; `u64`'s parser alone would take a leading `+`.
struct Digits;

impl Visitor<'_> for Digits {
    type Value = MsatString;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("millisatoshis as a string of decimal digits")
    }

    fn visit_str<E: de::Error>(self, digits: &str) -> Result<Self::Value, E> {
        if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(E::invalid_value(de::Unexpected::Str(digits), &self));
        }
        digits
            .parse()
            .map(|msat| MsatString(Msat(msat)))
            .map_err(|_| E::invalid_value(de::Unexpected::Str(digits), &self))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_amount_is_a_decimal_string_exact_past_two_to_the_53() {
        let amount = MsatString(Msat(2_100_000_000_000_000_000));
        assert_eq!(
            serde_json::to_string(&amount).unwrap(),
            "\"2100000000000000000\""
        );
    }

    #[test]
    fn an_amount_reads_only_from_a_string_of_digits() {
        let read = |json| serde_json::from_str::<MsatString>(json).map(|amount| amount.0);
        assert_eq!(read("\"1000\"").unwrap(), Msat(1_000));
        for refused in [
            "1000",
            "\"+1000\"",
            "\"-1\"",
            "\"1e3\"",
            "\"\"",
            "\"18446744073709551616\"",
        ] {
            assert!(read(refused).is_err(), "{refused}");
        }
    }
}
