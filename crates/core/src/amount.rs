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

/// A proportional rate in parts per million, LSPS0's unit for proportions.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct Ppm(pub u32);
