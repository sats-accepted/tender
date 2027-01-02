//! Spec 03, The balance: which of a closed channel's funds are a `closing` part, and which only
//! set `uncounted`.

use std::collections::{BTreeMap, BTreeSet};

use crate::amount::{Msat, Sat};
use crate::fee_rate::{MaxSweepFeeRate, SatPerVb};
use crate::splice_in::fee_share_limit;

fee_share_limit!(
    /// The largest share of a fresh closed-channel sweep's input value its fee may take, in whole
    /// percent (1..=99); defaults to 30% (spec 03, Fee rate).
    MaxSweepFeeShare = 30
);

/// Why a released closed-channel output is currently held from automatic sweeping.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ClosingHold {
    FeeOverLimit {
        estimate: SatPerVb,
        limit: MaxSweepFeeRate,
    },
    FeeOverShare {
        fee: Msat,
        max_share: MaxSweepFeeShare,
    },
    Uneconomic {
        fee: Msat,
    },
}

impl ClosingHold {
    const fn priority(self) -> u8 {
        match self {
            Self::FeeOverLimit { .. } => 3,
            Self::FeeOverShare { .. } => 2,
            Self::Uneconomic { .. } => 1,
        }
    }

    /// Commutative, associative merge preserving precedence `FeeOverLimit` > `FeeOverShare` >
    /// `Uneconomic`.
    fn later(self, other: Self) -> Self {
        match (self, other) {
            (
                Self::FeeOverLimit {
                    estimate: e1,
                    limit: l1,
                },
                Self::FeeOverLimit {
                    estimate: e2,
                    limit: l2,
                },
            ) => {
                if (e1, l1) >= (e2, l2) {
                    Self::FeeOverLimit {
                        estimate: e1,
                        limit: l1,
                    }
                } else {
                    Self::FeeOverLimit {
                        estimate: e2,
                        limit: l2,
                    }
                }
            }
            (
                Self::FeeOverShare {
                    fee: f1,
                    max_share: s1,
                },
                Self::FeeOverShare {
                    fee: f2,
                    max_share: s2,
                },
            ) => {
                if (f1, s1) >= (f2, s2) {
                    Self::FeeOverShare {
                        fee: f1,
                        max_share: s1,
                    }
                } else {
                    Self::FeeOverShare {
                        fee: f2,
                        max_share: s2,
                    }
                }
            }
            (Self::Uneconomic { fee: f1 }, Self::Uneconomic { fee: f2 }) => {
                Self::Uneconomic { fee: f1.max(f2) }
            }
            (a, b) if a.priority() >= b.priority() => a,
            (_, b) => b,
        }
    }
}

/// How the node lists the channel a claim is on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Listing {
    /// Differently at the start of the balance's reads than at their end.
    Changed,
    Closing,
    Open,
    Unlisted,
}

/// What the node says of funds a closed channel owes the wallet.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Claim {
    /// The channel monitor's: the wallet's own force close confirmed, and its output is released
    /// at `height`.
    HolderForceClosed { height: u32 },
    /// The channel monitor's, of any other kind.
    Monitored,
    /// The sweeper's, its spend confirmed in the on-chain wallet before the coins were read.
    Settled,
    /// The sweeper's, with any other transaction spending it built.
    Swept,
    /// The sweeper's, with no transaction spending it built yet.
    Unswept { hold: Option<ClosingHold> },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ChannelClaim<Ch> {
    /// `None` where the sweeper does not say.
    pub channel: Option<Ch>,
    pub listing: Listing,
    pub claim: Claim,
    pub amount: Sat,
}

/// When a closed channel's funds are released to the sweeper, which then spends them to the
/// on-chain wallet.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Unlocks {
    /// At this block, as LDK expects.
    AtHeight(u32),
    /// Released to the sweeper; `held` is `Some` when the sweep is deferred under policy or
    /// economics.
    Released { held: Option<ClosingHold> },
}

impl Unlocks {
    fn later(self, other: Self) -> Self {
        match (self, other) {
            (Self::AtHeight(one), Self::AtHeight(two)) => Self::AtHeight(one.max(two)),
            (Self::AtHeight(height), Self::Released { .. })
            | (Self::Released { .. }, Self::AtHeight(height)) => Self::AtHeight(height),
            (Self::Released { held: one }, Self::Released { held: two }) => Self::Released {
                held: match (one, two) {
                    (Some(a), Some(b)) => Some(a.later(b)),
                    (Some(hold), None) | (None, Some(hold)) => Some(hold),
                    (None, None) => None,
                },
            },
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Disposition<Ch> {
    Counted(Ch, Unlocks),
    /// Counted already: an open channel's in `spendable`, a settled sweep's in the wallet's coins.
    Excluded,
    /// The on-chain wallet or another claim may hold the same funds.
    Flagged,
}

/// `sweeping` is every channel the sweeper lists a claim for.
fn dispose<Ch: Ord>(claim: ChannelClaim<Ch>, sweeping: &BTreeSet<Ch>, tip: u32) -> Disposition<Ch> {
    match (claim.listing, claim.claim, claim.channel) {
        (Listing::Open, Claim::HolderForceClosed { .. } | Claim::Monitored, _)
        | (_, Claim::Settled, _) => Disposition::Excluded,
        // Spec 03, The balance: LDK persists the monitor, the sweeper and the tip apart, so after a
        // crash the sweeper can hold an output whose monitor and tip predate its release.
        (Listing::Unlisted, Claim::HolderForceClosed { height }, Some(channel))
            if height > tip && !sweeping.contains(&channel) =>
        {
            Disposition::Counted(channel, Unlocks::AtHeight(height))
        }
        (Listing::Unlisted, Claim::Unswept { hold }, Some(channel)) => {
            Disposition::Counted(channel, Unlocks::Released { held: hold })
        }
        _ => Disposition::Flagged,
    }
}

/// The `closing` parts, one per channel, and whether any claim is left out of them.
pub(crate) struct Closing<Ch> {
    pub(crate) parts: BTreeMap<Ch, (Msat, Unlocks)>,
    pub(crate) uncounted: bool,
}

/// `tip` is the best block's height, read no earlier than `claims`.
pub(crate) fn closing<Ch: Copy + Ord>(
    claims: impl IntoIterator<Item = ChannelClaim<Ch>>,
    tip: u32,
) -> Closing<Ch> {
    let none = Closing {
        parts: BTreeMap::new(),
        uncounted: false,
    };
    let claims: Vec<_> = claims.into_iter().collect();
    let sweeping: BTreeSet<Ch> = claims
        .iter()
        .filter(|claim| {
            matches!(
                claim.claim,
                Claim::Settled | Claim::Swept | Claim::Unswept { .. }
            )
        })
        .filter_map(|claim| claim.channel)
        .collect();
    claims.into_iter().fold(none, |mut closing, claim| {
        let amount = Msat::from(claim.amount);
        match dispose(claim, &sweeping, tip) {
            Disposition::Counted(_, _) if amount == Msat(0) => {}
            Disposition::Counted(channel, unlocks) => {
                closing
                    .parts
                    .entry(channel)
                    .and_modify(|(sum, latest)| {
                        *sum = Msat(sum.0.saturating_add(amount.0));
                        *latest = latest.later(unlocks);
                    })
                    .or_insert((amount, unlocks));
            }
            Disposition::Excluded => {}
            Disposition::Flagged => closing.uncounted = true,
        }
        closing
    })
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::splice_in::{FeeShareOutOfRange, NotFeeShare};

    const TIP: u32 = 100;

    fn claim(channel: u8, claim: Claim, sats: u64) -> ChannelClaim<u8> {
        ChannelClaim {
            channel: Some(channel),
            listing: Listing::Unlisted,
            claim,
            amount: Sat(sats),
        }
    }

    fn force_closed(height: u32) -> Claim {
        Claim::HolderForceClosed { height }
    }

    fn unswept() -> Claim {
        Claim::Unswept { hold: None }
    }

    fn released() -> Unlocks {
        Unlocks::Released { held: None }
    }

    fn parts(claims: &[ChannelClaim<u8>]) -> (Vec<(u8, Msat, Unlocks)>, bool) {
        let closing = closing(claims.iter().copied(), TIP);
        let parts = closing
            .parts
            .into_iter()
            .map(|(channel, (amount, unlocks))| (channel, amount, unlocks))
            .collect();
        (parts, closing.uncounted)
    }

    #[test]
    fn max_sweep_fee_share_rejects_zero_and_hundred_and_parses_in_range() {
        assert_eq!(MaxSweepFeeShare::default().percent(), 30);
        assert_eq!(MaxSweepFeeShare::default().to_string(), "30%");
        assert_eq!("1".parse(), Ok(MaxSweepFeeShare::new(1).unwrap()));
        assert_eq!("99".parse(), Ok(MaxSweepFeeShare::new(99).unwrap()));
        for out in [0_u8, 100, 255] {
            assert_eq!(
                MaxSweepFeeShare::new(out),
                Err(FeeShareOutOfRange { percent: out })
            );
            assert_eq!(
                out.to_string().parse::<MaxSweepFeeShare>(),
                Err(NotFeeShare::OutOfRange { percent: out })
            );
        }
        assert_eq!(
            "256".parse::<MaxSweepFeeShare>(),
            Err(NotFeeShare::TooLarge("256".to_string()))
        );
        for refused in ["", "+30", "-1", "30%", "abc"] {
            assert_eq!(
                refused.parse::<MaxSweepFeeShare>(),
                Err(NotFeeShare::NotDigits(refused.to_string()))
            );
        }
    }

    #[test]
    fn a_force_close_counts_until_the_block_that_releases_it() {
        assert_eq!(
            parts(&[claim(1, force_closed(TIP + 1), 50)]),
            (vec![(1, Msat(50_000), Unlocks::AtHeight(TIP + 1))], false)
        );
        for height in [TIP, TIP - 1] {
            assert_eq!(
                parts(&[claim(1, force_closed(height), 50)]),
                (vec![], true),
                "{height}"
            );
        }
    }

    #[test]
    fn an_output_listed_by_the_monitor_and_the_sweeper_at_its_release_counts_once() {
        assert_eq!(
            parts(&[claim(1, force_closed(TIP), 50), claim(1, unswept(), 50)]),
            (vec![(1, Msat(50_000), released())], true)
        );
    }

    #[test]
    fn a_force_close_the_sweeper_lists_too_is_not_counted_whatever_the_tip() {
        let stale = claim(1, force_closed(TIP + 1), 50);
        for (sweep, counted) in [
            (Claim::Settled, vec![]),
            (Claim::Swept, vec![]),
            (unswept(), vec![(1, Msat(50_000), released())]),
        ] {
            assert_eq!(
                parts(&[stale, claim(1, sweep, 50)]),
                (counted, true),
                "{sweep:?}"
            );
            let other = claim(2, sweep, 50);
            assert_eq!(
                parts(&[stale, other]).0.first(),
                Some(&(1, Msat(50_000), Unlocks::AtHeight(TIP + 1))),
                "{sweep:?}"
            );
        }
    }

    #[test]
    fn a_channels_claims_sum_into_one_part_that_unlocks_with_the_last() {
        assert_eq!(
            parts(&[
                claim(2, unswept(), 7),
                claim(1, force_closed(TIP + 5), 20),
                claim(1, force_closed(TIP + 9), 30),
                claim(1, force_closed(TIP + 2), 40),
                claim(2, unswept(), 1),
            ]),
            (
                vec![
                    (1, Msat(90_000), Unlocks::AtHeight(TIP + 9)),
                    (2, Msat(8_000), released())
                ],
                false
            )
        );
    }

    #[test]
    fn unswept_hold_surfaces_in_pending_with_uncounted_false() {
        let hold = ClosingHold::FeeOverLimit {
            estimate: SatPerVb::new(50).unwrap(),
            limit: MaxSweepFeeRate::default(),
        };
        assert_eq!(
            parts(&[claim(1, Claim::Unswept { hold: Some(hold) }, 50)]),
            (
                vec![(1, Msat(50_000), Unlocks::Released { held: Some(hold) })],
                false
            )
        );
    }

    #[test]
    fn unswept_holds_fold_by_precedence_regardless_of_order() {
        let limit_hold = ClosingHold::FeeOverLimit {
            estimate: SatPerVb::new(50).unwrap(),
            limit: MaxSweepFeeRate::default(),
        };
        let share_hold = ClosingHold::FeeOverShare {
            fee: Msat(3_019_000),
            max_share: MaxSweepFeeShare::default(),
        };
        let uneconomic_hold = ClosingHold::Uneconomic { fee: Msat(111_000) };

        for order in [
            [
                None,
                Some(uneconomic_hold),
                Some(share_hold),
                Some(limit_hold),
            ],
            [
                Some(limit_hold),
                Some(share_hold),
                Some(uneconomic_hold),
                None,
            ],
            [
                Some(share_hold),
                None,
                Some(limit_hold),
                Some(uneconomic_hold),
            ],
        ] {
            let claims: Vec<_> = order
                .into_iter()
                .map(|hold| claim(1, Claim::Unswept { hold }, 10))
                .collect();
            let expected = Unlocks::Released {
                held: Some(limit_hold),
            };
            assert_eq!(parts(&claims), (vec![(1, Msat(40_000), expected)], false));
        }

        let share_over_uneconomic = [
            claim(
                1,
                Claim::Unswept {
                    hold: Some(uneconomic_hold),
                },
                10,
            ),
            claim(
                1,
                Claim::Unswept {
                    hold: Some(share_hold),
                },
                20,
            ),
        ];
        assert_eq!(
            parts(&share_over_uneconomic),
            (
                vec![(
                    1,
                    Msat(30_000),
                    Unlocks::Released {
                        held: Some(share_hold)
                    }
                )],
                false
            )
        );

        let uneconomic_over_none = [
            claim(1, Claim::Unswept { hold: None }, 10),
            claim(
                1,
                Claim::Unswept {
                    hold: Some(uneconomic_hold),
                },
                20,
            ),
        ];
        assert_eq!(
            parts(&uneconomic_over_none),
            (
                vec![(
                    1,
                    Msat(30_000),
                    Unlocks::Released {
                        held: Some(uneconomic_hold)
                    }
                )],
                false
            )
        );
    }

    #[test]
    fn a_settled_sweep_is_neither_a_part_nor_uncounted_with_or_without_its_channel() {
        let settled = claim(1, Claim::Settled, 50);
        let nameless = ChannelClaim {
            channel: None,
            ..settled
        };
        assert_eq!(parts(&[settled, nameless]), (vec![], false));
    }

    #[test]
    fn a_sweep_with_no_channel_is_uncounted() {
        let sweep = ChannelClaim {
            channel: None,
            ..claim(1, unswept(), 50)
        };
        assert_eq!(parts(&[sweep]), (vec![], true));
    }

    #[test]
    fn nothing_owed_is_no_part() {
        assert_eq!(
            parts(&[claim(1, force_closed(TIP + 1), 0)]),
            (vec![], false)
        );
    }

    fn any_hold() -> impl Strategy<Value = ClosingHold> {
        prop_oneof![
            (2..=200_u64, 1..=100_u64).prop_map(|(est, lim)| ClosingHold::FeeOverLimit {
                estimate: SatPerVb::new(est.max(lim + 1)).unwrap(),
                limit: MaxSweepFeeRate(SatPerVb::new(lim).unwrap()),
            }),
            (1..=100_000_u64, 1..=99_u8).prop_map(|(fee, pct)| ClosingHold::FeeOverShare {
                fee: Msat(fee * 1_000),
                max_share: MaxSweepFeeShare::new(pct).unwrap(),
            }),
            (1..=100_000_u64).prop_map(|fee| ClosingHold::Uneconomic {
                fee: Msat(fee * 1_000),
            }),
        ]
    }

    fn any_unlocks() -> impl Strategy<Value = Unlocks> {
        prop_oneof![
            (1..=1_000_u32).prop_map(Unlocks::AtHeight),
            proptest::option::of(any_hold()).prop_map(|held| Unlocks::Released { held }),
        ]
    }

    fn any_claim() -> impl Strategy<Value = ChannelClaim<u8>> {
        (
            proptest::option::weighted(0.9, 0..3_u8),
            prop_oneof![
                1 => Just(Listing::Changed),
                1 => Just(Listing::Closing),
                1 => Just(Listing::Open),
                3 => Just(Listing::Unlisted),
            ],
            prop_oneof![
                3 => (TIP - 2..=TIP + 2).prop_map(force_closed),
                1 => Just(Claim::Monitored),
                1 => Just(Claim::Settled),
                1 => Just(Claim::Swept),
                2 => proptest::option::of(any_hold()).prop_map(|hold| Claim::Unswept { hold }),
            ],
            0..=1_000_u64,
        )
            .prop_map(|(channel, listing, claim, sats)| ChannelClaim {
                channel,
                listing,
                claim,
                amount: Sat(sats),
            })
    }

    proptest! {
        /// Each claim is counted, counted elsewhere, or flagged; nothing is dropped in silence.
        #[test]
        fn a_claim_counts_only_where_nothing_else_can_hold_it_and_any_other_is_flagged(
            claims in proptest::collection::vec(any_claim(), 0..8),
        ) {
            let sweeping = |channel| {
                claims.iter().any(|claim| {
                    claim.channel == channel
                        && matches!(
                            claim.claim,
                            Claim::Settled | Claim::Swept | Claim::Unswept { .. }
                        )
                })
            };
            let exact = |claim: &ChannelClaim<u8>| {
                claim.channel.is_some()
                    && claim.listing == Listing::Unlisted
                    && match claim.claim {
                        Claim::HolderForceClosed { height } => height > TIP && !sweeping(claim.channel),
                        Claim::Monitored | Claim::Settled | Claim::Swept => false,
                        Claim::Unswept { .. } => true,
                    }
            };
            let elsewhere = |claim: &ChannelClaim<u8>| match claim.claim {
                Claim::HolderForceClosed { .. } | Claim::Monitored => claim.listing == Listing::Open,
                Claim::Settled => true,
                Claim::Swept | Claim::Unswept { .. } => false,
            };
            let (parts, uncounted) = parts(&claims);
            let counted: u64 = parts.iter().map(|(_, amount, _)| amount.0).sum();
            let owed: u64 = claims.iter().filter(|claim| exact(claim)).map(|c| c.amount.0).sum();
            prop_assert_eq!(counted, owed * 1_000);
            prop_assert_eq!(uncounted, claims.iter().any(|c| !exact(c) && !elsewhere(c)));
        }

        #[test]
        fn unlocks_later_is_commutative_and_associative(
            a in any_unlocks(),
            b in any_unlocks(),
            c in any_unlocks(),
        ) {
            prop_assert_eq!(a.later(b), b.later(a));
            prop_assert_eq!(a.later(b).later(c), a.later(b.later(c)));
        }
    }
}
