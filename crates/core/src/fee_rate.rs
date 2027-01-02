//! Spec 03, Fee rate: sat/vB and sat/kvB rates on surfaces, sat/kWu rates in the core with their
//! floors, the splice-in, on-chain send and close fee-rate limits, the priority tiers and bid
//! resolution.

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

/// The fee rate of a send on chain in satoshis per 1,000 virtual bytes: at least 100 sat/kvB
/// (0.1 sat/vB).
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct SatPerKvb(u64);

/// A fee rate below the 100 sat/kvB minimum of a send on chain.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SatPerKvbTooLow;

impl fmt::Display for SatPerKvbTooLow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "fee rate must be at least {} sat/kvB (0.1 sat/vB)",
            SatPerKvb::MIN.0
        )
    }
}

impl std::error::Error for SatPerKvbTooLow {}

/// A string that is not a fee rate in sat/vB of at least 0.1 sat/vB.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NotSatPerKvb {
    BelowMinimum,
    /// Not decimal digits, with at most one `.` between two of them.
    NotDecimal(String),
    /// Counts more sat/kvB than a `u64` holds.
    TooLarge(String),
    /// More than three decimals, finer than 1 sat/kvB.
    TooPrecise(String),
}

impl fmt::Display for NotSatPerKvb {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BelowMinimum => SatPerKvbTooLow.fmt(f),
            Self::NotDecimal(text) => write!(f, "{text:?} is not a decimal number"),
            Self::TooLarge(text) => {
                write!(f, "{text:?} sat/vB is more than a u64 of sat/kvB holds")
            }
            Self::TooPrecise(text) => write!(f, "{text:?} sat/vB has more than three decimals"),
        }
    }
}

impl std::error::Error for NotSatPerKvb {}

impl SatPerKvb {
    pub const MIN: Self = Self(100);
    pub const SAT_PER_KVB_PER_SAT_PER_VB: u64 = 1_000;

    /// # Errors
    ///
    /// Returns [`SatPerKvbTooLow`] when `sat_per_kvb` is below [`Self::MIN`].
    pub const fn new(sat_per_kvb: u64) -> Result<Self, SatPerKvbTooLow> {
        if sat_per_kvb < Self::MIN.0 {
            Err(SatPerKvbTooLow)
        } else {
            Ok(Self(sat_per_kvb))
        }
    }

    /// Saturates on overflow.
    pub const fn from_sat_per_vb(rate: SatPerVb) -> Self {
        Self(rate.0.saturating_mul(Self::SAT_PER_KVB_PER_SAT_PER_VB))
    }

    /// Whole sat/vB, rounded up.
    pub const fn sat_per_vb_ceil(self) -> SatPerVb {
        SatPerVb(self.0.div_ceil(Self::SAT_PER_KVB_PER_SAT_PER_VB))
    }

    pub const fn get(self) -> u64 {
        self.0
    }

    /// Whether this rate is below 1 sat/vB (`1_000` sat/kvB).
    pub const fn is_sub_one(self) -> bool {
        self.0 < Self::SAT_PER_KVB_PER_SAT_PER_VB
    }
}

/// Exact sat/vB, with no trailing zeros.
impl fmt::Display for SatPerKvb {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let whole = self.0 / Self::SAT_PER_KVB_PER_SAT_PER_VB;
        match self.0 % Self::SAT_PER_KVB_PER_SAT_PER_VB {
            0 => write!(f, "{whole} sat/vB"),
            mut thousandths => {
                let mut width = 3;
                while thousandths % 10 == 0 {
                    thousandths /= 10;
                    width -= 1;
                }
                write!(f, "{whole}.{thousandths:0width$} sat/vB")
            }
        }
    }
}

impl FromStr for SatPerKvb {
    type Err = NotSatPerKvb;

    /// Takes sat/vB, such as `1.5`.
    fn from_str(text: &str) -> Result<Self, NotSatPerKvb> {
        let digits =
            |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());
        let (whole, decimals) = match text.split_once('.') {
            None => (text, None),
            Some((whole, decimals)) => (whole, Some(decimals)),
        };
        if !digits(whole) || decimals.is_some_and(|decimals| !digits(decimals)) {
            return Err(NotSatPerKvb::NotDecimal(text.to_string()));
        }
        let decimals = decimals.unwrap_or("");
        if decimals.len() > 3 {
            return Err(NotSatPerKvb::TooPrecise(text.to_string()));
        }
        // All digits, so only overflow fails the parse.
        let sat_per_kvb: u64 = format!("{whole}{decimals:0<3}")
            .parse()
            .map_err(|_| NotSatPerKvb::TooLarge(text.to_string()))?;
        Self::new(sat_per_kvb).map_err(|SatPerKvbTooLow| NotSatPerKvb::BelowMinimum)
    }
}

/// How soon a send that names no rate should confirm.
#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub enum FeePriority {
    /// The next block, about 10 minutes.
    High,
    /// Within 144 blocks, about a day.
    Low,
    /// Within 6 blocks, about an hour.
    #[default]
    Medium,
}

/// Text that is not the name of a [`FeePriority`].
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[error("{0:?} is not a fee priority: low, medium or high")]
pub struct NotFeePriority(pub String);

impl fmt::Display for FeePriority {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::High => "high",
            Self::Low => "low",
            Self::Medium => "medium",
        })
    }
}

impl FromStr for FeePriority {
    type Err = NotFeePriority;

    fn from_str(name: &str) -> Result<Self, NotFeePriority> {
        match name {
            "high" => Ok(Self::High),
            "low" => Ok(Self::Low),
            "medium" => Ok(Self::Medium),
            _ => Err(NotFeePriority(name.to_string())),
        }
    }
}

/// The estimated rate of each [`FeePriority`], with `low <= medium <= high`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OnchainFeeEstimates {
    pub low: SatPerKvb,
    pub medium: SatPerKvb,
    pub high: SatPerKvb,
}

impl OnchainFeeEstimates {
    pub const fn rate(self, priority: FeePriority) -> SatPerKvb {
        match priority {
            FeePriority::High => self.high,
            FeePriority::Low => self.low,
            FeePriority::Medium => self.medium,
        }
    }

    pub fn all_equal(self) -> bool {
        self.low == self.high
    }

    /// Whether no tier is above [`SatPerKvb::MIN`].
    pub const fn at_minimum(self) -> bool {
        self.high.0 <= SatPerKvb::MIN.0
    }
}

/// An on-chain fee rate in satoshis per 1,000 weight units, at least 25 sat/kWu.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct FeeRate(u64);

impl FeeRate {
    // rust-lightning 8653ce2e1, lightning/src/chain/chaininterface.rs:373 (FEERATE_FLOOR_SATS_PER_KW).
    pub const LDK_FLOOR_SAT_PER_KWU: u64 = 253;
    /// The floor of a send on chain, [`SatPerKvb::MIN`].
    pub const MIN_ONCHAIN_SAT_PER_KWU: u64 = 25;
    pub const SAT_PER_KWU_PER_SAT_PER_VB: u64 = 250;

    /// Raises `sat_per_kwu` to [`Self::MIN_ONCHAIN_SAT_PER_KWU`] when below it.
    pub const fn from_sat_per_kwu(sat_per_kwu: u64) -> Self {
        if sat_per_kwu < Self::MIN_ONCHAIN_SAT_PER_KWU {
            Self(Self::MIN_ONCHAIN_SAT_PER_KWU)
        } else {
            Self(sat_per_kwu)
        }
    }

    /// Raises `sat_per_kwu` to [`Self::LDK_FLOOR_SAT_PER_KWU`] when below it, as LDK requires of
    /// a channel's transactions.
    pub const fn from_ldk_sat_per_kwu(sat_per_kwu: u64) -> Self {
        if sat_per_kwu < Self::LDK_FLOOR_SAT_PER_KWU {
            Self(Self::LDK_FLOOR_SAT_PER_KWU)
        } else {
            Self(sat_per_kwu)
        }
    }

    pub const fn sat_per_kwu(self) -> u64 {
        self.0
    }

    /// The same rate per virtual byte, exact unless it saturates.
    pub const fn sat_per_kvb(self) -> SatPerKvb {
        SatPerKvb(self.0.saturating_mul(4))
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
        Self::from_ldk_sat_per_kwu(rate.0.saturating_mul(Self::SAT_PER_KWU_PER_SAT_PER_VB))
    }
}

impl From<SatPerKvb> for FeeRate {
    /// Rounds up to whole sat/kWu.
    fn from(rate: SatPerKvb) -> Self {
        Self::from_sat_per_kwu(rate.0.div_ceil(4))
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
    };
}

fee_rate_limit!(
    /// The highest fee rate the wallet's force-close and its claims pay, outside the exception for
    /// claimed HTLCs (spec 00, Fee limits); defaults to 25 sat/vB.
    MaxCloseFeeRate = 25
);

impl From<MaxCloseFeeRate> for FeeRate {
    fn from(limit: MaxCloseFeeRate) -> Self {
        Self::from(limit.0)
    }
}

fee_rate_limit!(
    /// The highest on-chain fee rate an automatic splice-in bids; defaults to 25 sat/vB.
    MaxSpliceInFeeRate = 25
);

impl From<MaxSpliceInFeeRate> for FeeRate {
    fn from(limit: MaxSpliceInFeeRate) -> Self {
        Self::from(limit.0)
    }
}

fee_rate_limit!(
    /// The highest on-chain fee rate automatic closed-channel sweeps pay; defaults to 25 sat/vB.
    MaxSweepFeeRate = 25
);

impl From<MaxSweepFeeRate> for FeeRate {
    fn from(limit: MaxSweepFeeRate) -> Self {
        Self::from(limit.0)
    }
}

fee_rate_limit!(
    /// The highest on-chain fee rate a send that names none bids; defaults to 15 sat/vB.
    MaxOnchainSendFeeRate = 15
);

impl From<MaxOnchainSendFeeRate> for SatPerKvb {
    fn from(limit: MaxOnchainSendFeeRate) -> Self {
        Self::from_sat_per_vb(limit.0)
    }
}

impl From<MaxOnchainSendFeeRate> for FeeRate {
    fn from(limit: MaxOnchainSendFeeRate) -> Self {
        Self::from(SatPerKvb::from(limit))
    }
}

/// A resolved on-chain fee rate carrying its origin (spec 03, Fee rate).
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ResolvedRate {
    Estimate(FeeRate),
    Named(SatPerKvb),
}

impl ResolvedRate {
    pub fn fee_rate(self) -> FeeRate {
        match self {
            Self::Estimate(rate) => rate,
            Self::Named(rate) => FeeRate::from(rate),
        }
    }

    pub const fn sat_per_kvb(self) -> SatPerKvb {
        match self {
            Self::Estimate(rate) => rate.sat_per_kvb(),
            Self::Named(rate) => rate,
        }
    }

    pub const fn sat_per_vb_ceil(self) -> SatPerVb {
        match self {
            Self::Estimate(rate) => rate.sat_per_vb_ceil(),
            Self::Named(rate) => rate.sat_per_vb_ceil(),
        }
    }
}

impl fmt::Display for ResolvedRate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.sat_per_kvb().fmt(f)
    }
}

/// The resolved on-chain fee-rate bid for a splice or send.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Bid<L> {
    /// No rate was named, and LDK's estimate is within the limit.
    Estimate(FeeRate),
    /// A rate named by the caller, with no limit check; keeps the given sat/kvB.
    Named(SatPerKvb),
    /// No rate was named, and LDK's estimate is over the limit.
    OverLimit { estimate: FeeRate, limit: L },
}

impl<L: Copy> Bid<L> {
    /// Resolves `named` without a limit check when given, else `estimate` if at most `limit`,
    /// else [`Self::OverLimit`].
    pub fn resolve(named: Option<SatPerKvb>, estimate: FeeRate, limit: L) -> Self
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

    /// The resolved fee rate in sat/kWu, or `None` when [`Self::OverLimit`].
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

    fn kvb(value: u64) -> SatPerKvb {
        SatPerKvb::new(value).unwrap()
    }

    fn vb_kvb(value: u64) -> SatPerKvb {
        SatPerKvb::from_sat_per_vb(sat_vb(value))
    }

    #[test]
    fn a_send_rate_parses_and_displays_as_exact_sat_per_vb() {
        for (text, rate, shown) in [
            ("0.1", 100, "0.1 sat/vB"),
            ("0.100", 100, "0.1 sat/vB"),
            ("0.15", 150, "0.15 sat/vB"),
            ("1", 1_000, "1 sat/vB"),
            ("1.012", 1_012, "1.012 sat/vB"),
            ("1.5", 1_500, "1.5 sat/vB"),
            ("015", 15_000, "15 sat/vB"),
        ] {
            assert_eq!(text.parse(), Ok(kvb(rate)), "{text}");
            assert_eq!(kvb(rate).to_string(), shown);
        }
    }

    #[test]
    fn a_send_rate_below_100_sat_per_kvb_or_not_a_decimal_is_refused() {
        assert_eq!(SatPerKvb::new(99), Err(SatPerKvbTooLow));
        assert_eq!(
            SatPerKvbTooLow.to_string(),
            "fee rate must be at least 100 sat/kvB (0.1 sat/vB)"
        );
        for below in ["0", "0.0", "0.099"] {
            assert_eq!(
                below.parse::<SatPerKvb>(),
                Err(NotSatPerKvb::BelowMinimum),
                "{below}"
            );
        }
        for text in [
            "", ".", ".5", "1.", "1.2.3", "+1", "-1", " 1", "1e3", "1 sat/vB",
        ] {
            assert_eq!(
                text.parse::<SatPerKvb>(),
                Err(NotSatPerKvb::NotDecimal(text.to_string())),
                "{text:?}"
            );
        }
        assert_eq!(
            "1.0000".parse::<SatPerKvb>(),
            Err(NotSatPerKvb::TooPrecise("1.0000".to_string()))
        );
        let huge = "18446744073709552";
        assert_eq!(
            huge.parse::<SatPerKvb>(),
            Err(NotSatPerKvb::TooLarge(huge.to_string()))
        );
    }

    #[test]
    fn a_send_rate_converts_to_sat_per_kwu_rounding_up_from_25() {
        for (rate, kwu) in [(100, 25), (101, 26), (1_000, 250), (1_012, 253)] {
            assert_eq!(FeeRate::from(kvb(rate)).sat_per_kwu(), kwu);
        }
        assert_eq!(FeeRate::from_sat_per_kwu(253).sat_per_kvb(), kvb(1_012));
        assert_eq!(FeeRate::from_sat_per_kwu(0).sat_per_kwu(), 25);
        assert_eq!(FeeRate::from_ldk_sat_per_kwu(0).sat_per_kwu(), 253);
        assert_eq!(vb_kvb(2), kvb(2_000));
        assert_eq!(kvb(1_001).sat_per_vb_ceil(), sat_vb(2));
        assert_eq!(kvb(100).sat_per_vb_ceil(), sat_vb(1));
    }

    #[test]
    fn a_fee_priority_parses_back_from_its_name_and_defaults_to_medium() {
        for priority in [FeePriority::High, FeePriority::Low, FeePriority::Medium] {
            assert_eq!(priority.to_string().parse(), Ok(priority));
        }
        assert_eq!(
            "Medium".parse::<FeePriority>(),
            Err(NotFeePriority("Medium".to_string()))
        );
        assert_eq!(FeePriority::default(), FeePriority::Medium);
    }

    #[test]
    fn estimates_tell_equal_tiers_from_tiers_at_the_minimum() {
        let tiers = |low, medium, high| OnchainFeeEstimates {
            low: kvb(low),
            medium: kvb(medium),
            high: kvb(high),
        };
        let distinct = tiers(100, 200, 300);
        assert_eq!(distinct.rate(FeePriority::Low), kvb(100));
        assert_eq!(distinct.rate(FeePriority::Medium), kvb(200));
        assert_eq!(distinct.rate(FeePriority::High), kvb(300));
        for (estimates, all_equal, at_minimum) in [
            (distinct, false, false),
            (tiers(100, 100, 100), true, true),
            (tiers(500, 500, 500), true, false),
            (tiers(100, 100, 101), false, false),
        ] {
            assert_eq!(
                (estimates.all_equal(), estimates.at_minimum()),
                (all_equal, at_minimum),
                "{estimates:?}"
            );
        }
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
        assert_eq!(FeeRate::from_ldk_sat_per_kwu(252).sat_per_kwu(), 253);
        assert_eq!(FeeRate::from_ldk_sat_per_kwu(253).sat_per_kwu(), 253);
        assert_eq!(FeeRate::from_ldk_sat_per_kwu(254).sat_per_kwu(), 254);
        assert_eq!(FeeRate::from_sat_per_kwu(24).sat_per_kwu(), 25);
        assert_eq!(FeeRate::from_sat_per_kwu(252).sat_per_kwu(), 252);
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
    fn a_splice_in_limit_of_1_sat_per_vb_keeps_ldks_floor() {
        let one = MaxSpliceInFeeRate(sat_vb(1));
        assert_eq!(FeeRate::from(one).sat_per_kwu(), 253);
        assert_eq!(FeeRate::from(MaxCloseFeeRate(sat_vb(1))).sat_per_kwu(), 253);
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
        assert_eq!(SatPerKvb::from(default), kvb(15_000));
        assert_eq!("15".parse(), Ok(default));
    }

    #[test]
    fn a_named_rate_is_used_as_given_with_no_limit_check() {
        let limit = MaxSpliceInFeeRate::default();
        let estimate = FeeRate::from_sat_per_kwu(1_000);
        let high = Bid::resolve(Some(vb_kvb(100)), estimate, limit);
        assert_eq!(high, Bid::Named(vb_kvb(100)));
        assert_eq!(high.rate(), Some(FeeRate::from_sat_per_kwu(25_000)));
        assert_eq!(
            high.resolved().map(ResolvedRate::sat_per_kvb),
            Some(vb_kvb(100))
        );

        let floor = Bid::resolve(Some(vb_kvb(1)), estimate, limit);
        assert_eq!(floor, Bid::Named(vb_kvb(1)));
        assert_eq!(floor.rate(), Some(FeeRate::from_sat_per_kwu(250)));
        assert_eq!(
            floor.resolved().map(ResolvedRate::sat_per_kvb),
            Some(vb_kvb(1))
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
        assert_eq!(floor_resolved.sat_per_vb_ceil(), sat_vb(2));
        assert_eq!(floor_resolved.to_string(), "1.012 sat/vB");

        let named_one = Bid::resolve(Some(vb_kvb(1)), FeeRate::from_sat_per_kwu(253), limit);
        assert_eq!(named_one.rate(), Some(FeeRate::from_sat_per_kwu(250)));
        let named_resolved = named_one.resolved().unwrap();
        assert_eq!(named_resolved.sat_per_vb_ceil(), sat_vb(1));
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

    fn any_sat_per_kvb() -> impl Strategy<Value = SatPerKvb> {
        prop_oneof![3 => 100..=10_000_000_u64, 1 => 100..=u64::MAX].prop_map(kvb)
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
        fn every_send_rate_parses_back_from_how_it_displays(rate in any_sat_per_kvb()) {
            let shown = rate.to_string();
            prop_assert_eq!(shown.strip_suffix(" sat/vB").unwrap().parse(), Ok(rate));
        }

        #[test]
        fn a_send_rate_parses_from_its_thousandths(value: u64) {
            let text = format!("{}.{:03}", value / 1_000, value % 1_000);
            prop_assert_eq!(
                text.parse::<SatPerKvb>(),
                SatPerKvb::new(value).map_err(|SatPerKvbTooLow| NotSatPerKvb::BelowMinimum)
            );
        }

        #[test]
        fn each_floor_is_the_least_its_constructor_makes(kwu: u64) {
            prop_assert_eq!(FeeRate::from_sat_per_kwu(kwu).sat_per_kwu(), kwu.max(25));
            prop_assert_eq!(FeeRate::from_ldk_sat_per_kwu(kwu).sat_per_kwu(), kwu.max(253));
        }

        #[test]
        fn converting_sat_per_vb_matches_250_sat_per_kwu_floored_at_253(rate in any_sat_per_vb()) {
            let expected = rate.get().saturating_mul(250).max(253);
            prop_assert_eq!(FeeRate::from(rate).sat_per_kwu(), expected);
        }

        #[test]
        fn bid_resolution_uses_named_else_checks_estimate_against_limit(
            named in proptest::option::of(any_sat_per_kvb()),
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
                        bid.resolved().map(ResolvedRate::sat_per_vb_ceil),
                        Some(estimate.sat_per_vb_ceil())
                    );
                }
                Some(named) => {
                    prop_assert_eq!(bid, Bid::Named(named));
                    prop_assert_eq!(bid.rate(), Some(FeeRate::from(named)));
                    prop_assert_eq!(bid.resolved().map(ResolvedRate::sat_per_kvb), Some(named));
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

    #[test]
    fn onchain_send_limit_of_one_sat_per_vb_is_250_sat_per_kwu_while_ldk_limits_stay_at_253() {
        let one = SatPerVb::new(1).unwrap();
        assert_eq!(FeeRate::from(MaxOnchainSendFeeRate(one)).sat_per_kwu(), 250);
        assert_eq!(FeeRate::from(MaxSpliceInFeeRate(one)).sat_per_kwu(), 253);
        assert_eq!(FeeRate::from(MaxSweepFeeRate(one)).sat_per_kwu(), 253);
        assert_eq!(FeeRate::from(MaxCloseFeeRate(one)).sat_per_kwu(), 253);
        assert_eq!(
            MaxSweepFeeRate::default(),
            MaxSweepFeeRate(SatPerVb::new(25).unwrap())
        );
        assert_eq!(
            FeeRate::from(MaxSweepFeeRate::default()).sat_per_kwu(),
            6_250
        );

        let limit = MaxOnchainSendFeeRate(one);
        let at_limit = FeeRate::from(SatPerKvb::new(1_000).unwrap());
        let above_limit = FeeRate::from(SatPerKvb::new(1_004).unwrap());
        assert_eq!(Bid::resolve(None, at_limit, limit), Bid::Estimate(at_limit));
        assert_eq!(
            Bid::resolve(None, above_limit, limit),
            Bid::OverLimit {
                estimate: above_limit,
                limit,
            }
        );
    }

    #[test]
    fn is_sub_one_splits_below_and_at_one_sat_per_vb() {
        for rate in [100, 101, 500, 999] {
            assert!(kvb(rate).is_sub_one(), "{rate}");
        }
        for rate in [1_000, 1_001, 15_000, u64::MAX] {
            assert!(!kvb(rate).is_sub_one(), "{rate}");
        }
    }
}
