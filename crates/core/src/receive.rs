//! Spec 00, Liquidity: a receive buys inbound capacity only when no channel has room for it,
//! and is refused when its amount is zero or over every channel's inbound HTLC maximum.

use crate::amount::Msat;

/// A usable channel, as a receive sees it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Inbound {
    /// What the channel can take now.
    pub room: Msat,
    /// The largest HTLC the channel takes now: its in-flight cap, which no splice raises, or
    /// its value less both reserves if that is smaller (spec 00, Evidence).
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

/// Why a receive is refused before any invoice exists.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RouteError {
    /// Over every channel's inbound HTLC maximum; `limit` is the largest of them.
    AboveChannelLimit { limit: Msat },
    /// A receive must name a non-zero amount.
    AmountZero,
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

/// The route for a receive of `amount`, given each usable channel, judged alone.
///
/// # Errors
///
/// `amount` is zero, or the wallet has a channel and `amount` is over every channel's inbound
/// HTLC maximum.
pub fn route(amount: Msat, channels: &[Inbound]) -> Result<Route, RouteError> {
    self::amount(amount).map_err(|AmountZero| RouteError::AmountZero)?;
    if let Some(limit) = channels.iter().map(|channel| channel.htlc_maximum).max()
        && limit < amount
    {
        return Err(RouteError::AboveChannelLimit { limit });
    }
    let takes = |channel: &Inbound| channel.htlc_maximum >= amount && channel.room >= amount;
    Ok(if channels.iter().any(takes) {
        Route::Channel
    } else {
        Route::Lsps2
    })
}

#[cfg(test)]
mod tests {
    use super::*;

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
            route(Msat(5_000_000), &[channel(1_000_000, 5_000_000)]),
            Ok(Route::Lsps2)
        );
    }

    #[test]
    fn a_receive_of_zero_is_refused() {
        assert_eq!(amount(Msat(0)), Err(AmountZero));
        assert_eq!(amount(Msat(1)), Ok(Msat(1)));
        assert_eq!(route(Msat(0), &[]), Err(RouteError::AmountZero));
        assert_eq!(
            route(Msat(0), &[channel(1_000_000, 5_000_000)]),
            Err(RouteError::AmountZero)
        );
    }

    #[test]
    fn a_receive_over_the_channels_limit_is_refused_with_the_limit() {
        assert_eq!(
            route(Msat(5_000_001), &[channel(1_000_000, 5_000_000)]),
            Err(RouteError::AboveChannelLimit {
                limit: Msat(5_000_000)
            })
        );
    }

    #[test]
    fn room_over_the_limit_does_not_take_a_payment_over_the_limit() {
        assert_eq!(
            route(Msat(6_000_000), &[channel(9_000_000, 5_000_000)]),
            Err(RouteError::AboveChannelLimit {
                limit: Msat(5_000_000)
            })
        );
    }

    #[test]
    fn the_limit_is_the_largest_channels() {
        let channels = [channel(1_000_000, 5_000_000), channel(1_000_000, 7_000_000)];
        assert_eq!(
            route(Msat(8_000_000), &channels),
            Err(RouteError::AboveChannelLimit {
                limit: Msat(7_000_000)
            })
        );
        assert_eq!(route(Msat(6_000_000), &channels), Ok(Route::Lsps2));
    }

    #[test]
    fn room_counts_only_on_a_channel_whose_limit_carries_the_payment() {
        let channels = [channel(9_000_000, 5_000_000), channel(1_000_000, 7_000_000)];
        assert_eq!(route(Msat(6_000_000), &channels), Ok(Route::Lsps2));
    }
}
