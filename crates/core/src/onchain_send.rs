//! Spec 03, Sends on chain and Fee rate: the rate a send bids, whether it is spliced out of the
//! channel or spends the wallet's coins, why it is refused, and the state of a signed one.

use std::fmt;
use std::num::NonZeroU32;

use bitcoin::Address;

use crate::amount::{Msat, Sat};
use crate::fee_rate::{
    FeePriority, FeeRate, MaxOnchainSendFeeRate, OnchainFeeEstimates, ResolvedRate, SatPerKvb,
};
use crate::receive::UnlockedSplice;

/// A send on chain, by the 32 bytes its client chose.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct OnchainSendId(pub [u8; 32]);

/// The record's key: 64 lowercase hex characters.
impl fmt::Display for OnchainSendId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        crate::hex::fmt_lower(f, &self.0)
    }
}

/// A fee rate the send's request names.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NamedRate {
    pub rate: SatPerKvb,
    /// Whether the request allows `rate` to be under the estimate.
    pub below_estimate: bool,
}

/// How a send's request sets its fee rate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FeeSelection {
    Custom(NamedRate),
    Priority(FeePriority),
}

impl Default for FeeSelection {
    fn default() -> Self {
        Self::Priority(FeePriority::Medium)
    }
}

impl FeeSelection {
    /// The estimate the selection is taken against: its tier's, or for a named rate the medium.
    pub const fn estimate(self, estimates: OnchainFeeEstimates) -> SatPerKvb {
        match self {
            Self::Custom(_) => estimates.medium,
            Self::Priority(priority) => estimates.rate(priority),
        }
    }
}

/// Why a send has no fee rate to bid.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum RateRefused {
    /// The request names `named`, under `estimate`, without allowing it.
    #[error("{named} is below the estimate of {}", .estimate.sat_per_kvb())]
    BelowEstimate { named: SatPerKvb, estimate: FeeRate },
    /// The request names no rate, and its tier's estimate is over the wallet's limit.
    #[error("the estimate of {} is over the limit of {limit}", .estimate.sat_per_kvb())]
    OverLimit {
        estimate: FeeRate,
        limit: MaxOnchainSendFeeRate,
    },
}

/// The rate a send bids: the one it names, with no limit check, else its tier's estimate.
///
/// # Errors
///
/// The named rate is below the medium estimate without allowing it, or none is named and the
/// tier's estimate is over `limit`.
pub fn rate(
    selection: FeeSelection,
    estimates: OnchainFeeEstimates,
    limit: MaxOnchainSendFeeRate,
) -> Result<ResolvedRate, RateRefused> {
    let estimate = FeeRate::from(selection.estimate(estimates));
    match selection {
        FeeSelection::Custom(NamedRate {
            rate,
            below_estimate,
        }) => {
            if !below_estimate && FeeRate::from(rate) < estimate {
                Err(RateRefused::BelowEstimate {
                    named: rate,
                    estimate,
                })
            } else {
                Ok(ResolvedRate::Named(rate))
            }
        }
        FeeSelection::Priority(_) => {
            if estimate > FeeRate::from(limit) {
                Err(RateRefused::OverLimit { estimate, limit })
            } else {
                Ok(ResolvedRate::Estimate(estimate))
            }
        }
    }
}

/// A whole number of satoshis above zero.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ExactAmount(Sat);

/// Why an amount cannot be sent on chain, whatever the wallet holds.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum NotExactAmount {
    #[error("{0} is not a whole number of satoshis")]
    NotWholeSats(Msat),
    #[error("a send on chain needs an amount above zero")]
    Zero,
}

impl ExactAmount {
    pub const fn sat(self) -> Sat {
        self.0
    }
}

impl TryFrom<Msat> for ExactAmount {
    type Error = NotExactAmount;

    fn try_from(amount: Msat) -> Result<Self, NotExactAmount> {
        match (amount.0 / 1_000, amount.0 % 1_000) {
            (0, 0) => Err(NotExactAmount::Zero),
            (sats, 0) => Ok(Self(Sat(sats))),
            _ => Err(NotExactAmount::NotWholeSats(amount)),
        }
    }
}

/// How much a send asks to pay.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Amount {
    /// The most the wallet can send.
    All,
    Exact(ExactAmount),
}

impl fmt::Display for Amount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::All => f.write_str("all"),
            Self::Exact(exact) => write!(f, "{}", exact.sat()),
        }
    }
}

/// An unspent output of the on-chain wallet.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Unspent {
    pub value: Sat,
    pub confirmed: bool,
    /// Whether a splice may spend it, or its owner is unknown; a send never does.
    pub locked: bool,
}

/// What a send can be paid from. Each `max` is LDK Node's, for the send's address and rate: what
/// can arrive once the fee is paid, zero if that is nothing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Source<Tx> {
    /// The usable channel with the LSP, with no splice of the wallet's unlocked.
    Channel { max: Sat },
    /// The on-chain wallet. Only for a wallet with no channel with the LSP listed in any state: one
    /// that is merely offline is [`Self::Unusable`].
    Coins { unspent: Vec<Unspent>, max: Sat },
    /// A channel with the LSP, usable or not, whose splice of the wallet's is unlocked.
    Splicing(UnlockedSplice<Tx>),
    /// A channel with the LSP that cannot splice now: opening, offline or closing.
    Unusable,
}

/// What the coins a send from the on-chain wallet cannot spend are worth; zero for a send from the
/// channel. A coin both locked and unconfirmed counts as locked.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LeftOut {
    pub locked: Sat,
    pub unconfirmed: Sat,
}

impl LeftOut {
    const NOTHING: Self = Self {
        locked: Sat(0),
        unconfirmed: Sat(0),
    };
}

impl fmt::Display for LeftOut {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} locked and {} unconfirmed",
            self.locked, self.unconfirmed
        )
    }
}

/// How a send is made; `rate` is both its bid and the most it may pay.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Decision {
    /// Spend on-chain coins, confirmed and unlocked ones only.
    Direct {
        amount: Sat,
        rate: ResolvedRate,
    },
    /// Spend every confirmed, unlocked coin, leaving `left_out` behind.
    DirectAll {
        left_out: LeftOut,
        rate: ResolvedRate,
    },
    SpliceOut {
        amount: Sat,
        rate: ResolvedRate,
    },
    /// Splice out the most the channel allows, leaving it open.
    SpliceOutAll {
        rate: ResolvedRate,
    },
}

/// How a direct send spends confirmed, unlocked on-chain coins.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Direct {
    /// Spend every confirmed, unlocked coin, leaving `left_out` behind.
    All {
        left_out: LeftOut,
        rate: ResolvedRate,
    },
    Exact {
        amount: Sat,
        rate: ResolvedRate,
    },
}

impl From<Direct> for Decision {
    fn from(direct: Direct) -> Self {
        match direct {
            Direct::All { left_out, rate } => Self::DirectAll { left_out, rate },
            Direct::Exact { amount, rate } => Self::Direct { amount, rate },
        }
    }
}

/// How a send is spliced out of the channel.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SpliceOut {
    /// The most the channel allows, leaving it open.
    All {
        rate: ResolvedRate,
    },
    Exact {
        amount: Sat,
        rate: ResolvedRate,
    },
}

impl From<SpliceOut> for Decision {
    fn from(splice_out: SpliceOut) -> Self {
        match splice_out {
            SpliceOut::All { rate } => Self::SpliceOutAll { rate },
            SpliceOut::Exact { amount, rate } => Self::SpliceOut { amount, rate },
        }
    }
}

/// Why a send is refused, with nothing moved.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum Refused<Tx> {
    /// Nodes relay no output of `amount` to the address, so it would never confirm.
    #[error("{amount} is below {limit}, the least an output to the address can carry")]
    BelowDust { amount: Sat, limit: Sat },
    #[error("the channel with the LSP is not usable now")]
    ChannelUnusable,
    #[error("a closed channel still has unresolved funds")]
    CloseUnresolved,
    /// Everything was asked for, and no coin is confirmed and unlocked.
    #[error("the wallet has no coin it can spend now: {left_out}")]
    NoSpendableCoin { left_out: LeftOut },
    /// Everything was asked for, and it does not cover the fee and an output that relays.
    #[error("nothing is left to send at {rate} once the fee is paid{}", besides(*.left_out))]
    NothingToSend {
        left_out: LeftOut,
        rate: ResolvedRate,
    },
    #[error("{amount} is over {max}, the most the wallet can send at {rate}{}", besides(*.left_out))]
    OverMaximum {
        amount: Sat,
        left_out: LeftOut,
        max: Sat,
        rate: ResolvedRate,
    },
    #[error("the wallet's last splice has yet to lock: {0}")]
    SpliceUnlocked(UnlockedSplice<Tx>),
}

fn besides(left_out: LeftOut) -> String {
    if left_out == LeftOut::NOTHING {
        String::new()
    } else {
        format!(", besides {left_out}")
    }
}

fn total(unspent: &[Unspent], counted: impl Fn(&Unspent) -> bool) -> Sat {
    unspent
        .iter()
        .filter(|coin| counted(coin))
        .fold(Sat(0), |sum, coin| Sat(sum.0.saturating_add(coin.value.0)))
}

/// What a direct send cannot spend of `unspent`.
pub fn left_out(unspent: &[Unspent]) -> LeftOut {
    LeftOut {
        locked: total(unspent, |coin| coin.locked),
        unconfirmed: total(unspent, |coin| !coin.confirmed && !coin.locked),
    }
}

/// What a direct send can spend of `unspent`: the confirmed, unlocked coins.
pub fn spendable(unspent: &[Unspent]) -> Sat {
    total(unspent, |coin| coin.confirmed && !coin.locked)
}

/// Refuses an exact amount that no output to `to` can carry; returns the least one can.
fn above_dust<Tx>(to: &Address, amount: Amount) -> Result<Sat, Refused<Tx>> {
    let limit = Sat(to.script_pubkey().minimal_non_dust().to_sat());
    match amount {
        Amount::Exact(ExactAmount(amount)) if amount < limit => {
            Err(Refused::BelowDust { amount, limit })
        }
        Amount::All | Amount::Exact(_) => Ok(limit),
    }
}

/// Refuses an exact amount over `max`, and everything if that is under `dust`.
fn within<Tx>(
    amount: Amount,
    dust: Sat,
    max: Sat,
    left_out: LeftOut,
    rate: ResolvedRate,
) -> Result<(), Refused<Tx>> {
    match amount {
        Amount::All if max < dust => Err(Refused::NothingToSend { left_out, rate }),
        Amount::Exact(ExactAmount(amount)) if amount > max => Err(Refused::OverMaximum {
            amount,
            left_out,
            max,
            rate,
        }),
        Amount::All | Amount::Exact(_) => Ok(()),
    }
}

/// How to splice `amount` out to `to` at `rate`, from a usable channel with no splice of the
/// wallet's unlocked. `max` is LDK Node's, as for [`Source::Channel`].
///
/// # Errors
///
/// The amount is one no output to `to` can carry or over `max`, or everything comes to nothing.
pub fn splice_out<Tx>(
    max: Sat,
    to: &Address,
    amount: Amount,
    rate: ResolvedRate,
) -> Result<SpliceOut, Refused<Tx>> {
    let dust = above_dust(to, amount)?;
    within(amount, dust, max, LeftOut::NOTHING, rate)?;
    Ok(match amount {
        Amount::All => SpliceOut::All { rate },
        Amount::Exact(ExactAmount(amount)) => SpliceOut::Exact { amount, rate },
    })
}

/// How to send `amount` to `to` at `rate` directly from confirmed, unlocked on-chain coins.
/// `max` is LDK Node's, as for [`Source::Coins`].
///
/// # Errors
///
/// The amount is one no output to `to` can carry or over `max`, everything comes to nothing, or no
/// coin is confirmed and unlocked.
pub fn direct<Tx>(
    unspent: &[Unspent],
    max: Sat,
    to: &Address,
    amount: Amount,
    rate: ResolvedRate,
) -> Result<Direct, Refused<Tx>> {
    let dust = above_dust(to, amount)?;
    let left_out = left_out(unspent);
    let spendable = spendable(unspent);
    if amount == Amount::All && spendable == Sat(0) {
        return Err(Refused::NoSpendableCoin { left_out });
    }
    // LDK Node reads the coins and `max` apart, so the lower one is all that both allow.
    within(amount, dust, max.min(spendable), left_out, rate)?;
    Ok(match amount {
        Amount::All => Direct::All { left_out, rate },
        Amount::Exact(ExactAmount(amount)) => Direct::Exact { amount, rate },
    })
}

/// How to send `amount` to `to` at `rate` from `source`.
///
/// # Errors
///
/// The amount is one no output to `to` can carry or over the most `source` can send, everything
/// comes to nothing, no coin can be spent, or the channel cannot splice now.
pub fn decide<Tx>(
    source: Source<Tx>,
    to: &Address,
    amount: Amount,
    rate: ResolvedRate,
) -> Result<Decision, Refused<Tx>> {
    match source {
        Source::Channel { max } => splice_out(max, to, amount, rate).map(Decision::from),
        Source::Coins { unspent, max } => {
            direct(&unspent, max, to, amount, rate).map(Decision::from)
        }
        Source::Splicing(splice) => {
            above_dust(to, amount)?;
            Err(Refused::SpliceUnlocked(splice))
        }
        Source::Unusable => {
            above_dust(to, amount)?;
            Err(Refused::ChannelUnusable)
        }
    }
}

/// What the wallet pays for one version; in a round the LSP started, only for the wallet's part.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Cost {
    pub fee: Sat,
    pub rate: FeeRate,
}

/// One signed transaction of a send: the first, or a fee bump of it, whoever started it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Version<Tx> {
    pub txid: Tx,
    /// `None` if LDK did not list the transaction when it was read.
    pub cost: Option<Cost>,
}

/// Where one version stands on chain. One the node does not know is `Unconfirmed`, as nothing shows
/// that it cannot confirm.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Observation<Tx> {
    Confirmed {
        confirmations: NonZeroU32,
    },
    /// `by` has confirmed, and spends what this version or an unconfirmed ancestor of it spends.
    Conflicted {
        by: Tx,
    },
    Unconfirmed,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SignedState {
    Confirmed {
        confirmations: NonZeroU32,
    },
    Confirming,
    /// A confirmed transaction that is not the send's rules out every version, unless a reorg
    /// removes it.
    Conflicted,
}

/// A signed send, as a read reports it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SignedSend<Tx> {
    pub state: SignedState,
    /// The confirmed version, else the latest signed.
    pub version: Version<Tx>,
}

/// The state of a send whose `versions` were signed in this order; `None` if none was.
///
/// Precondition: `versions` has every round that pays the send and may be signed, the LSP's fee
/// bumps included; if a missing one confirms, a paid send reads as [`SignedState::Conflicted`].
pub fn state<Tx: Copy + Eq>(versions: &[(Version<Tx>, Observation<Tx>)]) -> Option<SignedSend<Tx>> {
    let confirmed = versions
        .iter()
        .rev()
        .find_map(|(version, seen)| match *seen {
            Observation::Confirmed { confirmations } => Some(SignedSend {
                state: SignedState::Confirmed { confirmations },
                version: *version,
            }),
            Observation::Conflicted { .. } | Observation::Unconfirmed => None,
        });
    let &(latest, _) = versions.last()?;
    // Versions are observed one by one, so a reorg in between can show each ruled out by another.
    let foreign = |by| versions.iter().all(|(version, _)| version.txid != by);
    let conflicted = versions
        .iter()
        .all(|(_, seen)| matches!(*seen, Observation::Conflicted { by } if foreign(by)));
    Some(confirmed.unwrap_or(SignedSend {
        state: if conflicted {
            SignedState::Conflicted
        } else {
            SignedState::Confirming
        },
        version: latest,
    }))
}

/// A bump fee rate whose sat/kWu value overflows `u32` (rust-lightning `splice_init` and
/// `bitcoin-units` `Weight * FeeRate` guard).
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("bump fee rate {rate} exceeds u32 sat/kWu")]
pub struct BumpRateTooHigh {
    pub rate: SatPerKvb,
}

/// Converts a bump fee rate to [`FeeRate`] if its sat/kWu fits in `u32`.
///
/// # Errors
///
/// Returns [`BumpRateTooHigh`] when `FeeRate::from(rate).sat_per_kwu()` does not fit in `u32`.
pub fn check_bump_rate(rate: SatPerKvb) -> Result<FeeRate, BumpRateTooHigh> {
    let fee_rate = FeeRate::from(rate);
    if u32::try_from(fee_rate.sat_per_kwu()).is_err() {
        return Err(BumpRateTooHigh { rate });
    }
    Ok(fee_rate)
}

/// Lifecycle state of a channel as seen by a splice-out fee bump.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BumpChannelState {
    Closing,
    Offline,
    Opening,
    Usable,
}

/// One LSP channel's state and splice candidates for classifying a splice-out bump.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BumpChannelView<Target> {
    pub target: Target,
    pub state: BumpChannelState,
    pub has_active_candidate: bool,
    pub has_send_negotiated_candidate: bool,
}

/// Whether the LSP channels allow initiating a splice-out fee bump.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BumpChannel<Target> {
    Negotiating,
    NoPendingSplice,
    Offline,
    Unusable,
    Usable(Target),
}

/// Classifies the LSP channels for bumping a signed splice-out send.
pub fn bump_channel<Target: Copy>(channels: &[BumpChannelView<Target>]) -> BumpChannel<Target> {
    let Some(channel) = channels
        .iter()
        .find(|channel| channel.has_send_negotiated_candidate)
    else {
        return BumpChannel::NoPendingSplice;
    };
    if channel.state == BumpChannelState::Closing {
        return BumpChannel::Unusable;
    }
    if channels
        .iter()
        .any(|c| c.state != BumpChannelState::Closing && c.has_active_candidate)
    {
        return BumpChannel::Negotiating;
    }
    match channel.state {
        BumpChannelState::Closing | BumpChannelState::Opening => BumpChannel::Unusable,
        BumpChannelState::Offline => BumpChannel::Offline,
        BumpChannelState::Usable => BumpChannel::Usable(channel.target),
    }
}

/// Estimated fee of a replacement transaction at `new_rate` scaled from `current_fee` at
/// `current_rate`, rounded up and saturated at `u64::MAX`.
pub fn estimated_replacement_fee(
    current_fee: Sat,
    current_rate: SatPerKvb,
    new_rate: SatPerKvb,
) -> Sat {
    let num = u128::from(current_fee.0).saturating_mul(u128::from(new_rate.get()));
    // `SatPerKvb::MIN` is 100, so the denominator is always non-zero.
    let denom = u128::from(current_rate.get());
    let est = num.div_ceil(denom);
    Sat(u64::try_from(est).unwrap_or(u64::MAX))
}

/// Whether a confirming transaction has already been replaced relative to its baseline txid.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BumpCheck {
    Bumped,
    Wait,
}

/// Compares `current_txid` against `baseline_txid` for a confirming on-chain send.
pub fn check_confirming_bump<T: Eq + ?Sized>(baseline_txid: &T, current_txid: &T) -> BumpCheck {
    if current_txid == baseline_txid {
        BumpCheck::Wait
    } else {
        BumpCheck::Bumped
    }
}

/// Chooses the confirming baseline txid for a bump response.
///
/// When `has_splice_bump` is `true` (a splice-out bump handover returned `bump_id: Some(_)`),
/// the response's own confirming txid is the baseline so an earlier round signing before the
/// bump was accepted cannot mask the new bump. Otherwise (no splice bump in progress, e.g. a
/// synchronous direct bump), `prior_txid` is the baseline.
pub fn bump_baseline_txid<'a, T: ?Sized>(
    returned_txid: Option<&'a T>,
    has_splice_bump: bool,
    prior_txid: Option<&'a T>,
) -> Option<&'a T> {
    if has_splice_bump {
        returned_txid
    } else {
        prior_txid
    }
}

#[cfg(test)]
mod tests {
    use bitcoin::address::NetworkUnchecked;
    use bitcoin::hashes::Hash as _;
    use bitcoin::{
        PubkeyHash, ScriptBuf, ScriptHash, WPubkeyHash, WScriptHash, WitnessProgram, WitnessVersion,
    };
    use proptest::prelude::*;

    use super::*;
    use crate::balance::SignedSplice;
    use crate::fee_rate::SatPerVb;

    /// The least a P2WPKH output can carry, at Bitcoin Core's default dust relay fee.
    const P2WPKH_DUST: u64 = 294;

    fn to() -> Address {
        "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080"
            .parse::<Address<NetworkUnchecked>>()
            .unwrap()
            .assume_checked()
    }

    fn sat_vb(value: u64) -> SatPerVb {
        SatPerVb::new(value).unwrap()
    }

    fn kvb(value: u64) -> SatPerKvb {
        SatPerKvb::new(value).unwrap()
    }

    fn at(value: u64) -> ResolvedRate {
        ResolvedRate::Named(kvb(value * 1_000))
    }

    fn estimates(low: u64, medium: u64, high: u64) -> OnchainFeeEstimates {
        OnchainFeeEstimates {
            low: kvb(low),
            medium: kvb(medium),
            high: kvb(high),
        }
    }

    fn custom(rate: u64, below_estimate: bool) -> FeeSelection {
        FeeSelection::Custom(NamedRate {
            rate: kvb(rate),
            below_estimate,
        })
    }

    fn exactly(sats: u64) -> Amount {
        Amount::Exact(Msat::from(Sat(sats)).try_into().unwrap())
    }

    fn free(value: u64) -> Unspent {
        Unspent {
            value: Sat(value),
            confirmed: true,
            locked: false,
        }
    }

    fn locked(value: u64) -> Unspent {
        Unspent {
            locked: true,
            ..free(value)
        }
    }

    fn unconfirmed(value: u64) -> Unspent {
        Unspent {
            confirmed: false,
            ..free(value)
        }
    }

    fn left_out(locked: u64, unconfirmed: u64) -> LeftOut {
        LeftOut {
            locked: Sat(locked),
            unconfirmed: Sat(unconfirmed),
        }
    }

    fn channel(max: u64) -> Source<u8> {
        Source::Channel { max: Sat(max) }
    }

    fn coins(unspent: &[Unspent], max: u64) -> Source<u8> {
        Source::Coins {
            unspent: unspent.to_vec(),
            max: Sat(max),
        }
    }

    fn send(source: Source<u8>, amount: Amount) -> Result<Decision, Refused<u8>> {
        decide(source, &to(), amount, at(5))
    }

    #[test]
    fn a_named_rate_at_or_over_the_medium_estimate_is_bid_with_no_limit_check() {
        let limit = MaxOnchainSendFeeRate(sat_vb(1));
        let tiers = estimates(100, 2_000, 9_000);
        for named in [2_000, 2_001, 1_000_000] {
            assert_eq!(
                rate(custom(named, false), tiers, limit),
                Ok(ResolvedRate::Named(kvb(named)))
            );
        }
    }

    #[test]
    fn a_named_rate_under_the_medium_estimate_is_refused_unless_the_request_allows_it() {
        let tiers = estimates(100, 2_004, 9_000);
        let refused = RateRefused::BelowEstimate {
            named: kvb(2_000),
            estimate: FeeRate::from_sat_per_kwu(501),
        };
        let limit = MaxOnchainSendFeeRate::default();
        assert_eq!(rate(custom(2_000, false), tiers, limit), Err(refused));
        assert_eq!(
            refused.to_string(),
            "2 sat/vB is below the estimate of 2.004 sat/vB"
        );
        assert_eq!(rate(custom(2_000, true), tiers, limit), Ok(at(2)));
    }

    #[test]
    fn a_priority_bids_its_tiers_estimate_up_to_the_limit() {
        let limit = MaxOnchainSendFeeRate::default();
        let tiers = estimates(100, 15_000, 15_004);
        for (priority, kwu) in [(FeePriority::Low, 25), (FeePriority::Medium, 3_750)] {
            assert_eq!(
                rate(FeeSelection::Priority(priority), tiers, limit),
                Ok(ResolvedRate::Estimate(FeeRate::from_sat_per_kwu(kwu)))
            );
        }
        let refused = RateRefused::OverLimit {
            estimate: FeeRate::from_sat_per_kwu(3_751),
            limit,
        };
        assert_eq!(
            rate(FeeSelection::Priority(FeePriority::High), tiers, limit),
            Err(refused)
        );
        assert_eq!(
            refused.to_string(),
            "the estimate of 15.004 sat/vB is over the limit of 15 sat/vB"
        );
    }

    #[test]
    fn a_send_that_selects_nothing_bids_the_medium_tier() {
        assert_eq!(
            FeeSelection::default(),
            FeeSelection::Priority(FeePriority::Medium)
        );
    }

    #[test]
    fn an_amount_on_chain_is_a_whole_number_of_satoshis_above_zero() {
        assert_eq!(
            ExactAmount::try_from(Msat(1_000)).map(ExactAmount::sat),
            Ok(Sat(1))
        );
        assert_eq!(ExactAmount::try_from(Msat(0)), Err(NotExactAmount::Zero));
        for msat in [1, 999, 1_001] {
            assert_eq!(
                ExactAmount::try_from(Msat(msat)),
                Err(NotExactAmount::NotWholeSats(Msat(msat)))
            );
        }
    }

    #[test]
    fn an_amount_displays_as_all_or_its_satoshis() {
        assert_eq!(Amount::All.to_string(), "all");
        assert_eq!(exactly(50_000).to_string(), "50000 sat");
    }

    #[test]
    fn a_send_with_a_usable_channel_is_spliced_out_of_it() {
        assert_eq!(
            send(channel(10_000), exactly(10_000)),
            Ok(Decision::SpliceOut {
                amount: Sat(10_000),
                rate: at(5)
            })
        );
        assert_eq!(
            send(channel(10_000), Amount::All),
            Ok(Decision::SpliceOutAll { rate: at(5) })
        );
    }

    #[test]
    fn a_send_with_no_channel_spends_the_coins() {
        assert_eq!(
            send(coins(&[free(6_000), free(5_000)], 10_000), exactly(10_000)),
            Ok(Decision::Direct {
                amount: Sat(10_000),
                rate: at(5)
            })
        );
        assert_eq!(
            send(coins(&[free(6_000), free(5_000)], 10_000), Amount::All),
            Ok(Decision::DirectAll {
                left_out: left_out(0, 0),
                rate: at(5)
            })
        );
    }

    #[test]
    fn a_send_while_the_wallets_splice_is_unlocked_is_refused_naming_it() {
        let signed = UnlockedSplice::Signed(SignedSplice {
            txid: 7,
            confirmations: 0,
        });
        for splice in [UnlockedSplice::Negotiating, signed] {
            for amount in [Amount::All, exactly(10_000)] {
                assert_eq!(
                    send(Source::Splicing(splice), amount),
                    Err(Refused::SpliceUnlocked(splice))
                );
            }
        }
    }

    #[test]
    fn a_send_while_the_channel_is_unusable_is_refused_and_spends_no_coins() {
        for amount in [Amount::All, exactly(10_000)] {
            assert_eq!(
                send(Source::Unusable, amount),
                Err(Refused::ChannelUnusable)
            );
        }
    }

    #[test]
    fn a_send_over_the_maximum_is_refused_naming_it() {
        let over = |left_out, max| Refused::OverMaximum {
            amount: Sat(10_001),
            left_out,
            max: Sat(max),
            rate: at(5),
        };
        let nothing = left_out(0, 0);
        let some = left_out(700, 60);
        assert_eq!(
            send(channel(10_000), exactly(10_001)),
            Err(over(nothing, 10_000))
        );
        let some_held = coins(&[free(10_500), locked(700), unconfirmed(60)], 10_000);
        assert_eq!(send(some_held, exactly(10_001)), Err(over(some, 10_000)));
        assert_eq!(send(coins(&[], 0), exactly(10_001)), Err(over(nothing, 0)));
        assert_eq!(
            over(nothing, 10_000).to_string(),
            "10001 sat is over 10000 sat, the most the wallet can send at 5 sat/vB"
        );
        assert_eq!(
            over(some, 10_000).to_string(),
            "10001 sat is over 10000 sat, the most the wallet can send at 5 sat/vB, \
             besides 700 sat locked and 60 sat unconfirmed"
        );
    }

    #[test]
    fn sending_all_of_too_little_to_pay_the_fee_is_refused() {
        let nothing = |locked, unconfirmed| {
            Err(Refused::NothingToSend {
                left_out: left_out(locked, unconfirmed),
                rate: at(5),
            })
        };
        assert_eq!(send(channel(0), Amount::All), nothing(0, 0));
        assert_eq!(send(channel(P2WPKH_DUST - 1), Amount::All), nothing(0, 0));
        assert!(send(channel(P2WPKH_DUST), Amount::All).is_ok());
        let too_little = [free(300), locked(9_000), unconfirmed(50)];
        assert_eq!(send(coins(&too_little, 0), Amount::All), nothing(9_000, 50));
    }

    #[test]
    fn sending_all_with_no_confirmed_unlocked_coin_is_refused_for_that_and_not_the_fee() {
        let both = Unspent {
            confirmed: false,
            ..locked(9_000)
        };
        for (unspent, left_out) in [
            (vec![], left_out(0, 0)),
            (vec![unconfirmed(50_000)], left_out(0, 50_000)),
            (vec![locked(9_000)], left_out(9_000, 0)),
            (vec![both], left_out(9_000, 0)),
            (vec![both, unconfirmed(50_000)], left_out(9_000, 50_000)),
        ] {
            assert_eq!(
                send(coins(&unspent, 45_000), Amount::All),
                Err(Refused::NoSpendableCoin { left_out })
            );
        }
        let refused = Refused::<u8>::NoSpendableCoin {
            left_out: left_out(0, 50_000),
        };
        assert_eq!(
            refused.to_string(),
            "the wallet has no coin it can spend now: 0 sat locked and 50000 sat unconfirmed"
        );
    }

    #[test]
    fn an_amount_no_output_to_the_address_can_carry_is_refused() {
        let taproot = WitnessProgram::new(WitnessVersion::V1, &[7; 32]).unwrap();
        for (script, limit) in [
            (
                ScriptBuf::new_p2pkh(&PubkeyHash::from_byte_array([7; 20])),
                546,
            ),
            (
                ScriptBuf::new_p2sh(&ScriptHash::from_byte_array([7; 20])),
                540,
            ),
            (ScriptBuf::new_witness_program(&taproot), 330),
            (
                ScriptBuf::new_p2wpkh(&WPubkeyHash::from_byte_array([7; 20])),
                P2WPKH_DUST,
            ),
            (
                ScriptBuf::new_p2wsh(&WScriptHash::from_byte_array([7; 32])),
                330,
            ),
        ] {
            let to = Address::from_script(&script, bitcoin::Network::Regtest).unwrap();
            for source in [channel(10_000), coins(&[free(11_000)], 10_000)] {
                assert_eq!(
                    decide(source.clone(), &to, exactly(limit - 1), at(5)),
                    Err(Refused::BelowDust {
                        amount: Sat(limit - 1),
                        limit: Sat(limit),
                    }),
                    "{to}"
                );
                assert!(decide(source, &to, exactly(limit), at(5)).is_ok(), "{to}");
            }
        }
    }

    #[test]
    fn a_locked_or_unconfirmed_coin_is_never_offered_even_if_the_maximum_counts_it() {
        for held in [
            locked(50_000),
            unconfirmed(50_000),
            Unspent {
                confirmed: false,
                ..locked(50_000)
            },
        ] {
            let refused = send(coins(&[free(10_000), held], 55_000), exactly(10_001));
            assert!(
                matches!(
                    refused,
                    Err(Refused::OverMaximum {
                        max: Sat(10_000),
                        ..
                    })
                ),
                "{refused:?}"
            );
            let refused = send(coins(&[held], 45_000), Amount::All);
            assert!(
                matches!(refused, Err(Refused::NoSpendableCoin { .. })),
                "{refused:?}"
            );
        }
    }

    #[test]
    fn sending_all_the_coins_says_how_much_stays_locked_or_unconfirmed() {
        let unspent = [free(10_000), locked(700), locked(30), unconfirmed(60)];
        assert_eq!(
            send(coins(&unspent, 9_000), Amount::All),
            Ok(Decision::DirectAll {
                left_out: left_out(730, 60),
                rate: at(5)
            })
        );
    }

    /// Version 2 is one whose cost is not known.
    fn version(txid: u8) -> Version<u8> {
        Version {
            txid,
            cost: (txid != 2).then(|| Cost {
                fee: Sat(u64::from(txid) * 100),
                rate: FeeRate::from(sat_vb(u64::from(txid) + 1)),
            }),
        }
    }

    fn confirmed(depth: u32) -> Observation<u8> {
        Observation::Confirmed {
            confirmations: NonZeroU32::new(depth).unwrap(),
        }
    }

    /// The state and reported txid of versions 1, 2, ... seen as `seen`.
    fn seen(seen: &[Observation<u8>]) -> Option<(SignedState, u8)> {
        let versions: Vec<_> = (1..).map(version).zip(seen.iter().copied()).collect();
        state(&versions).map(|send| {
            assert_eq!(send.version, version(send.version.txid));
            (send.state, send.version.txid)
        })
    }

    fn confirmed_at(depth: u32) -> SignedState {
        SignedState::Confirmed {
            confirmations: NonZeroU32::new(depth).unwrap(),
        }
    }

    const UNCONFIRMED: Observation<u8> = Observation::Unconfirmed;
    /// A transaction that is no version of the send, such as a close on the old funding.
    const CLOSE: Observation<u8> = Observation::Conflicted { by: 99 };

    #[test]
    fn a_send_with_no_signed_version_has_no_signed_state() {
        assert_eq!(seen(&[]), None);
    }

    #[test]
    fn a_confirming_send_reports_its_latest_version() {
        assert_eq!(seen(&[UNCONFIRMED]), Some((SignedState::Confirming, 1)));
        assert_eq!(
            seen(&[UNCONFIRMED, UNCONFIRMED]),
            Some((SignedState::Confirming, 2))
        );
    }

    #[test]
    fn an_earlier_version_that_confirms_confirms_the_send_and_is_the_one_reported() {
        let by_first = Observation::Conflicted { by: 1 };
        assert_eq!(
            seen(&[confirmed(3), by_first, by_first]),
            Some((confirmed_at(3), 1))
        );
    }

    #[test]
    fn a_reorg_takes_a_confirmed_or_conflicted_send_back_to_confirming() {
        let by_first = Observation::Conflicted { by: 1 };
        assert_eq!(seen(&[confirmed(1), by_first]), Some((confirmed_at(1), 1)));
        assert_eq!(seen(&[CLOSE, CLOSE]), Some((SignedState::Conflicted, 2)));
        assert_eq!(
            seen(&[UNCONFIRMED, UNCONFIRMED]),
            Some((SignedState::Confirming, 2))
        );
    }

    #[test]
    fn a_send_is_conflicted_only_once_every_version_is() {
        assert_eq!(seen(&[CLOSE]), Some((SignedState::Conflicted, 1)));
        assert_eq!(seen(&[CLOSE, CLOSE]), Some((SignedState::Conflicted, 2)));
        for some in [[CLOSE, UNCONFIRMED], [UNCONFIRMED, CLOSE]] {
            assert_eq!(seen(&some), Some((SignedState::Confirming, 2)));
        }
    }

    #[test]
    fn versions_ruled_out_only_by_each_other_are_confirming() {
        let by = |by| Observation::Conflicted { by };
        assert_eq!(seen(&[by(2), by(1)]), Some((SignedState::Confirming, 2)));
        assert_eq!(seen(&[by(2), CLOSE]), Some((SignedState::Confirming, 2)));
    }

    fn any_sat_per_vb() -> impl Strategy<Value = SatPerVb> {
        prop_oneof![3 => 1..=200_u64, 1 => 1..=u64::MAX].prop_map(sat_vb)
    }

    fn any_sat_per_kvb() -> impl Strategy<Value = SatPerKvb> {
        prop_oneof![3 => 100..=200_000_u64, 1 => 100..=u64::MAX].prop_map(kvb)
    }

    fn any_estimates() -> impl Strategy<Value = OnchainFeeEstimates> {
        [any_sat_per_kvb(), any_sat_per_kvb(), any_sat_per_kvb()].prop_map(|mut rates| {
            rates.sort();
            let [low, medium, high] = rates;
            OnchainFeeEstimates { low, medium, high }
        })
    }

    fn any_priority() -> impl Strategy<Value = FeePriority> {
        prop_oneof![
            Just(FeePriority::High),
            Just(FeePriority::Low),
            Just(FeePriority::Medium)
        ]
    }

    fn any_unspent() -> impl Strategy<Value = Unspent> {
        (0..=100_000_u64, any::<bool>(), any::<bool>()).prop_map(|(value, confirmed, locked)| {
            Unspent {
                value: Sat(value),
                confirmed,
                locked,
            }
        })
    }

    fn any_amount() -> impl Strategy<Value = Amount> {
        prop_oneof![1 => Just(Amount::All), 3 => (1..=200_000_u64).prop_map(exactly)]
    }

    fn any_observation() -> impl Strategy<Value = Observation<u8>> {
        prop_oneof![
            1 => (1..=10_u32).prop_map(confirmed),
            3 => prop_oneof![1..=5_u8, Just(99)].prop_map(|by| Observation::Conflicted { by }),
            2 => Just(UNCONFIRMED),
        ]
    }

    /// The most LDK Node says can arrive out of `there` for `fee`: zero if that is dust.
    fn most(there: u64, fee: u64) -> u64 {
        there
            .checked_sub(fee)
            .filter(|most| *most >= P2WPKH_DUST)
            .unwrap_or(0)
    }

    /// What `amount` pays, if a send of it was decided; `max` is what everything comes to.
    fn leaves(amount: Amount, max: u64) -> u64 {
        match amount {
            Amount::All => max,
            Amount::Exact(exact) => exact.sat().0,
        }
    }

    proptest! {
        #[test]
        fn a_rate_the_wallet_chooses_is_its_tiers_and_never_over_the_limit(
            priority in any_priority(),
            tiers in any_estimates(),
            limit in any_sat_per_vb().prop_map(MaxOnchainSendFeeRate),
        ) {
            let estimate = FeeRate::from(tiers.rate(priority));
            match rate(FeeSelection::Priority(priority), tiers, limit) {
                Ok(chosen) => {
                    prop_assert_eq!(chosen, ResolvedRate::Estimate(estimate));
                    prop_assert!(chosen.fee_rate() <= FeeRate::from(limit));
                }
                Err(refused) => {
                    prop_assert!(estimate > FeeRate::from(limit));
                    prop_assert_eq!(refused, RateRefused::OverLimit { estimate, limit });
                }
            }
        }

        #[test]
        fn a_named_rate_is_bid_as_given_or_refused_and_the_estimate_as_shown_never_is(
            named in any_sat_per_kvb(),
            below_estimate: bool,
            tiers in any_estimates(),
            limit in any_sat_per_vb().prop_map(MaxOnchainSendFeeRate),
        ) {
            let naming = |rate| FeeSelection::Custom(NamedRate { rate, below_estimate });
            let estimate = FeeRate::from(tiers.medium);
            let expected = if !below_estimate && FeeRate::from(named) < estimate {
                Err(RateRefused::BelowEstimate { named, estimate })
            } else {
                Ok(ResolvedRate::Named(named))
            };
            prop_assert_eq!(rate(naming(named), tiers, limit), expected);
            let shown = estimate.sat_per_kvb();
            prop_assert_eq!(rate(naming(shown), tiers, limit), Ok(ResolvedRate::Named(shown)));
        }

        #[test]
        fn an_amount_on_chain_is_the_millisatoshis_asked_or_refused(msat: u64) {
            match ExactAmount::try_from(Msat(msat)) {
                Ok(exact) => prop_assert_eq!(Msat::from(exact.sat()), Msat(msat)),
                Err(NotExactAmount::NotWholeSats(refused)) => {
                    prop_assert!(refused == Msat(msat) && !msat.is_multiple_of(1_000));
                }
                Err(NotExactAmount::Zero) => prop_assert_eq!(msat, 0),
            }
        }

        #[test]
        fn a_splice_out_sends_what_was_asked_and_is_refused_only_if_it_does_not_fit_with_its_fee(
            there in 0..=200_000_u64,
            fee in 100..=50_000_u64,
            amount in any_amount(),
        ) {
            let max = most(there, fee);
            let decided = send(channel(max), amount);
            let leaves = leaves(amount, max);
            let fits = leaves + fee <= there;
            match decided {
                Ok(Decision::SpliceOut { amount: sent, .. }) => {
                    prop_assert_eq!(amount, exactly(sent.0));
                    prop_assert!(fits);
                }
                Ok(Decision::SpliceOutAll { .. }) => {
                    prop_assert_eq!(amount, Amount::All);
                    prop_assert!(max >= P2WPKH_DUST);
                }
                Err(_) => prop_assert!(!fits || leaves < P2WPKH_DUST),
                Ok(sent) => prop_assert!(false, "{sent:?} spends coins with a channel"),
            }
        }

        #[test]
        fn a_direct_send_never_takes_more_than_the_confirmed_unlocked_coins(
            unspent in proptest::collection::vec(any_unspent(), 0..6),
            max in 0..=400_000_u64,
            amount in any_amount(),
        ) {
            let sum = |counted: fn(&&Unspent) -> bool| -> u64 {
                unspent.iter().filter(counted).map(|coin| coin.value.0).sum()
            };
            let spendable = sum(|coin| coin.confirmed && !coin.locked);
            let held = left_out(
                sum(|coin| coin.locked),
                sum(|coin| !coin.confirmed && !coin.locked),
            );
            let allowed = max.min(spendable);
            match send(coins(&unspent, max), amount) {
                Ok(Decision::Direct { amount: sent, .. }) => {
                    prop_assert_eq!(amount, exactly(sent.0));
                    prop_assert!(sent.0 <= allowed);
                }
                Ok(Decision::DirectAll { left_out, .. }) => {
                    prop_assert_eq!(amount, Amount::All);
                    prop_assert!(allowed >= P2WPKH_DUST);
                    prop_assert_eq!(left_out, held);
                }
                Err(Refused::OverMaximum { amount: asked, left_out, max, .. }) => {
                    prop_assert!(asked.0 > allowed);
                    prop_assert_eq!((max, left_out), (Sat(allowed), held));
                }
                Err(Refused::NoSpendableCoin { left_out }) => {
                    prop_assert!(amount == Amount::All && spendable == 0);
                    prop_assert_eq!(left_out, held);
                }
                Err(Refused::NothingToSend { left_out, .. }) => {
                    prop_assert!(amount == Amount::All && spendable > 0 && allowed < P2WPKH_DUST);
                    prop_assert_eq!(left_out, held);
                }
                Err(Refused::BelowDust { amount: asked, .. }) => {
                    prop_assert!(asked.0 < P2WPKH_DUST);
                }
                other => prop_assert!(false, "{other:?} with no channel"),
            }
        }

        #[test]
        fn a_signed_send_is_confirmed_by_any_version_and_conflicted_only_by_others(
            observed in proptest::collection::vec(any_observation(), 1..=5),
        ) {
            let (state, reported) = seen(&observed).unwrap();
            let last = u8::try_from(observed.len()).unwrap();
            let is_confirmed = |seen: &Observation<u8>| matches!(seen, Observation::Confirmed { .. });
            let ruled_out = observed.iter().all(|seen| {
                matches!(seen, Observation::Conflicted { by } if *by > last)
            });
            match state {
                SignedState::Confirmed { confirmations } => prop_assert_eq!(
                    observed[usize::from(reported) - 1],
                    Observation::Confirmed { confirmations }
                ),
                SignedState::Confirming => {
                    prop_assert!(!observed.iter().any(is_confirmed) && !ruled_out);
                    prop_assert_eq!(reported, last);
                }
                SignedState::Conflicted => {
                    prop_assert!(ruled_out);
                    prop_assert_eq!(reported, last);
                }
            }
        }
    }

    #[test]
    fn check_bump_rate_accepts_u32_kwu_and_refuses_overflow() {
        let most = u64::from(u32::MAX) * 4;
        assert_eq!(check_bump_rate(kvb(100)), Ok(FeeRate::from_sat_per_kwu(25)));
        assert_eq!(
            check_bump_rate(kvb(most)),
            Ok(FeeRate::from_sat_per_kwu(u64::from(u32::MAX)))
        );
        for over in [most + 1, u64::MAX] {
            assert_eq!(
                check_bump_rate(kvb(over)),
                Err(BumpRateTooHigh { rate: kvb(over) })
            );
        }
    }

    #[test]
    fn bump_channel_classifies_every_state_and_precedence() {
        let view =
            |target, state, has_active_candidate, has_send_negotiated_candidate| BumpChannelView {
                target,
                state,
                has_active_candidate,
                has_send_negotiated_candidate,
            };
        assert_eq!(bump_channel::<u8>(&[]), BumpChannel::NoPendingSplice);
        assert_eq!(
            bump_channel(&[view(1, BumpChannelState::Usable, true, false)]),
            BumpChannel::NoPendingSplice
        );
        assert_eq!(
            bump_channel(&[view(1, BumpChannelState::Closing, true, true)]),
            BumpChannel::Unusable
        );
        assert_eq!(
            bump_channel(&[view(1, BumpChannelState::Offline, true, true)]),
            BumpChannel::Negotiating
        );
        assert_eq!(
            bump_channel(&[
                view(1, BumpChannelState::Usable, false, true),
                view(2, BumpChannelState::Offline, true, false),
            ]),
            BumpChannel::Negotiating
        );
        assert_eq!(
            bump_channel(&[view(1, BumpChannelState::Offline, false, true)]),
            BumpChannel::Offline
        );
        assert_eq!(
            bump_channel(&[view(1, BumpChannelState::Opening, false, true)]),
            BumpChannel::Unusable
        );
        assert_eq!(
            bump_channel(&[view(7, BumpChannelState::Usable, false, true)]),
            BumpChannel::Usable(7)
        );
    }

    #[test]
    fn estimated_replacement_fee_scales_rounds_up_and_saturates() {
        assert_eq!(
            estimated_replacement_fee(Sat(0), kvb(1_000), kvb(5_000)),
            Sat(0)
        );
        assert_eq!(
            estimated_replacement_fee(Sat(1_000), kvb(2_000), kvb(2_000)),
            Sat(1_000)
        );
        assert_eq!(
            estimated_replacement_fee(Sat(1_000), kvb(2_000), kvb(6_000)),
            Sat(3_000)
        );
        assert_eq!(
            estimated_replacement_fee(Sat(1_000), kvb(3_000), kvb(4_000)),
            Sat(1_334)
        );
        assert_eq!(
            estimated_replacement_fee(Sat(1), kvb(10_000), kvb(100)),
            Sat(1)
        );
        assert_eq!(
            estimated_replacement_fee(Sat(u64::MAX), kvb(100), kvb(u64::MAX)),
            Sat(u64::MAX)
        );
    }

    #[test]
    fn check_confirming_bump_compares_baseline_and_current() {
        assert_eq!(check_confirming_bump("tx1", "tx1"), BumpCheck::Wait);
        assert_eq!(check_confirming_bump("tx1", "tx2"), BumpCheck::Bumped);
        assert_eq!(check_confirming_bump(&7_u8, &7_u8), BumpCheck::Wait);
        assert_eq!(check_confirming_bump(&7_u8, &8_u8), BumpCheck::Bumped);
    }

    #[test]
    fn bump_baseline_txid_prefers_returned_for_splice_bump_and_prior_otherwise() {
        assert_eq!(bump_baseline_txid(Some("t1"), true, Some("t0")), Some("t1"));
        assert_eq!(bump_baseline_txid(Some("t1"), true, None), Some("t1"));
        assert_eq!(bump_baseline_txid::<str>(None, true, Some("t0")), None);
        assert_eq!(
            bump_baseline_txid(Some("t1"), false, Some("t0")),
            Some("t0")
        );
        assert_eq!(bump_baseline_txid(Some("t1"), false, None), None);
        assert_eq!(bump_baseline_txid(None, false, Some("t0")), Some("t0"));
    }

    proptest! {
        #[test]
        fn estimated_replacement_fee_is_ceiling_ratio_saturated_at_u64_max(
            fee in prop_oneof![3 => 0..=10_000_000_u64, 1 => any::<u64>()],
            current_rate in any_sat_per_kvb(),
            new_rate in any_sat_per_kvb(),
        ) {
            let est = estimated_replacement_fee(Sat(fee), current_rate, new_rate).0;
            let product = u128::from(fee) * u128::from(new_rate.get());
            let denom = u128::from(current_rate.get());
            if est < u64::MAX {
                prop_assert!(u128::from(est) * denom >= product);
                prop_assert!(est == 0 || u128::from(est - 1) * denom < product);
            } else {
                prop_assert!(product.div_ceil(denom) >= u128::from(u64::MAX));
            }
        }
    }
}
