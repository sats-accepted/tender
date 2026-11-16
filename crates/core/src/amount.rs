//! Spec 00, Constraints: amounts and rates are integers, the unit in the type.

use std::fmt;

/// An amount in millisatoshis, LSPS0's unit for amounts on the wire.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Msat(pub u64);

impl fmt::Display for Msat {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} msat", self.0)
    }
}

/// An amount in satoshis, the unit of on-chain amounts and channel values.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Sat(pub u64);

impl From<Sat> for Msat {
    /// Saturates, though every bitcoin there will be fits in a `u64` of millisatoshis.
    fn from(sat: Sat) -> Self {
        Msat(sat.0.saturating_mul(1_000))
    }
}

/// A proportional rate in parts per million, LSPS0's unit for proportions.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Ppm(pub u32);
