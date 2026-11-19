//! Spec 01, The API: an amount in millisatoshis, written as a decimal string.

use serde::{Serialize, Serializer};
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
}
