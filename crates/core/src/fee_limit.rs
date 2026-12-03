//! Spec 00, Fees the user sets: the limits a quote is checked against.

use std::fmt;

use crate::amount::Msat;
use crate::error::ErrorKind;

/// The most the user pays the LSP for inbound liquidity on one receive.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct MaxLiquidityFee(pub Msat);

impl MaxLiquidityFee {
    /// The most a receive of `amount` pays: the limit, or the amount itself if smaller.
    pub fn cap(self, amount: Msat) -> Msat {
        self.0.min(amount)
    }
}

impl fmt::Display for MaxLiquidityFee {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} of liquidity fees", self.0)
    }
}

/// The most the user pays in routing fees on one send.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MaxRoutingFee(pub Msat);

/// Neither the send nor the wallet's defaults named a routing-fee limit.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct MissingRoutingFee;

impl MissingRoutingFee {
    pub fn kind(&self) -> ErrorKind {
        ErrorKind::Rule
    }
}

impl fmt::Display for MissingRoutingFee {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("no routing-fee limit was given or configured")
    }
}

impl std::error::Error for MissingRoutingFee {}

impl MaxRoutingFee {
    /// The routing-fee limit for a send: `given` if named, else `default`.
    ///
    /// # Errors
    ///
    /// Neither `given` nor `default` named a limit.
    pub fn resolve(given: Option<Self>, default: Option<Self>) -> Result<Self, MissingRoutingFee> {
        given.or(default).ok_or(MissingRoutingFee)
    }
}

impl fmt::Display for MaxRoutingFee {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} of routing fees", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_limit_caps_a_receive_it_is_below() {
        assert_eq!(MaxLiquidityFee(Msat(1_000)).cap(Msat(50_000)), Msat(1_000));
    }

    #[test]
    fn a_receive_never_pays_more_than_its_amount() {
        assert_eq!(MaxLiquidityFee(Msat(2_000)).cap(Msat(1_000)), Msat(1_000));
    }

    #[test]
    fn a_sends_own_routing_limit_overrides_the_default() {
        let given = MaxRoutingFee(Msat(1_000));
        let default = MaxRoutingFee(Msat(5_000));
        assert_eq!(
            MaxRoutingFee::resolve(Some(given), Some(default)),
            Ok(given)
        );
    }

    #[test]
    fn a_sends_own_routing_limit_holds_without_a_default() {
        let given = MaxRoutingFee(Msat(1_000));
        assert_eq!(MaxRoutingFee::resolve(Some(given), None), Ok(given));
    }

    #[test]
    fn a_missing_routing_limit_falls_back_to_the_default() {
        let default = MaxRoutingFee(Msat(5_000));
        assert_eq!(MaxRoutingFee::resolve(None, Some(default)), Ok(default));
    }

    #[test]
    fn a_send_with_no_routing_limit_and_no_default_is_refused() {
        assert_eq!(MaxRoutingFee::resolve(None, None), Err(MissingRoutingFee));
        assert_eq!(MissingRoutingFee.kind(), ErrorKind::Rule);
    }
}
