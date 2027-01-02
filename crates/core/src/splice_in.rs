//! Spec 03, Addresses and deposits: when to splice in confirmed on-chain coins, which coins to
//! include, and why a splice-in is held. Spec 03, Events: when a hold is new.

use std::collections::BTreeSet;
use std::fmt;

use crate::amount::{Msat, Sat};
use crate::fee_rate::{Bid, FeeRate, MaxSpliceInFeeRate, ResolvedRate, SatPerVb};

// rust-lightning 8653ce2e1: 42 common (interactivetxs.rs:58) + 172 P2WSH out + 384 old funding in (chan_utils.rs:134-150).
const BASE_WEIGHT_WU: u64 = 598;
// rust-lightning 8653ce2e1: P2WPKH input weight, 160 base + 4 empty scriptSig + 108 witness (interactivetxs.rs:64-65).
const INPUT_WEIGHT_WU: u64 = 272;
// ldk-node a85058b: src/lib.rs:2298 refuses value_added < DUST_LIMIT_SATS (src/wallet/mod.rs:119).
pub const DUST_LIMIT: Sat = Sat(546);

/// State of the wallet's channel with the LSP, as a splice-in sees it.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Channel {
    /// A usable channel with the LSP, while a splice the wallet contributes to is unlocked or a
    /// closed channel has an open claim that needs coins.
    Busy,
    /// A usable channel with the LSP, with neither of those.
    Ready,
    /// No usable channel with the LSP (none, opening, offline, or closing).
    Unavailable,
}

/// A confirmed, unreserved on-chain coin available to splice in.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Coin<T> {
    pub id: T,
    pub value: Sat,
}

/// A fee share outside 1..=99 percent.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FeeShareOutOfRange {
    pub percent: u8,
}

const FEE_SHARE_MIN: u8 = 1;
const FEE_SHARE_MAX: u8 = 99;

impl fmt::Display for FeeShareOutOfRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "fee share of {}% is outside {}..={}%",
            self.percent, FEE_SHARE_MIN, FEE_SHARE_MAX
        )
    }
}

impl std::error::Error for FeeShareOutOfRange {}

/// A string that is not a whole-percent fee share in 1..=99.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum NotFeeShare {
    /// Holds something besides decimal digits, or nothing.
    NotDigits(String),
    /// Outside 1..=99 percent.
    OutOfRange { percent: u8 },
    /// Counts more than a `u8` holds.
    TooLarge(String),
}

impl fmt::Display for NotFeeShare {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotDigits(text) => write!(f, "{text:?} is not a string of decimal digits"),
            Self::OutOfRange { percent } => FeeShareOutOfRange { percent: *percent }.fmt(f),
            Self::TooLarge(text) => {
                write!(f, "{text:?}% is outside {FEE_SHARE_MIN}..={FEE_SHARE_MAX}%")
            }
        }
    }
}

impl std::error::Error for NotFeeShare {}

macro_rules! fee_share_limit {
    ($(#[$doc:meta])* $name:ident = $default:literal) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
        pub struct $name(u8);

        impl $name {
            pub const MIN: u8 = 1;
            pub const MAX: u8 = 99;
            pub const DEFAULT: u8 = $default;

            /// # Errors
            ///
            /// Returns [`crate::splice_in::FeeShareOutOfRange`] when `percent` is outside `1..=99`.
            pub const fn new(percent: u8) -> Result<Self, crate::splice_in::FeeShareOutOfRange> {
                if percent < Self::MIN || percent > Self::MAX {
                    Err(crate::splice_in::FeeShareOutOfRange { percent })
                } else {
                    Ok(Self(percent))
                }
            }

            pub const fn percent(self) -> u8 {
                self.0
            }
        }

        impl Default for $name {
            fn default() -> Self {
                Self(Self::DEFAULT)
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "{}%", self.0)
            }
        }

        impl std::str::FromStr for $name {
            type Err = crate::splice_in::NotFeeShare;

            /// Takes only decimal digits; `u8`'s parser alone would take a leading `+`.
            fn from_str(digits: &str) -> Result<Self, crate::splice_in::NotFeeShare> {
                if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
                    return Err(crate::splice_in::NotFeeShare::NotDigits(digits.to_string()));
                }
                // All digits, so only overflow fails the parse.
                let value: u8 = digits
                    .parse()
                    .map_err(|_| crate::splice_in::NotFeeShare::TooLarge(digits.to_string()))?;
                Self::new(value).map_err(|crate::splice_in::FeeShareOutOfRange { percent }| {
                    crate::splice_in::NotFeeShare::OutOfRange { percent }
                })
            }
        }
    };
}

pub(crate) use fee_share_limit;

fee_share_limit!(
    /// The largest share of a splice-in's coins its fee may take, in whole percent (1..=99);
    /// defaults to 30% (lightning-kmp, spec 03).
    MaxSpliceInFeeShare = 30
);

/// Why confirmed coins are not spliced in now.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Hold {
    /// What the splice-in would add after fees is below LDK Node's dust limit.
    BelowDust { added: Sat, limit: Sat },
    /// Every confirmed coin is worth at most its own input fee at `rate`.
    BelowFee { rate: ResolvedRate },
    /// The fee-rate estimate is over the wallet's limit.
    FeeOverLimit {
        estimate: FeeRate,
        limit: MaxSpliceInFeeRate,
    },
    /// The splice's estimated fee is over `share` of the kept coins' total value.
    FeeOverShare {
        fee: Sat,
        share: MaxSpliceInFeeShare,
    },
    /// The wallet has no usable channel with the LSP yet.
    NoChannel,
    /// There are no confirmed, unreserved coins to splice in.
    Nothing,
    /// Another splice the wallet contributes to is negotiating or waiting to lock, a closed
    /// channel has an open claim that needs coins, or an invoice it bought capacity for is open.
    Waiting,
}

impl fmt::Display for Hold {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BelowDust { added, limit } => {
                write!(
                    f,
                    "splice-in would add {added}, below the {limit} dust limit"
                )
            }
            Self::BelowFee { rate } => {
                write!(f, "every confirmed coin is at most its input fee at {rate}")
            }
            Self::FeeOverLimit { estimate, limit } => {
                write!(
                    f,
                    "fee estimate {} is over the limit of {limit}",
                    estimate.sat_per_vb_ceil()
                )
            }
            Self::FeeOverShare { fee, share } => {
                write!(f, "splice fee {fee} is over {share} of the coins")
            }
            Self::NoChannel => f.write_str("no usable channel with the LSP"),
            Self::Nothing => f.write_str("no confirmed unreserved coins"),
            Self::Waiting => f.write_str(
                "another splice of the wallet's is unlocked, a closed channel has an open claim, or an invoice it bought capacity for is open",
            ),
        }
    }
}

/// What the wallet should do with its confirmed, unreserved on-chain coins.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Decision<T> {
    Hold(Hold),
    /// Splice in `included` at `rate` (bid and max); `max_fee` is the conservative initiator fee
    /// without `grind_signatures`'s 1 WU reduction.
    Start {
        included: Vec<Coin<T>>,
        max_fee: Sat,
        rate: FeeRate,
    },
}

/// Fee in satoshis of spending one P2WPKH input at `rate`.
pub fn input_fee(rate: FeeRate) -> Sat {
    rate.fee(INPUT_WEIGHT_WU)
}

/// Exact initiator fee in satoshis for a no-change splice-in of `coin_count` P2WPKH inputs.
fn splice_fee_sats(coin_count: usize, rate: FeeRate) -> u128 {
    let inputs_wu = u128::try_from(coin_count)
        .unwrap_or(u128::MAX)
        .saturating_mul(u128::from(INPUT_WEIGHT_WU));
    let weight_wu = u128::from(BASE_WEIGHT_WU).saturating_add(inputs_wu);
    // bitcoin-units 0.1.101, src/fee_rate.rs:138-140: ceil((sat_per_kwu * wu) / 1000).
    u128::from(rate.sat_per_kwu())
        .saturating_mul(weight_wu)
        .div_ceil(1_000)
}

/// The coins worth more than their own input fee at `rate`.
fn kept<T>(coins: impl IntoIterator<Item = Coin<T>>, rate: FeeRate) -> Vec<Coin<T>> {
    let min_coin = input_fee(rate);
    coins
        .into_iter()
        .filter(|coin| coin.value > min_coin)
        .collect()
}

/// Precondition: `coins` contains only confirmed, unreserved outputs of the on-chain wallet.
pub fn decide<T>(
    channel: Channel,
    coins: impl IntoIterator<Item = Coin<T>>,
    bid: Bid<MaxSpliceInFeeRate>,
    max_share: MaxSpliceInFeeShare,
) -> Decision<T> {
    let coins: Vec<Coin<T>> = coins.into_iter().collect();
    if coins.is_empty() {
        return Decision::Hold(Hold::Nothing);
    }
    match channel {
        Channel::Busy => return Decision::Hold(Hold::Waiting),
        Channel::Ready => {}
        Channel::Unavailable => return Decision::Hold(Hold::NoChannel),
    }
    let resolved = match bid {
        Bid::Estimate(rate) => ResolvedRate::Estimate(rate),
        Bid::Named(rate) => ResolvedRate::Named(rate),
        Bid::OverLimit { estimate, limit } => {
            return Decision::Hold(Hold::FeeOverLimit { estimate, limit });
        }
    };
    let rate = resolved.fee_rate();
    let kept = kept(coins, rate);
    if kept.is_empty() {
        return Decision::Hold(Hold::BelowFee { rate: resolved });
    }
    let fee_sats = splice_fee_sats(kept.len(), rate);
    let total: u128 = kept.iter().map(|coin| u128::from(coin.value.0)).sum();
    let max_fee_scaled = total.saturating_mul(u128::from(max_share.percent()));
    if fee_sats
        .checked_mul(100)
        .is_none_or(|fee_scaled| fee_scaled > max_fee_scaled)
    {
        return Decision::Hold(Hold::FeeOverShare {
            fee: Sat(u64::try_from(fee_sats).unwrap_or(u64::MAX)),
            share: max_share,
        });
    }
    let added = total.saturating_sub(fee_sats);
    if added < u128::from(DUST_LIMIT.0) {
        return Decision::Hold(Hold::BelowDust {
            added: Sat(u64::try_from(added).unwrap_or(u64::MAX)),
            limit: DUST_LIMIT,
        });
    }
    Decision::Start {
        included: kept,
        max_fee: Sat(u64::try_from(fee_sats).unwrap_or(u64::MAX)),
        rate,
    }
}

/// The confirmations at which a splice-in's newest coin no longer waits for a bought invoice
/// (spec 03, Receives and the splice slot).
pub const BOUGHT_WAIT_ENDS: u32 = 6;

/// `decision`, with a start held as [`Hold::Waiting`] while an invoice the wallet bought capacity
/// for is `bought_open`, until each coin has [`BOUGHT_WAIT_ENDS`] `confirmations`. A hold stays as
/// it is, so [`LastHold`] sees no change.
pub fn behind_bought<T>(
    decision: Decision<T>,
    bought_open: bool,
    confirmations: impl Fn(&T) -> u32,
) -> Decision<T> {
    match decision {
        Decision::Start { ref included, .. }
            if bought_open
                && included
                    .iter()
                    .any(|coin| confirmations(&coin.id) < BOUGHT_WAIT_ENDS) =>
        {
            Decision::Hold(Hold::Waiting)
        }
        decision => decision,
    }
}

/// The `pending` part of coins held over the fee-rate limit or the splice-in fee share, as it was
/// when their hold began (spec 03, Events).
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum HeldPart {
    FeeOverLimit {
        amount: Msat,
        estimate: SatPerVb,
        limit: MaxSpliceInFeeRate,
    },
    FeeOverShare {
        amount: Msat,
        fee: Msat,
        max_share: MaxSpliceInFeeShare,
    },
}

/// Which hold a [`HeldPart`] reports; with the held coins, it names one hold.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HeldReason {
    FeeOverLimit,
    FeeOverShare,
}

impl HeldPart {
    const fn reason(&self) -> HeldReason {
        match self {
            Self::FeeOverLimit { .. } => HeldReason::FeeOverLimit,
            Self::FeeOverShare { .. } => HeldReason::FeeOverShare,
        }
    }
}

/// Coins held over the fee-rate limit or the splice-in fee share, and the part they show as.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FeeHold<T> {
    coins: BTreeSet<T>,
    part: HeldPart,
}

impl<T: Copy + Ord> FeeHold<T> {
    fn new<'a>(
        coins: impl IntoIterator<Item = &'a Coin<T>>,
        part: impl FnOnce(Msat) -> HeldPart,
    ) -> Self
    where
        T: 'a,
    {
        let (coins, amount) =
            coins
                .into_iter()
                .fold((BTreeSet::new(), Msat(0)), |(mut ids, amount), coin| {
                    ids.insert(coin.id);
                    (ids, Msat(amount.0.saturating_add(Msat::from(coin.value).0)))
                });
        Self {
            coins,
            part: part(amount),
        }
    }
}

/// Spec 03, Events: the fee hold `decision` puts on `coins` at `bid`, if it is one.
///
/// Precondition: `decision` is what [`decide`] returned for `coins` and `bid`.
pub fn fee_hold<T: Copy + Ord>(
    decision: &Decision<T>,
    coins: &[Coin<T>],
    bid: Bid<MaxSpliceInFeeRate>,
) -> Option<FeeHold<T>> {
    match *decision {
        Decision::Hold(Hold::FeeOverLimit { estimate, limit }) => {
            Some(FeeHold::new(coins, |amount| HeldPart::FeeOverLimit {
                amount,
                estimate: estimate.sat_per_vb_ceil(),
                limit,
            }))
        }
        Decision::Hold(Hold::FeeOverShare { fee, share }) => {
            let held = kept(coins.iter().copied(), bid.rate()?);
            Some(FeeHold::new(&held, |amount| HeldPart::FeeOverShare {
                amount,
                fee: Msat::from(fee),
                max_share: share,
            }))
        }
        Decision::Hold(
            Hold::BelowDust { .. }
            | Hold::BelowFee { .. }
            | Hold::NoChannel
            | Hold::Nothing
            | Hold::Waiting,
        )
        | Decision::Start { .. } => None,
    }
}

/// The last fee hold, by reason and held coins; empty at start and kept in memory only.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LastHold<T>(Option<(HeldReason, BTreeSet<T>)>);

impl<T> Default for LastHold<T> {
    fn default() -> Self {
        Self(None)
    }
}

impl<T: Ord> LastHold<T> {
    /// Spec 03, Events: the part to raise when `now` begins a new hold, else `None`. A hold is new
    /// when its reason or held coins differ from the last decision's, or that one held nothing.
    pub fn observe(&mut self, now: Option<FeeHold<T>>) -> Option<HeldPart> {
        let Some(FeeHold { coins, part }) = now else {
            self.0 = None;
            return None;
        };
        let hold = (part.reason(), coins);
        let new = self.0.as_ref() != Some(&hold);
        self.0 = Some(hold);
        new.then_some(part)
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::balance::{BalanceSnapshot, PendingPart, compute_balance};
    use crate::fee_rate::SatPerKvb;

    fn coin(id: u32, sats: u64) -> Coin<u32> {
        Coin {
            id,
            value: Sat(sats),
        }
    }

    fn estimate_bid(kwu: u64) -> Bid<MaxSpliceInFeeRate> {
        Bid::resolve(
            None,
            FeeRate::from_sat_per_kwu(kwu),
            MaxSpliceInFeeRate::default(),
        )
    }

    #[test]
    fn the_splice_in_fee_share_defaults_to_30_percent_and_accepts_1_to_99() {
        let default = MaxSpliceInFeeShare::default();
        assert_eq!(default.percent(), 30);
        assert_eq!(default.to_string(), "30%");
        assert_eq!("30".parse(), Ok(default));
        assert_eq!("1".parse(), Ok(MaxSpliceInFeeShare::new(1).unwrap()));
        assert_eq!("99".parse(), Ok(MaxSpliceInFeeShare::new(99).unwrap()));

        for out in [0_u8, 100, 255] {
            assert_eq!(
                MaxSpliceInFeeShare::new(out),
                Err(FeeShareOutOfRange { percent: out })
            );
            assert_eq!(
                out.to_string().parse::<MaxSpliceInFeeShare>(),
                Err(NotFeeShare::OutOfRange { percent: out })
            );
        }
        assert_eq!(
            "256".parse::<MaxSpliceInFeeShare>(),
            Err(NotFeeShare::TooLarge("256".to_string()))
        );
        for refused in ["", "+30", "-1", "30%", "30.5", " 30"] {
            assert_eq!(
                refused.parse::<MaxSpliceInFeeShare>(),
                Err(NotFeeShare::NotDigits(refused.to_string())),
                "{refused:?}"
            );
        }
    }

    #[test]
    fn confirmed_coins_with_a_ready_channel_within_limits_start_a_splice() {
        let rate = FeeRate::from_sat_per_kwu(500);
        let decision = decide(
            Channel::Ready,
            [coin(1, 10_000)],
            Bid::Estimate(rate),
            MaxSpliceInFeeShare::default(),
        );
        assert_eq!(
            decision,
            Decision::Start {
                included: vec![coin(1, 10_000)],
                max_fee: Sat(435),
                rate,
            }
        );
    }

    #[test]
    fn no_confirmed_coins_holds_with_nothing() {
        let over_limit = Bid::OverLimit {
            estimate: FeeRate::from_sat_per_kwu(10_000),
            limit: MaxSpliceInFeeRate::default(),
        };
        for channel in [Channel::Busy, Channel::Ready, Channel::Unavailable] {
            assert_eq!(
                decide::<u32>(channel, [], over_limit, MaxSpliceInFeeShare::default()),
                Decision::Hold(Hold::Nothing)
            );
        }
    }

    #[test]
    fn confirmed_coins_with_no_usable_channel_hold_with_no_channel() {
        assert_eq!(
            decide(
                Channel::Unavailable,
                [coin(1, 10_000)],
                estimate_bid(500),
                MaxSpliceInFeeShare::default(),
            ),
            Decision::Hold(Hold::NoChannel)
        );
    }

    #[test]
    fn confirmed_coins_while_another_splice_is_unlocked_hold_with_waiting() {
        assert_eq!(
            decide(
                Channel::Busy,
                [coin(1, 10_000)],
                estimate_bid(500),
                MaxSpliceInFeeShare::default(),
            ),
            Decision::Hold(Hold::Waiting)
        );
    }

    #[test]
    fn confirmed_coins_when_the_estimate_is_over_the_limit_hold_with_fee_over_limit() {
        let limit = MaxSpliceInFeeRate::default();
        let estimate = FeeRate::from_sat_per_kwu(6_251);
        let bid = Bid::resolve(None, estimate, limit);
        let held = Hold::FeeOverLimit { estimate, limit };
        assert_eq!(
            decide(
                Channel::Ready,
                [coin(1, 100_000)],
                bid,
                MaxSpliceInFeeShare::default(),
            ),
            Decision::Hold(held)
        );
        assert_eq!(
            held.to_string(),
            "fee estimate 26 sat/vB is over the limit of 25 sat/vB"
        );
    }

    #[test]
    fn an_estimate_exactly_at_the_limit_starts_a_splice() {
        let limit = MaxSpliceInFeeRate::default();
        let estimate = FeeRate::from_sat_per_kwu(6_250);
        let bid = Bid::resolve(None, estimate, limit);
        assert_eq!(
            decide(
                Channel::Ready,
                [coin(1, 100_000)],
                bid,
                MaxSpliceInFeeShare::default(),
            ),
            Decision::Start {
                included: vec![coin(1, 100_000)],
                max_fee: Sat(5_438),
                rate: estimate,
            }
        );
    }

    #[test]
    fn a_coin_worth_at_most_its_input_fee_is_left_out() {
        let rate = FeeRate::from_sat_per_kwu(500);
        assert_eq!(input_fee(rate), Sat(136));
        let decision = decide(
            Channel::Ready,
            [coin(1, 135), coin(2, 136), coin(3, 137), coin(4, 10_000)],
            Bid::Estimate(rate),
            MaxSpliceInFeeShare::default(),
        );
        assert_eq!(
            decision,
            Decision::Start {
                included: vec![coin(3, 137), coin(4, 10_000)],
                max_fee: Sat(571),
                rate,
            }
        );
    }

    #[test]
    fn when_every_coin_is_at_most_its_input_fee_the_splice_holds_with_below_fee() {
        let rate = FeeRate::from_sat_per_kwu(253);
        assert_eq!(input_fee(rate), Sat(69));
        let held = Hold::BelowFee {
            rate: ResolvedRate::Estimate(rate),
        };
        assert_eq!(
            decide(
                Channel::Ready,
                [coin(1, 1), coin(2, 68), coin(3, 69)],
                Bid::Estimate(rate),
                MaxSpliceInFeeShare::default(),
            ),
            Decision::Hold(held)
        );
        assert_eq!(
            held.to_string(),
            "every confirmed coin is at most its input fee at 1.012 sat/vB"
        );
    }

    #[test]
    fn a_splice_at_exactly_30_percent_fee_share_starts_and_one_over_holds() {
        let rate = FeeRate::from_sat_per_kwu(500);
        let share = MaxSpliceInFeeShare::default();
        assert_eq!(splice_fee_sats(1, rate), 435);
        assert_eq!(
            decide(Channel::Ready, [coin(1, 1_450)], Bid::Estimate(rate), share),
            Decision::Start {
                included: vec![coin(1, 1_450)],
                max_fee: Sat(435),
                rate,
            }
        );
        let held = Hold::FeeOverShare {
            fee: Sat(435),
            share,
        };
        assert_eq!(
            decide(Channel::Ready, [coin(1, 1_449)], Bid::Estimate(rate), share),
            Decision::Hold(held)
        );
        assert_eq!(
            held.to_string(),
            "splice fee 435 sat is over 30% of the coins"
        );
    }

    #[test]
    fn a_splice_adding_545_sat_holds_as_below_dust_and_546_sat_starts() {
        let rate = FeeRate::from_sat_per_kwu(253);
        let share = MaxSpliceInFeeShare::default();
        assert_eq!(splice_fee_sats(1, rate), 221);
        let held = Hold::BelowDust {
            added: Sat(545),
            limit: DUST_LIMIT,
        };
        assert_eq!(
            decide(Channel::Ready, [coin(1, 766)], Bid::Estimate(rate), share),
            Decision::Hold(held)
        );
        assert_eq!(
            held.to_string(),
            "splice-in would add 545 sat, below the 546 sat dust limit"
        );
        assert_eq!(
            decide(Channel::Ready, [coin(1, 767)], Bid::Estimate(rate), share),
            Decision::Start {
                included: vec![coin(1, 767)],
                max_fee: Sat(221),
                rate,
            }
        );
    }

    #[test]
    fn fee_over_share_takes_precedence_over_below_dust() {
        let rate = FeeRate::from_sat_per_kwu(253);
        let share = MaxSpliceInFeeShare::default();
        assert_eq!(
            decide(Channel::Ready, [coin(1, 736)], Bid::Estimate(rate), share),
            Decision::Hold(Hold::FeeOverShare {
                fee: Sat(221),
                share,
            })
        );
        assert_eq!(
            decide(Channel::Ready, [coin(1, 737)], Bid::Estimate(rate), share),
            Decision::Hold(Hold::BelowDust {
                added: Sat(516),
                limit: DUST_LIMIT,
            })
        );
    }

    #[test]
    fn a_splice_fee_past_a_u64_is_checked_without_truncating() {
        let rate = FeeRate::from_sat_per_kwu(u64::MAX);
        let share = MaxSpliceInFeeShare::new(55).unwrap();
        assert_eq!(
            decide(
                Channel::Ready,
                [coin(1, u64::MAX), coin(2, u64::MAX)],
                Bid::Estimate(rate),
                share,
            ),
            Decision::Hold(Hold::FeeOverShare {
                fee: Sat(u64::MAX),
                share,
            })
        );
    }

    #[test]
    fn left_out_coins_do_not_count_toward_the_splice_fee_or_value() {
        let rate = FeeRate::from_sat_per_kwu(500);
        let share = MaxSpliceInFeeShare::default();
        assert_eq!(
            decide(
                Channel::Ready,
                [coin(1, 136), coin(2, 1_449)],
                Bid::Estimate(rate),
                share,
            ),
            Decision::Hold(Hold::FeeOverShare {
                fee: Sat(435),
                share,
            })
        );
        assert_eq!(
            decide(
                Channel::Ready,
                [coin(1, 136), coin(2, 1_450)],
                Bid::Estimate(rate),
                share,
            ),
            Decision::Start {
                included: vec![coin(2, 1_450)],
                max_fee: Sat(435),
                rate,
            }
        );
    }

    #[test]
    fn additional_coins_add_one_p2wpkh_input_weight_each() {
        let rate = FeeRate::from_sat_per_kwu(500);
        let share = MaxSpliceInFeeShare::default();
        assert_eq!(splice_fee_sats(2, rate), 571);
        assert_eq!(
            decide(
                Channel::Ready,
                [coin(1, 952), coin(2, 952)],
                Bid::Estimate(rate),
                share,
            ),
            Decision::Start {
                included: vec![coin(1, 952), coin(2, 952)],
                max_fee: Sat(571),
                rate,
            }
        );
        assert_eq!(
            decide(
                Channel::Ready,
                [coin(1, 952), coin(2, 951)],
                Bid::Estimate(rate),
                share,
            ),
            Decision::Hold(Hold::FeeOverShare {
                fee: Sat(571),
                share,
            })
        );
    }

    #[test]
    fn hold_reasons_follow_spec_precedence() {
        let limit = MaxSpliceInFeeRate(SatPerVb::new(1).unwrap());
        let estimate = FeeRate::from_sat_per_kwu(1_000);
        let over_limit = Bid::resolve(None, estimate, limit);
        let share = MaxSpliceInFeeShare::default();

        assert_eq!(
            decide(Channel::Unavailable, [coin(1, 1)], over_limit, share),
            Decision::Hold(Hold::NoChannel)
        );
        assert_eq!(
            decide(Channel::Busy, [coin(1, 1)], over_limit, share),
            Decision::Hold(Hold::Waiting)
        );
        assert_eq!(
            decide(Channel::Ready, [coin(1, 1)], over_limit, share),
            Decision::Hold(Hold::FeeOverLimit { estimate, limit })
        );
    }

    fn any_coins() -> impl Strategy<Value = Vec<Coin<usize>>> {
        let value = prop_oneof![3 => 0..=20_000_u64, 1 => any::<u64>()];
        proptest::collection::vec(value, 0..8).prop_map(|values| {
            values
                .into_iter()
                .enumerate()
                .map(|(id, sats)| Coin {
                    id,
                    value: Sat(sats),
                })
                .collect()
        })
    }

    fn any_channel() -> impl Strategy<Value = Channel> {
        prop_oneof![
            Just(Channel::Busy),
            Just(Channel::Ready),
            Just(Channel::Unavailable),
        ]
    }

    fn any_bid() -> impl Strategy<Value = Bid<MaxSpliceInFeeRate>> {
        let rate = prop_oneof![3 => 253..=25_000_u64, 1 => any::<u64>()]
            .prop_map(FeeRate::from_sat_per_kwu);
        let sat_vb = prop_oneof![3 => 1..=100_u64, 1 => 1..=u64::MAX]
            .prop_map(|v| SatPerVb::new(v).unwrap());
        let limit = sat_vb.clone().prop_map(MaxSpliceInFeeRate);
        let named = sat_vb.prop_map(SatPerKvb::from_sat_per_vb);
        (proptest::option::of(named), rate, limit)
            .prop_map(|(named, estimate, limit)| Bid::resolve(named, estimate, limit))
    }

    fn any_share() -> impl Strategy<Value = MaxSpliceInFeeShare> {
        (MaxSpliceInFeeShare::MIN..=MaxSpliceInFeeShare::MAX)
            .prop_map(|percent| MaxSpliceInFeeShare::new(percent).unwrap())
    }

    fn estimate(sat_per_kwu: u64) -> Bid<MaxSpliceInFeeRate> {
        Bid::Estimate(FeeRate::from_sat_per_kwu(sat_per_kwu))
    }

    #[test]
    fn a_start_waits_while_a_bought_invoice_is_open() {
        let coins = [coin(1, 50_000), coin(2, 50_000)];
        let start = decide(
            Channel::Ready,
            coins,
            estimate(500),
            MaxSpliceInFeeShare::default(),
        );
        assert!(matches!(start, Decision::Start { .. }));
        let newest = |confirmations| move |id: &u32| if *id == 2 { confirmations } else { 100 };

        for confirmations in [1, 5] {
            assert_eq!(
                behind_bought(start.clone(), true, newest(confirmations)),
                Decision::Hold(Hold::Waiting)
            );
            assert_eq!(
                behind_bought(start.clone(), false, newest(confirmations)),
                start
            );
        }
        assert_eq!(behind_bought(start.clone(), true, newest(6)), start);
    }

    #[test]
    fn a_coin_left_out_of_a_start_does_not_make_it_wait() {
        let coins = [coin(1, 50_000), coin(2, 1)];
        let start = decide(
            Channel::Ready,
            coins,
            estimate(500),
            MaxSpliceInFeeShare::default(),
        );
        let confirmations = |id: &u32| if *id == 2 { 1 } else { 6 };
        assert!(matches!(
            &start,
            Decision::Start { included, .. } if matches!(included[..], [Coin { id: 1, .. }])
        ));
        assert_eq!(behind_bought(start.clone(), true, confirmations), start);
    }

    #[test]
    fn a_fee_hold_is_not_replaced_by_a_bought_invoice() {
        let share = MaxSpliceInFeeShare::default();
        let held = decide(Channel::Ready, [coin(1, 600)], estimate(253), share);
        assert!(matches!(held, Decision::Hold(Hold::FeeOverShare { .. })));
        assert_eq!(behind_bought(held.clone(), true, |_| 1), held);
    }

    proptest! {
        #[test]
        fn every_started_splice_leaves_out_only_coins_at_most_their_input_fee_and_respects_share(
            channel in any_channel(),
            coins in any_coins(),
            bid in any_bid(),
            share in any_share(),
        ) {
            let decision = decide(channel, coins.clone(), bid, share);
            match decision {
                Decision::Hold(Hold::BelowDust { added, limit }) => {
                    let rate = bid.rate().unwrap();
                    let kept: Vec<_> = coins.iter().filter(|c| c.value > input_fee(rate)).collect();
                    let total: u128 = kept.iter().map(|c| u128::from(c.value.0)).sum();
                    let exact_fee = splice_fee_sats(kept.len(), rate);
                    prop_assert_eq!(channel, Channel::Ready);
                    prop_assert!(!kept.is_empty());
                    prop_assert!(
                        exact_fee
                            .checked_mul(100)
                            .is_some_and(|scaled| scaled <= total.saturating_mul(u128::from(share.percent())))
                    );
                    prop_assert_eq!(limit, DUST_LIMIT);
                    prop_assert_eq!(u128::from(added.0), total - exact_fee);
                    prop_assert!(added < DUST_LIMIT);
                }
                Decision::Hold(Hold::BelowFee { rate }) => {
                    prop_assert_eq!(channel, Channel::Ready);
                    prop_assert_eq!(bid.resolved(), Some(rate));
                    prop_assert!(!coins.is_empty());
                    prop_assert!(coins.iter().all(|c| c.value <= input_fee(rate.fee_rate())));
                }
                Decision::Hold(Hold::FeeOverLimit { estimate, limit }) => {
                    prop_assert_eq!(channel, Channel::Ready);
                    prop_assert!(!coins.is_empty());
                    prop_assert_eq!(bid, Bid::OverLimit { estimate, limit });
                }
                Decision::Hold(Hold::FeeOverShare { fee, share: held_share }) => {
                    let rate = bid.rate().unwrap();
                    let kept: Vec<_> = coins.iter().filter(|c| c.value > input_fee(rate)).collect();
                    let total: u128 = kept.iter().map(|c| u128::from(c.value.0)).sum();
                    let exact_fee = splice_fee_sats(kept.len(), rate);
                    prop_assert_eq!(channel, Channel::Ready);
                    prop_assert_eq!(held_share, share);
                    prop_assert!(!kept.is_empty());
                    prop_assert_eq!(fee, Sat(u64::try_from(exact_fee).unwrap_or(u64::MAX)));
                    prop_assert!(
                        exact_fee
                            .checked_mul(100)
                            .is_none_or(|scaled| scaled > total.saturating_mul(u128::from(share.percent())))
                    );
                }
                Decision::Hold(Hold::NoChannel) => {
                    prop_assert_eq!(channel, Channel::Unavailable);
                    prop_assert!(!coins.is_empty());
                }
                Decision::Hold(Hold::Nothing) => {
                    prop_assert!(coins.is_empty());
                }
                Decision::Hold(Hold::Waiting) => {
                    prop_assert_eq!(channel, Channel::Busy);
                    prop_assert!(!coins.is_empty());
                }
                Decision::Start {
                    included,
                    max_fee,
                    rate,
                } => {
                    prop_assert_eq!(channel, Channel::Ready);
                    prop_assert_eq!(bid.rate(), Some(rate));
                    let kept: Vec<_> = coins
                        .iter()
                        .copied()
                        .filter(|c| c.value > input_fee(rate))
                        .collect();
                    let total: u128 = kept.iter().map(|c| u128::from(c.value.0)).sum();
                    let exact_fee = splice_fee_sats(kept.len(), rate);
                    prop_assert_eq!(&included, &kept);
                    prop_assert_eq!(max_fee, Sat(u64::try_from(exact_fee).unwrap_or(u64::MAX)));
                    prop_assert!(!included.is_empty());
                    prop_assert!(
                        exact_fee
                            .checked_mul(100)
                            .is_some_and(|scaled| scaled <= total.saturating_mul(u128::from(share.percent())))
                    );
                    prop_assert!(total - exact_fee >= u128::from(DUST_LIMIT.0));
                }
            }
        }

        #[test]
        fn a_looser_fee_share_never_holds_a_splice_a_tighter_one_starts(
            coins in any_coins(),
            bid in any_bid(),
            shares in (any_share(), any_share()),
        ) {
            let (tighter, looser) = (shares.0.min(shares.1), shares.0.max(shares.1));
            if let Decision::Start {
                included,
                max_fee,
                rate,
            } = decide(Channel::Ready, coins.clone(), bid, tighter)
            {
                prop_assert_eq!(
                    decide(Channel::Ready, coins, bid, looser),
                    Decision::Start {
                        included,
                        max_fee,
                        rate,
                    }
                );
            }
        }
    }

    fn held(
        channel: Channel,
        coins: &[Coin<u32>],
        bid: Bid<MaxSpliceInFeeRate>,
    ) -> Option<FeeHold<u32>> {
        let decision = decide(
            channel,
            coins.iter().copied(),
            bid,
            MaxSpliceInFeeShare::default(),
        );
        fee_hold(&decision, coins, bid)
    }

    fn over_share(amount_sats: u64, fee_sats: u64) -> HeldPart {
        HeldPart::FeeOverShare {
            amount: Msat::from(Sat(amount_sats)),
            fee: Msat::from(Sat(fee_sats)),
            max_share: MaxSpliceInFeeShare::default(),
        }
    }

    fn over_limit_bid(kwu: u64) -> Bid<MaxSpliceInFeeRate> {
        Bid::resolve(
            None,
            FeeRate::from_sat_per_kwu(kwu),
            MaxSpliceInFeeRate::default(),
        )
    }

    #[test]
    fn a_fee_hold_is_raised_once_per_hold_not_once_per_block() {
        let mut last = LastHold::default();
        let coins = [coin(1, 600)];
        assert_eq!(
            last.observe(held(Channel::Ready, &coins, estimate_bid(253))),
            Some(over_share(600, 221))
        );
        assert_eq!(
            last.observe(held(Channel::Ready, &coins, estimate_bid(253))),
            None
        );
        assert_eq!(
            held(Channel::Ready, &coins, estimate_bid(300)).map(|hold| hold.part),
            Some(over_share(600, 261))
        );
        assert_eq!(
            last.observe(held(Channel::Ready, &coins, estimate_bid(300))),
            None
        );

        let mut last = LastHold::default();
        assert_eq!(
            last.observe(held(Channel::Ready, &coins, over_limit_bid(6_251))),
            Some(HeldPart::FeeOverLimit {
                amount: Msat(600_000),
                estimate: SatPerVb::new(26).unwrap(),
                limit: MaxSpliceInFeeRate::default(),
            })
        );
        assert_eq!(
            last.observe(held(Channel::Ready, &coins, over_limit_bid(7_000))),
            None
        );
    }

    #[test]
    fn a_new_hold_begins_when_the_held_coins_change() {
        let mut last = LastHold::default();
        let one = [coin(1, 600)];
        let two = [coin(1, 600), coin(2, 100)];
        assert_eq!(
            last.observe(held(Channel::Ready, &one, estimate_bid(253))),
            Some(over_share(600, 221))
        );
        assert_eq!(
            last.observe(held(Channel::Ready, &two, estimate_bid(253))),
            Some(over_share(700, 289))
        );
        assert_eq!(
            last.observe(held(Channel::Ready, &one, estimate_bid(253))),
            Some(over_share(600, 221))
        );
        let other = [coin(3, 600)];
        assert_eq!(
            last.observe(held(Channel::Ready, &other, estimate_bid(253))),
            Some(over_share(600, 221))
        );
    }

    #[test]
    fn a_new_hold_begins_when_its_reason_changes() {
        let mut last = LastHold::default();
        let coins = [coin(1, 600)];
        assert_eq!(
            last.observe(held(Channel::Ready, &coins, estimate_bid(253))),
            Some(over_share(600, 221))
        );
        assert_eq!(
            last.observe(held(Channel::Ready, &coins, over_limit_bid(6_251))),
            Some(HeldPart::FeeOverLimit {
                amount: Msat(600_000),
                estimate: SatPerVb::new(26).unwrap(),
                limit: MaxSpliceInFeeRate::default(),
            })
        );
        assert_eq!(
            last.observe(held(Channel::Ready, &coins, estimate_bid(253))),
            Some(over_share(600, 221))
        );
    }

    fn other_decisions() -> [Decision<u32>; 6] {
        let rate = FeeRate::from_sat_per_kwu(253);
        [
            Decision::Hold(Hold::BelowDust {
                added: Sat(379),
                limit: DUST_LIMIT,
            }),
            Decision::Hold(Hold::BelowFee {
                rate: ResolvedRate::Estimate(rate),
            }),
            Decision::Hold(Hold::NoChannel),
            Decision::Hold(Hold::Nothing),
            Decision::Hold(Hold::Waiting),
            Decision::Start {
                included: vec![coin(1, 600)],
                max_fee: Sat(221),
                rate,
            },
        ]
    }

    #[test]
    fn only_holds_over_the_fee_limit_or_share_are_raised() {
        let coins = [coin(1, 600)];
        for decision in other_decisions() {
            assert_eq!(
                fee_hold(&decision, &coins, estimate_bid(253)),
                None,
                "{decision:?}"
            );
            assert_eq!(
                LastHold::default().observe(fee_hold(&decision, &coins, estimate_bid(253))),
                None
            );
        }
    }

    #[test]
    fn a_hold_ends_when_its_coins_start_a_splice_or_wait_for_another_reason() {
        let coins = [coin(1, 600)];
        for decision in other_decisions() {
            let mut last = LastHold::default();
            assert_eq!(
                last.observe(held(Channel::Ready, &coins, estimate_bid(253))),
                Some(over_share(600, 221))
            );
            assert_eq!(
                last.observe(fee_hold(&decision, &coins, estimate_bid(253))),
                None
            );
            assert_eq!(
                last.observe(held(Channel::Ready, &coins, estimate_bid(253))),
                Some(over_share(600, 221)),
                "after {decision:?}"
            );
        }
    }

    #[test]
    fn a_hold_still_in_place_at_a_restart_is_raised_again_with_a_fresh_snapshot() {
        let coins = [coin(1, 50_000)];
        let limit = MaxSpliceInFeeRate(SatPerVb::new(4).unwrap());
        let at = |kwu| {
            held(
                Channel::Ready,
                &coins,
                Bid::resolve(None, FeeRate::from_sat_per_kwu(kwu), limit),
            )
        };
        let over_limit = |estimate| {
            Some(HeldPart::FeeOverLimit {
                amount: Msat(50_000_000),
                estimate: SatPerVb::new(estimate).unwrap(),
                limit,
            })
        };
        let mut before = LastHold::default();
        assert_eq!(before.observe(at(1_250)), over_limit(5));
        assert_eq!(before.observe(at(1_500)), None);
        let mut after = LastHold::default();
        assert_eq!(after.observe(at(1_500)), over_limit(6));
        assert_eq!(after.observe(at(1_500)), None);
    }

    #[test]
    fn a_fee_change_that_moves_a_coin_across_its_input_fee_begins_a_new_hold() {
        let coins = [coin(1, 600), coin(2, 100)];
        let mut last = LastHold::default();
        assert_eq!(
            last.observe(held(Channel::Ready, &coins, estimate_bid(253))),
            Some(over_share(700, 289))
        );
        assert_eq!(input_fee(FeeRate::from_sat_per_kwu(400)), Sat(109));
        assert_eq!(
            last.observe(held(Channel::Ready, &coins, estimate_bid(400))),
            Some(over_share(600, 348))
        );
        assert_eq!(
            last.observe(held(Channel::Ready, &coins, estimate_bid(400))),
            None
        );
        assert_eq!(
            last.observe(held(Channel::Ready, &coins, estimate_bid(253))),
            Some(over_share(700, 289))
        );
    }

    #[test]
    fn a_coin_worth_at_most_its_input_fee_joins_no_hold_over_the_fee_share() {
        let one = [coin(1, 600)];
        let with_small = [coin(1, 600), coin(2, 69)];
        assert_eq!(
            held(Channel::Ready, &with_small, estimate_bid(253)),
            Some(FeeHold {
                coins: BTreeSet::from([1]),
                part: over_share(600, 221),
            })
        );
        let mut last = LastHold::default();
        assert_eq!(
            last.observe(held(Channel::Ready, &one, estimate_bid(253))),
            Some(over_share(600, 221))
        );
        assert_eq!(
            last.observe(held(Channel::Ready, &with_small, estimate_bid(253))),
            None
        );
    }

    fn pending_part(part: HeldPart) -> PendingPart<u8> {
        match part {
            HeldPart::FeeOverLimit {
                amount,
                estimate,
                limit,
            } => PendingPart::FeeOverLimit {
                amount,
                estimate,
                limit,
            },
            HeldPart::FeeOverShare {
                amount,
                fee,
                max_share,
            } => PendingPart::FeeOverShare {
                amount,
                fee,
                max_share,
            },
        }
    }

    proptest! {
        #[test]
        fn a_raised_hold_reports_the_pending_part_the_balance_shows_when_the_hold_begins(
            coins in any_coins(),
            bid in any_bid(),
            share in any_share(),
        ) {
            let decision = decide(Channel::Ready, coins.clone(), bid, share);
            let raised = LastHold::default().observe(fee_hold(&decision, &coins, bid));
            prop_assert_eq!(
                raised.is_some(),
                matches!(
                    decision,
                    Decision::Hold(Hold::FeeOverLimit { .. } | Hold::FeeOverShare { .. })
                )
            );
            let computed = compute_balance(BalanceSnapshot::<u8> {
                spendable: Vec::new(),
                incoming_htlcs: Vec::new(),
                unconfirmed: Vec::new(),
                confirmed: coins.iter().map(|coin| coin.value).collect(),
                live_splice_ins: Vec::new(),
                channel: Channel::Ready,
                bid,
                max_splice_in_fee_share: share,
                claims: Vec::new(),
                tip: 100,
                sends: Vec::new(),
                stuck_send_after: crate::outgoing::StuckSendAfter::default(),
                has_closing_or_changed_channel: false,
                has_missing_splice_in_record: false,
                has_unaccounted_locked_coins: false,
                has_undecodable_splice_in_record: false,
            });
            let fee_parts: Vec<PendingPart<u8>> = computed
                .pending
                .into_iter()
                .filter(|part| {
                    matches!(
                        part,
                        PendingPart::FeeOverLimit { .. } | PendingPart::FeeOverShare { .. }
                    )
                })
                .collect();
            prop_assert_eq!(
                fee_parts,
                raised.map(pending_part).into_iter().collect::<Vec<_>>()
            );
        }

        #[test]
        fn observing_the_same_hold_again_never_raises(
            channel in any_channel(),
            coins in any_coins(),
            bid in any_bid(),
            share in any_share(),
        ) {
            let decision = decide(channel, coins.clone(), bid, share);
            let hold = fee_hold(&decision, &coins, bid);
            let mut last = LastHold::default();
            prop_assert_eq!(last.observe(hold.clone()), hold.as_ref().map(|hold| hold.part));
            prop_assert_eq!(last.observe(hold), None);
        }
    }
}
