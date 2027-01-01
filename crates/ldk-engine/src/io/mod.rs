// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

//! Objects and traits for data persistence.

use std::collections::HashSet;
use std::fmt;
use std::future::Future;

use lightning::io;
use lightning::util::persist::{KVStore, PaginatedKVStoreSync, PaginatedKVStoreSyncWrapper};

use crate::io::utils::check_namespace_key_validity;

/// Maximum operations per [`BatchKVStore::write_batch`] call.
///
/// Leaves one slot for `vss_freshness_manifest` under `vss-server`'s 1000-item
/// `PutObjectRequest` limit (`vss-server@6b123c1:impls/src/postgres_store.rs:292`).
pub const MAX_BATCH_OPS: usize = 999;

/// One mutation inside an atomic [`BatchKVStore::write_batch`] call.
#[derive(Clone, PartialEq, Eq)]
pub enum BatchOp {
    /// Writes `buf` under `(primary_namespace, secondary_namespace, key)`.
    Put {
        /// Primary namespace.
        primary_namespace: String,
        /// Secondary namespace.
        secondary_namespace: String,
        /// Key within the namespace.
        key: String,
        /// Serialized bytes to persist.
        buf: Vec<u8>,
    },
    /// Durably removes `(primary_namespace, secondary_namespace, key)`.
    Remove {
        /// Primary namespace.
        primary_namespace: String,
        /// Secondary namespace.
        secondary_namespace: String,
        /// Key within the namespace.
        key: String,
    },
}

impl BatchOp {
    /// Returns `(primary_namespace, secondary_namespace, key)`.
    pub fn key_parts(&self) -> (&str, &str, &str) {
        match self {
            Self::Put {
                primary_namespace,
                secondary_namespace,
                key,
                ..
            }
            | Self::Remove {
                primary_namespace,
                secondary_namespace,
                key,
            } => (primary_namespace, secondary_namespace, key),
        }
    }
}

impl fmt::Debug for BatchOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Put {
                primary_namespace,
                secondary_namespace,
                key,
                buf,
            } => f
                .debug_struct("Put")
                .field("primary_namespace", primary_namespace)
                .field("secondary_namespace", secondary_namespace)
                .field("key", key)
                .field("buf_len", &buf.len())
                .finish(),
            Self::Remove {
                primary_namespace,
                secondary_namespace,
                key,
            } => f
                .debug_struct("Remove")
                .field("primary_namespace", primary_namespace)
                .field("secondary_namespace", secondary_namespace)
                .field("key", key)
                .finish(),
        }
    }
}

/// Validates batch length, uniqueness of `(primary, secondary, key)` triples, and namespace/key
/// syntax before a backend begins executing a batch.
pub(crate) fn validate_batch_ops(ops: &[BatchOp]) -> io::Result<()> {
    if ops.is_empty() {
        return Ok(());
    }
    if ops.len() > MAX_BATCH_OPS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "Batch size {} exceeds maximum of {}",
                ops.len(),
                MAX_BATCH_OPS
            ),
        ));
    }
    let mut seen = HashSet::with_capacity(ops.len());
    for op in ops {
        let (primary, secondary, key) = op.key_parts();
        check_namespace_key_validity(primary, secondary, Some(key), "write_batch")?;
        if !seen.insert((primary, secondary, key)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "Duplicate key in write_batch: {}/{}/{}",
                    primary, secondary, key
                ),
            ));
        }
    }
    Ok(())
}

/// Formats a bounded op-count and key summary for batch error messages and logs.
#[cfg(feature = "storage-vss")]
pub(crate) fn format_batch_summary<'a, I>(keys: I) -> String
where
    I: IntoIterator<Item = (&'a str, &'a str, &'a str)>,
    I::IntoIter: ExactSizeIterator,
{
    const MAX_LISTED: usize = 8;
    let iter = keys.into_iter();
    let count = iter.len();
    let listed: Vec<String> = iter
        .take(MAX_LISTED)
        .map(|(p, s, k)| format!("{}/{}/{}", p, s, k))
        .collect();
    if count > MAX_LISTED {
        format!(
            "{} ops [{}, +{} more]",
            count,
            listed.join(", "),
            count - MAX_LISTED
        )
    } else {
        format!("{} ops [{}]", count, listed.join(", "))
    }
}

/// Extension of [`KVStore`] that applies a batch of writes and durable removals atomically.
pub trait BatchKVStore: KVStore {
    /// Atomically applies all `ops` in a single durable transaction.
    ///
    /// Rules enforced across all implementations:
    /// - Empty `ops` returns `Ok(())` without mutating storage.
    /// - `ops.len() > MAX_BATCH_OPS` or duplicate `(primary, secondary, key)` triples return
    ///   `Err(io::ErrorKind::InvalidInput)`.
    /// - Namespace/key validity is checked via the same rules as single-key [`KVStore`] methods.
    /// - Per-key call order is preserved across concurrent single-key and batch operations.
    /// - `Put` items are applied in caller `ops` order so insertion-order pagination matches.
    /// - Removing an absent key is a no-op and never errors or rolls back sibling puts.
    fn write_batch(
        &self,
        ops: Vec<BatchOp>,
    ) -> impl Future<Output = io::Result<()>> + 'static + Send;
}

/// Synchronous companion to [`BatchKVStore`], bridged by [`PaginatedKVStoreSyncWrapper`].
pub trait BatchKVStoreSync: PaginatedKVStoreSync {
    /// Atomically applies all `ops` in a single durable transaction.
    fn write_batch(&self, ops: Vec<BatchOp>) -> io::Result<()>;
}

impl<K: core::ops::Deref> BatchKVStore for PaginatedKVStoreSyncWrapper<K>
where
    K::Target: PaginatedKVStoreSync + BatchKVStoreSync,
{
    fn write_batch(
        &self,
        ops: Vec<BatchOp>,
    ) -> impl Future<Output = io::Result<()>> + 'static + Send {
        let res = self.0.write_batch(ops);
        async move { res }
    }
}

#[cfg(feature = "storage-vss")]
pub mod freshness;
#[cfg(feature = "storage-sqlite")]
pub mod sqlite_store;
#[cfg(test)]
pub(crate) mod test_utils;
pub(crate) mod utils;
#[cfg(all(test, feature = "storage-vss"))]
mod vss_freshness_tests;
#[cfg(feature = "storage-vss")]
mod vss_lease;
#[cfg(all(test, feature = "storage-vss"))]
mod vss_lease_tests;
#[cfg(feature = "storage-vss")]
mod vss_manifest;
#[cfg(feature = "storage-vss")]
pub mod vss_store;
#[cfg(feature = "storage-vss")]
mod vss_versions;

/// The peer information will be persisted under this key.
pub(crate) const PEER_INFO_PERSISTENCE_PRIMARY_NAMESPACE: &str = "";
pub(crate) const PEER_INFO_PERSISTENCE_SECONDARY_NAMESPACE: &str = "";
pub(crate) const PEER_INFO_PERSISTENCE_KEY: &str = "peers";

/// The payment information will be persisted under this prefix.
pub(crate) const PAYMENT_INFO_PERSISTENCE_PRIMARY_NAMESPACE: &str = "payments";
pub(crate) const PAYMENT_INFO_PERSISTENCE_SECONDARY_NAMESPACE: &str = "";

/// Inbound BOLT11 payment-hash index entries and backfill metadata.
pub(crate) const INBOUND_PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE: &str = "inbound_payments_by_hash";
pub(crate) const INBOUND_PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE: &str = "";
pub(crate) const INBOUND_PAYMENT_HASH_INDEX_META_SECONDARY_NAMESPACE: &str = "meta";
pub(crate) const INBOUND_PAYMENT_HASH_INDEX_VERSION_KEY: &str = "version";

/// Tracked on-chain payments are persisted under this prefix.
pub(crate) const ONCHAIN_PAYMENT_TRACKER_PERSISTENCE_PRIMARY_NAMESPACE: &str = "pending_payments";
pub(crate) const ONCHAIN_PAYMENT_TRACKER_PERSISTENCE_SECONDARY_NAMESPACE: &str = "";

/// Prepared direct on-chain transactions are persisted under this prefix.
pub(crate) const PREPARED_ONCHAIN_TX_PERSISTENCE_PRIMARY_NAMESPACE: &str = "prepared_onchain_txs";
pub(crate) const PREPARED_ONCHAIN_TX_PERSISTENCE_SECONDARY_NAMESPACE: &str = "";

/// The channel transaction provenance facts will be persisted under this prefix.
pub(crate) const CHANNEL_TX_FACTS_PERSISTENCE_PRIMARY_NAMESPACE: &str = "channel_tx_facts";
pub(crate) const CHANNEL_TX_FACTS_PERSISTENCE_SECONDARY_NAMESPACE: &str = "";

/// The splice-outs [`crate::splice_watch::SpliceWatch`] follows on chain: those whose spend is not
/// yet final under one key, and each settled one under its own key in a namespace of their own.
pub(crate) const SPLICE_WATCH_PERSISTENCE_PRIMARY_NAMESPACE: &str = "splice_watch";
pub(crate) const SPLICE_WATCH_LIVE_SECONDARY_NAMESPACE: &str = "";
pub(crate) const SPLICE_WATCH_LIVE_KEY: &str = "live";
pub(crate) const SPLICE_WATCH_SETTLED_SECONDARY_NAMESPACE: &str = "settled";

/// Cached LSPS2 payment leases are persisted under this prefix.
pub(crate) const LSPS2_LEASE_PERSISTENCE_PRIMARY_NAMESPACE: &str = "lsps2_leases";
pub(crate) const LSPS2_LEASE_PERSISTENCE_SECONDARY_NAMESPACE: &str = "";

/// LSPS2 lease cache targets are persisted under this key.
pub(crate) const LSPS2_CACHE_TARGET_PERSISTENCE_PRIMARY_NAMESPACE: &str = "lsps2_cache_targets";
pub(crate) const LSPS2_CACHE_TARGET_PERSISTENCE_SECONDARY_NAMESPACE: &str = "";
pub(crate) const LSPS2_CACHE_TARGET_PERSISTENCE_KEY: &str = "targets";

/// The node metrics will be persisted under this key.
pub(crate) const NODE_METRICS_PRIMARY_NAMESPACE: &str = "";
pub(crate) const NODE_METRICS_SECONDARY_NAMESPACE: &str = "";
pub(crate) const NODE_METRICS_KEY: &str = "node_metrics";

/// The BDK wallet's [`ChangeSet::descriptor`] will be persisted under this key.
///
/// [`ChangeSet::descriptor`]: bdk_wallet::ChangeSet::descriptor
pub(crate) const BDK_WALLET_DESCRIPTOR_PRIMARY_NAMESPACE: &str = "bdk_wallet";
pub(crate) const BDK_WALLET_DESCRIPTOR_SECONDARY_NAMESPACE: &str = "";
pub(crate) const BDK_WALLET_DESCRIPTOR_KEY: &str = "descriptor";

/// The BDK wallet's [`ChangeSet::change_descriptor`] will be persisted under this key.
///
/// [`ChangeSet::change_descriptor`]: bdk_wallet::ChangeSet::change_descriptor
pub(crate) const BDK_WALLET_CHANGE_DESCRIPTOR_PRIMARY_NAMESPACE: &str = "bdk_wallet";
pub(crate) const BDK_WALLET_CHANGE_DESCRIPTOR_SECONDARY_NAMESPACE: &str = "";
pub(crate) const BDK_WALLET_CHANGE_DESCRIPTOR_KEY: &str = "change_descriptor";

/// The BDK wallet's [`ChangeSet::network`] will be persisted under this key.
///
/// [`ChangeSet::network`]: bdk_wallet::ChangeSet::network
pub(crate) const BDK_WALLET_NETWORK_PRIMARY_NAMESPACE: &str = "bdk_wallet";
pub(crate) const BDK_WALLET_NETWORK_SECONDARY_NAMESPACE: &str = "";
pub(crate) const BDK_WALLET_NETWORK_KEY: &str = "network";

/// The BDK wallet's [`ChangeSet::local_chain`] will be persisted under this key.
///
/// [`ChangeSet::local_chain`]: bdk_wallet::ChangeSet::local_chain
pub(crate) const BDK_WALLET_LOCAL_CHAIN_PRIMARY_NAMESPACE: &str = "bdk_wallet";
pub(crate) const BDK_WALLET_LOCAL_CHAIN_SECONDARY_NAMESPACE: &str = "";
pub(crate) const BDK_WALLET_LOCAL_CHAIN_KEY: &str = "local_chain";

/// The BDK wallet's [`ChangeSet::tx_graph`] will be persisted under this key.
///
/// [`ChangeSet::tx_graph`]: bdk_wallet::ChangeSet::tx_graph
pub(crate) const BDK_WALLET_TX_GRAPH_PRIMARY_NAMESPACE: &str = "bdk_wallet";
pub(crate) const BDK_WALLET_TX_GRAPH_SECONDARY_NAMESPACE: &str = "";
pub(crate) const BDK_WALLET_TX_GRAPH_KEY: &str = "tx_graph";

/// The BDK wallet's [`ChangeSet::locked_outpoints`] will be persisted under this key.
///
/// [`ChangeSet::locked_outpoints`]: bdk_wallet::ChangeSet::locked_outpoints
pub(crate) const BDK_WALLET_LOCKED_OUTPOINTS_PRIMARY_NAMESPACE: &str = "bdk_wallet";
pub(crate) const BDK_WALLET_LOCKED_OUTPOINTS_SECONDARY_NAMESPACE: &str = "";
pub(crate) const BDK_WALLET_LOCKED_OUTPOINTS_KEY: &str = "locked_outpoints";

/// The BDK wallet's [`ChangeSet::indexer`] will be persisted under this key.
///
/// [`ChangeSet::indexer`]: bdk_wallet::ChangeSet::indexer
pub(crate) const BDK_WALLET_INDEXER_PRIMARY_NAMESPACE: &str = "bdk_wallet";
pub(crate) const BDK_WALLET_INDEXER_SECONDARY_NAMESPACE: &str = "";
pub(crate) const BDK_WALLET_INDEXER_KEY: &str = "indexer";

/// The derivation indices of the wallet's address pool will be persisted under this key.
pub(crate) const BDK_WALLET_ADDRESS_POOL_PRIMARY_NAMESPACE: &str = "bdk_wallet";
pub(crate) const BDK_WALLET_ADDRESS_POOL_SECONDARY_NAMESPACE: &str = "";
pub(crate) const BDK_WALLET_ADDRESS_POOL_KEY: &str = "address_pool";

/// Who holds each of the on-chain wallet's output locks, one record rewritten whole.
pub(crate) const INPUT_OWNERS_PERSISTENCE_PRIMARY_NAMESPACE: &str = "input_owners";
pub(crate) const INPUT_OWNERS_PERSISTENCE_SECONDARY_NAMESPACE: &str = "";
pub(crate) const INPUT_OWNERS_PERSISTENCE_KEY: &str = "input_owners";
/// Present once the record above was written, whatever its value.
pub(crate) const INPUT_OWNERS_WRITTEN_PERSISTENCE_KEY: &str = "input_owners_written";
