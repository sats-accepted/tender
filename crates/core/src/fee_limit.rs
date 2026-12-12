//! Spec 00, Fee limits: the limits a quote is checked against.

use std::fmt;

use crate::amount::{Msat, Ppm};

/// The most the user pays the LSP for inbound liquidity on one receive: both limits hold.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct MaxLiquidityFee {
    /// The share of the amount received.
    pub proportional: Ppm,
    pub total: Option<Msat>,
}

impl MaxLiquidityFee {
    /// The most a receive of `amount` pays: within both limits, and less than the amount, as
    /// bLIP-52 has the LSP require.
    pub fn cap(self, amount: Msat) -> Msat {
        let below_amount = Msat(amount.0.saturating_sub(1));
        let share = self.proportional.of(amount).min(below_amount);
        self.total.map_or(share, |total| total.min(share))
    }
}

impl Default for MaxLiquidityFee {
    /// 2% of the amount, with no total.
    fn default() -> Self {
        Self {
            proportional: Ppm(20_000),
            total: None,
        }
    }
}

impl fmt::Display for MaxLiquidityFee {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} of a receive", self.proportional)?;
        self.total
            .map_or(Ok(()), |total| write!(f, " or {total}, the smaller,"))?;
        write!(f, " in liquidity fees")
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
    use proptest::prelude::*;

    use super::*;

    fn limit(proportional: u32, total: Option<u64>) -> MaxLiquidityFee {
        MaxLiquidityFee {
            proportional: Ppm(proportional),
            total: total.map(Msat),
        }
    }

    #[test]
    fn both_liquidity_limits_hold_when_both_are_set() {
        let both = limit(20_000, Some(1_000));
        assert_eq!(both.cap(Msat(40_000)), Msat(800));
        assert_eq!(both.cap(Msat(60_000)), Msat(1_000));
    }

    #[test]
    fn a_receive_pays_less_than_its_amount() {
        assert_eq!(limit(1_000_000, None).cap(Msat(1_000)), Msat(999));
        assert_eq!(limit(1_000_000, Some(2_000)).cap(Msat(1_000)), Msat(999));
    }

    #[test]
    fn the_liquidity_limit_defaults_to_2_percent_with_no_total() {
        assert_eq!(MaxLiquidityFee::default(), limit(20_000, None));
        assert_eq!(
            MaxLiquidityFee::default().cap(Msat(10_000_000_000)),
            Msat(200_000_000)
        );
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

    fn any_limit() -> impl Strategy<Value = MaxLiquidityFee> {
        let proportional = prop_oneof![3 => 0..=1_100_000_u32, 1 => any::<u32>()];
        (proportional, any::<Option<u64>>())
            .prop_map(|(proportional, total)| limit(proportional, total))
    }

    proptest! {
        #[test]
        fn the_liquidity_cap_is_the_largest_fee_within_both_limits_and_below_the_amount(
            limit in any_limit(),
            amount: u64,
        ) {
            let amount = Msat(amount);
            let within = |fee: Msat| {
                (fee < amount || fee == Msat(0))
                    && fee <= limit.proportional.of(amount)
                    && limit.total.is_none_or(|total| fee <= total)
            };
            let cap = limit.cap(amount);
            prop_assert!(within(cap));
            prop_assert!(!within(Msat(cap.0 + 1)));
        }

        #[test]
        fn a_looser_liquidity_limit_never_caps_a_receive_lower(
            limit in any_limit(),
            more: (u32, u64),
            amount: u64,
        ) {
            let looser = MaxLiquidityFee {
                proportional: Ppm(limit.proportional.0.saturating_add(more.0)),
                total: limit.total.map(|total| Msat(total.0.saturating_add(more.1))),
            };
            let unbounded = MaxLiquidityFee { total: None, ..limit };
            prop_assert!(limit.cap(Msat(amount)) <= looser.cap(Msat(amount)));
            prop_assert!(limit.cap(Msat(amount)) <= unbounded.cap(Msat(amount)));
        }

        #[test]
        fn a_larger_receive_is_never_capped_lower(limit in any_limit(), amounts: (u64, u64)) {
            let (amount, larger) = (amounts.0.min(amounts.1), amounts.0.max(amounts.1));
            prop_assert!(limit.cap(Msat(amount)) <= limit.cap(Msat(larger)));
        }

        #[test]
        fn a_routing_limit_is_the_named_one_else_the_configured_one_else_the_default(
            given: u64,
            configured: Option<u64>,
            amount: u64,
        ) {
            let given = MaxRoutingFee(Msat(given));
            let configured = configured.map(|fee| MaxRoutingFee(Msat(fee)));
            let amount = Msat(amount);
            prop_assert_eq!(MaxRoutingFee::resolve(Some(given), configured, amount), given);
            let fallback = configured.unwrap_or_else(|| MaxRoutingFee::default_for(amount));
            prop_assert_eq!(MaxRoutingFee::resolve(None, configured, amount), fallback);
        }

        #[test]
        fn the_default_routing_limit_is_50_sat_over_1_percent_of_the_amount_rounded_down(
            amount in prop_oneof![0..1_000_u64, any::<u64>()],
        ) {
            let MaxRoutingFee(Msat(limit)) = MaxRoutingFee::default_for(Msat(amount));
            let share = u128::from(limit.checked_sub(50_000).expect("at least 50 sat"));
            prop_assert!(share * 100 <= u128::from(amount));
            prop_assert!(u128::from(amount) < (share + 1) * 100);
        }
    }
}
