//! Spec 00, Liquidity: a receive buys inbound capacity only when no channel has room for it.

use crate::amount::Msat;

/// How a payment reaches the wallet.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Route {
    /// Over a channel that can take it, for the LSP's routing fee alone.
    Channel,
    /// Through LSPS2, buying the capacity for it.
    Lsps2,
}

/// The route for a receive of `amount`, given each channel's inbound capacity, judged alone.
pub fn route(amount: Msat, inbound: impl IntoIterator<Item = Msat>) -> Route {
    if inbound.into_iter().any(|room| room >= amount) {
        Route::Channel
    } else {
        Route::Lsps2
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_channel_with_room_takes_the_payment() {
        assert_eq!(route(Msat(2_000_000), [Msat(3_900_000)]), Route::Channel);
    }

    #[test]
    fn room_for_exactly_the_amount_is_room() {
        assert_eq!(route(Msat(3_900_000), [Msat(3_900_000)]), Route::Channel);
    }

    #[test]
    fn with_no_channel_the_wallet_buys_one() {
        assert_eq!(route(Msat(2_000_000), []), Route::Lsps2);
    }

    #[test]
    fn channels_each_too_small_do_not_add_up() {
        assert_eq!(
            route(Msat(5_000_000), [Msat(3_000_000), Msat(3_000_000)]),
            Route::Lsps2
        );
    }
}
