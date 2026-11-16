//! Spec 00, Fees the user sets: the limits a quote is checked against.

use std::fmt;

use crate::amount::{Msat, Ppm};

/// The most the user pays the LSP for inbound liquidity on one receive.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct LiquidityFeeLimits {
    pub max_proportional: Ppm,
    pub max_total: Msat,
}

/// The most the user pays in routing fees on one send.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MaxRoutingFee(pub Msat);

impl fmt::Display for MaxRoutingFee {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} of routing fees", self.0)
    }
}

/// Which of the user's limits sets an opening-fee cap.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Limit {
    Both,
    Rate,
    Total,
}

/// The highest LSPS2 `opening_fee` the user accepts on one receive, and the limit that sets it.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct OpeningFeeCap {
    fee: Msat,
    limit: Limit,
}

impl OpeningFeeCap {
    pub fn fee(&self) -> Msat {
        self.fee
    }

    pub fn limit(&self) -> Limit {
        self.limit
    }
}

impl fmt::Display for OpeningFeeCap {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let limit = match self.limit {
            Limit::Both => "both the rate and the total limit",
            Limit::Rate => "the rate limit applied to the amount",
            Limit::Total => "the total limit",
        };
        write!(f, "{}, set by {limit}", self.fee)
    }
}

impl LiquidityFeeLimits {
    /// The cap on a receive of `amount`, rounding the rate up as bLIP-52 does.
    pub fn opening_fee_cap(&self, amount: Msat) -> OpeningFeeCap {
        let by_rate =
            (u128::from(amount.0) * u128::from(self.max_proportional.0)).div_ceil(1_000_000);
        let (fee, limit) = match u64::try_from(by_rate).map(Msat) {
            Ok(fee) if fee < self.max_total => (fee, Limit::Rate),
            Ok(fee) if fee == self.max_total => (fee, Limit::Both),
            _ => (self.max_total, Limit::Total),
        };
        OpeningFeeCap { fee, limit }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// bLIP-52's Rust `compute_opening_fee`, "Computing The `opening_fee`".
    fn opening_fee(payment: Msat, min_fee: Msat, proportional: Ppm) -> Option<Msat> {
        payment
            .0
            .checked_mul(u64::from(proportional.0))
            .and_then(|fee| fee.checked_add(999_999))
            .and_then(|fee| fee.checked_div(1_000_000))
            .map(|fee| Msat(fee.max(min_fee.0)))
    }

    fn limits(max_proportional: u32, max_total: u64) -> LiquidityFeeLimits {
        LiquidityFeeLimits {
            max_proportional: Ppm(max_proportional),
            max_total: Msat(max_total),
        }
    }

    fn cap(limits: LiquidityFeeLimits, amount: u64) -> (Msat, Limit) {
        let cap = limits.opening_fee_cap(Msat(amount));
        (cap.fee(), cap.limit())
    }

    #[test]
    fn total_sets_the_cap_when_the_rate_allows_more() {
        assert_eq!(
            cap(limits(10_000, 5_000), 1_000_000),
            (Msat(5_000), Limit::Total)
        );
    }

    #[test]
    fn both_set_the_cap_on_a_tie() {
        assert_eq!(
            cap(limits(1_000, 1_000), 1_000_000),
            (Msat(1_000), Limit::Both)
        );
    }

    #[test]
    fn rate_applied_to_the_amount_sets_the_cap_when_lower() {
        assert_eq!(
            cap(limits(1_000, 5_000), 1_000_000),
            (Msat(1_000), Limit::Rate)
        );
    }

    #[test]
    fn rate_rounds_up_as_blip52_does() {
        assert_eq!(cap(limits(1, u64::MAX), 1), (Msat(1), Limit::Rate));
        assert_eq!(cap(limits(1, u64::MAX), 1_000_001), (Msat(2), Limit::Rate));
    }

    #[test]
    fn quote_at_the_rate_limit_is_within_the_cap() {
        let rate = Ppm(1_234);
        let limits = LiquidityFeeLimits {
            max_proportional: rate,
            max_total: Msat(u64::MAX),
        };
        for amount in [Msat(1), Msat(999_999), Msat(1_000_000), Msat(123_456_789)] {
            let fee = opening_fee(amount, Msat(0), rate).unwrap();
            let cap = limits.opening_fee_cap(amount).fee();
            assert!(fee <= cap, "{amount:?}: {fee:?} over {cap:?}");
        }
    }

    #[test]
    fn quote_within_the_rate_is_over_the_cap_once_its_min_fee_is() {
        let amount = Msat(1_000_000);
        let cap = limits(1_000, u64::MAX).opening_fee_cap(amount).fee();
        let at = opening_fee(amount, cap, Ppm(500)).unwrap();
        let over = opening_fee(amount, Msat(cap.0 + 1), Ppm(500)).unwrap();
        assert!(at <= cap && over > cap, "{at:?}, {over:?}, {cap:?}");
    }

    #[test]
    fn largest_amount_and_rate_cap_at_the_total() {
        assert_eq!(cap(limits(u32::MAX, 7), u64::MAX), (Msat(7), Limit::Total));
    }
}
