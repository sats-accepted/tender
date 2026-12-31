//! Spec 03, Failure modes: the wallet's coins that stay locked for a reason that was lost.

use std::fmt;

use tender_core::amount::Sat;
use tender_ldk_engine::bitcoin::OutPoint;
use tender_ldk_engine::lightning::ln::msgs::DecodeError;
use tender_ldk_engine::payment::UnspentOutput;
use tender_ldk_engine::{InputOwnersReport, LostRecord};
use tokio::task::JoinError;

use crate::Wallet;

#[derive(Debug, thiserror::Error)]
pub enum LockReportError {
    #[error("reading the locked coins: the runtime shut down")]
    Shutdown(#[source] JoinError),
}

/// Why the record of which coins are in use had to be rebuilt.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum LostLockRecord {
    /// The store holds no record, but says that one was written.
    Deleted,
    /// The record's `len` bytes are damaged, or were written by a version with more kinds of
    /// holder.
    Undecodable { error: DecodeError, len: usize },
    /// The store could not decrypt or decode what it holds.
    Unreadable { message: String },
}

impl fmt::Display for LostLockRecord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Deleted => f.write_str("it was deleted"),
            Self::Undecodable { error, len } => {
                write!(f, "its {len} bytes do not decode: {error}")
            }
            Self::Unreadable { message } => write!(f, "the store could not decode it: {message}"),
        }
    }
}

impl From<LostRecord> for LostLockRecord {
    fn from(lost: LostRecord) -> Self {
        match lost {
            LostRecord::Deleted => Self::Deleted,
            LostRecord::Undecodable { error, len } => Self::Undecodable { error, len },
            LostRecord::Unreadable { message } => Self::Unreadable { message },
        }
    }
}

/// An unspent coin kept out of payments and splices because why it was locked is not known.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct HeldCoin {
    pub outpoint: OutPoint,
    pub value: Sat,
}

/// What the wallet knows of the locks it cannot explain.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LockReport {
    /// Why this start had to rebuild the record, `None` if it did not.
    pub rebuilt: Option<LostLockRecord>,
    /// Held since this start or an earlier one. A force-close can still spend one for its fees.
    pub held: Vec<HeldCoin>,
}

impl LockReport {
    #[must_use]
    pub fn held_total(&self) -> Sat {
        Sat(self
            .held
            .iter()
            .fold(0, |total, coin| total.saturating_add(coin.value.0)))
    }
}

/// The coins of `held` still in `unspent`. LDK Node lists a held outpoint until its spend is six
/// blocks deep, but once spent it is no longer a coin of the wallet's.
pub(crate) fn held_coins(held: &[OutPoint], unspent: &[UnspentOutput]) -> Vec<HeldCoin> {
    unspent
        .iter()
        .filter(|output| held.contains(&output.outpoint))
        .map(|output| HeldCoin {
            outpoint: output.outpoint,
            value: Sat(output.value_sats),
        })
        .collect()
}

fn lock_report(report: InputOwnersReport, unspent: &[UnspentOutput]) -> LockReport {
    LockReport {
        held: held_coins(&report.held, unspent),
        rebuilt: report.rebuilt.map(LostLockRecord::from),
    }
}

impl Wallet {
    /// The coins held locked for a reason that was lost, and why this start lost it if it did.
    ///
    /// # Errors
    ///
    /// The runtime shuts down.
    pub async fn lock_report(&self) -> Result<LockReport, LockReportError> {
        self.blocking(|node| {
            lock_report(
                node.input_owners_report(),
                &node.onchain_payment().list_unspent(),
            )
        })
        .await
        .map_err(LockReportError::Shutdown)
    }
}

#[cfg(test)]
mod tests {
    use tender_ldk_engine::bitcoin::Txid;
    use tender_ldk_engine::bitcoin::hashes::Hash as _;
    use tender_ldk_engine::payment::ConfirmationStatus;

    use super::*;

    fn outpoint(n: u8) -> OutPoint {
        OutPoint::new(Txid::from_byte_array([n; 32]), 0)
    }

    fn unspent(n: u8, value_sats: u64) -> UnspentOutput {
        UnspentOutput {
            outpoint: outpoint(n),
            value_sats,
            confirmation_status: ConfirmationStatus::Unconfirmed,
            is_locked: true,
            is_internal: false,
        }
    }

    #[test]
    fn a_lock_report_holds_the_unspent_held_coins_with_their_total() {
        let report = lock_report(
            InputOwnersReport {
                rebuilt: None,
                held: vec![outpoint(1), outpoint(2), outpoint(3)],
            },
            &[unspent(1, 30_000), unspent(3, 20_000), unspent(4, 7_000)],
        );
        assert_eq!(
            report,
            LockReport {
                rebuilt: None,
                held: vec![
                    HeldCoin {
                        outpoint: outpoint(1),
                        value: Sat(30_000),
                    },
                    HeldCoin {
                        outpoint: outpoint(3),
                        value: Sat(20_000),
                    },
                ],
            }
        );
        assert_eq!(report.held_total(), Sat(50_000));
    }

    #[test]
    fn a_lost_lock_record_reads_as_why_it_was_lost() {
        let error = DecodeError::UnknownRequiredFeature;
        assert_eq!(LostLockRecord::Deleted.to_string(), "it was deleted");
        assert_eq!(
            LostLockRecord::Undecodable {
                error: error.clone(),
                len: 9,
            }
            .to_string(),
            format!("its 9 bytes do not decode: {error}")
        );
        assert_eq!(
            LostLockRecord::Unreadable {
                message: "not decrypted".to_string(),
            }
            .to_string(),
            "the store could not decode it: not decrypted"
        );
    }

    #[test]
    fn a_lock_report_says_why_the_record_was_rebuilt() {
        let error = DecodeError::UnknownRequiredFeature;
        let message = "not decrypted".to_string();
        for (lost, expected) in [
            (LostRecord::Deleted, LostLockRecord::Deleted),
            (
                LostRecord::Undecodable {
                    error: error.clone(),
                    len: 9,
                },
                LostLockRecord::Undecodable { error, len: 9 },
            ),
            (
                LostRecord::Unreadable {
                    message: message.clone(),
                },
                LostLockRecord::Unreadable { message },
            ),
        ] {
            let report = lock_report(
                InputOwnersReport {
                    rebuilt: Some(lost),
                    held: Vec::new(),
                },
                &[],
            );
            assert_eq!(report.rebuilt, Some(expected));
        }
    }
}
