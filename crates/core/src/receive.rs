//! Spec 00, Liquidity: a receive buys inbound capacity only when no channel has room for it,
//! and is refused when its amount is zero. Spec 03, Receives and the splice slot: one that would
//! buy is refused while a splice of the wallet's is unlocked.

use std::fmt;

use crate::amount::Msat;
use crate::balance::SignedSplice;

/// A usable channel, as a receive sees it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Inbound {
    /// What the channel can take now.
    pub room: Msat,
    /// The largest HTLC the channel takes now: the smaller of its in-flight cap, which follows
    /// splices, and its value less both reserves (spec 00, External evidence).
    pub htlc_maximum: Msat,
}

/// How a payment reaches the wallet.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Route {
    /// Over a channel that can take it, for the LSP's routing fee alone.
    Channel,
    /// Through LSPS2, buying the capacity for it.
    Lsps2,
}

/// A receive of zero millisatoshis is refused.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AmountZero;

/// A splice the wallet contributes to that has not locked.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum UnlockedSplice<Tx> {
    /// Queued, being negotiated or being signed, so with no transaction to name yet.
    Negotiating,
    Signed(SignedSplice<Tx>),
}

impl<Tx: fmt::Display> fmt::Display for UnlockedSplice<Tx> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Negotiating => f.write_str("a splice still being negotiated"),
            Self::Signed(SignedSplice {
                txid,
                confirmations,
            }) => write!(f, "splice {txid} at {confirmations} confirmation(s)"),
        }
    }
}

/// Why a receive has no route.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Refused<Tx> {
    AmountZero,
    /// It needs inbound capacity, which the LSP cannot add while `0` is unlocked.
    SpliceUnlocked(UnlockedSplice<Tx>),
}

/// Checks that a receive's `amount` is above zero.
///
/// # Errors
///
/// `amount` is zero.
pub fn amount(amount: Msat) -> Result<Msat, AmountZero> {
    if amount == Msat(0) {
        Err(AmountZero)
    } else {
        Ok(amount)
    }
}

/// The route for a receive of `amount`, given each usable channel, judged alone, and the wallet's
/// `unlocked` splice, if any.
///
/// # Errors
///
/// `amount` is zero, or no channel has room for it while a splice of the wallet's is unlocked.
pub fn route<Tx>(
    amount: Msat,
    channels: &[Inbound],
    unlocked: Option<UnlockedSplice<Tx>>,
) -> Result<Route, Refused<Tx>> {
    self::amount(amount).map_err(|AmountZero| Refused::AmountZero)?;
    let takes = |channel: &Inbound| channel.htlc_maximum >= amount && channel.room >= amount;
    if channels.iter().any(takes) {
        return Ok(Route::Channel);
    }
    match unlocked {
        None => Ok(Route::Lsps2),
        Some(splice) => Err(Refused::SpliceUnlocked(splice)),
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    /// The route with no splice of the wallet's unlocked.
    fn route(amount: Msat, channels: &[Inbound]) -> Result<Route, Refused<u8>> {
        super::route(amount, channels, None)
    }

    fn channel(room: u64, htlc_maximum: u64) -> Inbound {
        Inbound {
            room: Msat(room),
            htlc_maximum: Msat(htlc_maximum),
        }
    }

    #[test]
    fn a_channel_with_room_takes_the_payment() {
        assert_eq!(
            route(Msat(2_000_000), &[channel(3_900_000, 5_000_000)]),
            Ok(Route::Channel)
        );
    }

    #[test]
    fn room_for_exactly_the_amount_is_room() {
        assert_eq!(
            route(Msat(3_900_000), &[channel(3_900_000, 5_000_000)]),
            Ok(Route::Channel)
        );
    }

    #[test]
    fn with_no_channel_the_wallet_buys_one() {
        assert_eq!(route(Msat(2_000_000), &[]), Ok(Route::Lsps2));
    }

    #[test]
    fn channels_each_too_small_do_not_add_up() {
        let channels = [channel(3_000_000, 5_000_000), channel(3_000_000, 5_000_000)];
        assert_eq!(route(Msat(5_000_000), &channels), Ok(Route::Lsps2));
    }

    #[test]
    fn a_receive_within_the_limit_but_over_the_room_buys_a_splice() {
        assert_eq!(
            route(Msat(4_000_000), &[channel(1_000_000, 5_000_000)]),
            Ok(Route::Lsps2)
        );
    }

    #[test]
    fn a_receive_of_exactly_the_limit_is_within_it() {
        assert_eq!(
            route(Msat(5_000_000), &[channel(9_000_000, 5_000_000)]),
            Ok(Route::Channel)
        );
    }

    #[test]
    fn a_receive_of_zero_is_refused() {
        assert_eq!(amount(Msat(0)), Err(AmountZero));
        assert_eq!(amount(Msat(1)), Ok(Msat(1)));
        assert_eq!(route(Msat(0), &[]), Err(Refused::AmountZero));
        assert_eq!(
            route(Msat(0), &[channel(1_000_000, 5_000_000)]),
            Err(Refused::AmountZero)
        );
    }

    #[test]
    fn a_receive_over_the_channels_limit_buys_a_splice() {
        assert_eq!(
            route(Msat(5_000_001), &[channel(1_000_000, 5_000_000)]),
            Ok(Route::Lsps2)
        );
    }

    #[test]
    fn room_over_the_limit_does_not_take_a_payment_over_the_limit() {
        assert_eq!(
            route(Msat(6_000_000), &[channel(9_000_000, 5_000_000)]),
            Ok(Route::Lsps2)
        );
    }

    #[test]
    fn room_counts_only_on_a_channel_whose_limit_carries_the_payment() {
        let channels = [channel(9_000_000, 5_000_000), channel(1_000_000, 7_000_000)];
        assert_eq!(route(Msat(6_000_000), &channels), Ok(Route::Lsps2));
    }

    fn any_channel() -> impl Strategy<Value = Inbound> {
        (0..10_000_000_u64, 0..10_000_000_u64)
            .prop_map(|(room, htlc_maximum)| channel(room, htlc_maximum))
    }

    fn channels() -> impl Strategy<Value = Vec<Inbound>> {
        proptest::collection::vec(any_channel(), 0..5)
    }

    /// A nonzero amount and channels, often one with room or maximum at or one off the amount.
    fn amount_and_channels() -> impl Strategy<Value = (u64, Vec<Inbound>)> {
        let near = (
            1..=u64::MAX,
            any::<bool>(),
            -1_i8..=1,
            any::<u64>(),
            channels(),
        )
            .prop_map(|(amount, limit, by, spare, mut channels)| {
                let edge = amount.saturating_add_signed(by.into());
                let other = amount.saturating_add(spare);
                let (room, htlc_maximum) = if limit { (other, edge) } else { (edge, other) };
                channels.push(channel(room, htlc_maximum));
                (amount, channels)
            });
        let wide = (
            1..=u64::MAX,
            proptest::collection::vec(any::<(u64, u64)>(), 0..5),
        )
            .prop_map(|(amount, channels)| {
                let channels = channels.into_iter().map(|(room, max)| channel(room, max));
                (amount, channels.collect())
            });
        prop_oneof![3 => (1..10_000_000_u64, channels()), 4 => near, 1 => wide]
    }

    #[test]
    fn a_receive_needing_inbound_is_refused_while_our_splice_is_unlocked() {
        let channels = [channel(3_900_000, 5_000_000)];
        let signed = UnlockedSplice::Signed(SignedSplice {
            txid: 7,
            confirmations: 1,
        });
        for unlocked in [UnlockedSplice::Negotiating, signed] {
            let refused = Err(Refused::SpliceUnlocked(unlocked));
            let route = |amount| super::route(Msat(amount), &channels, Some(unlocked));
            assert_eq!(route(3_900_001), refused);
            assert_eq!(route(3_900_000), Ok(Route::Channel));
            assert_eq!(route(0), Err(Refused::AmountZero));
        }
    }

    proptest! {
        #[test]
        fn a_receive_takes_a_channel_only_when_one_carries_it_alone(
            (amount, channels) in amount_and_channels(),
        ) {
            let carries = channels
                .iter()
                .any(|channel| channel.room.0 >= amount && channel.htlc_maximum.0 >= amount);
            let amount = Msat(amount);
            let expected = if carries { Route::Channel } else { Route::Lsps2 };
            prop_assert_eq!(route(amount, &channels), Ok(expected));
        }

        #[test]
        fn a_receive_of_zero_is_refused_whatever_the_channels(channels in channels()) {
            prop_assert_eq!(route(Msat(0), &channels), Err(Refused::AmountZero));
        }

        #[test]
        fn another_channel_never_sends_a_receive_to_lsps2(
            amount in 1..10_000_000_u64,
            channels in channels(),
            another in any_channel(),
        ) {
            let more: Vec<_> = channels.iter().copied().chain([another]).collect();
            if route(Msat(amount), &channels) == Ok(Route::Channel) {
                prop_assert_eq!(route(Msat(amount), &more), Ok(Route::Channel));
            }
        }

        #[test]
        fn a_smaller_receive_takes_a_channel_a_larger_one_takes(
            amounts in (1..10_000_000_u64, 1..10_000_000_u64),
            channels in channels(),
        ) {
            let (amount, larger) = (amounts.0.min(amounts.1), amounts.0.max(amounts.1));
            if route(Msat(larger), &channels) == Ok(Route::Channel) {
                prop_assert_eq!(route(Msat(amount), &channels), Ok(Route::Channel));
            }
        }
    }
}
