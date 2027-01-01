//! Spec 04, Key layout and schema versioning: the wallet's `tender` primary namespace in LDK
//! Node's `PaginatedKVStore`, schema checks, and wipe guard.

use std::fmt::{self, Write as _};
use std::future::Future;
use std::pin::Pin;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

use tender_core::amount::Sat;
use tender_core::fee_rate::{FeeRate, SatPerKvbTooLow, SatPerVbZero};
use tender_core::network::{Network, NotNetwork};
use tender_core::onchain_send::NotExactAmount;
use tender_core::receive::Route;
use tender_ldk_engine::UserSpliceId;
use tender_ldk_engine::bitcoin::Txid;
use tender_ldk_engine::bitcoin::address::ParseError;
use tender_ldk_engine::bitcoin::hashes::Hash as _;
use tender_ldk_engine::io::{BatchKVStore, BatchOp};
use tender_ldk_engine::lightning::io;
use tender_ldk_engine::lightning::util::persist::{
    KVStore, PageToken, PaginatedKVStore, PaginatedListResponse,
};
use tender_ldk_engine::lightning_invoice::{Bolt11Invoice, ParseOrSemanticError};
use tender_ldk_engine::lightning_types::payment::PaymentHash;

use crate::onchain_sends::{NotOnchainSendFailure, OnchainSendTag, Sends};
use crate::pay::{NotReason, Reason};
use crate::splice_in::AmbiguousSpliceIns;
use crate::wait::{FailedBack, NotFailedBack};

/// Primary namespace for every wallet record in LDK Node's `PaginatedKVStore`.
pub(crate) const PRIMARY: &str = "tender";
/// Secondary namespace for store metadata (`schema_version`, `migration`).
pub(crate) const META_SECONDARY: &str = "";
pub(crate) const ACTIVITY_SECONDARY: &str = "activity";
pub(crate) const ACTIVITY_META_SECONDARY: &str = "activity_meta";
pub(crate) const ACTIVITY_CHECKPOINT_KEY: &str = "checkpoint";
pub(crate) const INVOICES_SECONDARY: &str = "invoices";
pub(crate) const ONCHAIN_PAYMENTS_SECONDARY: &str = "onchain_payments";
pub(crate) const OPEN_INVOICES_SECONDARY: &str = "open_invoices";
pub(crate) const SENDS_SECONDARY: &str = "sends";
pub(crate) const SPLICE_INS_SECONDARY: &str = "splice_ins";
pub(crate) const SCHEMA_VERSION_KEY: &str = "schema_version";
pub(crate) const MIGRATION_KEY: &str = "migration";

pub(crate) const RECORD_VERSION: u8 = 1;
pub(crate) const SCHEMA_VERSION: u32 = 6;
/// The version of an `open_invoices` record whose invoice the wallet bought capacity for.
pub(crate) const BOUGHT_OPEN_INVOICE_VERSION: u8 = 2;
/// The version of a `splice_ins` record that this wallet writes; 1 is still read.
pub(crate) const SPLICE_IN_RECORD_VERSION: u8 = 2;

/// Known secondary namespaces under `tender` checked for unexpected orphan keys when
/// `schema_version` is absent.
const KNOWN_SECONDARIES: [&str; 7] = [
    ACTIVITY_SECONDARY,
    ACTIVITY_META_SECONDARY,
    INVOICES_SECONDARY,
    ONCHAIN_PAYMENTS_SECONDARY,
    OPEN_INVOICES_SECONDARY,
    SENDS_SECONDARY,
    SPLICE_INS_SECONDARY,
];

/// LDK Node, `rust-lightning`, and `lightning-liquidity` `(primary, secondary)` namespaces
/// checked by the `tender`-wipe guard (spec 04, External evidence).
const LDK_NAMESPACES: [(&str, &str); 27] = [
    ("", ""),
    ("archived_monitors", ""),
    ("bdk_wallet", ""),
    ("channel_tx_facts", ""),
    ("forwarded_payments", "channel_pair_stats"),
    ("forwarded_payments", "channel_stats"),
    ("forwarded_payments", "details"),
    ("forwarded_payments", "replay_markers"),
    ("inbound_payments_by_hash", ""),
    ("inbound_payments_by_hash", "meta"),
    ("input_owners", ""),
    ("lightning_liquidity_state", ""),
    ("lightning_liquidity_state", "lsps1_service"),
    ("lightning_liquidity_state", "lsps2_service"),
    ("lightning_liquidity_state", "lsps5_service"),
    ("lsps2_cache_targets", ""),
    ("lsps2_leases", ""),
    ("monitors", ""),
    ("outbound_reservations", ""),
    ("outbound_tombstones", ""),
    ("payments", ""),
    ("pending_payments", ""),
    ("prepared_onchain_txs", ""),
    ("splice_watch", ""),
    ("splice_watch", "settled"),
    ("static_invoices", ""),
    ("static_remote_sweeps", ""),
];

/// Written by VSS init before `tender / "" / schema_version`; ignored in `("", "")` while
/// `store.mode` is `initializing` (spec 04, Key layout and schema versioning).
const VSS_SCHEMA_VERSION_KEY: &str = "vss_schema_version";

/// Moves one owned `PaginatedKVStore` into a shared `Arc` for LDK Node and `tender`.
pub(crate) struct SharedStore<S>(Arc<S>);

impl<S: PaginatedKVStore + BatchKVStore + Send + Sync + 'static> SharedStore<S> {
    pub(crate) fn pair(store: S) -> (Self, KvStore) {
        let shared = Arc::new(store);
        (
            Self(Arc::clone(&shared)),
            KvStore {
                store: shared,
                onchain_sends: Sends::default(),
                splice_in_ambiguous: AmbiguousSpliceIns::default(),
                splice_in_lock: Arc::new(tokio::sync::Mutex::new(())),
            },
        )
    }
}

impl<S: KVStore> KVStore for SharedStore<S> {
    fn read(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
        key: &str,
    ) -> impl Future<Output = Result<Vec<u8>, io::Error>> + 'static + Send {
        self.0.read(primary_namespace, secondary_namespace, key)
    }

    fn write(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
        key: &str,
        buf: Vec<u8>,
    ) -> impl Future<Output = Result<(), io::Error>> + 'static + Send {
        self.0
            .write(primary_namespace, secondary_namespace, key, buf)
    }

    fn remove(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
        key: &str,
        lazy: bool,
    ) -> impl Future<Output = Result<(), io::Error>> + 'static + Send {
        self.0
            .remove(primary_namespace, secondary_namespace, key, lazy)
    }

    fn list(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
    ) -> impl Future<Output = Result<Vec<String>, io::Error>> + 'static + Send {
        self.0.list(primary_namespace, secondary_namespace)
    }
}

impl<S: PaginatedKVStore> PaginatedKVStore for SharedStore<S> {
    fn list_paginated(
        &self,
        primary_namespace: &str,
        secondary_namespace: &str,
        page_token: Option<PageToken>,
    ) -> impl Future<Output = Result<PaginatedListResponse, io::Error>> + 'static + Send {
        self.0
            .list_paginated(primary_namespace, secondary_namespace, page_token)
    }
}

impl<S: BatchKVStore> BatchKVStore for SharedStore<S> {
    fn write_batch(
        &self,
        ops: Vec<BatchOp>,
    ) -> impl Future<Output = io::Result<()>> + 'static + Send {
        self.0.write_batch(ops)
    }
}

type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send + 'static>>;

trait DynKv: Send + Sync {
    fn read_async(
        &self,
        primary: &str,
        secondary: &str,
        key: &str,
    ) -> BoxFuture<Result<Vec<u8>, io::Error>>;

    fn write_async(
        &self,
        primary: &str,
        secondary: &str,
        key: &str,
        buf: Vec<u8>,
    ) -> BoxFuture<Result<(), io::Error>>;

    fn remove_async(
        &self,
        primary: &str,
        secondary: &str,
        key: &str,
        lazy: bool,
    ) -> BoxFuture<Result<(), io::Error>>;

    fn list_async(
        &self,
        primary: &str,
        secondary: &str,
    ) -> BoxFuture<Result<Vec<String>, io::Error>>;

    fn list_page_async(
        &self,
        primary: &str,
        secondary: &str,
        page: Option<PageToken>,
    ) -> BoxFuture<Result<PaginatedListResponse, io::Error>>;

    fn write_batch_async(&self, ops: Vec<BatchOp>) -> BoxFuture<Result<(), io::Error>>;
}

impl<S: PaginatedKVStore + BatchKVStore + Send + Sync + 'static> DynKv for S {
    fn read_async(
        &self,
        primary: &str,
        secondary: &str,
        key: &str,
    ) -> BoxFuture<Result<Vec<u8>, io::Error>> {
        Box::pin(self.read(primary, secondary, key))
    }

    fn write_async(
        &self,
        primary: &str,
        secondary: &str,
        key: &str,
        buf: Vec<u8>,
    ) -> BoxFuture<Result<(), io::Error>> {
        Box::pin(self.write(primary, secondary, key, buf))
    }

    fn remove_async(
        &self,
        primary: &str,
        secondary: &str,
        key: &str,
        lazy: bool,
    ) -> BoxFuture<Result<(), io::Error>> {
        Box::pin(self.remove(primary, secondary, key, lazy))
    }

    fn list_async(
        &self,
        primary: &str,
        secondary: &str,
    ) -> BoxFuture<Result<Vec<String>, io::Error>> {
        Box::pin(self.list(primary, secondary))
    }

    fn list_page_async(
        &self,
        primary: &str,
        secondary: &str,
        page: Option<PageToken>,
    ) -> BoxFuture<Result<PaginatedListResponse, io::Error>> {
        Box::pin(self.list_paginated(primary, secondary, page))
    }

    fn write_batch_async(&self, ops: Vec<BatchOp>) -> BoxFuture<Result<(), io::Error>> {
        Box::pin(self.write_batch(ops))
    }
}

#[derive(Clone)]
pub(crate) struct KvStore {
    store: Arc<dyn DynKv>,
    pub(crate) onchain_sends: Sends,
    pub(crate) splice_in_ambiguous: AmbiguousSpliceIns,
    pub(crate) splice_in_lock: Arc<tokio::sync::Mutex<()>>,
}

impl KvStore {
    pub(crate) async fn read_optional(
        &self,
        primary: &str,
        secondary: &str,
        key: &str,
    ) -> Result<Option<Vec<u8>>, io::Error> {
        match self.store.read_async(primary, secondary, key).await {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
            Ok(bytes) => Ok(Some(bytes)),
        }
    }

    pub(crate) async fn write(
        &self,
        primary: &str,
        secondary: &str,
        key: &str,
        buf: Vec<u8>,
    ) -> Result<(), io::Error> {
        self.store.write_async(primary, secondary, key, buf).await
    }

    pub(crate) async fn write_batch(&self, ops: Vec<BatchOp>) -> Result<(), io::Error> {
        self.store.write_batch_async(ops).await
    }

    pub(crate) async fn write_batch_kv(&self, ops: Vec<BatchOp>) -> Result<(), KvError> {
        if ops.is_empty() {
            return Ok(());
        }
        let keys: Vec<KvBatchKey> = ops.iter().map(KvBatchKey::from_op).collect();
        self.write_batch(ops)
            .await
            .map_err(|source| kv_io(KvOperation::WriteBatch { ops: keys }, source))
    }

    pub(crate) async fn remove(
        &self,
        primary: &str,
        secondary: &str,
        key: &str,
    ) -> Result<(), io::Error> {
        // Non-lazy so the removal is durable before returning (spec 04, Contract #2).
        self.store
            .remove_async(primary, secondary, key, false)
            .await
    }

    pub(crate) async fn list(
        &self,
        primary: &str,
        secondary: &str,
    ) -> Result<Vec<String>, io::Error> {
        self.store.list_async(primary, secondary).await
    }

    /// One page of keys, newest first; `page` is the token the page before it returned.
    pub(crate) async fn list_page(
        &self,
        primary: &str,
        secondary: &str,
        page: Option<PageToken>,
    ) -> Result<PaginatedListResponse, io::Error> {
        self.store.list_page_async(primary, secondary, page).await
    }

    /// Records `reason` under `tender / sends / <payment_hash_hex>`.
    /// Refuses to overwrite an existing record that cannot be decoded (spec 04).
    pub(crate) async fn set_send_failure(
        &self,
        payment_hash: PaymentHash,
        reason: Reason,
    ) -> Result<(), KvError> {
        if self.send_failure(payment_hash).await? == Some(reason) {
            return Ok(());
        }
        let key = payment_hash_key(payment_hash);
        self.write(PRIMARY, SENDS_SECONDARY, &key, encode_send_failure(reason))
            .await
            .map_err(|source| {
                kv_io(
                    KvOperation::Write {
                        primary: PRIMARY.to_string(),
                        secondary: SENDS_SECONDARY.to_string(),
                        key,
                    },
                    source,
                )
            })
    }

    /// Reads and decodes `tender / sends / <payment_hash_hex>`.
    pub(crate) async fn send_failure(
        &self,
        payment_hash: PaymentHash,
    ) -> Result<Option<Reason>, KvError> {
        let key = payment_hash_key(payment_hash);
        let bytes = self
            .read_optional(PRIMARY, SENDS_SECONDARY, &key)
            .await
            .map_err(|source| read_error(SENDS_SECONDARY, &key, source))?;
        bytes
            .as_deref()
            .map(decode_send_failure)
            .transpose()
            .map_err(|source| KvError::CorruptRecord {
                secondary: SENDS_SECONDARY.to_string(),
                key,
                source,
            })
    }

    /// Durably removes `tender / sends / <payment_hash_hex>`.
    pub(crate) async fn forget_send_failure(
        &self,
        payment_hash: PaymentHash,
    ) -> Result<(), KvError> {
        let key = payment_hash_key(payment_hash);
        self.remove(PRIMARY, SENDS_SECONDARY, &key)
            .await
            .map_err(|source| {
                kv_io(
                    KvOperation::Remove {
                        primary: PRIMARY.to_string(),
                        secondary: SENDS_SECONDARY.to_string(),
                        key,
                    },
                    source,
                )
            })
    }

    /// Writes `tender / invoices / <payment_hash_hex>`.
    #[cfg(test)]
    pub(crate) async fn write_invoice(
        &self,
        payment_hash: PaymentHash,
        raw_bolt11: &str,
        failure: Option<FailedBack>,
    ) -> Result<(), KvError> {
        let key = payment_hash_key(payment_hash);
        self.write(
            PRIMARY,
            INVOICES_SECONDARY,
            &key,
            encode_invoice_record(raw_bolt11, failure),
        )
        .await
        .map_err(|source| {
            kv_io(
                KvOperation::Write {
                    primary: PRIMARY.to_string(),
                    secondary: INVOICES_SECONDARY.to_string(),
                    key,
                },
                source,
            )
        })
    }

    /// Reads and decodes `tender / invoices / <payment_hash_hex>`.
    pub(crate) async fn invoice(
        &self,
        payment_hash: PaymentHash,
    ) -> Result<Option<InvoiceRecord>, KvError> {
        let key = payment_hash_key(payment_hash);
        let bytes = self
            .read_optional(PRIMARY, INVOICES_SECONDARY, &key)
            .await
            .map_err(|source| read_error(INVOICES_SECONDARY, &key, source))?;
        bytes
            .as_deref()
            .map(|raw| decode_invoice_record(payment_hash, raw))
            .transpose()
            .map_err(|source| KvError::CorruptRecord {
                secondary: INVOICES_SECONDARY.to_string(),
                key,
                source,
            })
    }

    /// Writes `tender / open_invoices / <payment_hash_hex>` with expiry `deadline`.
    #[cfg(test)]
    pub(crate) async fn write_open_invoice(
        &self,
        payment_hash: PaymentHash,
        deadline: Duration,
        capacity: Capacity,
    ) -> Result<(), KvError> {
        let key = payment_hash_key(payment_hash);
        self.write(
            PRIMARY,
            OPEN_INVOICES_SECONDARY,
            &key,
            encode_open_invoice(deadline, capacity),
        )
        .await
        .map_err(|source| {
            kv_io(
                KvOperation::Write {
                    primary: PRIMARY.to_string(),
                    secondary: OPEN_INVOICES_SECONDARY.to_string(),
                    key,
                },
                source,
            )
        })
    }

    /// Reads and decodes `tender / open_invoices / <payment_hash_hex>`.
    pub(crate) async fn read_open_invoice(
        &self,
        payment_hash: PaymentHash,
    ) -> Result<Option<OpenInvoice>, KvError> {
        let key = payment_hash_key(payment_hash);
        let bytes = self
            .read_optional(PRIMARY, OPEN_INVOICES_SECONDARY, &key)
            .await
            .map_err(|source| read_error(OPEN_INVOICES_SECONDARY, &key, source))?;
        bytes
            .as_deref()
            .map(decode_open_invoice)
            .transpose()
            .map_err(|source| KvError::CorruptRecord {
                secondary: OPEN_INVOICES_SECONDARY.to_string(),
                key,
                source,
            })
    }

    /// Durably removes `tender / open_invoices / <payment_hash_hex>`.
    #[cfg(test)]
    pub(crate) async fn remove_open_invoice(
        &self,
        payment_hash: PaymentHash,
    ) -> Result<(), KvError> {
        let key = payment_hash_key(payment_hash);
        self.remove(PRIMARY, OPEN_INVOICES_SECONDARY, &key)
            .await
            .map_err(|source| {
                kv_io(
                    KvOperation::Remove {
                        primary: PRIMARY.to_string(),
                        secondary: OPEN_INVOICES_SECONDARY.to_string(),
                        key,
                    },
                    source,
                )
            })
    }

    /// Lists every key under `tender / open_invoices`.
    pub(crate) async fn list_open_invoices(&self) -> Result<Vec<String>, KvError> {
        self.list(PRIMARY, OPEN_INVOICES_SECONDARY)
            .await
            .map_err(|source| {
                kv_io(
                    KvOperation::List {
                        primary: PRIMARY.to_string(),
                        secondary: OPEN_INVOICES_SECONDARY.to_string(),
                    },
                    source,
                )
            })
    }

    /// Reads and decodes `tender / splice_ins / <user_splice_id_hex>`.
    pub(crate) async fn read_splice_in(
        &self,
        id: UserSpliceId,
    ) -> Result<Option<SpliceInRecord>, KvError> {
        let key = user_splice_id_key(id);
        let bytes = self
            .read_optional(PRIMARY, SPLICE_INS_SECONDARY, &key)
            .await
            .map_err(|source| read_error(SPLICE_INS_SECONDARY, &key, source))?;
        bytes
            .as_deref()
            .map(|raw| decode_splice_in_record(id, raw))
            .transpose()
            .map_err(|source| KvError::CorruptRecord {
                secondary: SPLICE_INS_SECONDARY.to_string(),
                key,
                source,
            })
    }

    /// Writes `tender / splice_ins / <user_splice_id_hex>`; refuses to overwrite an undecodable
    /// record (spec 04).
    pub(crate) async fn write_splice_in(&self, record: &SpliceInRecord) -> Result<(), KvError> {
        let _ = self.read_splice_in(record.user_splice_id).await?;
        let key = user_splice_id_key(record.user_splice_id);
        self.write(
            PRIMARY,
            SPLICE_INS_SECONDARY,
            &key,
            encode_splice_in_record(record),
        )
        .await
        .map_err(|source| {
            kv_io(
                KvOperation::Write {
                    primary: PRIMARY.to_string(),
                    secondary: SPLICE_INS_SECONDARY.to_string(),
                    key,
                },
                source,
            )
        })
    }

    /// Durably removes `tender / splice_ins / <user_splice_id_hex>`; refuses to delete an
    /// undecodable record (spec 04).
    pub(crate) async fn remove_splice_in(&self, id: UserSpliceId) -> Result<(), KvError> {
        if self.read_splice_in(id).await?.is_none() {
            return Ok(());
        }
        let key = user_splice_id_key(id);
        self.remove(PRIMARY, SPLICE_INS_SECONDARY, &key)
            .await
            .map_err(|source| {
                kv_io(
                    KvOperation::Remove {
                        primary: PRIMARY.to_string(),
                        secondary: SPLICE_INS_SECONDARY.to_string(),
                        key,
                    },
                    source,
                )
            })
    }

    /// Lists and decodes every `tender / splice_ins` entry, counting undecodable keys or values
    /// without overwriting or deleting them (spec 04).
    pub(crate) async fn list_splice_ins(&self) -> Result<SpliceInRecords, KvError> {
        let keys = self
            .list(PRIMARY, SPLICE_INS_SECONDARY)
            .await
            .map_err(|source| {
                kv_io(
                    KvOperation::List {
                        primary: PRIMARY.to_string(),
                        secondary: SPLICE_INS_SECONDARY.to_string(),
                    },
                    source,
                )
            })?;
        let mut records = Vec::new();
        let mut undecodable = 0_usize;
        for key in keys {
            let Some(id) = parse_user_splice_id_key(&key) else {
                log::warn!("passing over undecodable key {PRIMARY}/{SPLICE_INS_SECONDARY}/{key}");
                undecodable += 1;
                continue;
            };
            let bytes = match self
                .read_optional(PRIMARY, SPLICE_INS_SECONDARY, &key)
                .await
                .map_err(|source| read_error(SPLICE_INS_SECONDARY, &key, source))
            {
                Err(KvError::CorruptRecord { source, .. }) => {
                    log::warn!(
                        "passing over unreadable record {PRIMARY}/{SPLICE_INS_SECONDARY}/{key}: \
                         {source}"
                    );
                    undecodable += 1;
                    continue;
                }
                Err(error) => return Err(error),
                Ok(None) => continue,
                Ok(Some(bytes)) => bytes,
            };
            match decode_splice_in_record(id, &bytes) {
                Err(source) => {
                    log::warn!(
                        "passing over undecodable record {PRIMARY}/{SPLICE_INS_SECONDARY}/{key}: \
                         {source}"
                    );
                    undecodable += 1;
                }
                Ok(record) => records.push(record),
            }
        }
        Ok(SpliceInRecords {
            records,
            undecodable,
        })
    }

    #[cfg(test)]
    pub(crate) fn in_memory() -> Self {
        tests::kv_with(Arc::new(tests::Memory::default()))
    }

    #[cfg(test)]
    pub(crate) fn from_store<S: PaginatedKVStore + BatchKVStore + Send + Sync + 'static>(
        store: S,
    ) -> Self {
        let (_, kv) = SharedStore::pair(store);
        kv
    }
}

/// Decoded `tender / invoices / <payment_hash_hex>` record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct InvoiceRecord {
    pub(crate) bolt11: Bolt11Invoice,
    pub(crate) raw: String,
    pub(crate) failure: Option<FailedBack>,
}

/// Contribution figures returned by `Node::splice_in_with_inputs`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct RecordedContribution {
    pub(crate) added: Sat,
    pub(crate) fee: Sat,
}

/// Lifecycle stage of an active `tender / splice_ins` record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum SpliceInRecordState {
    /// Written before `Node::splice_in_with_inputs`; no signed transaction yet.
    Negotiating,
    /// Negotiated and signed; awaiting confirmation and lock. The candidates are non-empty,
    /// oldest first and unique by txid: any one of them can confirm.
    Signed { candidates: Vec<SpliceInCandidate> },
}

/// One signed transaction of a splice-in: its first, or a fee bump of it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct SpliceInCandidate {
    pub(crate) txid: Txid,
    /// What LDK reported for this transaction, if it did.
    pub(crate) contribution: Option<RecordedContribution>,
}

/// Decoded `tender / splice_ins` entries plus the count of undecodable keys or values (spec 04).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct SpliceInRecords {
    pub(crate) records: Vec<SpliceInRecord>,
    pub(crate) undecodable: usize,
}

/// Decoded `tender / splice_ins / <user_splice_id_hex>` record (spec 03, spec 04).
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct SpliceInRecord {
    pub(crate) user_splice_id: UserSpliceId,
    pub(crate) rate: FeeRate,
    /// What `Node::splice_in_with_inputs` returned; a candidate's own contribution overrides it.
    pub(crate) contribution: Option<RecordedContribution>,
    pub(crate) state: SpliceInRecordState,
}

/// 32 lowercase hex characters for `id`, conforming to `KVSTORE_NAMESPACE_KEY_ALPHABET`.
pub(crate) fn user_splice_id_key(id: UserSpliceId) -> String {
    format!("{:032x}", id.0)
}

/// Parses 32 lowercase hex characters back into a [`UserSpliceId`].
pub(crate) fn parse_user_splice_id_key(key: &str) -> Option<UserSpliceId> {
    if key.len() != 32
        || !key
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        return None;
    }
    u128::from_str_radix(key, 16).ok().map(UserSpliceId)
}

pub(crate) fn encode_splice_in_record(record: &SpliceInRecord) -> Vec<u8> {
    let mut out = Vec::with_capacity(62);
    out.push(SPLICE_IN_RECORD_VERSION);
    out.extend_from_slice(&record.rate.sat_per_kwu().to_be_bytes());
    push_contribution(&mut out, record.contribution);
    match &record.state {
        SpliceInRecordState::Negotiating => out.push(0),
        SpliceInRecordState::Signed { candidates } => {
            out.push(1);
            let count = u16::try_from(candidates.len()).unwrap_or(u16::MAX);
            out.extend_from_slice(&count.to_be_bytes());
            // Past the count's range the newest are kept.
            let skipped = candidates.len().saturating_sub(usize::from(count));
            for candidate in candidates.iter().skip(skipped) {
                out.extend_from_slice(&candidate.txid.to_byte_array());
                push_contribution(&mut out, candidate.contribution);
            }
        }
    }
    out
}

fn push_contribution(out: &mut Vec<u8>, contribution: Option<RecordedContribution>) {
    match contribution {
        None => out.push(0),
        Some(contribution) => {
            out.push(1);
            out.extend_from_slice(&contribution.added.0.to_be_bytes());
            out.extend_from_slice(&contribution.fee.0.to_be_bytes());
        }
    }
}

/// The next `N` bytes of `rest`, which is advanced past them; `len` is the whole record's.
fn take<const N: usize>(rest: &mut &[u8], len: usize) -> Result<[u8; N], RecordDecodeError> {
    let (&chunk, tail) = rest
        .split_first_chunk::<N>()
        .ok_or(RecordDecodeError::Truncated {
            len,
            min_len: len.saturating_add(N.saturating_sub(rest.len())),
        })?;
    *rest = tail;
    Ok(chunk)
}

fn take_contribution(
    rest: &mut &[u8],
    len: usize,
) -> Result<Option<RecordedContribution>, RecordDecodeError> {
    match take::<1>(rest, len)? {
        [0] => Ok(None),
        [1] => Ok(Some(RecordedContribution {
            added: Sat(u64::from_be_bytes(take(rest, len)?)),
            fee: Sat(u64::from_be_bytes(take(rest, len)?)),
        })),
        [tag] => Err(RecordDecodeError::InvalidContributionTag { tag }),
    }
}

fn take_candidates(
    rest: &mut &[u8],
    len: usize,
) -> Result<Vec<SpliceInCandidate>, RecordDecodeError> {
    let count = u16::from_be_bytes(take(rest, len)?);
    if count == 0 {
        return Err(RecordDecodeError::NoSpliceCandidate);
    }
    (0..count).try_fold(Vec::new(), |mut candidates: Vec<SpliceInCandidate>, _| {
        let txid = Txid::from_byte_array(take(rest, len)?);
        if candidates.iter().any(|candidate| candidate.txid == txid) {
            return Err(RecordDecodeError::DuplicateSpliceCandidate { txid });
        }
        let contribution = take_contribution(rest, len)?;
        candidates.push(SpliceInCandidate { txid, contribution });
        Ok(candidates)
    })
}

pub(crate) fn decode_splice_in_record(
    user_splice_id: UserSpliceId,
    bytes: &[u8],
) -> Result<SpliceInRecord, RecordDecodeError> {
    let (&format_version, mut rest) = bytes.split_first().ok_or(RecordDecodeError::Empty)?;
    if format_version == 0 || format_version > SPLICE_IN_RECORD_VERSION {
        return Err(RecordDecodeError::UnsupportedVersion {
            found: format_version,
            known: SPLICE_IN_RECORD_VERSION,
        });
    }
    let len = bytes.len();
    let sat_per_kwu = u64::from_be_bytes(take(&mut rest, len)?);
    if sat_per_kwu < FeeRate::LDK_FLOOR_SAT_PER_KWU {
        return Err(RecordDecodeError::FeeRateBelowLdkFloor { sat_per_kwu });
    }
    let rate = FeeRate::from_ldk_sat_per_kwu(sat_per_kwu);
    let contribution = take_contribution(&mut rest, len)?;
    let state = match take::<1>(&mut rest, len)? {
        [0] => SpliceInRecordState::Negotiating,
        [1] => SpliceInRecordState::Signed {
            candidates: if format_version == 1 {
                vec![SpliceInCandidate {
                    txid: Txid::from_byte_array(take(&mut rest, len)?),
                    contribution: None,
                }]
            } else {
                take_candidates(&mut rest, len)?
            },
        },
        [tag] => return Err(RecordDecodeError::InvalidSpliceStateTag { tag }),
    };
    if !rest.is_empty() {
        return Err(RecordDecodeError::TrailingBytes { count: rest.len() });
    }
    Ok(SpliceInRecord {
        user_splice_id,
        rate,
        contribution,
        state,
    })
}

/// 64 lowercase hex characters for `payment_hash`, conforming to `KVSTORE_NAMESPACE_KEY_ALPHABET`.
pub(crate) fn payment_hash_key(payment_hash: PaymentHash) -> String {
    payment_hash
        .0
        .iter()
        .fold(String::with_capacity(64), |mut hex, byte| {
            let _ = write!(hex, "{byte:02x}");
            hex
        })
}

/// Parses 64 lowercase hex characters back into a [`PaymentHash`].
pub(crate) fn parse_payment_hash_key(key: &str) -> Option<PaymentHash> {
    fn nibble(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            _ => None,
        }
    }

    let raw = key.as_bytes();
    if raw.len() != 64 {
        return None;
    }
    let (pairs, remainder) = raw.as_chunks::<2>();
    if !remainder.is_empty() {
        return None;
    }
    let mut out = [0_u8; 32];
    for (slot, &[hi, lo]) in out.iter_mut().zip(pairs) {
        *slot = (nibble(hi)? << 4) | nibble(lo)?;
    }
    Some(PaymentHash(out))
}

pub(crate) fn put_op(secondary: &str, key: impl Into<String>, buf: Vec<u8>) -> BatchOp {
    BatchOp::Put {
        primary_namespace: PRIMARY.to_string(),
        secondary_namespace: secondary.to_string(),
        key: key.into(),
        buf,
    }
}

pub(crate) fn remove_op(secondary: &str, key: impl Into<String>) -> BatchOp {
    BatchOp::Remove {
        primary_namespace: PRIMARY.to_string(),
        secondary_namespace: secondary.to_string(),
        key: key.into(),
    }
}

pub(crate) fn write_invoice_op(
    payment_hash: PaymentHash,
    raw_bolt11: &str,
    failure: Option<FailedBack>,
) -> BatchOp {
    put_op(
        INVOICES_SECONDARY,
        payment_hash_key(payment_hash),
        encode_invoice_record(raw_bolt11, failure),
    )
}

pub(crate) fn write_open_invoice_op(
    payment_hash: PaymentHash,
    deadline: Duration,
    capacity: Capacity,
) -> BatchOp {
    put_op(
        OPEN_INVOICES_SECONDARY,
        payment_hash_key(payment_hash),
        encode_open_invoice(deadline, capacity),
    )
}

pub(crate) fn remove_open_invoice_op(payment_hash: PaymentHash) -> BatchOp {
    remove_op(OPEN_INVOICES_SECONDARY, payment_hash_key(payment_hash))
}

pub(crate) fn write_splice_in_op(record: &SpliceInRecord) -> BatchOp {
    put_op(
        SPLICE_INS_SECONDARY,
        user_splice_id_key(record.user_splice_id),
        encode_splice_in_record(record),
    )
}

pub(crate) fn remove_splice_in_op(id: UserSpliceId) -> BatchOp {
    remove_op(SPLICE_INS_SECONDARY, user_splice_id_key(id))
}

pub(crate) fn encode_invoice_record(raw_bolt11: &str, failure: Option<FailedBack>) -> Vec<u8> {
    let bolt11_bytes = raw_bolt11.as_bytes();
    let failure_text = failure.map(|reason| reason.to_string());
    let failure_bytes = failure_text.as_deref().map_or(&[][..], str::as_bytes);
    let mut out = Vec::with_capacity(1 + 8 + bolt11_bytes.len() + 1 + failure_bytes.len());
    out.push(RECORD_VERSION);
    out.extend_from_slice(&(bolt11_bytes.len() as u64).to_be_bytes());
    out.extend_from_slice(bolt11_bytes);
    if failure_text.is_some() {
        out.push(1);
        out.extend_from_slice(failure_bytes);
    } else {
        out.push(0);
    }
    out
}

pub(crate) fn decode_invoice_record(
    expected_hash: PaymentHash,
    bytes: &[u8],
) -> Result<InvoiceRecord, RecordDecodeError> {
    let (&format_version, rest) = bytes.split_first().ok_or(RecordDecodeError::Empty)?;
    if format_version == 0 || format_version > RECORD_VERSION {
        return Err(RecordDecodeError::UnsupportedVersion {
            found: format_version,
            known: RECORD_VERSION,
        });
    }
    let (&len_bytes, rest) = rest
        .split_first_chunk::<8>()
        .ok_or(RecordDecodeError::Truncated {
            len: bytes.len(),
            min_len: 10,
        })?;
    let bolt11_len = usize::try_from(u64::from_be_bytes(len_bytes)).map_err(|_| {
        RecordDecodeError::Truncated {
            len: bytes.len(),
            min_len: usize::MAX,
        }
    })?;
    let (bolt11_bytes, rest) =
        rest.split_at_checked(bolt11_len)
            .ok_or(RecordDecodeError::Truncated {
                len: bytes.len(),
                min_len: bolt11_len.saturating_add(10),
            })?;
    let (&has_failure, failure_bytes) = rest.split_first().ok_or(RecordDecodeError::Truncated {
        len: bytes.len(),
        min_len: bolt11_len.saturating_add(10),
    })?;
    let raw = std::str::from_utf8(bolt11_bytes).map_err(|_| RecordDecodeError::NotUtf8)?;
    let bolt11 = Bolt11Invoice::from_str(raw)
        .map_err(|source| RecordDecodeError::CorruptInvoice(Box::new(source)))?;
    if bolt11.payment_hash() != expected_hash {
        return Err(RecordDecodeError::MismatchedInvoiceHash {
            expected: Box::new(expected_hash),
            recorded: Box::new(bolt11.payment_hash()),
        });
    }
    let failure = match has_failure {
        0 => {
            if !failure_bytes.is_empty() {
                return Err(RecordDecodeError::TrailingBytes {
                    count: failure_bytes.len(),
                });
            }
            None
        }
        1 => {
            let text =
                std::str::from_utf8(failure_bytes).map_err(|_| RecordDecodeError::NotUtf8)?;
            Some(
                text.parse::<FailedBack>()
                    .map_err(|source| RecordDecodeError::UnknownFailedBack(Box::new(source)))?,
            )
        }
        tag => return Err(RecordDecodeError::InvalidFailureTag { tag }),
    };
    Ok(InvoiceRecord {
        bolt11,
        raw: raw.to_string(),
        failure,
    })
}

/// The inbound capacity an invoice was made on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Capacity {
    /// Bought from the LSP for this invoice.
    Bought,
    /// The channel's own.
    Existing,
}

impl From<Route> for Capacity {
    fn from(route: Route) -> Self {
        match route {
            Route::Channel => Self::Existing,
            Route::Lsps2 => Self::Bought,
        }
    }
}

/// A decoded `open_invoices` record.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct OpenInvoice {
    pub(crate) deadline: Duration,
    pub(crate) capacity: Capacity,
}

pub(crate) fn encode_open_invoice(deadline: Duration, capacity: Capacity) -> Vec<u8> {
    let mut out = Vec::with_capacity(9);
    out.push(match capacity {
        Capacity::Bought => BOUGHT_OPEN_INVOICE_VERSION,
        Capacity::Existing => RECORD_VERSION,
    });
    out.extend_from_slice(&deadline.as_secs().to_be_bytes());
    out
}

pub(crate) fn decode_open_invoice(bytes: &[u8]) -> Result<OpenInvoice, RecordDecodeError> {
    let (&format_version, rest) = bytes.split_first().ok_or(RecordDecodeError::Empty)?;
    let capacity = match format_version {
        RECORD_VERSION => Capacity::Existing,
        BOUGHT_OPEN_INVOICE_VERSION => Capacity::Bought,
        found => {
            return Err(RecordDecodeError::UnsupportedVersion {
                found,
                known: BOUGHT_OPEN_INVOICE_VERSION,
            });
        }
    };
    let Ok(secs_bytes) = <[u8; 8]>::try_from(rest) else {
        return Err(RecordDecodeError::InvalidLength {
            expected: 9,
            found: bytes.len(),
        });
    };
    Ok(OpenInvoice {
        deadline: Duration::from_secs(u64::from_be_bytes(secs_bytes)),
        capacity,
    })
}

pub(crate) fn encode_send_failure(reason: Reason) -> Vec<u8> {
    let code = reason.code().as_bytes();
    let mut out = Vec::with_capacity(1 + code.len());
    out.push(RECORD_VERSION);
    out.extend_from_slice(code);
    out
}

pub(crate) fn decode_send_failure(bytes: &[u8]) -> Result<Reason, RecordDecodeError> {
    let (&format_version, rest) = bytes.split_first().ok_or(RecordDecodeError::Empty)?;
    if format_version == 0 || format_version > RECORD_VERSION {
        return Err(RecordDecodeError::UnsupportedVersion {
            found: format_version,
            known: RECORD_VERSION,
        });
    }
    let code = std::str::from_utf8(rest).map_err(|_| RecordDecodeError::NotUtf8)?;
    code.parse::<Reason>()
        .map_err(RecordDecodeError::UnknownSendReason)
}

/// A send record's named fee rate below the minimum of the unit its version holds it in.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
pub enum NamedRateTooLow {
    /// Version 4.
    #[error(transparent)]
    SatPerKvb(SatPerKvbTooLow),
    /// Versions 1 to 3.
    #[error(transparent)]
    SatPerVb(SatPerVbZero),
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum RecordDecodeError {
    #[error("record holds bump splice ids without a splice-out attempt")]
    BumpSplicesWithoutSpliceAttempt,
    #[error("record holds no valid BOLT11 invoice")]
    CorruptInvoice(#[source] Box<ParseOrSemanticError>),
    #[error("record holds direct bump metadata without a built direct attempt")]
    DirectBumpWithoutBuiltDirect,
    #[error("record holds a built direct attempt that is not signed")]
    DirectBuiltWithoutSigned,
    #[error("record names splice candidate {txid} twice")]
    DuplicateSpliceCandidate { txid: Txid },
    #[error("record is empty")]
    Empty,
    #[error("record fee rate {sat_per_kwu} sat/kWu is below LDK's 253 sat/kWu floor")]
    FeeRateBelowLdkFloor { sat_per_kwu: u64 },
    #[error("record fee rate {sat_per_kwu} sat/kWu is below the 25 sat/kWu floor of a send")]
    FeeRateBelowOnchainFloor { sat_per_kwu: u64 },
    #[error("record holds no valid Bitcoin address")]
    InvalidAddress(#[source] Box<ParseError>),
    #[error("record holds no valid amount on chain")]
    InvalidAmount(#[source] NotExactAmount),
    #[error("record contribution flag {tag} is invalid (expected 0 or 1)")]
    InvalidContributionTag { tag: u8 },
    #[error("record direct attempt version {version} is invalid for next_direct_version {next}")]
    InvalidDirectVersion { next: u32, version: u32 },
    #[error("record failure flag {tag} is invalid (expected 0 or 1)")]
    InvalidFailureTag { tag: u8 },
    #[error("record holds no valid fee rate")]
    InvalidFeeRate(#[source] NamedRateTooLow),
    #[error(
        "record latest_direct_bump {latest} is invalid for base {base}, next {next}, and {version_count} version(s)"
    )]
    InvalidLatestDirectBump {
        base: u32,
        latest: u32,
        next: u32,
        version_count: usize,
    },
    #[error("record is {found} bytes; expected {expected}")]
    InvalidLength { expected: usize, found: usize },
    #[error("record's {field} flag {tag} is unknown")]
    InvalidOnchainSendTag { field: OnchainSendTag, tag: u8 },
    #[error(
        "record pending_direct_bump {pending} is invalid for base {base}, latest {latest:?}, and next {next}"
    )]
    InvalidPendingDirectBump {
        base: u32,
        latest: Option<u32>,
        next: u32,
        pending: u32,
    },
    #[error("record splice state flag {tag} is invalid (expected 0 or 1)")]
    InvalidSpliceStateTag { tag: u8 },
    #[error("record of invoice {expected} holds invoice {recorded}")]
    MismatchedInvoiceHash {
        expected: Box<PaymentHash>,
        recorded: Box<PaymentHash>,
    },
    #[error("record of a signed send holds no signed version")]
    NoSignedVersion,
    #[error("record of a signed splice-in holds no candidate")]
    NoSpliceCandidate,
    #[error("record text is not valid UTF-8")]
    NotUtf8,
    #[error("record has {count} unexpected trailing bytes")]
    TrailingBytes { count: usize },
    #[error("record is {len} bytes; expected at least {min_len}")]
    Truncated { len: usize, min_len: usize },
    #[error("record holds no reason a payment was failed back")]
    UnknownFailedBack(#[source] Box<NotFailedBack>),
    #[error("record names unknown network")]
    UnknownNetwork(#[source] NotNetwork),
    #[error("record names unknown reason for a failed send on chain")]
    UnknownOnchainSendFailure(#[source] NotOnchainSendFailure),
    #[error("record names unknown send failure reason")]
    UnknownSendReason(#[source] NotReason),
    #[error("the store cannot decrypt or decode the value: {0}")]
    UnreadableValue(String),
    #[error("record format version {found} is unsupported (expected 1..={known})")]
    UnsupportedVersion { found: u8, known: u8 },
    #[error("schema_version integer is zero")]
    ZeroSchemaVersion,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct SchemaVersion {
    pub(crate) network: Network,
    pub(crate) version: u32,
}

impl SchemaVersion {
    pub(crate) fn encode(self) -> Vec<u8> {
        let name = self.network.dir().as_bytes();
        let mut out = Vec::with_capacity(1 + 4 + name.len());
        out.push(RECORD_VERSION);
        out.extend_from_slice(&self.version.to_be_bytes());
        out.extend_from_slice(name);
        out
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, RecordDecodeError> {
        let (&format_version, rest) = bytes.split_first().ok_or(RecordDecodeError::Empty)?;
        if format_version == 0 || format_version > RECORD_VERSION {
            return Err(RecordDecodeError::UnsupportedVersion {
                found: format_version,
                known: RECORD_VERSION,
            });
        }
        let (&version_bytes, network_bytes) =
            rest.split_first_chunk::<4>()
                .ok_or(RecordDecodeError::Truncated {
                    len: bytes.len(),
                    min_len: 5,
                })?;
        let version = u32::from_be_bytes(version_bytes);
        if version == 0 {
            return Err(RecordDecodeError::ZeroSchemaVersion);
        }
        let network_str =
            std::str::from_utf8(network_bytes).map_err(|_| RecordDecodeError::NotUtf8)?;
        let network = network_str
            .parse::<Network>()
            .map_err(RecordDecodeError::UnknownNetwork)?;
        Ok(Self { network, version })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct MigrationMarker {
    pub(crate) from_version: u32,
    pub(crate) to_version: u32,
}

impl MigrationMarker {
    #[cfg(test)]
    pub(crate) fn encode(self) -> Vec<u8> {
        let mut out = Vec::with_capacity(9);
        out.push(RECORD_VERSION);
        out.extend_from_slice(&self.from_version.to_be_bytes());
        out.extend_from_slice(&self.to_version.to_be_bytes());
        out
    }

    pub(crate) fn decode(bytes: &[u8]) -> Result<Self, RecordDecodeError> {
        let (&format_version, rest) = bytes.split_first().ok_or(RecordDecodeError::Empty)?;
        if format_version == 0 || format_version > RECORD_VERSION {
            return Err(RecordDecodeError::UnsupportedVersion {
                found: format_version,
                known: RECORD_VERSION,
            });
        }
        let Ok(payload) = <[u8; 8]>::try_from(rest) else {
            return Err(RecordDecodeError::InvalidLength {
                expected: 9,
                found: bytes.len(),
            });
        };
        let from_version = u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
        let to_version = u32::from_be_bytes([payload[4], payload[5], payload[6], payload[7]]);
        Ok(Self {
            from_version,
            to_version,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum KvBatchOpKind {
    Put,
    Remove,
}

impl fmt::Display for KvBatchOpKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Put => "put",
            Self::Remove => "remove",
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct KvBatchKey {
    pub key: String,
    pub kind: KvBatchOpKind,
    pub primary: String,
    pub secondary: String,
}

impl KvBatchKey {
    pub(crate) fn from_op(op: &BatchOp) -> Self {
        match op {
            BatchOp::Put {
                primary_namespace,
                secondary_namespace,
                key,
                ..
            } => Self {
                key: key.clone(),
                kind: KvBatchOpKind::Put,
                primary: primary_namespace.clone(),
                secondary: secondary_namespace.clone(),
            },
            BatchOp::Remove {
                primary_namespace,
                secondary_namespace,
                key,
            } => Self {
                key: key.clone(),
                kind: KvBatchOpKind::Remove,
                primary: primary_namespace.clone(),
                secondary: secondary_namespace.clone(),
            },
        }
    }
}

impl fmt::Display for KvBatchKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {}/{}/{}",
            self.kind, self.primary, self.secondary, self.key
        )
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum KvOperation {
    List {
        primary: String,
        secondary: String,
    },
    Read {
        primary: String,
        secondary: String,
        key: String,
    },
    Remove {
        primary: String,
        secondary: String,
        key: String,
    },
    Write {
        primary: String,
        secondary: String,
        key: String,
    },
    WriteBatch {
        ops: Vec<KvBatchKey>,
    },
}

impl fmt::Display for KvOperation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::List { primary, secondary } => write!(f, "listing {primary}/{secondary}"),
            Self::Read {
                primary,
                secondary,
                key,
            } => write!(f, "reading {primary}/{secondary}/{key}"),
            Self::Remove {
                primary,
                secondary,
                key,
            } => write!(f, "removing {primary}/{secondary}/{key}"),
            Self::Write {
                primary,
                secondary,
                key,
            } => write!(f, "writing {primary}/{secondary}/{key}"),
            Self::WriteBatch { ops } => {
                f.write_str("writing batch [")?;
                for (idx, op) in ops.iter().enumerate() {
                    if idx > 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "{op}")?;
                }
                f.write_str("]")
            }
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum WipeEvidence {
    LdkKey {
        key: String,
        primary: String,
        secondary: String,
    },
    StoreModeReady,
}

impl fmt::Display for WipeEvidence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LdkKey {
                key,
                primary,
                secondary,
            } => write!(f, "LDK key {primary}/{secondary}/{key} exists"),
            Self::StoreModeReady => f.write_str("store.mode is already ready"),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum KvError {
    #[error("record {PRIMARY}/{secondary}/{key} is corrupt")]
    CorruptRecord {
        key: String,
        secondary: String,
        #[source]
        source: RecordDecodeError,
    },
    #[error("{operation} in the node's KV store")]
    Io {
        operation: Box<KvOperation>,
        #[source]
        source: std::io::Error,
    },
    #[error(
        "migration marker {PRIMARY}/{META_SECONDARY}/{MIGRATION_KEY} targets schema {to} (from {from}), newer than this wallet's {known}"
    )]
    NewerMigration { from: u32, known: u32, to: u32 },
    #[error(
        "record {PRIMARY}/{META_SECONDARY}/{SCHEMA_VERSION_KEY} has schema {found}, newer than this wallet's {known}"
    )]
    NewerSchema { found: u32, known: u32 },
    #[error(
        "found unexpected record {PRIMARY}/{secondary}/{key} with {PRIMARY}/{META_SECONDARY}/{SCHEMA_VERSION_KEY} missing"
    )]
    OrphanData { key: String, secondary: String },
    #[error(
        "the {PRIMARY} namespace is missing ({evidence}); refusing to create an empty namespace"
    )]
    TenderNamespaceMissing { evidence: WipeEvidence },
    #[error(
        "migration marker {PRIMARY}/{META_SECONDARY}/{MIGRATION_KEY} ({from} -> {to}) is invalid for schema {current}"
    )]
    UnexpectedMigration { current: u32, from: u32, to: u32 },
    #[error(
        "record {PRIMARY}/{META_SECONDARY}/{SCHEMA_VERSION_KEY} is for {found}, not {expected}"
    )]
    WrongNetwork { expected: Network, found: Network },
}

/// A failed read of `tender / secondary / key`: a value the backend cannot decrypt or decode
/// (`InvalidData`) is a corrupt record, not a store outage.
pub(crate) fn read_error(secondary: &str, key: &str, source: io::Error) -> KvError {
    if source.kind() == io::ErrorKind::InvalidData {
        KvError::CorruptRecord {
            key: key.to_string(),
            secondary: secondary.to_string(),
            source: RecordDecodeError::UnreadableValue(source.to_string()),
        }
    } else {
        kv_io(
            KvOperation::Read {
                primary: PRIMARY.to_string(),
                secondary: secondary.to_string(),
                key: key.to_string(),
            },
            source,
        )
    }
}

pub(crate) fn kv_io(operation: KvOperation, source: io::Error) -> KvError {
    KvError::Io {
        operation: Box::new(operation),
        source: source.into(),
    }
}

async fn read_migration(store: &KvStore) -> Result<Option<MigrationMarker>, KvError> {
    let bytes = store
        .read_optional(PRIMARY, META_SECONDARY, MIGRATION_KEY)
        .await
        .map_err(|source| read_error(META_SECONDARY, MIGRATION_KEY, source))?;
    let Some(bytes) = bytes else {
        return Ok(None);
    };
    let marker = MigrationMarker::decode(&bytes).map_err(|source| KvError::CorruptRecord {
        secondary: META_SECONDARY.to_string(),
        key: MIGRATION_KEY.to_string(),
        source,
    })?;
    if marker.to_version > SCHEMA_VERSION {
        return Err(KvError::NewerMigration {
            from: marker.from_version,
            to: marker.to_version,
            known: SCHEMA_VERSION,
        });
    }
    Ok(Some(marker))
}

async fn ensure_fresh_store(store: &KvStore, store_mode_ready: bool) -> Result<(), KvError> {
    for secondary in std::iter::once(META_SECONDARY).chain(KNOWN_SECONDARIES) {
        let keys = store.list(PRIMARY, secondary).await.map_err(|source| {
            kv_io(
                KvOperation::List {
                    primary: PRIMARY.to_string(),
                    secondary: secondary.to_string(),
                },
                source,
            )
        })?;
        if let Some(key) = keys.into_iter().next() {
            return Err(KvError::OrphanData {
                secondary: secondary.to_string(),
                key,
            });
        }
    }
    if store_mode_ready {
        return Err(KvError::TenderNamespaceMissing {
            evidence: WipeEvidence::StoreModeReady,
        });
    }
    for (primary, secondary) in LDK_NAMESPACES {
        let keys = store.list(primary, secondary).await.map_err(|source| {
            kv_io(
                KvOperation::List {
                    primary: primary.to_string(),
                    secondary: secondary.to_string(),
                },
                source,
            )
        })?;
        let existing = keys.into_iter().find(|key| {
            !(primary.is_empty() && secondary.is_empty() && key == VSS_SCHEMA_VERSION_KEY)
        });
        if let Some(key) = existing {
            return Err(KvError::TenderNamespaceMissing {
                evidence: WipeEvidence::LdkKey {
                    primary: primary.to_string(),
                    secondary: secondary.to_string(),
                    key,
                },
            });
        }
    }
    Ok(())
}

fn verify_existing_schema(
    bytes: &[u8],
    expected_network: Network,
    migration: Option<MigrationMarker>,
) -> Result<SchemaVersion, KvError> {
    let found = SchemaVersion::decode(bytes).map_err(|source| KvError::CorruptRecord {
        secondary: META_SECONDARY.to_string(),
        key: SCHEMA_VERSION_KEY.to_string(),
        source,
    })?;
    if found.network != expected_network {
        return Err(KvError::WrongNetwork {
            found: found.network,
            expected: expected_network,
        });
    }
    if found.version > SCHEMA_VERSION {
        return Err(KvError::NewerSchema {
            found: found.version,
            known: SCHEMA_VERSION,
        });
    }
    if let Some(marker) = migration {
        // No build writes one: steps 1 to 4 rewrite no record (spec 04).
        return Err(KvError::UnexpectedMigration {
            current: found.version,
            from: marker.from_version,
            to: marker.to_version,
        });
    }
    Ok(found)
}

/// Writes the current schema version for `network`.
async fn write_schema(store: &KvStore, network: Network) -> Result<(), KvError> {
    let current = SchemaVersion {
        version: SCHEMA_VERSION,
        network,
    };
    store
        .write(
            PRIMARY,
            META_SECONDARY,
            SCHEMA_VERSION_KEY,
            current.encode(),
        )
        .await
        .map_err(|source| {
            kv_io(
                KvOperation::Write {
                    primary: PRIMARY.to_string(),
                    secondary: META_SECONDARY.to_string(),
                    key: SCHEMA_VERSION_KEY.to_string(),
                },
                source,
            )
        })
}

/// Checks, initializes or advances `tender / "" / schema_version` and `tender / "" / migration` before
/// `Node::start`, enforcing the `TenderNamespaceMissing` wipe guard (spec 04).
pub(crate) async fn init_schema(
    store: &KvStore,
    expected_network: Network,
    store_mode_ready: bool,
) -> Result<(), KvError> {
    let migration = read_migration(store).await?;
    let schema_bytes = store
        .read_optional(PRIMARY, META_SECONDARY, SCHEMA_VERSION_KEY)
        .await
        .map_err(|source| read_error(META_SECONDARY, SCHEMA_VERSION_KEY, source))?;

    match schema_bytes {
        None => {
            if migration.is_some() {
                return Err(KvError::OrphanData {
                    secondary: META_SECONDARY.to_string(),
                    key: MIGRATION_KEY.to_string(),
                });
            }
            ensure_fresh_store(store, store_mode_ready).await?;
            write_schema(store, expected_network).await
        }
        Some(bytes) => {
            let found = verify_existing_schema(&bytes, expected_network, migration)?;
            // A step that rewrites records first needs the `migration` marker (spec 04).
            if found.version < SCHEMA_VERSION {
                write_schema(store, expected_network).await?;
            }
            Ok(())
        }
    }
}

#[cfg(test)]
pub(crate) use tests::{Memory, kv_failing_reads, signed};

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::collections::btree_map::Entry;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use tender_ldk_engine::io::{BatchKVStoreSync, MAX_BATCH_OPS};
    use tender_ldk_engine::lightning::util::persist::{
        KVStoreSync, PageToken, PaginatedKVStoreSync, PaginatedKVStoreSyncWrapper,
        PaginatedListResponse,
    };

    fn validate_test_batch(ops: &[BatchOp]) -> io::Result<()> {
        if ops.len() > MAX_BATCH_OPS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "batch exceeds MAX_BATCH_OPS",
            ));
        }
        let mut seen = std::collections::HashSet::with_capacity(ops.len());
        for op in ops {
            if !seen.insert(op.key_parts()) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "duplicate key in write_batch",
                ));
            }
        }
        Ok(())
    }

    use super::*;

    #[test]
    fn only_an_invoice_the_lsp_sold_capacity_for_is_recorded_as_bought() {
        assert_eq!(Capacity::from(Route::Channel), Capacity::Existing);
        assert_eq!(Capacity::from(Route::Lsps2), Capacity::Bought);
    }

    /// A signed splice-in with one candidate LDK reported no contribution for.
    pub(crate) fn signed(txid: Txid) -> SpliceInRecordState {
        SpliceInRecordState::Signed {
            candidates: vec![SpliceInCandidate {
                txid,
                contribution: None,
            }],
        }
    }

    type Entries = BTreeMap<[String; 3], (usize, Vec<u8>)>;

    #[derive(Default)]
    pub(crate) struct Memory(Mutex<(usize, Entries, Vec<bool>)>, AtomicUsize, AtomicBool);

    impl Memory {
        /// Keys in a page: few, so that a test with three records reads a second page.
        const PAGE: usize = 2;

        fn keys(&self, primary: &str, secondary: &str) -> Vec<(usize, String)> {
            self.0
                .lock()
                .unwrap()
                .1
                .iter()
                .filter(|([p, s, _], _)| p == primary && s == secondary)
                .map(|([_, _, key], (created, _))| (*created, key.clone()))
                .collect()
        }

        /// How many writes and removes it has taken.
        pub(crate) fn mutations(&self) -> usize {
            self.1.load(Ordering::SeqCst)
        }

        pub(crate) fn fail_reads(&self) {
            self.2.store(true, Ordering::SeqCst);
        }

        fn remove_lazy_flags(&self) -> Vec<bool> {
            self.0.lock().unwrap().2.clone()
        }
    }

    impl KVStoreSync for Memory {
        fn read(&self, primary: &str, secondary: &str, key: &str) -> io::Result<Vec<u8>> {
            if self.2.load(Ordering::SeqCst) {
                return Err(io::Error::new(io::ErrorKind::Other, "the disk"));
            }
            self.0
                .lock()
                .unwrap()
                .1
                .get(&[primary.into(), secondary.into(), key.into()])
                .map(|(_, value)| value.clone())
                .ok_or_else(|| io::ErrorKind::NotFound.into())
        }

        fn write(
            &self,
            primary: &str,
            secondary: &str,
            key: &str,
            value: Vec<u8>,
        ) -> io::Result<()> {
            self.1.fetch_add(1, Ordering::SeqCst);
            let mut store = self.0.lock().unwrap();
            let (created, entries, _) = &mut *store;
            match entries.entry([primary.into(), secondary.into(), key.into()]) {
                Entry::Occupied(mut entry) => entry.get_mut().1 = value,
                Entry::Vacant(entry) => {
                    *created += 1;
                    entry.insert((*created, value));
                }
            }
            Ok(())
        }

        fn remove(&self, primary: &str, secondary: &str, key: &str, lazy: bool) -> io::Result<()> {
            self.1.fetch_add(1, Ordering::SeqCst);
            let mut store = self.0.lock().unwrap();
            store.2.push(lazy);
            store
                .1
                .remove(&[primary.into(), secondary.into(), key.into()]);
            Ok(())
        }

        fn list(&self, primary: &str, secondary: &str) -> io::Result<Vec<String>> {
            Ok(self
                .keys(primary, secondary)
                .into_iter()
                .map(|(_, key)| key)
                .collect())
        }
    }

    impl PaginatedKVStoreSync for Memory {
        fn list_paginated(
            &self,
            primary: &str,
            secondary: &str,
            page_token: Option<PageToken>,
        ) -> io::Result<PaginatedListResponse> {
            let before = page_token.map_or(usize::MAX, |token| token.as_str().parse().unwrap());
            let mut keys = self.keys(primary, secondary);
            keys.retain(|(created, _)| *created < before);
            keys.sort_unstable_by_key(|(created, _)| std::cmp::Reverse(*created));
            let more = keys.len() > Self::PAGE;
            keys.truncate(Self::PAGE);
            Ok(PaginatedListResponse {
                next_page_token: keys
                    .last()
                    .filter(|_| more)
                    .map(|(created, _)| PageToken::new(created.to_string())),
                keys: keys.into_iter().map(|(_, key)| key).collect(),
            })
        }
    }

    impl BatchKVStoreSync for Memory {
        fn write_batch(&self, ops: Vec<BatchOp>) -> io::Result<()> {
            validate_test_batch(&ops)?;
            if ops.is_empty() {
                return Ok(());
            }
            self.1.fetch_add(1, Ordering::SeqCst);
            let mut store = self.0.lock().unwrap();
            let (created, entries, lazy_flags) = &mut *store;
            for op in ops {
                match op {
                    BatchOp::Put {
                        primary_namespace,
                        secondary_namespace,
                        key,
                        buf,
                    } => match entries.entry([primary_namespace, secondary_namespace, key]) {
                        Entry::Occupied(mut entry) => entry.get_mut().1 = buf,
                        Entry::Vacant(entry) => {
                            *created += 1;
                            entry.insert((*created, buf));
                        }
                    },
                    BatchOp::Remove {
                        primary_namespace,
                        secondary_namespace,
                        key,
                    } => {
                        lazy_flags.push(false);
                        entries.remove(&[primary_namespace, secondary_namespace, key]);
                    }
                }
            }
            Ok(())
        }
    }

    /// `memory`, but failing every read under `tender / secondary` with `kind`.
    pub(crate) fn kv_failing_reads(
        memory: Arc<Memory>,
        secondary: &'static str,
        kind: io::ErrorKind,
    ) -> KvStore {
        kv_failing_key_reads(memory, secondary, None, kind)
    }

    /// As [`kv_failing_reads`], but only for `key` where one is given.
    fn kv_failing_key_reads(
        memory: Arc<Memory>,
        secondary: &'static str,
        key: Option<String>,
        kind: io::ErrorKind,
    ) -> KvStore {
        struct FailReads {
            memory: Arc<Memory>,
            secondary: &'static str,
            key: Option<String>,
            kind: io::ErrorKind,
        }
        impl KVStoreSync for FailReads {
            fn read(&self, p: &str, s: &str, k: &str) -> io::Result<Vec<u8>> {
                if s == self.secondary && self.key.as_ref().is_none_or(|key| key == k) {
                    return Err(io::Error::new(self.kind, "auth tag mismatch"));
                }
                self.memory.read(p, s, k)
            }
            fn write(&self, p: &str, s: &str, k: &str, buf: Vec<u8>) -> io::Result<()> {
                self.memory.write(p, s, k, buf)
            }
            fn remove(&self, p: &str, s: &str, k: &str, lazy: bool) -> io::Result<()> {
                self.memory.remove(p, s, k, lazy)
            }
            fn list(&self, p: &str, s: &str) -> io::Result<Vec<String>> {
                self.memory.list(p, s)
            }
        }
        impl PaginatedKVStoreSync for FailReads {
            fn list_paginated(
                &self,
                p: &str,
                s: &str,
                token: Option<PageToken>,
            ) -> io::Result<PaginatedListResponse> {
                self.memory.list_paginated(p, s, token)
            }
        }
        impl BatchKVStoreSync for FailReads {
            fn write_batch(&self, ops: Vec<BatchOp>) -> io::Result<()> {
                self.memory.write_batch(ops)
            }
        }
        KvStore::from_store(PaginatedKVStoreSyncWrapper(Arc::new(FailReads {
            memory,
            secondary,
            key,
            kind,
        })))
    }

    pub(super) fn kv_with(memory: Arc<Memory>) -> KvStore {
        let (_, kv) = SharedStore::pair(PaginatedKVStoreSyncWrapper(memory));
        kv
    }

    fn block_on<F: Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(future)
    }

    #[test]
    fn schema_version_and_migration_marker_round_trip() {
        for network in Network::ALL {
            let schema = SchemaVersion {
                version: SCHEMA_VERSION,
                network,
            };
            assert_eq!(SchemaVersion::decode(&schema.encode()), Ok(schema));
        }
        let marker = MigrationMarker {
            from_version: 1,
            to_version: 2,
        };
        assert_eq!(MigrationMarker::decode(&marker.encode()), Ok(marker));
    }

    #[test]
    fn undecodable_schema_version_and_migration_bytes_report_the_specific_cause() {
        assert_eq!(SchemaVersion::decode(&[]), Err(RecordDecodeError::Empty));
        assert_eq!(
            SchemaVersion::decode(&[0, 0, 0, 0, 1, b'r']),
            Err(RecordDecodeError::UnsupportedVersion { found: 0, known: 1 })
        );
        assert_eq!(
            SchemaVersion::decode(&[2, 0, 0, 0, 1, b'r']),
            Err(RecordDecodeError::UnsupportedVersion { found: 2, known: 1 })
        );
        assert_eq!(
            SchemaVersion::decode(&[1, 0, 0]),
            Err(RecordDecodeError::Truncated { len: 3, min_len: 5 })
        );
        assert_eq!(
            SchemaVersion::decode(&[1, 0, 0, 0, 0, b'r']),
            Err(RecordDecodeError::ZeroSchemaVersion)
        );
        assert_eq!(
            SchemaVersion::decode(&[1, 0, 0, 0, 1, 0xff]),
            Err(RecordDecodeError::NotUtf8)
        );
        assert!(matches!(
            SchemaVersion::decode(&[1, 0, 0, 0, 1, b'm', b'a', b'i', b'n']),
            Err(RecordDecodeError::UnknownNetwork(_))
        ));

        assert_eq!(MigrationMarker::decode(&[]), Err(RecordDecodeError::Empty));
        assert_eq!(
            MigrationMarker::decode(&[0, 0, 0, 0, 1, 0, 0, 0, 2]),
            Err(RecordDecodeError::UnsupportedVersion { found: 0, known: 1 })
        );
        assert_eq!(
            MigrationMarker::decode(&[2, 0, 0, 0, 1, 0, 0, 0, 2]),
            Err(RecordDecodeError::UnsupportedVersion { found: 2, known: 1 })
        );
        assert_eq!(
            MigrationMarker::decode(&[1, 0, 0, 0, 1]),
            Err(RecordDecodeError::InvalidLength {
                expected: 9,
                found: 5
            })
        );
    }

    #[test]
    fn fresh_store_initializes_schema_version_and_subsequent_start_succeeds() {
        let memory = Arc::new(Memory::default());
        let kv = kv_with(Arc::clone(&memory));
        block_on(init_schema(&kv, Network::Regtest, false)).unwrap();
        let raw = memory
            .read(PRIMARY, META_SECONDARY, SCHEMA_VERSION_KEY)
            .unwrap();
        assert_eq!(
            SchemaVersion::decode(&raw),
            Ok(SchemaVersion {
                version: SCHEMA_VERSION,
                network: Network::Regtest,
            })
        );
        block_on(init_schema(&kv, Network::Regtest, true)).unwrap();
    }

    fn schema(version: u32) -> Vec<u8> {
        SchemaVersion {
            version,
            network: Network::Regtest,
        }
        .encode()
    }

    #[test]
    fn a_store_on_an_older_schema_advances_to_6_keeping_its_records() {
        for initial in [1_u32, 2, 3, 4, 5] {
            let memory = Arc::new(Memory::default());
            let kv = kv_with(Arc::clone(&memory));
            let hash = PaymentHash([7; 32]);
            let deadline = Duration::from_secs(1_700_000_000);
            memory
                .write(PRIMARY, META_SECONDARY, SCHEMA_VERSION_KEY, schema(initial))
                .unwrap();
            block_on(kv.write_open_invoice(hash, deadline, Capacity::Bought)).unwrap();

            for _ in 0..2 {
                block_on(init_schema(&kv, Network::Regtest, true)).unwrap();
                assert_eq!(
                    memory
                        .read(PRIMARY, META_SECONDARY, SCHEMA_VERSION_KEY)
                        .unwrap(),
                    schema(6)
                );
                assert_eq!(
                    memory.list(PRIMARY, META_SECONDARY).unwrap(),
                    [SCHEMA_VERSION_KEY]
                );
                assert_eq!(
                    memory.list(PRIMARY, ACTIVITY_SECONDARY).unwrap(),
                    Vec::<String>::new()
                );
                assert_eq!(
                    memory.list(PRIMARY, ACTIVITY_META_SECONDARY).unwrap(),
                    Vec::<String>::new()
                );
            }
            assert_eq!(
                block_on(kv.read_open_invoice(hash)).unwrap(),
                Some(OpenInvoice {
                    deadline,
                    capacity: Capacity::Bought
                })
            );
        }
    }

    #[test]
    fn a_fresh_store_names_schema_6_in_the_form_a_build_on_5_reads_and_refuses() {
        let memory = Arc::new(Memory::default());
        let kv = kv_with(Arc::clone(&memory));
        block_on(init_schema(&kv, Network::Regtest, false)).unwrap();
        assert_eq!(
            memory
                .read(PRIMARY, META_SECONDARY, SCHEMA_VERSION_KEY)
                .unwrap(),
            [&[1, 0, 0, 0, 6], b"regtest".as_slice()].concat()
        );
    }

    #[test]
    fn vss_schema_version_alone_during_initializing_is_not_treated_as_a_wipe() {
        let memory = Arc::new(Memory::default());
        memory
            .write("", "", VSS_SCHEMA_VERSION_KEY, vec![1])
            .unwrap();
        let kv = kv_with(Arc::clone(&memory));
        block_on(init_schema(&kv, Network::Signet, false)).unwrap();
        let raw = memory
            .read(PRIMARY, META_SECONDARY, SCHEMA_VERSION_KEY)
            .unwrap();
        assert_eq!(
            SchemaVersion::decode(&raw),
            Ok(SchemaVersion {
                version: SCHEMA_VERSION,
                network: Network::Signet,
            })
        );
    }

    #[test]
    fn missing_schema_version_with_ready_store_mode_refuses_with_tender_namespace_missing() {
        let memory = Arc::new(Memory::default());
        let kv = kv_with(Arc::clone(&memory));
        assert!(matches!(
            block_on(init_schema(&kv, Network::Regtest, true)),
            Err(KvError::TenderNamespaceMissing {
                evidence: WipeEvidence::StoreModeReady
            })
        ));
        assert!(
            memory
                .read(PRIMARY, META_SECONDARY, SCHEMA_VERSION_KEY)
                .is_err()
        );
    }

    #[test]
    fn missing_schema_version_with_ldk_state_refuses_with_tender_namespace_missing() {
        for (primary, secondary, key) in [
            ("", "", "manager"),
            ("bdk_wallet", "", "descriptor"),
            ("payments", "", "01"),
            ("monitors", "", "chan1"),
            ("input_owners", "", "owners"),
            ("outbound_reservations", "", "02"),
            ("outbound_tombstones", "", "03"),
            ("prepared_onchain_txs", "", "op1"),
            ("splice_watch", "settled", "tx1"),
            ("static_remote_sweeps", "", "pending"),
        ] {
            let memory = Arc::new(Memory::default());
            memory.write(primary, secondary, key, vec![1]).unwrap();
            let kv = kv_with(Arc::clone(&memory));
            assert!(matches!(
                block_on(init_schema(&kv, Network::Regtest, false)),
                Err(KvError::TenderNamespaceMissing {
                    evidence: WipeEvidence::LdkKey {
                        primary: found_primary,
                        secondary: found_secondary,
                        key: found_key,
                    }
                }) if found_primary == primary && found_secondary == secondary && found_key == key
            ));
            assert!(
                memory
                    .read(PRIMARY, META_SECONDARY, SCHEMA_VERSION_KEY)
                    .is_err()
            );
        }
    }

    #[test]
    fn missing_schema_version_with_orphan_tender_keys_or_migration_is_refused() {
        let memory = Arc::new(Memory::default());
        memory
            .write(
                PRIMARY,
                META_SECONDARY,
                MIGRATION_KEY,
                MigrationMarker {
                    from_version: 0,
                    to_version: 1,
                }
                .encode(),
            )
            .unwrap();
        let kv = kv_with(Arc::clone(&memory));
        assert!(matches!(
            block_on(init_schema(&kv, Network::Regtest, false)),
            Err(KvError::OrphanData { secondary, key })
                if secondary == META_SECONDARY && key == MIGRATION_KEY
        ));

        let memory = Arc::new(Memory::default());
        memory
            .write(PRIMARY, "sends", &"ab".repeat(32), vec![1])
            .unwrap();
        let kv = kv_with(Arc::clone(&memory));
        assert!(matches!(
            block_on(init_schema(&kv, Network::Regtest, false)),
            Err(KvError::OrphanData { secondary, key })
                if secondary == "sends" && key == "ab".repeat(32)
        ));

        for (orphan_secondary, orphan_key) in [
            (ACTIVITY_SECONDARY, "un_0000000000000001"),
            (ACTIVITY_META_SECONDARY, ACTIVITY_CHECKPOINT_KEY),
        ] {
            let memory = Arc::new(Memory::default());
            memory
                .write(PRIMARY, orphan_secondary, orphan_key, vec![1])
                .unwrap();
            let kv = kv_with(Arc::clone(&memory));
            assert!(matches!(
                block_on(init_schema(&kv, Network::Regtest, false)),
                Err(KvError::OrphanData { secondary, key })
                    if secondary == orphan_secondary && key == orphan_key
            ));
        }
    }

    #[test]
    fn wrong_network_or_newer_schema_version_is_refused() {
        let memory = Arc::new(Memory::default());
        memory
            .write(
                PRIMARY,
                META_SECONDARY,
                SCHEMA_VERSION_KEY,
                SchemaVersion {
                    version: SCHEMA_VERSION,
                    network: Network::Signet,
                }
                .encode(),
            )
            .unwrap();
        let kv = kv_with(Arc::clone(&memory));
        assert!(matches!(
            block_on(init_schema(&kv, Network::Regtest, true)),
            Err(KvError::WrongNetwork {
                found: Network::Signet,
                expected: Network::Regtest
            })
        ));

        memory
            .write(
                PRIMARY,
                META_SECONDARY,
                SCHEMA_VERSION_KEY,
                SchemaVersion {
                    version: SCHEMA_VERSION + 1,
                    network: Network::Regtest,
                }
                .encode(),
            )
            .unwrap();
        assert!(matches!(
            block_on(init_schema(&kv, Network::Regtest, true)),
            Err(KvError::NewerSchema { found: 7, known: 6 })
        ));
    }

    #[test]
    fn newer_or_undecodable_migration_marker_is_refused() {
        let memory = Arc::new(Memory::default());
        memory
            .write(
                PRIMARY,
                META_SECONDARY,
                MIGRATION_KEY,
                MigrationMarker {
                    from_version: 1,
                    to_version: SCHEMA_VERSION + 1,
                }
                .encode(),
            )
            .unwrap();
        let kv = kv_with(Arc::clone(&memory));
        assert!(matches!(
            block_on(init_schema(&kv, Network::Regtest, false)),
            Err(KvError::NewerMigration {
                from: 1,
                to: 7,
                known: 6
            })
        ));

        memory
            .write(PRIMARY, META_SECONDARY, MIGRATION_KEY, vec![0, 1, 2])
            .unwrap();
        assert!(matches!(
            block_on(init_schema(&kv, Network::Regtest, false)),
            Err(KvError::CorruptRecord {
                secondary,
                key,
                source: RecordDecodeError::UnsupportedVersion { found: 0, known: 1 },
            }) if secondary == META_SECONDARY && key == MIGRATION_KEY
        ));
    }

    #[test]
    fn unexpected_migration_marker_with_current_schema_is_refused() {
        let memory = Arc::new(Memory::default());
        memory
            .write(
                PRIMARY,
                META_SECONDARY,
                SCHEMA_VERSION_KEY,
                SchemaVersion {
                    version: SCHEMA_VERSION,
                    network: Network::Regtest,
                }
                .encode(),
            )
            .unwrap();
        memory
            .write(
                PRIMARY,
                META_SECONDARY,
                MIGRATION_KEY,
                MigrationMarker {
                    from_version: 5,
                    to_version: 6,
                }
                .encode(),
            )
            .unwrap();
        let kv = kv_with(Arc::clone(&memory));
        assert!(matches!(
            block_on(init_schema(&kv, Network::Regtest, true)),
            Err(KvError::UnexpectedMigration {
                current: 6,
                from: 5,
                to: 6
            })
        ));
    }

    #[test]
    fn payment_hash_key_and_tender_namespaces_conform_to_kvstore_alphabet() {
        use tender_ldk_engine::lightning::util::persist::{
            KVSTORE_NAMESPACE_KEY_ALPHABET, KVSTORE_NAMESPACE_KEY_MAX_LEN,
        };

        let hash = PaymentHash([0xab; 32]);
        let key = payment_hash_key(hash);
        assert_eq!(key.len(), 64);
        assert_eq!(key, "ab".repeat(32));
        for item in [
            PRIMARY,
            META_SECONDARY,
            ACTIVITY_SECONDARY,
            ACTIVITY_META_SECONDARY,
            ACTIVITY_CHECKPOINT_KEY,
            INVOICES_SECONDARY,
            ONCHAIN_PAYMENTS_SECONDARY,
            OPEN_INVOICES_SECONDARY,
            SENDS_SECONDARY,
            SCHEMA_VERSION_KEY,
            MIGRATION_KEY,
        ]
        .into_iter()
        .chain(KNOWN_SECONDARIES)
        .chain(std::iter::once(key.as_str()))
        {
            assert!(item.len() <= KVSTORE_NAMESPACE_KEY_MAX_LEN, "{item}");
            assert!(
                item.chars()
                    .all(|ch| KVSTORE_NAMESPACE_KEY_ALPHABET.contains(ch)),
                "{item}"
            );
        }
    }

    #[test]
    fn a_send_failure_is_versioned_replaced_and_forgotten_in_tender_sends() {
        use tender_ldk_engine::lightning::events::PaymentFailureReason;

        let hash = PaymentHash([7; 32]);
        let key = payment_hash_key(hash);
        let memory = Arc::new(Memory::default());
        let kv = kv_with(Arc::clone(&memory));
        assert_eq!(block_on(kv.send_failure(hash)).unwrap(), None);

        let first = Reason::from_ldk(Some(PaymentFailureReason::RouteNotFound));
        block_on(kv.set_send_failure(hash, first)).unwrap();
        assert_eq!(
            memory.read(PRIMARY, SENDS_SECONDARY, &key).unwrap(),
            [&[RECORD_VERSION], b"route_not_found".as_slice()].concat()
        );
        assert_eq!(block_on(kv.send_failure(hash)).unwrap(), Some(first));
        block_on(kv.set_send_failure(hash, first)).unwrap();
        assert_eq!(block_on(kv.send_failure(hash)).unwrap(), Some(first));

        let second = Reason::from_ldk(Some(PaymentFailureReason::RecipientRejected));
        block_on(kv.set_send_failure(hash, second)).unwrap();
        assert_eq!(block_on(kv.send_failure(hash)).unwrap(), Some(second));

        block_on(kv.forget_send_failure(hash)).unwrap();
        assert_eq!(block_on(kv.send_failure(hash)).unwrap(), None);
        block_on(kv.forget_send_failure(hash)).unwrap();
        assert_eq!(memory.remove_lazy_flags(), [false, false]);
    }

    #[test]
    fn corrupt_or_unsupported_send_failure_records_are_refused_naming_record_and_version() {
        let hash = PaymentHash([1; 32]);
        let key = payment_hash_key(hash);
        let memory = Arc::new(Memory::default());
        let kv = kv_with(Arc::clone(&memory));

        memory
            .write(PRIMARY, SENDS_SECONDARY, &key, vec![])
            .unwrap();
        assert!(matches!(
            block_on(kv.send_failure(hash)),
            Err(KvError::CorruptRecord {
                secondary,
                key: found_key,
                source: RecordDecodeError::Empty,
            }) if secondary == SENDS_SECONDARY && found_key == key
        ));

        for bad_version in [0_u8, 2_u8] {
            let mut bytes = vec![bad_version];
            bytes.extend_from_slice(b"route_not_found");
            memory.write(PRIMARY, SENDS_SECONDARY, &key, bytes).unwrap();
            assert!(matches!(
                block_on(kv.send_failure(hash)),
                Err(KvError::CorruptRecord {
                    secondary,
                    key: found_key,
                    source: RecordDecodeError::UnsupportedVersion { found, known: 1 },
                }) if secondary == SENDS_SECONDARY && found_key == key && found == bad_version
            ));
        }

        memory
            .write(PRIMARY, SENDS_SECONDARY, &key, vec![RECORD_VERSION, 0xff])
            .unwrap();
        assert!(matches!(
            block_on(kv.send_failure(hash)),
            Err(KvError::CorruptRecord {
                secondary,
                key: found_key,
                source: RecordDecodeError::NotUtf8,
            }) if secondary == SENDS_SECONDARY && found_key == key
        ));

        let mut unknown = vec![RECORD_VERSION];
        unknown.extend_from_slice(b"no_such_reason");
        memory
            .write(PRIMARY, SENDS_SECONDARY, &key, unknown)
            .unwrap();
        assert!(matches!(
            block_on(kv.send_failure(hash)),
            Err(KvError::CorruptRecord {
                secondary,
                key: found_key,
                source: RecordDecodeError::UnknownSendReason(NotReason(code)),
            }) if secondary == SENDS_SECONDARY && found_key == key && code == "no_such_reason"
        ));
    }

    #[test]
    fn set_send_failure_refuses_to_overwrite_corrupt_or_unsupported_records() {
        use tender_ldk_engine::lightning::events::PaymentFailureReason;

        let hash = PaymentHash([2; 32]);
        let key = payment_hash_key(hash);
        let reason = Reason::from_ldk(Some(PaymentFailureReason::RouteNotFound));
        let memory = Arc::new(Memory::default());
        let kv = kv_with(Arc::clone(&memory));

        let cases = [
            (vec![], RecordDecodeError::Empty),
            (
                [&[0_u8], b"route_not_found".as_slice()].concat(),
                RecordDecodeError::UnsupportedVersion { found: 0, known: 1 },
            ),
            (
                [&[2_u8], b"route_not_found".as_slice()].concat(),
                RecordDecodeError::UnsupportedVersion { found: 2, known: 1 },
            ),
            (vec![RECORD_VERSION, 0xff], RecordDecodeError::NotUtf8),
            (
                [&[RECORD_VERSION], b"no_such_reason".as_slice()].concat(),
                RecordDecodeError::UnknownSendReason(NotReason("no_such_reason".into())),
            ),
        ];

        for (raw, expected) in cases {
            memory
                .write(PRIMARY, SENDS_SECONDARY, &key, raw.clone())
                .unwrap();
            assert!(matches!(
                block_on(kv.set_send_failure(hash, reason)),
                Err(KvError::CorruptRecord {
                    secondary,
                    key: found_key,
                    source,
                }) if secondary == SENDS_SECONDARY && found_key == key && source == expected
            ));
            assert_eq!(memory.read(PRIMARY, SENDS_SECONDARY, &key).unwrap(), raw);
        }
    }

    #[test]
    fn payment_hash_key_parses_strictly_from_64_lowercase_hex() {
        let hash = PaymentHash([0xab; 32]);
        let key = payment_hash_key(hash);
        assert_eq!(parse_payment_hash_key(&key), Some(hash));
        assert_eq!(parse_payment_hash_key(&key.to_uppercase()), None);
        assert_eq!(parse_payment_hash_key("ab"), None);
        assert_eq!(parse_payment_hash_key(&"zz".repeat(32)), None);
    }

    #[test]
    fn open_invoice_deadline_encodes_as_version_plus_8_byte_be_secs_and_removes_non_lazily() {
        let hash = PaymentHash([0x33; 32]);
        let key = payment_hash_key(hash);
        let deadline = Duration::from_secs(1_700_014_400);
        let memory = Arc::new(Memory::default());
        let kv = kv_with(Arc::clone(&memory));

        for (capacity, version) in [(Capacity::Existing, 1), (Capacity::Bought, 2)] {
            block_on(kv.write_open_invoice(hash, deadline, capacity)).unwrap();
            let raw = memory.read(PRIMARY, OPEN_INVOICES_SECONDARY, &key).unwrap();
            assert_eq!(raw.len(), 9);
            assert_eq!(raw[0], version);
            assert_eq!(&raw[1..9], &deadline.as_secs().to_be_bytes());
            assert_eq!(
                block_on(kv.read_open_invoice(hash)).unwrap(),
                Some(OpenInvoice { deadline, capacity })
            );
        }
        assert_eq!(
            block_on(kv.list_open_invoices()).unwrap(),
            vec![key.clone()]
        );

        block_on(kv.remove_open_invoice(hash)).unwrap();
        assert_eq!(block_on(kv.read_open_invoice(hash)).unwrap(), None);
        assert_eq!(memory.remove_lazy_flags(), [false]);

        assert_eq!(decode_open_invoice(&[]), Err(RecordDecodeError::Empty));
        assert_eq!(
            decode_open_invoice(&[0, 0, 0, 0, 0, 0, 0, 0, 1]),
            Err(RecordDecodeError::UnsupportedVersion { found: 0, known: 2 })
        );
        assert_eq!(
            decode_open_invoice(&[3, 0, 0, 0, 0, 0, 0, 0, 1]),
            Err(RecordDecodeError::UnsupportedVersion { found: 3, known: 2 })
        );
        assert_eq!(
            decode_open_invoice(&[1, 0, 0, 0]),
            Err(RecordDecodeError::InvalidLength {
                expected: 9,
                found: 4,
            })
        );
    }

    #[test]
    fn invoice_record_round_trips_and_refuses_corrupt_or_unsupported_bytes() {
        use tender_core::amount::Msat;
        use tender_ldk_engine::bitcoin::secp256k1::{Secp256k1, SecretKey};
        use tender_ldk_engine::lightning_invoice::{Currency, InvoiceBuilder};
        use tender_ldk_engine::lightning_types::payment::PaymentSecret;

        let secp = Secp256k1::new();
        let key = SecretKey::from_slice(&[0x42; 32]).unwrap();
        let hash = PaymentHash([0x55; 32]);
        let bolt11 = InvoiceBuilder::new(Currency::Regtest)
            .description("kv test".to_string())
            .payment_hash(hash)
            .payment_secret(PaymentSecret([8; 32]))
            .current_timestamp()
            .min_final_cltv_expiry_delta(144)
            .build_signed(|digest| secp.sign_ecdsa_recoverable(digest, &key))
            .unwrap();
        let raw_bolt11 = bolt11.to_string();

        let overcharged = FailedBack::Overcharged {
            withheld: Msat(2_000_000),
            quoted: Msat(1_000_000),
        };
        let encoded_none = encode_invoice_record(&raw_bolt11, None);
        assert_eq!(
            decode_invoice_record(hash, &encoded_none),
            Ok(InvoiceRecord {
                bolt11: bolt11.clone(),
                raw: raw_bolt11.clone(),
                failure: None,
            })
        );
        let encoded_failed = encode_invoice_record(&raw_bolt11, Some(overcharged));
        assert_eq!(
            decode_invoice_record(hash, &encoded_failed),
            Ok(InvoiceRecord {
                bolt11,
                raw: raw_bolt11.clone(),
                failure: Some(overcharged),
            })
        );

        assert_eq!(
            decode_invoice_record(hash, &[]),
            Err(RecordDecodeError::Empty)
        );
        assert_eq!(
            decode_invoice_record(hash, &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
            Err(RecordDecodeError::UnsupportedVersion { found: 0, known: 1 })
        );
        assert_eq!(
            decode_invoice_record(hash, &[2, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
            Err(RecordDecodeError::UnsupportedVersion { found: 2, known: 1 })
        );
        assert!(matches!(
            decode_invoice_record(hash, &[1, 0, 0]),
            Err(RecordDecodeError::Truncated {
                len: 3,
                min_len: 10
            })
        ));
        assert!(matches!(
            decode_invoice_record(PaymentHash([0x99; 32]), &encoded_none),
            Err(RecordDecodeError::MismatchedInvoiceHash {
                expected,
                recorded,
            }) if *expected == PaymentHash([0x99; 32]) && *recorded == hash
        ));

        let mut trailing = encoded_none.clone();
        trailing.push(0xaa);
        assert_eq!(
            decode_invoice_record(hash, &trailing),
            Err(RecordDecodeError::TrailingBytes { count: 1 })
        );

        let mut bad_tag = encoded_none;
        *bad_tag.last_mut().unwrap() = 2;
        assert_eq!(
            decode_invoice_record(hash, &bad_tag),
            Err(RecordDecodeError::InvalidFailureTag { tag: 2 })
        );

        let mut bad_failure = vec![RECORD_VERSION];
        bad_failure.extend_from_slice(&(raw_bolt11.len() as u64).to_be_bytes());
        bad_failure.extend_from_slice(raw_bolt11.as_bytes());
        bad_failure.push(1);
        bad_failure.extend_from_slice(b"no_such_reason");
        assert!(matches!(
            decode_invoice_record(hash, &bad_failure),
            Err(RecordDecodeError::UnknownFailedBack(err))
                if matches!(&*err, NotFailedBack::Form(text) if text == "no_such_reason")
        ));
    }

    #[test]
    fn invoice_record_refuses_non_utf8_and_truncated_payloads() {
        use tender_ldk_engine::bitcoin::secp256k1::{Secp256k1, SecretKey};
        use tender_ldk_engine::lightning_invoice::{Currency, InvoiceBuilder};
        use tender_ldk_engine::lightning_types::payment::PaymentSecret;

        let secp = Secp256k1::new();
        let key = SecretKey::from_slice(&[0x42; 32]).unwrap();
        let hash = PaymentHash([0x55; 32]);
        let raw_bolt11 = InvoiceBuilder::new(Currency::Regtest)
            .description("kv test".to_string())
            .payment_hash(hash)
            .payment_secret(PaymentSecret([8; 32]))
            .current_timestamp()
            .min_final_cltv_expiry_delta(144)
            .build_signed(|digest| secp.sign_ecdsa_recoverable(digest, &key))
            .unwrap()
            .to_string();

        let mut bad_utf8_bolt11 = vec![RECORD_VERSION];
        bad_utf8_bolt11.extend_from_slice(&2_u64.to_be_bytes());
        bad_utf8_bolt11.extend_from_slice(&[0xff, 0xfe, 0]);
        assert_eq!(
            decode_invoice_record(hash, &bad_utf8_bolt11),
            Err(RecordDecodeError::NotUtf8)
        );

        let mut bad_utf8_failure = vec![RECORD_VERSION];
        bad_utf8_failure.extend_from_slice(&(raw_bolt11.len() as u64).to_be_bytes());
        bad_utf8_failure.extend_from_slice(raw_bolt11.as_bytes());
        bad_utf8_failure.extend_from_slice(&[1, 0xff]);
        assert_eq!(
            decode_invoice_record(hash, &bad_utf8_failure),
            Err(RecordDecodeError::NotUtf8)
        );

        let mut truncated_body = vec![RECORD_VERSION];
        truncated_body.extend_from_slice(&100_u64.to_be_bytes());
        truncated_body.extend_from_slice(b"short");
        assert_eq!(
            decode_invoice_record(hash, &truncated_body),
            Err(RecordDecodeError::Truncated {
                len: 14,
                min_len: 110,
            })
        );

        let mut missing_tag = vec![RECORD_VERSION];
        missing_tag.extend_from_slice(&(raw_bolt11.len() as u64).to_be_bytes());
        missing_tag.extend_from_slice(raw_bolt11.as_bytes());
        assert_eq!(
            decode_invoice_record(hash, &missing_tag),
            Err(RecordDecodeError::Truncated {
                len: 9 + raw_bolt11.len(),
                min_len: 10 + raw_bolt11.len(),
            })
        );
    }

    #[test]
    fn user_splice_id_key_uses_32_lowercase_hex_chars_only() {
        let id = UserSpliceId(0x0123_4567_89ab_cdef_fedc_ba98_7654_3210);
        let key = user_splice_id_key(id);
        assert_eq!(key, "0123456789abcdeffedcba9876543210");
        assert_eq!(parse_user_splice_id_key(&key), Some(id));
        assert_eq!(
            parse_user_splice_id_key("00000000000000000000000000000001"),
            Some(UserSpliceId(1))
        );
        for refused in [
            "",
            "0123456789abcdeffedcba987654321",
            "0123456789abcdeffedcba98765432100",
            "0123456789ABCDEFFEDCBA9876543210",
            "0123456789abcdefgfedcba987654321",
        ] {
            assert_eq!(parse_user_splice_id_key(refused), None, "{refused:?}");
        }
    }

    #[test]
    fn splice_in_record_round_trips_every_lifecycle_stage_and_removes_durably() {
        let memory = Arc::new(Memory::default());
        let store = kv_with(Arc::clone(&memory));
        let id = UserSpliceId(0xdead_beef);
        let rate = FeeRate::from_sat_per_kwu(500);
        let txid = Txid::from_byte_array([0xab; 32]);
        let contribution = RecordedContribution {
            added: Sat(49_565),
            fee: Sat(435),
        };

        let stages = [
            SpliceInRecord {
                user_splice_id: id,
                rate,
                contribution: None,
                state: SpliceInRecordState::Negotiating,
            },
            SpliceInRecord {
                user_splice_id: id,
                rate,
                contribution: Some(contribution),
                state: SpliceInRecordState::Negotiating,
            },
            SpliceInRecord {
                user_splice_id: id,
                rate,
                contribution: None,
                state: signed(txid),
            },
            SpliceInRecord {
                user_splice_id: id,
                rate,
                contribution: Some(contribution),
                state: signed(txid),
            },
        ];

        block_on(async {
            for record in stages {
                store.write_splice_in(&record).await.unwrap();
                assert_eq!(store.read_splice_in(id).await.unwrap(), Some(record));
            }
            store.remove_splice_in(id).await.unwrap();
            assert_eq!(store.read_splice_in(id).await.unwrap(), None);
            store.remove_splice_in(id).await.unwrap();
        });
        assert_eq!(memory.remove_lazy_flags(), vec![false]);
    }

    #[test]
    fn splice_in_record_refuses_bad_versions_tags_floor_truncation_and_trailing_bytes() {
        let id = UserSpliceId(7);
        let txid = Txid::from_byte_array([0x11; 32]);
        let valid_negotiating = encode_splice_in_record(&SpliceInRecord {
            user_splice_id: id,
            rate: FeeRate::from_sat_per_kwu(253),
            contribution: None,
            state: SpliceInRecordState::Negotiating,
        });
        let valid_signed = encode_splice_in_record(&SpliceInRecord {
            user_splice_id: id,
            rate: FeeRate::from_sat_per_kwu(500),
            contribution: Some(RecordedContribution {
                added: Sat(10_000),
                fee: Sat(435),
            }),
            state: signed(txid),
        });
        assert_eq!(valid_negotiating.len(), 11);
        assert_eq!(valid_signed.len(), 62);

        assert_eq!(
            decode_splice_in_record(id, &[]),
            Err(RecordDecodeError::Empty)
        );
        for version in [0_u8, SPLICE_IN_RECORD_VERSION + 1, 255] {
            let mut bad = valid_negotiating.clone();
            bad[0] = version;
            assert_eq!(
                decode_splice_in_record(id, &bad),
                Err(RecordDecodeError::UnsupportedVersion {
                    found: version,
                    known: SPLICE_IN_RECORD_VERSION,
                })
            );
        }

        let mut below_floor = valid_negotiating.clone();
        below_floor[1..9].copy_from_slice(&252_u64.to_be_bytes());
        assert_eq!(
            decode_splice_in_record(id, &below_floor),
            Err(RecordDecodeError::FeeRateBelowLdkFloor { sat_per_kwu: 252 })
        );

        let mut bad_contrib_tag = valid_negotiating.clone();
        bad_contrib_tag[9] = 2;
        assert_eq!(
            decode_splice_in_record(id, &bad_contrib_tag),
            Err(RecordDecodeError::InvalidContributionTag { tag: 2 })
        );

        let mut bad_state_tag = valid_negotiating.clone();
        bad_state_tag[10] = 2;
        assert_eq!(
            decode_splice_in_record(id, &bad_state_tag),
            Err(RecordDecodeError::InvalidSpliceStateTag { tag: 2 })
        );

        let mut trailing = valid_negotiating.clone();
        trailing.push(0x99);
        assert_eq!(
            decode_splice_in_record(id, &trailing),
            Err(RecordDecodeError::TrailingBytes { count: 1 })
        );

        for (cut, min_len) in [(1, 9), (5, 9), (9, 10), (10, 11)] {
            assert_eq!(
                decode_splice_in_record(id, &valid_negotiating[..cut]),
                Err(RecordDecodeError::Truncated { len: cut, min_len }),
                "cut {cut}"
            );
        }
        for (cut, min_len) in [(15, 18), (20, 26), (26, 27), (28, 29), (40, 61), (61, 62)] {
            assert_eq!(
                decode_splice_in_record(id, &valid_signed[..cut]),
                Err(RecordDecodeError::Truncated { len: cut, min_len }),
                "cut {cut}"
            );
        }
    }

    #[test]
    fn a_version_1_signed_splice_in_reads_as_one_candidate_with_no_contribution() {
        let mut v1 = vec![1];
        v1.extend_from_slice(&500_u64.to_be_bytes());
        v1.push(1);
        v1.extend_from_slice(&10_000_u64.to_be_bytes());
        v1.extend_from_slice(&435_u64.to_be_bytes());
        v1.push(1);
        v1.extend_from_slice(&[0x11; 32]);
        let id = UserSpliceId(7);
        let decoded = decode_splice_in_record(id, &v1).unwrap();
        assert_eq!(
            decoded,
            SpliceInRecord {
                user_splice_id: id,
                rate: FeeRate::from_sat_per_kwu(500),
                contribution: Some(RecordedContribution {
                    added: Sat(10_000),
                    fee: Sat(435),
                }),
                state: signed(Txid::from_byte_array([0x11; 32])),
            }
        );
        assert_eq!(
            encode_splice_in_record(&decoded)[0],
            SPLICE_IN_RECORD_VERSION
        );
    }

    #[test]
    fn a_splice_ins_candidates_round_trip_and_must_be_present_and_distinct() {
        let id = UserSpliceId(7);
        let record = SpliceInRecord {
            user_splice_id: id,
            rate: FeeRate::from_sat_per_kwu(500),
            contribution: None,
            state: SpliceInRecordState::Signed {
                candidates: vec![
                    SpliceInCandidate {
                        txid: Txid::from_byte_array([0x11; 32]),
                        contribution: None,
                    },
                    SpliceInCandidate {
                        txid: Txid::from_byte_array([0x22; 32]),
                        contribution: Some(RecordedContribution {
                            added: Sat(9_000),
                            fee: Sat(900),
                        }),
                    },
                ],
            },
        };
        let encoded = encode_splice_in_record(&record);
        assert_eq!(decode_splice_in_record(id, &encoded), Ok(record));

        // version, rate, absent contribution, state tag, then the count at 11..13.
        let mut none = encoded[..13].to_vec();
        none[11..13].copy_from_slice(&0_u16.to_be_bytes());
        assert_eq!(
            decode_splice_in_record(id, &none),
            Err(RecordDecodeError::NoSpliceCandidate)
        );

        let mut twice = encoded;
        twice[46..78].copy_from_slice(&[0x11; 32]);
        assert_eq!(
            decode_splice_in_record(id, &twice),
            Err(RecordDecodeError::DuplicateSpliceCandidate {
                txid: Txid::from_byte_array([0x11; 32]),
            })
        );
    }

    #[test]
    fn an_undecryptable_splice_in_record_is_counted_beside_its_readable_neighbour() {
        let memory = Arc::new(Memory::default());
        let healthy = kv_with(Arc::clone(&memory));
        let good = SpliceInRecord {
            user_splice_id: tender_ldk_engine::UserSpliceId(1),
            rate: FeeRate::from_sat_per_kwu(500),
            contribution: None,
            state: signed(tender_ldk_engine::bitcoin::Txid::from_byte_array([1; 32])),
        };
        let unreadable = SpliceInRecord {
            user_splice_id: tender_ldk_engine::UserSpliceId(2),
            ..good.clone()
        };
        block_on(async {
            healthy.write_splice_in(&good).await.unwrap();
            healthy.write_splice_in(&unreadable).await.unwrap();
        });
        let kv = kv_failing_key_reads(
            memory,
            SPLICE_INS_SECONDARY,
            Some(user_splice_id_key(unreadable.user_splice_id)),
            io::ErrorKind::InvalidData,
        );

        let listed = block_on(kv.list_splice_ins()).unwrap();
        assert_eq!(listed.records, vec![good.clone()]);
        assert_eq!(listed.undecodable, 1);
    }

    #[test]
    fn undecodable_splice_in_records_are_passed_over_and_never_overwritten_or_deleted() {
        let memory = Arc::new(Memory::default());
        let store = kv_with(Arc::clone(&memory));
        let good_id = UserSpliceId(1);
        let corrupt_id = UserSpliceId(2);
        let future_id = UserSpliceId(3);
        let good = SpliceInRecord {
            user_splice_id: good_id,
            rate: FeeRate::from_sat_per_kwu(500),
            contribution: None,
            state: SpliceInRecordState::Negotiating,
        };

        block_on(async {
            store.write_splice_in(&good).await.unwrap();
            store
                .write(
                    PRIMARY,
                    SPLICE_INS_SECONDARY,
                    &user_splice_id_key(corrupt_id),
                    vec![0],
                )
                .await
                .unwrap();
            store
                .write(
                    PRIMARY,
                    SPLICE_INS_SECONDARY,
                    &user_splice_id_key(future_id),
                    vec![SPLICE_IN_RECORD_VERSION + 1, 1, 2, 3],
                )
                .await
                .unwrap();
            store
                .write(PRIMARY, SPLICE_INS_SECONDARY, "not_hex_key", vec![1])
                .await
                .unwrap();

            let listed = store.list_splice_ins().await.unwrap();
            assert_eq!(listed.records, vec![good.clone()]);
            assert_eq!(listed.undecodable, 3);

            let overwrite = SpliceInRecord {
                user_splice_id: corrupt_id,
                ..good.clone()
            };
            assert!(matches!(
                store.write_splice_in(&overwrite).await,
                Err(KvError::CorruptRecord {
                    secondary,
                    source: RecordDecodeError::UnsupportedVersion { found: 0, known: 2 },
                    ..
                }) if secondary == SPLICE_INS_SECONDARY
            ));
            assert!(matches!(
                store.remove_splice_in(future_id).await,
                Err(KvError::CorruptRecord {
                    secondary,
                    source: RecordDecodeError::UnsupportedVersion { found: 3, known: 2 },
                    ..
                }) if secondary == SPLICE_INS_SECONDARY
            ));

            assert_eq!(
                store
                    .read_optional(
                        PRIMARY,
                        SPLICE_INS_SECONDARY,
                        &user_splice_id_key(corrupt_id)
                    )
                    .await
                    .unwrap(),
                Some(vec![0])
            );
            assert_eq!(
                store
                    .read_optional(
                        PRIMARY,
                        SPLICE_INS_SECONDARY,
                        &user_splice_id_key(future_id)
                    )
                    .await
                    .unwrap(),
                Some(vec![SPLICE_IN_RECORD_VERSION + 1, 1, 2, 3])
            );
        });
    }
}
