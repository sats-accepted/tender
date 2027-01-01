//! Spec 01, Start: the running node's status, LSP connection, network graph size and sync times.

use std::time::Duration;

use tender_core::error::ErrorKind;
use tender_ldk_engine::bitcoin::secp256k1::PublicKey;
use tender_ldk_engine::{NodeStatus, PeerDetails, RgsSyncStatus};
use tokio::task::JoinError;

use crate::Wallet;

#[derive(Debug, thiserror::Error)]
pub enum StatusError {
    #[error("reading the status: the runtime shut down")]
    Shutdown(#[source] JoinError),
}

impl StatusError {
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::Shutdown(_) => ErrorKind::Transient,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GraphSize {
    pub nodes: u64,
    pub channels: u64,
}

/// Sync timestamps since the Unix epoch, each `None` until synced or applied.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct SyncTimes {
    /// When the Lightning wallet last synced.
    pub lightning: Option<Duration>,
    /// When the on-chain wallet last synced.
    pub onchain: Option<Duration>,
    /// Generation timestamp of the last applied RGS snapshot (not the local sync time).
    pub rgs_snapshot: Option<Duration>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct WalletStatus {
    pub running: bool,
    /// Whether the node has a live peer connection to the configured LSP.
    pub lsp_connected: bool,
    pub graph: GraphSize,
    pub synced: SyncTimes,
    /// Outcome of the most recent Rapid Gossip Sync attempt.
    pub rgs_sync: RgsSyncStatus,
}

fn snapshot(
    status: &NodeStatus,
    peers: &[PeerDetails],
    lsp: PublicKey,
    graph: GraphSize,
) -> WalletStatus {
    WalletStatus {
        running: status.is_running,
        lsp_connected: peers
            .iter()
            .any(|peer| peer.node_id == lsp && peer.is_connected),
        graph,
        synced: SyncTimes {
            lightning: status
                .latest_lightning_wallet_sync_timestamp
                .map(Duration::from_secs),
            onchain: status
                .latest_onchain_wallet_sync_timestamp
                .map(Duration::from_secs),
            rgs_snapshot: status
                .latest_rgs_snapshot_timestamp
                .map(Duration::from_secs),
        },
        rgs_sync: status.rgs_sync_status,
    }
}

impl Wallet {
    /// Reads the node's status on its runtime.
    ///
    /// # Errors
    ///
    /// The runtime shuts down.
    pub async fn status(&self) -> Result<WalletStatus, StatusError> {
        let lsp = self.lsp;
        self.blocking(move |node| {
            let status = node.status();
            let peers = node.list_peers();
            let graph = node.network_graph();
            let size = GraphSize {
                nodes: graph.node_count(),
                channels: graph.channel_count(),
            };
            snapshot(&status, &peers, lsp, size)
        })
        .await
        .map_err(StatusError::Shutdown)
    }
}

#[cfg(test)]
mod tests {
    use tender_ldk_engine::BestBlock;
    use tender_ldk_engine::bitcoin::hashes::Hash;
    use tender_ldk_engine::bitcoin::secp256k1::{Secp256k1, SecretKey};
    use tender_ldk_engine::bitcoin::{BlockHash, Network};
    use tender_ldk_engine::lightning_types::features::NodeFeatures;

    use super::*;

    fn key(byte: u8) -> PublicKey {
        let secp = Secp256k1::new();
        SecretKey::from_slice(&[byte; 32])
            .unwrap()
            .public_key(&secp)
    }

    fn peer(node_id: PublicKey, is_connected: bool) -> PeerDetails {
        PeerDetails {
            node_id,
            address: "127.0.0.1:9735".parse().unwrap(),
            is_persisted: true,
            is_connected,
        }
    }

    fn node_status(
        is_running: bool,
        lightning: Option<u64>,
        onchain: Option<u64>,
        rgs: Option<u64>,
        rgs_sync_status: RgsSyncStatus,
    ) -> NodeStatus {
        NodeStatus {
            is_running,
            network: Network::Regtest,
            current_best_block: BestBlock {
                block_hash: BlockHash::all_zeros(),
                height: 101,
            },
            latest_lightning_wallet_sync_timestamp: lightning,
            latest_onchain_wallet_sync_timestamp: onchain,
            latest_fee_rate_cache_update_timestamp: None,
            latest_rgs_snapshot_timestamp: rgs,
            rgs_sync_status,
            latest_pathfinding_scores_sync_timestamp: None,
            latest_node_announcement_broadcast_timestamp: None,
            node_features: NodeFeatures::empty(),
        }
    }

    #[test]
    fn a_snapshot_reads_running_lsp_connection_graph_and_sync_times() {
        let lsp = key(1);
        let status = node_status(
            true,
            Some(100),
            Some(200),
            Some(300),
            RgsSyncStatus::Synced { timestamp: 300 },
        );
        let graph = GraphSize {
            nodes: 42,
            channels: 120,
        };
        assert_eq!(
            snapshot(&status, &[peer(lsp, true)], lsp, graph),
            WalletStatus {
                running: true,
                lsp_connected: true,
                graph,
                synced: SyncTimes {
                    lightning: Some(Duration::from_secs(100)),
                    onchain: Some(Duration::from_secs(200)),
                    rgs_snapshot: Some(Duration::from_secs(300)),
                },
                rgs_sync: RgsSyncStatus::Synced { timestamp: 300 },
            }
        );
    }

    #[test]
    fn only_a_connected_lsp_peer_counts_as_lsp_connected() {
        let lsp = key(1);
        let other = key(2);
        let status = node_status(true, None, None, None, RgsSyncStatus::NotSynced);
        let graph = GraphSize {
            nodes: 0,
            channels: 0,
        };
        assert!(!snapshot(&status, &[], lsp, graph).lsp_connected);
        assert!(!snapshot(&status, &[peer(lsp, false)], lsp, graph).lsp_connected);
        assert!(!snapshot(&status, &[peer(other, true)], lsp, graph).lsp_connected);
        assert!(snapshot(&status, &[peer(other, true), peer(lsp, true)], lsp, graph).lsp_connected);
    }

    #[test]
    fn stopped_and_unsynced_fields_read_as_false_and_none() {
        let lsp = key(1);
        let status = node_status(false, None, None, None, RgsSyncStatus::NotSynced);
        let graph = GraphSize {
            nodes: 0,
            channels: 0,
        };
        assert_eq!(
            snapshot(&status, &[], lsp, graph),
            WalletStatus {
                running: false,
                lsp_connected: false,
                graph,
                synced: SyncTimes {
                    lightning: None,
                    onchain: None,
                    rgs_snapshot: None,
                },
                rgs_sync: RgsSyncStatus::NotSynced,
            }
        );
    }

    #[test]
    fn rgs_sync_status_passes_through_rejected_and_failed_states() {
        let lsp = key(1);
        let graph = GraphSize {
            nodes: 10,
            channels: 20,
        };
        let bound_err = tender_ldk_engine::GraphSyncBoundError::TooManyChannels {
            count: 30_000,
            max: 28_671,
        };
        let rejected = node_status(
            true,
            None,
            None,
            Some(300),
            RgsSyncStatus::Rejected(bound_err),
        );
        assert_eq!(
            snapshot(&rejected, &[], lsp, graph).rgs_sync,
            RgsSyncStatus::Rejected(bound_err)
        );
        let failed = node_status(true, None, None, Some(300), RgsSyncStatus::Failed);
        assert_eq!(
            snapshot(&failed, &[], lsp, graph).rgs_sync,
            RgsSyncStatus::Failed
        );
    }

    #[test]
    fn each_status_error_reports_its_kind() {
        assert_eq!(
            StatusError::Shutdown(crate::cancelled()).kind(),
            ErrorKind::Transient
        );
    }
}
