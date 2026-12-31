//! Spec 03, Addresses and deposits: generating new on-chain addresses from the node's wallet.

use tender_core::error::ErrorKind;
use tender_ldk_engine::{NodeError, bitcoin};
use tokio::task::JoinError;

use crate::Wallet;

#[derive(Debug, thiserror::Error)]
pub enum AddressError {
    #[error("generating a new on-chain address")]
    Node(#[source] NodeError),
    #[error("generating a new on-chain address: the node is not running")]
    NotRunning(#[source] NodeError),
    #[error("generating a new on-chain address: the runtime shut down")]
    Shutdown(#[source] JoinError),
}

impl AddressError {
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::Node(_) => ErrorKind::Internal,
            Self::NotRunning(_) | Self::Shutdown(_) => ErrorKind::Transient,
        }
    }
}

impl Wallet {
    /// Generates a new address of the node's on-chain wallet, never repeating an earlier one.
    ///
    /// # Errors
    ///
    /// The node is not running, the runtime shuts down, or the node fails to derive or persist
    /// the address.
    pub async fn new_address(&self) -> Result<bitcoin::Address, AddressError> {
        self.blocking(|node| {
            node.onchain_payment()
                .new_address()
                .map_err(|source| match source {
                    NodeError::NotRunning => AddressError::NotRunning(source),
                    source => AddressError::Node(source),
                })
        })
        .await
        .map_err(AddressError::Shutdown)?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_address_error_reports_its_kind() {
        let cases = [
            (
                AddressError::Node(NodeError::WalletOperationFailed),
                ErrorKind::Internal,
            ),
            (
                AddressError::NotRunning(NodeError::NotRunning),
                ErrorKind::Transient,
            ),
            (
                AddressError::Shutdown(crate::cancelled()),
                ErrorKind::Transient,
            ),
        ];
        for (error, expected) in cases {
            assert_eq!(error.kind(), expected, "{error}");
        }
    }
}
