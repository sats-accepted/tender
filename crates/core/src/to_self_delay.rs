//! Spec 00, What the defaults trust: how many blocks the LSP must wait to claim its own funds on
//! a unilateral close.

use std::fmt;

/// The `to_self_delay` the wallet asks of the LSP, in blocks: at least 144 (LDK's
/// `BREAKDOWN_TIMEOUT`), defaulting to 1,440 (~10 days).
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub struct ToSelfDelay(u16);

/// A `to_self_delay` below LDK's minimum (144 blocks).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ToSelfDelayTooLow {
    pub blocks: u16,
}

impl fmt::Display for ToSelfDelayTooLow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "to_self_delay of {} blocks is below LDK's minimum of {} blocks",
            self.blocks,
            ToSelfDelay::MIN
        )
    }
}

impl std::error::Error for ToSelfDelayTooLow {}

impl ToSelfDelay {
    /// LDK's `BREAKDOWN_TIMEOUT`, below which LDK Node refuses to build.
    pub const MIN: u16 = 144;
    /// About 10 days offline before trusting the LSP not to broadcast a revoked state (spec 00).
    pub const DEFAULT: u16 = 1_440;

    /// # Errors
    ///
    /// Returns [`ToSelfDelayTooLow`] when `blocks` is below [`Self::MIN`].
    pub const fn new(blocks: u16) -> Result<Self, ToSelfDelayTooLow> {
        if blocks < Self::MIN {
            Err(ToSelfDelayTooLow { blocks })
        } else {
            Ok(Self(blocks))
        }
    }

    pub const fn blocks(self) -> u16 {
        self.0
    }
}

impl Default for ToSelfDelay {
    fn default() -> Self {
        Self(Self::DEFAULT)
    }
}

impl fmt::Display for ToSelfDelay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} blocks", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_to_self_delay_is_1440_blocks() {
        assert_eq!(ToSelfDelay::default().blocks(), 1_440);
        assert_eq!(ToSelfDelay::default().to_string(), "1440 blocks");
    }

    #[test]
    fn delays_at_or_above_ldks_minimum_are_accepted() {
        for blocks in [ToSelfDelay::MIN, ToSelfDelay::DEFAULT, 2_016, u16::MAX] {
            let delay = ToSelfDelay::new(blocks).unwrap();
            assert_eq!(delay.blocks(), blocks);
        }
    }

    #[test]
    fn delays_below_ldks_minimum_are_refused() {
        for blocks in [0, 1, 143] {
            assert_eq!(
                ToSelfDelay::new(blocks),
                Err(ToSelfDelayTooLow { blocks }),
                "{blocks}"
            );
        }
    }
}
