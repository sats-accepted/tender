//! Spec 00, One balance: what the wallet can spend, with what is on its way beside it. Spec 01,
//! The API: how current the chain view behind a balance is.

use std::time::Duration;

use crate::amount::Msat;

/// The one balance the user sees.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Balance {
    /// What the wallet can send now.
    pub spendable: Msat,
    /// On its way but not yet spendable, and never added to `spendable`.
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

    fn secs(secs: u64) -> Duration {
        Duration::from_secs(secs)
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
    }
}
