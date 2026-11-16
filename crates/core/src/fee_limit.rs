//! Spec 00, Fees the user sets: the limits a quote is checked against.

use crate::amount::{Msat, Ppm};

/// The most the user pays the LSP for inbound liquidity on one receive.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct LiquidityFeeLimits {
    pub max_proportional: Ppm,
    pub max_total: Msat,
}
