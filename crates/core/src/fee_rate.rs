//! Spec 03, Fee rate: whole sat/vB rates on surfaces, sat/kWu rates in the core with LDK's floor,
//! the splice-in, on-chain send and close fee-rate limits, and bid resolution.

use std::fmt;
use std::str::FromStr;

use crate::amount::Sat;

/// An on-chain fee rate on a surface, in whole satoshis per virtual byte: at least 1 sat/vB.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct SatPerVb(u64);

/// A fee rate of zero sat/vB, below the 1 sat/vB minimum.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SatPerVbZero;

impl fmt::Display for SatPerVbZero {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "fee rate must be at least {} sat/vB", SatPerVb::MIN)
    }
}

impl std::error::Error for SatPerVbZero {}

/// A string that is not a whole-sat/vB fee rate of at least 1 sat/vB.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NotSatPerVb {
    /// Holds something besides decimal digits, or nothing.
    NotDigits(String),
    /// Counts more than a `u64` holds.
    TooLarge(String),
    /// Zero, below the 1 sat/vB minimum.
    Zero,
}

impl fmt::Display for NotSatPerVb {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotDigits(text) => write!(f, "{text:?} is not a string of decimal digits"),
            Self::TooLarge(text) => write!(f, "{text:?} sat/vB is more than a u64 holds"),
            Self::Zero => SatPerVbZero.fmt(f),
        }
    }
}

impl std::error::Error for NotSatPerVb {}

impl SatPerVb {
    /// Lowest on-chain fee rate a surface accepts, in sat/vB.
    pub const MIN: u64 = 1;

    /// # Errors
    ///
    /// Returns [`SatPerVbZero`] when `sat_per_vb` is zero.
    pub const fn new(sat_per_vb: u64) -> Result<Self, SatPerVbZero> {
        if sat_per_vb < Self::MIN {
            Err(SatPerVbZero)
        } else {
            Ok(Self(sat_per_vb))
        }
    }

    pub const fn get(self) -> u64 {
        self.0
    }
}

impl fmt::Display for SatPerVb {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} sat/vB", self.0)
    }
}

impl FromStr for SatPerVb {
    type Err = NotSatPerVb;

    /// Takes only decimal digits; `u64`'s parser alone would take a leading `+`.
    fn from_str(digits: &str) -> Result<Self, NotSatPerVb> {
        if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(NotSatPerVb::NotDigits(digits.to_string()));
        }
        // All digits, so only overflow fails the parse.
        let value: u64 = digits
            .parse()
            .map_err(|_| NotSatPerVb::TooLarge(digits.to_string()))?;
        Self::new(value).map_err(|SatPerVbZero| NotSatPerVb::Zero)
    }
}

/// An on-chain fee rate in satoshis per 1,000 weight units, at least LDK's floor of 253 sat/kWu.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct FeeRate(u64);

impl FeeRate {
    // rust-lightning 8653ce2e1, lightning/src/chain/chaininterface.rs:373 (FEERATE_FLOOR_SATS_PER_KW).
    pub const LDK_FLOOR_SAT_PER_KWU: u64 = 253;
    pub const SAT_PER_KWU_PER_SAT_PER_VB: u64 = 250;

    /// Raises `sat_per_kwu` to [`Self::LDK_FLOOR_SAT_PER_KWU`] when below it.
    pub const fn from_sat_per_kwu(sat_per_kwu: u64) -> Self {
        if sat_per_kwu < Self::LDK_FLOOR_SAT_PER_KWU {
            Self(Self::LDK_FLOOR_SAT_PER_KWU)
        } else {
            Self(sat_per_kwu)
        }
    }

    pub const fn sat_per_kwu(self) -> u64 {
        self.0
    }

    /// Whole sat/vB rounded up so a shown estimate is never below what would be paid (spec 03).
    pub const fn sat_per_vb_ceil(self) -> SatPerVb {
        SatPerVb(self.0.div_ceil(Self::SAT_PER_KWU_PER_SAT_PER_VB))
    }

    /// Fee in satoshis for `weight_wu` weight units, rounded up; saturates.
    pub fn fee(self, weight_wu: u64) -> Sat {
        // bitcoin-units 0.1.101, src/fee_rate.rs:138-140: ceil((sat_per_kwu * wu) / 1000).
        let sats = (u128::from(self.0) * u128::from(weight_wu)).div_ceil(1_000);
        Sat(u64::try_from(sats).unwrap_or(u64::MAX))
    }
}

impl From<SatPerVb> for FeeRate {
    /// Converts sat/vB to sat/kWu at 250 sat/kWu per sat/vB, raised to LDK's 253 sat/kWu floor;
    /// saturates on overflow.
    fn from(rate: SatPerVb) -> Self {
        Self::from_sat_per_kwu(rate.0.saturating_mul(Self::SAT_PER_KWU_PER_SAT_PER_VB))
    }
}

impl fmt::Display for FeeRate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} sat/kWu", self.0)
    }
}

macro_rules! fee_rate_limit {
    ($(#[$doc:meta])* $name:ident = $default:literal) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
        pub struct $name(pub SatPerVb);

        impl $name {
            /// Spec 03, Fee rate.
            pub const DEFAULT: Self = Self(SatPerVb($default));
        }

        impl Default for $name {
            fn default() -> Self {
                Self::DEFAULT
            }
        }

        impl FromStr for $name {
            type Err = NotSatPerVb;

            fn from_str(digits: &str) -> Result<Self, NotSatPerVb> {
                digits.parse().map(Self)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.fmt(f)
            }
        }

        impl From<$name> for FeeRate {
            fn from(limit: $name) -> Self {
                Self::from(limit.0)
            }
        }
    };
}

fee_rate_limit!(
    /// The highest fee rate the wallet's force-close and its claims pay, outside the exception for
    /// claimed HTLCs (spec 00, Fee limits); defaults to 25 sat/vB.
    MaxCloseFeeRate = 25
);

fee_rate_limit!(
    /// The highest on-chain fee rate an automatic splice-in bids; defaults to 25 sat/vB.
    MaxSpliceInFeeRate = 25
);

fee_rate_limit!(
    /// The highest on-chain fee rate a send that names none bids; defaults to 15 sat/vB.
    MaxOnchainSendFeeRate = 15
);

/// A resolved on-chain fee rate carrying its origin (spec 03, Fee rate).
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ResolvedRate {
    Estimate(FeeRate),
    Named(SatPerVb),
}

impl ResolvedRate {
    pub fn fee_rate(self) -> FeeRate {
        match self {
            Self::Estimate(rate) => rate,
            Self::Named(rate) => FeeRate::from(rate),
        }
    }

    pub const fn sat_per_vb(self) -> SatPerVb {
        match self {
            Self::Estimate(rate) => rate.sat_per_vb_ceil(),
            Self::Named(rate) => rate,
        }
    }
}

impl fmt::Display for ResolvedRate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.sat_per_vb().fmt(f)
    }
}

/// The resolved on-chain fee-rate bid for a splice or send.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Bid<L> {
    /// No rate was named, and LDK's estimate is within the limit.
    Estimate(FeeRate),
    /// A rate named by the caller, with no limit check; keeps the given whole sat/vB.
    Named(SatPerVb),
    /// No rate was named, and LDK's estimate is over the limit.
    OverLimit { estimate: FeeRate, limit: L },
}

impl<L: Copy> Bid<L> {
    /// Resolves `named` without a limit check when given, else `estimate` if at most `limit`,
    /// else [`Self::OverLimit`].
    pub fn resolve(named: Option<SatPerVb>, estimate: FeeRate, limit: L) -> Self
    where
        L: Into<FeeRate>,
    {
        if let Some(named) = named {
            return Self::Named(named);
        }
        if estimate > limit.into() {
            Self::OverLimit { estimate, limit }
        } else {
            Self::Estimate(estimate)
        }
    }

    /// The resolved rate with its origin, or `None` when [`Self::OverLimit`].
    pub const fn resolved(self) -> Option<ResolvedRate> {
        match self {
            Self::Estimate(rate) => Some(ResolvedRate::Estimate(rate)),
            Self::Named(rate) => Some(ResolvedRate::Named(rate)),
            Self::OverLimit { .. } => None,
        }
    }

    /// The resolved fee rate in sat/kWu (with LDK's floor), or `None` when [`Self::OverLimit`].
    pub fn rate(self) -> Option<FeeRate> {
        self.resolved().map(ResolvedRate::fee_rate)
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    fn sat_vb(value: u64) -> SatPerVb {
        SatPerVb::new(value).unwrap()
    }

    #[test]
    fn a_surface_fee_rate_parses_from_positive_decimal_digits_only() {
        assert_eq!("1".parse(), Ok(sat_vb(1)));
        assert_eq!("25".parse(), Ok(sat_vb(25)));
        assert_eq!(sat_vb(25).to_string(), "25 sat/vB");
        assert_eq!("0".parse::<SatPerVb>(), Err(NotSatPerVb::Zero));
        assert_eq!("00".parse::<SatPerVb>(), Err(NotSatPerVb::Zero));
        assert_eq!(SatPerVb::new(0), Err(SatPerVbZero));
        for refused in ["", "+1", "-1", "1.5", "1 sat/vB", " 1"] {
            assert_eq!(
                refused.parse::<SatPerVb>(),
                Err(NotSatPerVb::NotDigits(refused.to_string())),
                "{refused:?}"
            );
        }
    }

    #[test]
    fn a_surface_fee_rate_past_a_u64_is_too_large() {
        let text = "18446744073709551616";
        assert_eq!(
            text.parse::<SatPerVb>(),
            Err(NotSatPerVb::TooLarge(text.to_string()))
        );
    }

    #[test]
    fn converting_sat_per_vb_to_sat_per_kwu_raises_to_ldks_floor() {
        assert_eq!(FeeRate::from(sat_vb(1)).sat_per_kwu(), 253);
        assert_eq!(FeeRate::from(sat_vb(2)).sat_per_kwu(), 500);
        assert_eq!(FeeRate::from(sat_vb(25)).sat_per_kwu(), 6_250);
        assert_eq!(FeeRate::from(sat_vb(u64::MAX)).sat_per_kwu(), u64::MAX);
        assert_eq!(FeeRate::from_sat_per_kwu(0).sat_per_kwu(), 253);
        assert_eq!(FeeRate::from_sat_per_kwu(252).sat_per_kwu(), 253);
        assert_eq!(FeeRate::from_sat_per_kwu(253).sat_per_kwu(), 253);
        assert_eq!(FeeRate::from_sat_per_kwu(254).sat_per_kwu(), 254);
        assert_eq!(FeeRate::from_sat_per_kwu(500).to_string(), "500 sat/kWu");
    }

    #[test]
    fn the_close_fee_rate_limit_defaults_to_25_sat_per_vb() {
        let default = MaxCloseFeeRate::default();
        assert_eq!(default.0.get(), 25);
        assert_eq!(FeeRate::from(default).sat_per_kwu(), 6_250);
        assert_eq!(default.to_string(), "25 sat/vB");
        assert_eq!("25".parse(), Ok(default));
        assert_eq!("0".parse::<MaxCloseFeeRate>(), Err(NotSatPerVb::Zero));
    }

    #[test]
    fn the_splice_in_fee_rate_limit_defaults_to_25_sat_per_vb() {
        let default = MaxSpliceInFeeRate::default();
        assert_eq!(default.0.get(), 25);
        assert_eq!(FeeRate::from(default).sat_per_kwu(), 6_250);
        assert_eq!(default.to_string(), "25 sat/vB");
        assert_eq!("25".parse(), Ok(default));
    }

    #[test]
    fn the_onchain_send_fee_rate_limit_defaults_to_15_sat_per_vb() {
        let default = MaxOnchainSendFeeRate::default();
        assert_eq!(default.0.get(), 15);
        assert_eq!(FeeRate::from(default).sat_per_kwu(), 3_750);
        assert_eq!(default.to_string(), "15 sat/vB");
        assert_eq!("15".parse(), Ok(default));
    }

    #[test]
    fn a_named_rate_is_used_as_given_with_no_limit_check() {
        let limit = MaxSpliceInFeeRate::default();
        let estimate = FeeRate::from_sat_per_kwu(1_000);
        let high = Bid::resolve(Some(sat_vb(100)), estimate, limit);
        assert_eq!(high, Bid::Named(sat_vb(100)));
        assert_eq!(high.rate(), Some(FeeRate::from_sat_per_kwu(25_000)));
        assert_eq!(
            high.resolved().map(ResolvedRate::sat_per_vb),
            Some(sat_vb(100))
        );

        let floor = Bid::resolve(Some(sat_vb(1)), estimate, limit);
        assert_eq!(floor, Bid::Named(sat_vb(1)));
        assert_eq!(floor.rate(), Some(FeeRate::from_sat_per_kwu(253)));
        assert_eq!(
            floor.resolved().map(ResolvedRate::sat_per_vb),
            Some(sat_vb(1))
        );
    }

    #[test]
    fn an_estimate_rounds_up_to_whole_sat_per_vb_while_a_named_rate_stays_as_given() {
        assert_eq!(FeeRate::from_sat_per_kwu(253).sat_per_vb_ceil(), sat_vb(2));
        assert_eq!(FeeRate::from_sat_per_kwu(500).sat_per_vb_ceil(), sat_vb(2));
        assert_eq!(FeeRate::from_sat_per_kwu(501).sat_per_vb_ceil(), sat_vb(3));

        let limit = MaxSpliceInFeeRate::default();
        let floor_estimate = Bid::resolve(None, FeeRate::from_sat_per_kwu(253), limit);
        let floor_resolved = floor_estimate.resolved().unwrap();
        assert_eq!(floor_resolved.sat_per_vb(), sat_vb(2));
        assert_eq!(floor_resolved.to_string(), "2 sat/vB");

        let named_one = Bid::resolve(Some(sat_vb(1)), FeeRate::from_sat_per_kwu(253), limit);
        assert_eq!(named_one.rate(), Some(FeeRate::from_sat_per_kwu(253)));
        let named_resolved = named_one.resolved().unwrap();
        assert_eq!(named_resolved.sat_per_vb(), sat_vb(1));
        assert_eq!(named_resolved.to_string(), "1 sat/vB");
    }

    #[test]
    fn an_estimate_at_the_limit_is_accepted_and_one_over_it_is_over_limit() {
        let limit = MaxSpliceInFeeRate::default();
        let at_limit = FeeRate::from_sat_per_kwu(6_250);
        let over_limit = FeeRate::from_sat_per_kwu(6_251);
        assert_eq!(Bid::resolve(None, at_limit, limit), Bid::Estimate(at_limit));
        assert_eq!(
            Bid::resolve(None, over_limit, limit),
            Bid::OverLimit {
                estimate: over_limit,
                limit,
            }
        );

        let one = MaxSpliceInFeeRate(sat_vb(1));
        let floor = FeeRate::from_sat_per_kwu(253);
        let above_floor = FeeRate::from_sat_per_kwu(254);
        assert_eq!(Bid::resolve(None, floor, one), Bid::Estimate(floor));
        assert_eq!(
            Bid::resolve(None, above_floor, one),
            Bid::OverLimit {
                estimate: above_floor,
                limit: one,
            }
        );
    }

    #[test]
    fn a_fee_for_a_weight_rounds_up_and_saturates() {
        assert_eq!(FeeRate::from_sat_per_kwu(253).fee(0), Sat(0));
        assert_eq!(FeeRate::from_sat_per_kwu(253).fee(272), Sat(69));
        assert_eq!(FeeRate::from_sat_per_kwu(253).fee(870), Sat(221));
        assert_eq!(FeeRate::from_sat_per_kwu(500).fee(870), Sat(435));
        assert_eq!(FeeRate::from_sat_per_kwu(2_000).fee(870), Sat(1_740));
        assert_eq!(
            FeeRate::from_sat_per_kwu(u64::MAX).fee(u64::MAX),
            Sat(u64::MAX)
        );
    }

    fn any_sat_per_vb() -> impl Strategy<Value = SatPerVb> {
        prop_oneof![3 => 1..=10_000_u64, 1 => 1..=u64::MAX].prop_map(sat_vb)
    }

    fn any_fee_rate() -> impl Strategy<Value = FeeRate> {
        prop_oneof![3 => 0..=2_500_000_u64, 1 => any::<u64>()].prop_map(FeeRate::from_sat_per_kwu)
    }

    proptest! {
        #[test]
        fn every_positive_sat_per_vb_parses_back_from_its_digits(value in 1..=u64::MAX) {
            prop_assert_eq!(value.to_string().parse(), Ok(sat_vb(value)));
        }

        #[test]
        fn every_fee_rate_is_at_least_ldks_floor(kwu: u64) {
            let rate = FeeRate::from_sat_per_kwu(kwu);
            prop_assert_eq!(rate.sat_per_kwu(), kwu.max(FeeRate::LDK_FLOOR_SAT_PER_KWU));
        }

        #[test]
        fn converting_sat_per_vb_matches_250_sat_per_kwu_floored_at_253(rate in any_sat_per_vb()) {
            let expected = rate.get().saturating_mul(250).max(253);
            prop_assert_eq!(FeeRate::from(rate).sat_per_kwu(), expected);
        }

        #[test]
        fn bid_resolution_uses_named_else_checks_estimate_against_limit(
            named in proptest::option::of(any_sat_per_vb()),
            estimate in any_fee_rate(),
            limit in any_sat_per_vb().prop_map(MaxSpliceInFeeRate),
        ) {
            let bid = Bid::resolve(named, estimate, limit);
            match named {
                None if estimate > FeeRate::from(limit) => {
                    prop_assert_eq!(bid, Bid::OverLimit { estimate, limit });
                    prop_assert_eq!(bid.rate(), None);
                    prop_assert_eq!(bid.resolved(), None);
                    prop_assert!(estimate.sat_per_vb_ceil() > limit.0);
                }
                None => {
                    prop_assert_eq!(bid, Bid::Estimate(estimate));
                    prop_assert_eq!(bid.rate(), Some(estimate));
                    prop_assert_eq!(
                        bid.resolved().map(ResolvedRate::sat_per_vb),
                        Some(estimate.sat_per_vb_ceil())
                    );
                }
                Some(named) => {
                    prop_assert_eq!(bid, Bid::Named(named));
                    prop_assert_eq!(bid.rate(), Some(FeeRate::from(named)));
                    prop_assert_eq!(bid.resolved().map(ResolvedRate::sat_per_vb), Some(named));
                }
            }
        }

        #[test]
        fn a_fee_is_the_least_satoshi_covering_rate_times_weight(
            rate in any_fee_rate(),
            weight in prop_oneof![3 => 0..=100_000_u64, 1 => any::<u64>()],
        ) {
            let fee = rate.fee(weight).0;
            let product = u128::from(rate.sat_per_kwu()) * u128::from(weight);
            if fee < u64::MAX {
                prop_assert!(u128::from(fee) * 1_000 >= product);
            }
            prop_assert!(fee == 0 || u128::from(fee - 1) * 1_000 < product);
        }
    }
}
