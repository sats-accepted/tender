//! Spec 00, One balance: what the wallet can spend, with what is pending beside it. Spec 01,
//! The API: how current the chain view behind a balance is. Spec 03, The balance: the pending
//! parts and `uncounted`.

use std::collections::BTreeMap;
use std::time::Duration;

use crate::amount::{Msat, Sat};
use crate::closing::{ChannelClaim, Unlocks, closing};
use crate::fee_rate::{Bid, MaxSpliceInFeeRate, SatPerVb};
use crate::outgoing::{SendInFlight, Stuck, StuckSendAfter, outgoing};
use crate::splice_in::{self, Coin, Decision, Hold, MaxSpliceInFeeShare, decide, input_fee};

/// Confirmed on-chain coins a waiting force-close or HTLC claim needs before it can broadcast.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct CloseFundingNeeded {
    /// Minimum confirmed deposit to broadcast (at least 546 sat).
    pub min: Sat,
    /// Estimated confirmed deposit to broadcast at the current capped target fee rate.
    pub recommended: Sat,
    /// Unlocked unconfirmed wallet coins already arriving that can fund the close once confirmed.
    pub unconfirmed: Sat,
}

impl CloseFundingNeeded {
    /// Whether unconfirmed wallet coins already cover the minimum needed to broadcast.
    pub const fn covered_by_unconfirmed(self) -> bool {
        self.unconfirmed.0 >= self.min.0
    }
}

/// The one balance the user sees.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Balance {
    /// What the wallet can send now.
    pub spendable: Msat,
    /// Not spendable and not resolved, and never added to `spendable`.
    pub pending: Msat,
}

impl Balance {
    pub fn new(
        spendable: impl IntoIterator<Item = Msat>,
        pending: impl IntoIterator<Item = Msat>,
    ) -> Self {
        Self {
            spendable: total(spendable),
            pending: total(pending),
        }
    }
}

/// The default age allowed for the chain view behind a balance, in seconds: past three missed
/// on-chain syncs at LDK Node's 80 s interval (spec 01, Start).
pub const DEFAULT_MAX_AGE_SECS: u64 = 300;

/// The most age the user allows the chain view behind a balance before it is warned of.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MaxAge(pub Duration);

/// How current the chain view behind a balance is, against the most age the user allows.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Freshness {
    Current,
    /// Last synced at `synced_at`, since the Unix epoch, `age` ago, longer than allowed.
    Stale {
        synced_at: Duration,
        age: Duration,
    },
    /// Not yet synced by both of the node's wallets, so it may not know of a close or a
    /// confirmation.
    Unsynced,
}

/// When the chain view behind a balance last synced: the older of the node's Lightning and
/// on-chain wallets' last syncs, as a close or a confirmation either has not seen is missing;
/// `None` until both have synced.
pub fn synced_at(lightning: Option<Duration>, onchain: Option<Duration>) -> Option<Duration> {
    lightning
        .zip(onchain)
        .map(|(lightning, onchain)| lightning.min(onchain))
}

/// The freshness, at `now`, of a balance last synced at `synced_at`, both since the Unix epoch.
pub fn freshness(now: Duration, synced_at: Option<Duration>, max_age: MaxAge) -> Freshness {
    // Whole seconds, as LDK Node times syncs, so a balance just inside the limit stays current.
    let now = Duration::from_secs(now.as_secs());
    match synced_at {
        None => Freshness::Unsynced,
        Some(synced_at) => {
            // A clock behind the one the sync was timed by reads as no age at all.
            let age = now.saturating_sub(synced_at);
            if age > max_age.0 {
                Freshness::Stale { synced_at, age }
            } else {
                Freshness::Current
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct SignedSplice<Tx> {
    pub txid: Tx,
    pub confirmations: u32,
}

/// One part of `pending_msat`, carrying why it waits and the fields spec 03 names for that reason.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum PendingPart<Tx, Ch = Tx, Ph = Tx> {
    BelowDust {
        amount: Msat,
        added: Msat,
        limit: Msat,
    },
    BelowFee {
        amount: Msat,
        rate: SatPerVb,
    },
    Closing {
        amount: Msat,
        channel: Ch,
        unlocks: Unlocks,
    },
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
    IncomingPayment {
        amount: Msat,
    },
    NoChannel {
        amount: Msat,
    },
    Outgoing {
        amount: Msat,
        payment_hash: Ph,
        timeout_height: u32,
    },
    Splicing {
        amount: Msat,
        signed: Option<SignedSplice<Tx>>,
    },
    Unconfirmed {
        amount: Msat,
        txid: Tx,
    },
    Waiting {
        amount: Msat,
    },
}

impl<Tx, Ch, Ph> PendingPart<Tx, Ch, Ph> {
    pub const fn amount(&self) -> Msat {
        match self {
            Self::BelowDust { amount, .. }
            | Self::BelowFee { amount, .. }
            | Self::Closing { amount, .. }
            | Self::FeeOverLimit { amount, .. }
            | Self::FeeOverShare { amount, .. }
            | Self::IncomingPayment { amount }
            | Self::NoChannel { amount }
            | Self::Outgoing { amount, .. }
            | Self::Splicing { amount, .. }
            | Self::Unconfirmed { amount, .. }
            | Self::Waiting { amount } => *amount,
        }
    }
}

/// An unconfirmed deposit output of the on-chain wallet.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct UnconfirmedCoin<Tx> {
    pub txid: Tx,
    pub value: Sat,
}

/// A live splice-in on an open channel whose wallet record decoded.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct LiveSpliceIn<Tx> {
    pub added: Sat,
    pub signed: Option<SignedSplice<Tx>>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "one flag per spec 03 uncounted cause"
)]
pub struct BalanceSnapshot<Tx, Ch = Tx, Ph = Tx> {
    pub spendable: Vec<Msat>,
    pub incoming_htlcs: Vec<Msat>,
    pub unconfirmed: Vec<UnconfirmedCoin<Tx>>,
    /// Precondition: confirmed, unreserved outputs of the on-chain wallet only.
    pub confirmed: Vec<Sat>,
    pub live_splice_ins: Vec<LiveSpliceIn<Tx>>,
    pub channel: splice_in::Channel,
    pub bid: Bid<MaxSpliceInFeeRate>,
    pub max_splice_in_fee_share: MaxSpliceInFeeShare,
    /// What a closed channel owes the wallet, and what an open one would if it closed now.
    pub claims: Vec<ChannelClaim<Ch>>,
    /// Precondition: read no earlier than `claims`.
    pub tip: u32,
    pub sends: Vec<SendInFlight<Ph>>,
    pub stuck_send_after: StuckSendAfter,
    pub has_closing_or_changed_channel: bool,
    pub has_missing_splice_in_record: bool,
    pub has_unaccounted_locked_coins: bool,
    pub has_undecodable_splice_in_record: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ComputedBalance<Tx, Ch = Tx, Ph = Tx> {
    pub balance: Balance,
    pub pending: Vec<PendingPart<Tx, Ch, Ph>>,
    pub uncounted: bool,
}

fn sum_sats(coins: &[Sat]) -> Msat {
    total(coins.iter().copied().map(Msat::from))
}

fn push_below_fee_partition<Tx, Ch, Ph>(
    confirmed: &[Sat],
    bid: Bid<MaxSpliceInFeeRate>,
    pending: &mut Vec<PendingPart<Tx, Ch, Ph>>,
) -> Vec<Sat> {
    let Some(resolved) = bid.resolved() else {
        return Vec::new();
    };
    let min_coin = input_fee(resolved.fee_rate());
    let (kept, left_out): (Vec<Sat>, Vec<Sat>) = confirmed
        .iter()
        .copied()
        .partition(|&value| value > min_coin);
    if !left_out.is_empty() {
        pending.push(PendingPart::BelowFee {
            amount: sum_sats(&left_out),
            rate: resolved.sat_per_vb_ceil(),
        });
    }
    kept
}

fn push_confirmed_parts<Tx, Ch, Ph>(
    confirmed: &[Sat],
    channel: splice_in::Channel,
    bid: Bid<MaxSpliceInFeeRate>,
    max_share: MaxSpliceInFeeShare,
    pending: &mut Vec<PendingPart<Tx, Ch, Ph>>,
) {
    let decision = decide(
        channel,
        confirmed
            .iter()
            .copied()
            .map(|value| Coin { id: (), value }),
        bid,
        max_share,
    );
    match decision {
        Decision::Hold(Hold::BelowDust { added, limit }) => {
            let kept = push_below_fee_partition(confirmed, bid, pending);
            pending.push(PendingPart::BelowDust {
                amount: sum_sats(&kept),
                added: Msat::from(added),
                limit: Msat::from(limit),
            });
        }
        Decision::Hold(Hold::BelowFee { rate }) => {
            pending.push(PendingPart::BelowFee {
                amount: sum_sats(confirmed),
                rate: rate.sat_per_vb_ceil(),
            });
        }
        Decision::Hold(Hold::FeeOverLimit { estimate, limit }) => {
            pending.push(PendingPart::FeeOverLimit {
                amount: sum_sats(confirmed),
                estimate: estimate.sat_per_vb_ceil(),
                limit,
            });
        }
        Decision::Hold(Hold::FeeOverShare { fee, share }) => {
            let kept = push_below_fee_partition(confirmed, bid, pending);
            pending.push(PendingPart::FeeOverShare {
                amount: sum_sats(&kept),
                fee: Msat::from(fee),
                max_share: share,
            });
        }
        Decision::Hold(Hold::NoChannel) => {
            pending.push(PendingPart::NoChannel {
                amount: sum_sats(confirmed),
            });
        }
        Decision::Hold(Hold::Nothing) => {}
        Decision::Hold(Hold::Waiting) => {
            pending.push(PendingPart::Waiting {
                amount: sum_sats(confirmed),
            });
        }
        Decision::Start { included, .. } => {
            let _ = push_below_fee_partition(confirmed, bid, pending);
            let ready = total(included.into_iter().map(|coin| Msat::from(coin.value)));
            pending.push(PendingPart::Waiting { amount: ready });
        }
    }
}

/// Spec 03, The balance: computes `spendable`, `pending`, and `uncounted` from a node snapshot.
pub fn compute_balance<Tx: Ord, Ch: Copy + Ord, Ph>(
    snapshot: BalanceSnapshot<Tx, Ch, Ph>,
) -> ComputedBalance<Tx, Ch, Ph> {
    let incoming = total(snapshot.incoming_htlcs);
    let mut pending: Vec<PendingPart<Tx, Ch, Ph>> = (incoming > Msat(0))
        .then_some(PendingPart::IncomingPayment { amount: incoming })
        .into_iter()
        .chain(
            snapshot
                .live_splice_ins
                .into_iter()
                .map(|splice| PendingPart::Splicing {
                    amount: Msat::from(splice.added),
                    signed: splice.signed,
                }),
        )
        .chain(
            snapshot
                .unconfirmed
                .into_iter()
                .fold(BTreeMap::<Tx, Msat>::new(), |mut acc, coin| {
                    let entry = acc.entry(coin.txid).or_insert(Msat(0));
                    *entry = Msat(entry.0.saturating_add(Msat::from(coin.value).0));
                    acc
                })
                .into_iter()
                .filter(|(_, amount)| *amount > Msat(0))
                .map(|(txid, amount)| PendingPart::Unconfirmed { amount, txid }),
        )
        .collect();

    push_confirmed_parts(
        &snapshot.confirmed,
        snapshot.channel,
        snapshot.bid,
        snapshot.max_splice_in_fee_share,
        &mut pending,
    );

    let closing = closing(snapshot.claims, snapshot.tip);
    pending.extend(
        closing
            .parts
            .into_iter()
            .map(|(channel, (amount, unlocks))| PendingPart::Closing {
                amount,
                channel,
                unlocks,
            }),
    );

    let outgoing = outgoing(snapshot.sends, snapshot.stuck_send_after);
    pending.extend(outgoing.stuck.into_iter().map(
        |Stuck {
             payment_hash,
             amount,
             timeout_height,
         }| PendingPart::Outgoing {
            amount,
            payment_hash,
            timeout_height,
        },
    ));

    let balance = Balance::new(snapshot.spendable, pending.iter().map(PendingPart::amount));
    ComputedBalance {
        balance,
        pending,
        uncounted: closing.uncounted
            || outgoing.uncounted
            || snapshot.has_closing_or_changed_channel
            || snapshot.has_missing_splice_in_record
            || snapshot.has_unaccounted_locked_coins
            || snapshot.has_undecodable_splice_in_record,
    }
}

/// Saturates, though every bitcoin there will be fits in a `u64` of millisatoshis.
fn total(amounts: impl IntoIterator<Item = Msat>) -> Msat {
    amounts
        .into_iter()
        .fold(Msat(0), |sum, amount| Msat(sum.0.saturating_add(amount.0)))
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::closing::{Claim, Listing};
    use crate::fee_rate::{FeeRate, SatPerKvb};
    use crate::outgoing::{Htlc, HtlcState, SendStatus};
    use crate::splice_in::DUST_LIMIT;

    fn secs(secs: u64) -> Duration {
        Duration::from_secs(secs)
    }

    fn empty_snapshot() -> BalanceSnapshot<&'static str> {
        BalanceSnapshot {
            spendable: Vec::new(),
            incoming_htlcs: Vec::new(),
            unconfirmed: Vec::new(),
            confirmed: Vec::new(),
            live_splice_ins: Vec::new(),
            channel: splice_in::Channel::Ready,
            bid: Bid::Estimate(FeeRate::from_sat_per_kwu(500)),
            max_splice_in_fee_share: MaxSpliceInFeeShare::default(),
            claims: Vec::new(),
            tip: 100,
            sends: Vec::new(),
            stuck_send_after: StuckSendAfter::default(),
            has_closing_or_changed_channel: false,
            has_missing_splice_in_record: false,
            has_unaccounted_locked_coins: false,
            has_undecodable_splice_in_record: false,
        }
    }

    #[test]
    fn incoming_htlcs_sum_into_one_incoming_payment_part() {
        let computed = compute_balance(BalanceSnapshot {
            spendable: vec![Msat(48_000_000)],
            incoming_htlcs: vec![Msat(5_000), Msat(250)],
            ..empty_snapshot()
        });
        assert_eq!(
            computed,
            ComputedBalance {
                balance: Balance {
                    spendable: Msat(48_000_000),
                    pending: Msat(5_250),
                },
                pending: vec![PendingPart::IncomingPayment {
                    amount: Msat(5_250),
                }],
                uncounted: false,
            }
        );
    }

    #[test]
    fn unconfirmed_deposits_group_by_txid_and_are_not_uncounted() {
        let computed = compute_balance(BalanceSnapshot {
            unconfirmed: vec![
                UnconfirmedCoin {
                    txid: "tx_b",
                    value: Sat(10_000),
                },
                UnconfirmedCoin {
                    txid: "tx_a",
                    value: Sat(20_000),
                },
                UnconfirmedCoin {
                    txid: "tx_b",
                    value: Sat(5_000),
                },
            ],
            ..empty_snapshot()
        });
        assert_eq!(computed.balance.pending, Msat(35_000_000));
        assert_eq!(
            computed.pending,
            vec![
                PendingPart::Unconfirmed {
                    amount: Msat(20_000_000),
                    txid: "tx_a",
                },
                PendingPart::Unconfirmed {
                    amount: Msat(15_000_000),
                    txid: "tx_b",
                },
            ]
        );
        assert!(!computed.uncounted);
    }

    #[test]
    fn live_splice_ins_report_added_amount_and_signed_progress() {
        let computed = compute_balance(BalanceSnapshot {
            live_splice_ins: vec![
                LiveSpliceIn {
                    added: Sat(49_565),
                    signed: None,
                },
                LiveSpliceIn {
                    added: Sat(20_000),
                    signed: Some(SignedSplice {
                        txid: "splice_tx",
                        confirmations: 1,
                    }),
                },
            ],
            ..empty_snapshot()
        });
        assert_eq!(computed.balance.pending, Msat(69_565_000));
        assert_eq!(
            computed.pending,
            vec![
                PendingPart::Splicing {
                    amount: Msat(49_565_000),
                    signed: None,
                },
                PendingPart::Splicing {
                    amount: Msat(20_000_000),
                    signed: Some(SignedSplice {
                        txid: "splice_tx",
                        confirmations: 1,
                    }),
                },
            ]
        );
        assert!(!computed.uncounted);
    }

    #[test]
    fn confirmed_coins_with_no_usable_channel_report_no_channel() {
        let computed = compute_balance(BalanceSnapshot {
            channel: splice_in::Channel::Unavailable,
            confirmed: vec![Sat(50_000)],
            ..empty_snapshot()
        });
        assert_eq!(computed.balance.pending, Msat(50_000_000));
        assert_eq!(
            computed.pending,
            vec![PendingPart::NoChannel {
                amount: Msat(50_000_000),
            }]
        );
        assert!(!computed.uncounted);
    }

    #[test]
    fn confirmed_coins_while_a_splice_is_unlocked_or_before_start_report_waiting() {
        let busy = compute_balance(BalanceSnapshot {
            channel: splice_in::Channel::Busy,
            confirmed: vec![Sat(50_000)],
            ..empty_snapshot()
        });
        assert_eq!(
            busy.pending,
            vec![PendingPart::Waiting {
                amount: Msat(50_000_000),
            }]
        );
        assert!(!busy.uncounted);

        let ready = compute_balance(BalanceSnapshot {
            channel: splice_in::Channel::Ready,
            confirmed: vec![Sat(50_000)],
            ..empty_snapshot()
        });
        assert_eq!(
            ready.pending,
            vec![PendingPart::Waiting {
                amount: Msat(50_000_000),
            }]
        );
        assert!(!ready.uncounted);
    }

    #[test]
    fn confirmed_coins_over_the_fee_limit_show_ceiled_estimate_above_limit() {
        let limit = MaxSpliceInFeeRate(SatPerVb::new(1).unwrap());
        let estimate = FeeRate::from_sat_per_kwu(254);
        let computed = compute_balance(BalanceSnapshot {
            confirmed: vec![Sat(100_000)],
            bid: Bid::resolve(None, estimate, limit),
            ..empty_snapshot()
        });
        assert_eq!(
            computed.pending,
            vec![PendingPart::FeeOverLimit {
                amount: Msat(100_000_000),
                estimate: SatPerVb::new(2).unwrap(),
                limit,
            }]
        );
    }

    #[test]
    fn confirmed_coins_at_most_their_input_fee_report_below_fee_with_origin_rate() {
        let estimate_floor = compute_balance(BalanceSnapshot {
            confirmed: vec![Sat(69)],
            bid: Bid::Estimate(FeeRate::from_sat_per_kwu(253)),
            ..empty_snapshot()
        });
        assert_eq!(
            estimate_floor.pending,
            vec![PendingPart::BelowFee {
                amount: Msat(69_000),
                rate: SatPerVb::new(2).unwrap(),
            }]
        );

        // A named 1 sat/vB is 250 sat/kWu, under the estimate's floor, so one input costs 68 sat.
        let named_one = compute_balance(BalanceSnapshot {
            confirmed: vec![Sat(68)],
            bid: Bid::Named(SatPerKvb::new(1_000).unwrap()),
            ..empty_snapshot()
        });
        assert_eq!(
            named_one.pending,
            vec![PendingPart::BelowFee {
                amount: Msat(68_000),
                rate: SatPerVb::new(1).unwrap(),
            }]
        );
    }

    #[test]
    fn confirmed_coins_over_fee_share_or_below_dust_partition_below_fee_coins_apart() {
        let share = MaxSpliceInFeeShare::default();
        let over_share = compute_balance(BalanceSnapshot {
            confirmed: vec![Sat(136), Sat(1_449)],
            bid: Bid::Estimate(FeeRate::from_sat_per_kwu(500)),
            max_splice_in_fee_share: share,
            ..empty_snapshot()
        });
        assert_eq!(over_share.balance.pending, Msat(1_585_000));
        assert_eq!(
            over_share.pending,
            vec![
                PendingPart::BelowFee {
                    amount: Msat(136_000),
                    rate: SatPerVb::new(2).unwrap(),
                },
                PendingPart::FeeOverShare {
                    amount: Msat(1_449_000),
                    fee: Msat(435_000),
                    max_share: share,
                },
            ]
        );

        let below_dust = compute_balance(BalanceSnapshot {
            confirmed: vec![Sat(69), Sat(766)],
            bid: Bid::Estimate(FeeRate::from_sat_per_kwu(253)),
            max_splice_in_fee_share: share,
            ..empty_snapshot()
        });
        assert_eq!(below_dust.balance.pending, Msat(835_000));
        assert_eq!(
            below_dust.pending,
            vec![
                PendingPart::BelowFee {
                    amount: Msat(69_000),
                    rate: SatPerVb::new(2).unwrap(),
                },
                PendingPart::BelowDust {
                    amount: Msat(766_000),
                    added: Msat(545_000),
                    limit: Msat::from(DUST_LIMIT),
                },
            ]
        );

        let ready_mixed = compute_balance(BalanceSnapshot {
            confirmed: vec![Sat(136), Sat(50_000)],
            bid: Bid::Estimate(FeeRate::from_sat_per_kwu(500)),
            max_splice_in_fee_share: share,
            ..empty_snapshot()
        });
        assert_eq!(ready_mixed.balance.pending, Msat(50_136_000));
        assert_eq!(
            ready_mixed.pending,
            vec![
                PendingPart::BelowFee {
                    amount: Msat(136_000),
                    rate: SatPerVb::new(2).unwrap(),
                },
                PendingPart::Waiting {
                    amount: Msat(50_000_000),
                },
            ]
        );
    }

    #[test]
    fn a_closed_channels_exact_funds_are_a_closing_part_and_the_rest_uncounted() {
        let claim = |claim| ChannelClaim {
            channel: Some("channel"),
            listing: Listing::Unlisted,
            claim,
            amount: Sat(40_000),
        };
        let force_closed = compute_balance(BalanceSnapshot {
            claims: vec![claim(Claim::HolderForceClosed { height: 144 })],
            ..empty_snapshot()
        });
        assert_eq!(
            force_closed,
            ComputedBalance {
                balance: Balance {
                    spendable: Msat(0),
                    pending: Msat(40_000_000),
                },
                pending: vec![PendingPart::Closing {
                    amount: Msat(40_000_000),
                    channel: "channel",
                    unlocks: Unlocks::AtHeight(144),
                }],
                uncounted: false,
            }
        );

        let swept = compute_balance(BalanceSnapshot {
            claims: vec![claim(Claim::Swept)],
            ..empty_snapshot()
        });
        assert_eq!(swept.pending, Vec::new());
        assert!(swept.uncounted);
    }

    #[test]
    fn a_stuck_send_is_an_outgoing_part_beside_the_spendable_it_left() {
        let send = |status| SendInFlight {
            payment_hash: "hash",
            status,
            age: None,
            htlcs: vec![Htlc {
                amount: Msat(5_000),
                timeout_height: 200,
                state: HtlcState::InFlight,
            }],
        };
        let stuck = compute_balance(BalanceSnapshot {
            spendable: vec![Msat(44_000)],
            sends: vec![send(SendStatus::Pending)],
            ..empty_snapshot()
        });
        assert_eq!(
            stuck,
            ComputedBalance {
                balance: Balance {
                    spendable: Msat(44_000),
                    pending: Msat(5_000),
                },
                pending: vec![PendingPart::Outgoing {
                    amount: Msat(5_000),
                    payment_hash: "hash",
                    timeout_height: 200,
                }],
                uncounted: false,
            }
        );

        let unclear = compute_balance(BalanceSnapshot {
            sends: vec![send(SendStatus::Unclear)],
            ..empty_snapshot()
        });
        assert_eq!(unclear.pending, Vec::new());
        assert!(unclear.uncounted);
    }

    #[test]
    fn uncounted_flags_each_spec_cause_and_nothing_else() {
        assert!(
            !compute_balance(BalanceSnapshot {
                confirmed: vec![Sat(10_000)],
                unconfirmed: vec![UnconfirmedCoin {
                    txid: "tx",
                    value: Sat(5_000),
                }],
                ..empty_snapshot()
            })
            .uncounted
        );

        assert!(
            compute_balance(BalanceSnapshot {
                has_closing_or_changed_channel: true,
                ..empty_snapshot()
            })
            .uncounted
        );

        assert!(
            compute_balance(BalanceSnapshot {
                has_missing_splice_in_record: true,
                ..empty_snapshot()
            })
            .uncounted
        );

        assert!(
            compute_balance(BalanceSnapshot {
                has_unaccounted_locked_coins: true,
                ..empty_snapshot()
            })
            .uncounted
        );

        assert!(
            compute_balance(BalanceSnapshot {
                has_undecodable_splice_in_record: true,
                ..empty_snapshot()
            })
            .uncounted
        );
    }

    #[test]
    fn spendable_and_pending_are_summed_apart() {
        let balance = Balance::new([Msat(48_000_000), Msat(2_000)], [Msat(5_000)]);
        assert_eq!(
            balance,
            Balance {
                spendable: Msat(48_002_000),
                pending: Msat(5_000)
            }
        );
    }

    #[test]
    fn no_channels_is_a_zero_balance() {
        assert_eq!(
            Balance::new([], []),
            Balance {
                spendable: Msat(0),
                pending: Msat(0)
            }
        );
    }

    #[test]
    fn a_balance_synced_within_its_allowed_age_is_current() {
        assert_eq!(
            freshness(secs(400), Some(secs(100)), MaxAge(secs(300))),
            Freshness::Current
        );
        assert_eq!(
            freshness(secs(100), Some(secs(400)), MaxAge(secs(300))),
            Freshness::Current
        );
    }

    #[test]
    fn subsecond_time_does_not_age_a_balance_past_its_limit() {
        assert_eq!(
            freshness(
                Duration::new(400, 999_999_999),
                Some(secs(100)),
                MaxAge(secs(300))
            ),
            Freshness::Current
        );
    }

    #[test]
    fn a_balance_synced_longer_ago_is_stale_by_its_age() {
        assert_eq!(
            freshness(secs(401), Some(secs(100)), MaxAge(secs(300))),
            Freshness::Stale {
                synced_at: secs(100),
                age: secs(301)
            }
        );
    }

    #[test]
    fn a_balance_never_synced_is_unsynced() {
        assert_eq!(
            freshness(secs(1), None, MaxAge(secs(300))),
            Freshness::Unsynced
        );
    }

    #[test]
    fn a_balance_is_as_current_as_the_older_of_the_wallets_syncs() {
        assert_eq!(synced_at(Some(secs(90)), Some(secs(30))), Some(secs(30)));
        assert_eq!(synced_at(Some(secs(30)), Some(secs(90))), Some(secs(30)));
    }

    #[test]
    fn a_balance_is_unsynced_until_both_wallets_have_synced() {
        assert_eq!(synced_at(None, Some(secs(30))), None);
        assert_eq!(synced_at(Some(secs(30)), None), None);
    }

    /// Up to every bitcoin there will be, or any `u64`, so sums both fit and saturate.
    fn amounts() -> impl Strategy<Value = Vec<u64>> {
        let amount = prop_oneof![3 => 0..=2_100_000_000_000_000_000_u64, 1 => any::<u64>()];
        proptest::collection::vec(amount, 0..10)
    }

    /// Clock seconds and nanos, sync and allowed age; often the clock at or a second off the limit.
    fn clock() -> impl Strategy<Value = (u64, u32, u64, u64)> {
        let nanos = || 0..1_000_000_000_u32;
        let half = || 0..=u64::MAX / 2;
        let near = (half(), half(), -1_i8..=1, nanos()).prop_map(|(synced, max_age, by, nanos)| {
            let now = (synced + max_age).saturating_add_signed(by.into());
            (now, nanos, synced, max_age)
        });
        let small = || 0..1_000_000_u64;
        prop_oneof![
            3 => (small(), nanos(), small(), small()),
            3 => near,
            1 => (any::<u64>(), nanos(), any::<u64>(), any::<u64>()),
        ]
    }

    fn summed(amounts: &[u64]) -> Msat {
        let sum: u128 = amounts.iter().copied().map(u128::from).sum();
        Msat(u64::try_from(sum).unwrap_or(u64::MAX))
    }

    proptest! {
        #[test]
        fn each_side_of_a_balance_is_its_own_saturating_sum(
            spendable in amounts(),
            pending in amounts(),
        ) {
            let balance = Balance::new(
                spendable.iter().copied().map(Msat),
                pending.iter().copied().map(Msat),
            );
            prop_assert_eq!(balance.spendable, summed(&spendable));
            prop_assert_eq!(balance.pending, summed(&pending));
        }

        #[test]
        fn a_balance_is_synced_at_the_older_sync_once_both_wallets_have_one(
            lightning: Option<u64>,
            onchain: Option<u64>,
        ) {
            let synced = synced_at(lightning.map(secs), onchain.map(secs));
            if let (Some(lightning), Some(onchain)) = (lightning, onchain) {
                prop_assert_eq!(synced, Some(secs(lightning.min(onchain))));
            } else {
                prop_assert_eq!(synced, None);
            }
        }

        #[test]
        fn a_balance_is_stale_once_its_whole_second_age_passes_the_limit(
            (now, nanos, synced, max_age) in clock(),
        ) {
            let fresh = freshness(
                Duration::new(now, nanos),
                Some(secs(synced)),
                MaxAge(secs(max_age)),
            );
            let age = now.saturating_sub(synced);
            if age > max_age {
                let stale = Freshness::Stale { synced_at: secs(synced), age: secs(age) };
                prop_assert_eq!(fresh, stale);
            } else {
                prop_assert_eq!(fresh, Freshness::Current);
            }
        }

        #[test]
        fn a_stale_balance_stays_stale_as_the_clock_runs(
            synced in 0..=u64::MAX / 4,
            max_age in 0..=u64::MAX / 4,
            past in prop_oneof![1..=3_u64, 1..=u64::MAX / 4],
            later: u64,
        ) {
            let at = |now| freshness(secs(now), Some(secs(synced)), MaxAge(secs(max_age)));
            let stale = |now: u64| Freshness::Stale {
                synced_at: secs(synced),
                age: secs(now - synced),
            };
            let now = synced + max_age + past;
            prop_assert_eq!(at(now), stale(now));
            let later = now.saturating_add(later);
            prop_assert_eq!(at(later), stale(later));
        }

        #[test]
        fn a_balance_never_synced_is_unsynced_at_any_time(now: u64, max_age: u64) {
            let fresh = freshness(secs(now), None, MaxAge(secs(max_age)));
            prop_assert_eq!(fresh, Freshness::Unsynced);
        }

        #[test]
        fn pending_msat_always_equals_the_sum_of_its_parts_and_accounts_for_every_confirmed_coin(
            confirmed in proptest::collection::vec(1..=100_000_u64, 0..6),
            unconfirmed in proptest::collection::vec((0..3_u8, 1..=100_000_u64), 0..4),
            incoming in proptest::collection::vec(0..=100_000_u64, 0..3),
            channel in prop_oneof![
                Just(splice_in::Channel::Busy),
                Just(splice_in::Channel::Ready),
                Just(splice_in::Channel::Unavailable),
            ],
            estimate_kwu in 253..=10_000_u64,
            limit_vb in 1..=30_u64,
            share_pct in MaxSpliceInFeeShare::MIN..=MaxSpliceInFeeShare::MAX,
        ) {
            let limit = MaxSpliceInFeeRate(SatPerVb::new(limit_vb).unwrap());
            let bid = Bid::resolve(None, FeeRate::from_sat_per_kwu(estimate_kwu), limit);
            let confirmed_sats: Vec<Sat> = confirmed.iter().copied().map(Sat).collect();
            let computed = compute_balance(BalanceSnapshot::<u8> {
                spendable: vec![Msat(1_000_000)],
                incoming_htlcs: incoming.iter().copied().map(Msat).collect(),
                unconfirmed: unconfirmed
                    .iter()
                    .map(|&(txid, value)| UnconfirmedCoin {
                        txid,
                        value: Sat(value),
                    })
                    .collect(),
                confirmed: confirmed_sats.clone(),
                live_splice_ins: Vec::new(),
                channel,
                bid,
                max_splice_in_fee_share: MaxSpliceInFeeShare::new(share_pct).unwrap(),
                claims: Vec::new(),
                tip: 100,
                sends: Vec::new(),
                stuck_send_after: StuckSendAfter::default(),
                has_closing_or_changed_channel: false,
                has_missing_splice_in_record: false,
                has_unaccounted_locked_coins: false,
                has_undecodable_splice_in_record: false,
            });
            let parts_sum = total(computed.pending.iter().map(PendingPart::amount));
            prop_assert_eq!(computed.balance.pending, parts_sum);
            prop_assert!(!computed.uncounted);

            let confirmed_parts_sum = total(computed.pending.iter().filter_map(|part| match part {
                PendingPart::BelowDust { amount, .. }
                | PendingPart::BelowFee { amount, .. }
                | PendingPart::FeeOverLimit { amount, .. }
                | PendingPart::FeeOverShare { amount, .. }
                | PendingPart::NoChannel { amount }
                | PendingPart::Waiting { amount } => Some(*amount),
                PendingPart::Closing { .. }
                | PendingPart::IncomingPayment { .. }
                | PendingPart::Outgoing { .. }
                | PendingPart::Splicing { .. }
                | PendingPart::Unconfirmed { .. } => None,
            }));
            prop_assert_eq!(
                confirmed_parts_sum,
                total(confirmed_sats.into_iter().map(Msat::from))
            );
            for part in &computed.pending {
                if let PendingPart::FeeOverLimit { estimate, limit, .. } = part {
                    prop_assert!(*estimate > limit.0);
                }
            }
        }
    }

    #[test]
    fn close_funding_needed_reports_whether_unconfirmed_coins_cover_the_minimum() {
        let needed = |min, unconfirmed| CloseFundingNeeded {
            min: Sat(min),
            recommended: Sat(min.saturating_add(500)),
            unconfirmed: Sat(unconfirmed),
        };
        assert!(!needed(546, 0).covered_by_unconfirmed());
        assert!(!needed(546, 545).covered_by_unconfirmed());
        assert!(needed(546, 546).covered_by_unconfirmed());
        assert!(needed(546, 1_000).covered_by_unconfirmed());
        assert!(needed(0, 0).covered_by_unconfirmed());
    }
}
