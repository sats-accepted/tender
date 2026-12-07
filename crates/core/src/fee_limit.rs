//! Spec 00, Fee limits: the limits a quote is checked against.

use std::fmt;

use crate::amount::Msat;

/// The most the user pays the LSP for inbound liquidity on one receive.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct MaxLiquidityFee(pub Msat);

impl MaxLiquidityFee {
    /// The most a receive of `amount` pays: the limit, and less than the amount, as bLIP-52 has
    /// the LSP require.
    pub fn cap(self, amount: Msat) -> Msat {
        self.0.min(Msat(amount.0.saturating_sub(1)))
    }
}

impl Default for MaxLiquidityFee {
    /// 2,000 sat, lightning-kmp's absolute limit.
    fn default() -> Self {
        Self(Msat(2_000_000))
    }
}

impl fmt::Display for MaxLiquidityFee {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} of liquidity fees", self.0)
    }
}

/// The most the user pays in routing fees on one send.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MaxRoutingFee(pub Msat);

impl MaxRoutingFee {
    /// The limit on a send of `amount` that names none: 1% of it plus 50 sat, LDK's.
    pub fn default_for(amount: Msat) -> Self {
        Self(Msat(amount.0 / 100 + 50_000))
    }

    /// The limit on a send of `amount`: `given` if named, else `configured`, else the default.
    pub fn resolve(given: Option<Self>, configured: Option<Self>, amount: Msat) -> Self {
        given
            .or(configured)
            .unwrap_or_else(|| Self::default_for(amount))
    }
}

impl fmt::Display for MaxRoutingFee {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} of routing fees", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_limit_caps_a_receive_it_is_below() {
        assert_eq!(MaxLiquidityFee(Msat(1_000)).cap(Msat(50_000)), Msat(1_000));
    }

    #[test]
    fn a_receive_pays_less_than_its_amount() {
        assert_eq!(MaxLiquidityFee(Msat(2_000)).cap(Msat(1_000)), Msat(999));
    }

    #[test]
    fn the_liquidity_limit_defaults_to_2000_sat() {
        assert_eq!(MaxLiquidityFee::default(), MaxLiquidityFee(Msat(2_000_000)));
    }

    #[test]
    fn a_sends_own_routing_limit_overrides_the_configured_one() {
        let given = MaxRoutingFee(Msat(1_000));
        let configured = MaxRoutingFee(Msat(5_000));
        assert_eq!(
            MaxRoutingFee::resolve(Some(given), Some(configured), Msat(10_000_000)),
            given
        );
    }

    #[test]
    fn a_send_naming_no_routing_limit_takes_the_configured_one() {
        let configured = MaxRoutingFee(Msat(5_000));
        assert_eq!(
            MaxRoutingFee::resolve(None, Some(configured), Msat(10_000_000)),
            configured
        );
    }

    #[test]
    fn with_no_routing_limit_named_or_configured_the_default_applies() {
        assert_eq!(
            MaxRoutingFee::resolve(None, None, Msat(10_000_000)),
            MaxRoutingFee::default_for(Msat(10_000_000))
        );
    }

    #[test]
    fn the_routing_limit_defaults_to_1_percent_plus_50_sat() {
        assert_eq!(
            MaxRoutingFee::default_for(Msat(10_000_000)),
            MaxRoutingFee(Msat(150_000))
        );
        assert_eq!(
            MaxRoutingFee::default_for(Msat(1)),
            MaxRoutingFee(Msat(50_000))
        );
        assert_eq!(
            MaxRoutingFee::default_for(Msat(u64::MAX)),
            MaxRoutingFee(Msat(u64::MAX / 100 + 50_000))
        );
    }
}
