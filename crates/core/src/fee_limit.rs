//! Spec 00, Fees the user sets: the limits a quote is checked against.

use std::fmt;

use crate::amount::Msat;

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
}
