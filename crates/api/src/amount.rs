//! Spec 01, The API: amounts in millisatoshis, unsigned and signed, written as decimal strings.

use std::fmt;

use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use tender_core::activity::SignedMsat;
use tender_core::amount::Msat;

/// Integer millisatoshis as a decimal string: a JSON number is exact only to 2^53.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(
    feature = "openapi",
    schema(as = Msat, value_type = String, pattern = "^[0-9]+$", example = "1000")
)]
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

struct Digits;

impl Visitor<'_> for Digits {
    type Value = MsatString;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("millisatoshis as a string of decimal digits")
    }

    fn visit_str<E: de::Error>(self, digits: &str) -> Result<Self::Value, E> {
        digits.parse().map(MsatString).map_err(E::custom)
    }
}

/// A signed change in millisatoshis as a decimal string, with a leading `-` when negative.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[cfg_attr(
    feature = "openapi",
    schema(as = SignedMsat, value_type = String, pattern = "^(0|-?[1-9][0-9]*)$", example = "-1000")
)]
pub struct SignedMsatString(pub SignedMsat);

impl Serialize for SignedMsatString {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(&self.0.0)
    }
}

impl<'de> Deserialize<'de> for SignedMsatString {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_str(SignedDigits)
    }
}

struct SignedDigits;

impl Visitor<'_> for SignedDigits {
    type Value = SignedMsatString;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            "millisatoshis as a string of decimal digits with no leading zero, `-` before a negative one",
        )
    }

    fn visit_str<E: de::Error>(self, text: &str) -> Result<Self::Value, E> {
        let digits = text.strip_prefix('-').unwrap_or(text);
        // `i128::from_str` also takes a leading `+`.
        let leading_zero = digits.starts_with('0') && text != "0";
        if digits.is_empty() || leading_zero || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(E::invalid_value(de::Unexpected::Str(text), &self));
        }
        text.parse()
            .map(|msat| SignedMsatString(SignedMsat(msat)))
            .map_err(E::custom)
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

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
    fn an_amount_reads_from_a_string_and_says_why_one_is_refused() {
        let read = |json| serde_json::from_str::<MsatString>(json).map(|amount| amount.0);
        assert_eq!(read("\"1000\"").unwrap(), Msat(1_000));
        assert!(read("1000").is_err());
        let refused = read("\"18446744073709551616\"").unwrap_err().to_string();
        assert!(refused.contains("more than a u64 holds"), "{refused}");
    }

    #[test]
    fn a_signed_amount_is_refused_unless_it_is_digits_with_an_optional_minus() {
        for refused in [
            "\"\"",
            "\"-\"",
            "\"+1\"",
            "\"--1\"",
            "\"1.5\"",
            "-1",
            "\"-0\"",
            "\"00\"",
            "\"01\"",
            "\"-01\"",
            "\" 1\"",
            "\"1 \"",
            // One past `i128::MAX` and one under `i128::MIN`.
            "\"170141183460469231731687303715884105728\"",
            "\"-170141183460469231731687303715884105729\"",
        ] {
            assert!(
                serde_json::from_str::<SignedMsatString>(refused).is_err(),
                "{refused}"
            );
        }
    }

    proptest! {
        #[test]
        fn every_signed_amount_round_trips_through_its_decimal_string(msat: i128) {
            let json = serde_json::to_string(&SignedMsatString(SignedMsat(msat))).unwrap();
            prop_assert_eq!(&json, &format!("\"{msat}\""));
            let read = serde_json::from_str::<SignedMsatString>(&json).unwrap();
            prop_assert_eq!(read.0, SignedMsat(msat));
        }

        #[test]
        fn every_amount_round_trips_through_its_decimal_string(msat: u64) {
            let json = serde_json::to_string(&MsatString(Msat(msat))).unwrap();
            prop_assert_eq!(&json, &format!("\"{msat}\""));
            let read = serde_json::from_str::<MsatString>(&json).unwrap();
            prop_assert_eq!(read.0, Msat(msat));
        }

        #[test]
        fn a_string_reads_as_an_amount_exactly_when_it_parses_as_one(text in "[0-9]{0,22}|.{0,8}") {
            let json = serde_json::to_string(&text).unwrap();
            let read = serde_json::from_str::<MsatString>(&json).map(|amount| amount.0);
            prop_assert_eq!(read.ok(), text.parse::<Msat>().ok());
        }

        #[test]
        fn a_json_number_is_never_an_amount(msat: u64) {
            prop_assert!(serde_json::from_str::<MsatString>(&msat.to_string()).is_err());
        }
    }
}
