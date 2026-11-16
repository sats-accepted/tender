//! Spec 00, One balance: what the wallet can spend, with what is on its way beside it.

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

/// Saturates, though every bitcoin there will be fits in a `u64` of millisatoshis.
fn total(amounts: impl IntoIterator<Item = Msat>) -> Msat {
    amounts
        .into_iter()
        .fold(Msat(0), |sum, amount| Msat(sum.0.saturating_add(amount.0)))
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
