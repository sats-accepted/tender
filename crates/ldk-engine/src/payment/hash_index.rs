// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fmt;
use std::num::NonZeroUsize;
use std::ops::Deref;
use std::sync::{Arc, Mutex};

use lightning::io::ErrorKind;
use lightning::ln::channelmanager::PaymentId;
use lightning::util::persist::KVStore;
use lightning_types::payment::PaymentHash;

use crate::data_store::{DataStoreReadError, DataStoreWriteGuard, KeepLeastRecentlyUsed, PeekRead};
use crate::hex_utils;
use crate::io::utils::process_kv_store_reads;
use crate::io::{
    BatchOp, PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE, PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE,
};
use crate::logger::{log_error, LdkLogger, Logger};
use crate::payment::store::StoredPaymentDetails;
use crate::payment::{PaymentDetails, PaymentDirection, PaymentKind, PaymentRecord, PaymentStatus};
use crate::types::{ChannelManager, DynStore, PaymentStore};
use crate::Error;

/// Binary format version for `tender / payment_hashes / <payment_hash_hex>` records.
pub const PAYMENT_HASH_INDEX_RECORD_VERSION: u8 = 1;

/// Bidirectional `payment_hash -> (inbound, outbound)` index entry stored under
/// `tender / payment_hashes / <payment_hash_hex>`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PaymentHashEntry {
    /// Inbound BOLT 11 payment ID (either a pre-claim barrier or a settled claim).
    pub inbound: Option<PaymentId>,
    /// Outbound Lightning payment ID indexed under this payment hash.
    pub outbound: Option<PaymentId>,
}

/// Errors returned when decoding a v1 [`PaymentHashEntry`] fails strict validation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaymentHashEntryDecodeError {
    /// Both `inbound` and `outbound` were `None`; empty entries are never persisted.
    EmptyEntry,
    /// Input buffer was empty.
    EmptyPayload,
    /// Option tag byte was outside `{0, 1}`.
    InvalidOptionTag {
        /// Field name carrying the invalid tag.
        field: &'static str,
        /// Invalid tag byte observed.
        tag: u8,
    },
    /// Input contained unexpected trailing bytes after the `outbound` field.
    TrailingBytes(usize),
    /// Input ended before a full field could be read.
    Truncated {
        /// Field name that ran out of bytes.
        field: &'static str,
    },
    /// Leading format version byte was not [`PAYMENT_HASH_INDEX_RECORD_VERSION`].
    UnsupportedVersion(u8),
}

impl fmt::Display for PaymentHashEntryDecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyEntry => write!(f, "payment hash entry has neither inbound nor outbound id"),
            Self::EmptyPayload => write!(f, "payment hash entry payload is empty"),
            Self::InvalidOptionTag { field, tag } => {
                write!(f, "invalid option tag {tag} for payment hash entry {field}")
            }
            Self::TrailingBytes(n) => write!(f, "payment hash entry has {n} trailing bytes"),
            Self::Truncated { field } => {
                write!(f, "payment hash entry truncated while reading {field}")
            }
            Self::UnsupportedVersion(v) => {
                write!(f, "unsupported payment hash entry version {v}")
            }
        }
    }
}

impl std::error::Error for PaymentHashEntryDecodeError {}

impl PaymentHashEntry {
    /// Returns `true` when neither `inbound` nor `outbound` is populated.
    pub fn is_empty(&self) -> bool {
        self.inbound.is_none() && self.outbound.is_none()
    }

    /// Encodes a non-empty entry into v1 binary format (35 or 67 bytes).
    ///
    /// Returns `None` if both `inbound` and `outbound` are `None` so callers remove the key
    /// instead of persisting an empty entry.
    pub fn encode(&self) -> Option<Vec<u8>> {
        if self.is_empty() {
            return None;
        }
        let len = 3
            + usize::from(self.inbound.is_some()) * 32
            + usize::from(self.outbound.is_some()) * 32;
        let mut out = Vec::with_capacity(len);
        out.push(PAYMENT_HASH_INDEX_RECORD_VERSION);
        encode_opt_id(&mut out, self.inbound);
        encode_opt_id(&mut out, self.outbound);
        Some(out)
    }

    /// Decodes a v1 binary entry, rejecting empty payloads, unknown versions, invalid option tags,
    /// truncated payloads, trailing bytes, and all-`None` entries.
    pub fn decode(bytes: &[u8]) -> Result<Self, PaymentHashEntryDecodeError> {
        let (&version, rest) = bytes
            .split_first()
            .ok_or(PaymentHashEntryDecodeError::EmptyPayload)?;
        if version != PAYMENT_HASH_INDEX_RECORD_VERSION {
            return Err(PaymentHashEntryDecodeError::UnsupportedVersion(version));
        }
        let (inbound, rest) = decode_opt_id(rest, "inbound")?;
        let (outbound, rest) = decode_opt_id(rest, "outbound")?;
        if !rest.is_empty() {
            return Err(PaymentHashEntryDecodeError::TrailingBytes(rest.len()));
        }
        let entry = Self { inbound, outbound };
        if entry.is_empty() {
            return Err(PaymentHashEntryDecodeError::EmptyEntry);
        }
        Ok(entry)
    }
}

fn encode_opt_id(out: &mut Vec<u8>, id: Option<PaymentId>) {
    match id {
        None => out.push(0),
        Some(id) => {
            out.push(1);
            out.extend_from_slice(&id.0);
        }
    }
}

fn decode_opt_id<'a>(
    bytes: &'a [u8],
    field: &'static str,
) -> Result<(Option<PaymentId>, &'a [u8]), PaymentHashEntryDecodeError> {
    let (&tag, rest) = bytes
        .split_first()
        .ok_or(PaymentHashEntryDecodeError::Truncated { field })?;
    match tag {
        0 => Ok((None, rest)),
        1 => {
            if rest.len() < 32 {
                return Err(PaymentHashEntryDecodeError::Truncated { field });
            }
            let (raw, tail) = rest.split_at(32);
            let mut id = [0u8; 32];
            id.copy_from_slice(raw);
            Ok((Some(PaymentId(id)), tail))
        }
        other => Err(PaymentHashEntryDecodeError::InvalidOptionTag { field, tag: other }),
    }
}

/// Result of looking up Lightning payment state for a single payment hash.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaymentHashLookup {
    /// Whether an inbound payment record (or active inbound claim) exists for this hash.
    pub has_inbound: bool,
    /// The outbound Lightning payment record indexed under this hash, if any.
    pub outbound: Option<PaymentRecord>,
}

/// The result of looking up an inbound BOLT11 payment by its payment hash via
/// [`Node::inbound_payment_by_hash`].
///
/// [`Node::inbound_payment_by_hash`]: crate::Node::inbound_payment_by_hash
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InboundPaymentLookup {
    /// A qualifying inbound BOLT11 payment for this hash has been claimed and persisted as
    /// [`PaymentStatus::Succeeded`].
    Claimed {
        /// The persisted payment details.
        details: PaymentDetails,
    },
    /// An inbound claim for this hash is currently in progress: `ChannelManager` still tracks a
    /// pending inbound HTLC, claim, or queued claim event before the payment record reaches
    /// [`PaymentStatus::Succeeded`].
    ClaimInProgress {
        /// The payment ID from the pre-claim barrier, or `None` when an inbound HTLC arrived in
        /// `ChannelManager` before a barrier was written.
        payment_id: Option<PaymentId>,
    },
    /// No claimed inbound BOLT11 payment, active barrier, or pending LDK inbound claim exists for
    /// this hash.
    None,
}

/// What a lookup found under `claim_lock`, before it writes anything.
enum LockedLookup {
    Answer(InboundPaymentLookup),
    /// The hash's entry, whose inbound id no claim stands behind.
    StaleBarrier(PaymentHashEntry),
}

/// The result for one payment hash in [`Node::inbound_payments_by_hash`].
///
/// [`Node::inbound_payments_by_hash`]: crate::Node::inbound_payments_by_hash
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InboundPaymentBatchItem {
    /// The index entry or a payment record checked for this hash could not be decrypted or
    /// decoded (matching [`Error::CorruptPaymentRecord`] on [`Node::inbound_payment_by_hash`]).
    ///
    /// [`Node::inbound_payment_by_hash`]: crate::Node::inbound_payment_by_hash
    CorruptRecord,
    /// The lookup succeeded for this payment hash.
    Lookup(InboundPaymentLookup),
}

pub(crate) fn is_qualifying_inbound_bolt11_claim(
    payment: &PaymentDetails,
    payment_hash: &PaymentHash,
) -> bool {
    payment.direction == PaymentDirection::Inbound
        && payment.status == PaymentStatus::Succeeded
        && matches!(payment.kind, PaymentKind::Bolt11 { hash, .. } if hash == *payment_hash)
}

struct HashLruCache {
    capacity: NonZeroUsize,
    entries: HashMap<PaymentHash, (PaymentHashEntry, u64)>,
    recency: BTreeMap<u64, PaymentHash>,
    next_seq: u64,
}

impl HashLruCache {
    fn new(capacity: NonZeroUsize) -> Self {
        Self {
            capacity,
            entries: HashMap::new(),
            recency: BTreeMap::new(),
            next_seq: 0,
        }
    }

    fn take_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq += 1;
        seq
    }

    fn get(&mut self, hash: &PaymentHash) -> Option<PaymentHashEntry> {
        let seq = self.take_seq();
        let (entry_val, prev_seq) = {
            let entry = self.entries.get_mut(hash)?;
            let prev_seq = entry.1;
            entry.1 = seq;
            (entry.0, prev_seq)
        };
        self.recency.remove(&prev_seq);
        self.recency.insert(seq, *hash);
        Some(entry_val)
    }

    /// Like [`Self::get`], without marking the entry as used.
    fn peek(&self, hash: &PaymentHash) -> Option<PaymentHashEntry> {
        self.entries.get(hash).map(|&(entry, _)| entry)
    }

    fn insert(&mut self, hash: PaymentHash, entry: PaymentHashEntry) {
        debug_assert!(!entry.is_empty());
        let seq = self.take_seq();
        if let Some((_, prev_seq)) = self.entries.insert(hash, (entry, seq)) {
            self.recency.remove(&prev_seq);
        }
        self.recency.insert(seq, hash);

        while self.entries.len() > self.capacity.get() {
            let Some((_, evicted_hash)) = self.recency.pop_first() else {
                break;
            };
            self.entries.remove(&evicted_hash);
        }
    }

    fn remove(&mut self, hash: &PaymentHash) {
        if let Some((_, seq)) = self.entries.remove(hash) {
            self.recency.remove(&seq);
        }
    }
}

/// Whether the index names a send at `later` in place of the other send of its hash at `indexed`.
pub fn replaces_indexed_send(indexed: PaymentStatus, later: PaymentStatus) -> bool {
    match indexed {
        PaymentStatus::Failed => true,
        PaymentStatus::Pending => later != PaymentStatus::Failed,
        PaymentStatus::Succeeded => false,
    }
}

/// The payment records that can show `payment_hash` as claimed, in the order they are decisive.
fn claim_candidates(
    payment_hash: &PaymentHash,
    indexed_id: Option<PaymentId>,
) -> impl Iterator<Item = PaymentId> {
    let legacy_id = PaymentId(payment_hash.0);
    indexed_id
        .into_iter()
        .chain((indexed_id != Some(legacy_id)).then_some(legacy_id))
}

/// Decides one hash from reads taken under `claim_lock`. `payments` must hold every one of its
/// [`claim_candidates`].
fn classify_locked_reads<F: Fn(&PaymentHash) -> bool>(
    payment_hash: &PaymentHash,
    indexed_id: Option<PaymentId>,
    payments: &HashMap<PaymentId, PeekRead<PaymentDetails>>,
    has_pending_inbound_payment: &F,
) -> InboundPaymentBatchItem {
    for id in claim_candidates(payment_hash, indexed_id) {
        match &payments[&id] {
            PeekRead::Corrupt => return InboundPaymentBatchItem::CorruptRecord,
            PeekRead::Found(details)
                if is_qualifying_inbound_bolt11_claim(details, payment_hash) =>
            {
                let details = details.clone();
                return InboundPaymentBatchItem::Lookup(InboundPaymentLookup::Claimed { details });
            }
            PeekRead::Found(_) | PeekRead::Absent => {}
        }
    }

    InboundPaymentBatchItem::Lookup(if has_pending_inbound_payment(payment_hash) {
        InboundPaymentLookup::ClaimInProgress {
            payment_id: indexed_id,
        }
    } else {
        InboundPaymentLookup::None
    })
}

/// Persistent `payment_hash -> (inbound, outbound)` index and pre-`claim_funds` barrier stored under
/// `tender / payment_hashes / <payment_hash_hex>`, backed by a bounded LRU cache and serialized by
/// `claim_lock`.
pub(crate) struct PaymentHashIndex {
    kv_store: Arc<DynStore>,
    cache: Mutex<HashLruCache>,
    // Lock order: `claim_lock` -> `lightning_store.mutation_lock` -> `tombstones.mutation_lock`
    // -> `reservation_index.mutation_lock` -> `ChannelManager`.
    claim_lock: tokio::sync::Mutex<()>,
    #[cfg(test)]
    lock_requests: std::sync::atomic::AtomicUsize,
    logger: Arc<Logger>,
}

impl PaymentHashIndex {
    pub(crate) fn new(
        kv_store: Arc<DynStore>,
        capacity: NonZeroUsize,
        logger: Arc<Logger>,
    ) -> Self {
        Self {
            kv_store,
            cache: Mutex::new(HashLruCache::new(capacity)),
            claim_lock: tokio::sync::Mutex::new(()),
            #[cfg(test)]
            lock_requests: std::sync::atomic::AtomicUsize::new(0),
            logger,
        }
    }

    pub(crate) async fn lock_claim(&self) -> tokio::sync::MutexGuard<'_, ()> {
        #[cfg(test)]
        self.lock_requests
            .fetch_add(1, std::sync::atomic::Ordering::Release);
        self.claim_lock.lock().await
    }

    #[cfg(test)]
    pub(crate) fn lock_requests(&self) -> usize {
        self.lock_requests
            .load(std::sync::atomic::Ordering::Acquire)
    }

    /// Evicts `payment_hash` from the LRU cache before executing an atomic `write_batch`.
    pub(crate) fn pre_evict(&self, payment_hash: &PaymentHash) {
        self.cache.lock().expect("lock").remove(payment_hash);
    }

    /// Updates the LRU cache after an atomic `write_batch` returns `Ok(())`.
    pub(crate) fn commit_entry(&self, payment_hash: PaymentHash, entry: Option<PaymentHashEntry>) {
        let mut cache = self.cache.lock().expect("lock");
        match entry {
            Some(entry) if !entry.is_empty() => cache.insert(payment_hash, entry),
            _ => cache.remove(&payment_hash),
        }
    }

    /// Builds the `BatchOp` for persisting or removing `entry` at `payment_hash`.
    pub(crate) fn entry_op(
        payment_hash: &PaymentHash,
        entry: Option<&PaymentHashEntry>,
    ) -> BatchOp {
        let key = hex_utils::to_string(&payment_hash.0);
        match entry.and_then(PaymentHashEntry::encode) {
            Some(buf) => BatchOp::Put {
                primary_namespace: PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE.to_string(),
                secondary_namespace: PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE.to_string(),
                key,
                buf,
            },
            None => BatchOp::Remove {
                primary_namespace: PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE.to_string(),
                secondary_namespace: PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE.to_string(),
                key,
            },
        }
    }

    pub(crate) async fn get_locked(
        &self,
        _claim_guard: &tokio::sync::MutexGuard<'_, ()>,
        payment_hash: &PaymentHash,
    ) -> Result<Option<PaymentHashEntry>, DataStoreReadError> {
        if let Some(entry) = self.cache.lock().expect("lock").get(payment_hash) {
            return Ok(Some(entry));
        }

        let key = hex_utils::to_string(&payment_hash.0);
        let bytes = match KVStore::read(
            &*self.kv_store,
            PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE,
            PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE,
            &key,
        )
        .await
        {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                log_error!(
                    self.logger,
                    "Failed to read payment hash index key {}/{}/{}: {}",
                    PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE,
                    PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE,
                    key,
                    e
                );
                return Err(DataStoreReadError::from_io_error_kind(e.kind()));
            }
        };

        let entry = PaymentHashEntry::decode(&bytes).map_err(|e| {
            log_error!(
                self.logger,
                "Malformed payment hash index value for {}/{}/{}: {}",
                PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE,
                PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE,
                key,
                e
            );
            DataStoreReadError::Corrupt
        })?;
        self.cache
            .lock()
            .expect("lock")
            .insert(*payment_hash, entry);
        Ok(Some(entry))
    }

    /// Reads the entries for `hashes` concurrently without filling the cache or touching its
    /// recency, and without requiring `claim_lock`.
    async fn peek_many(
        &self,
        hashes: &[PaymentHash],
    ) -> Result<HashMap<PaymentHash, PeekRead<PaymentHashEntry>>, Error> {
        let mut seen = HashSet::with_capacity(hashes.len());
        let unique_hashes: Vec<PaymentHash> = hashes
            .iter()
            .copied()
            .filter(|hash| seen.insert(*hash))
            .collect();

        let mut slots: Vec<PeekRead<PaymentHashEntry>> = Vec::with_capacity(unique_hashes.len());
        let mut missing = Vec::new();
        {
            let locked_cache = self.cache.lock().expect("lock");
            for (idx, hash) in unique_hashes.iter().enumerate() {
                match locked_cache.peek(hash) {
                    Some(entry) => slots.push(PeekRead::Found(entry)),
                    None => {
                        // Also the placeholder for a slot the reads below overwrite.
                        slots.push(PeekRead::Absent);
                        missing.push((idx, hex_utils::to_string(&hash.0)));
                    }
                }
            }
        }

        process_kv_store_reads(
            &*self.kv_store,
            PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE,
            PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE,
            missing,
            |idx: usize, key, read_res| {
                slots[idx] = match read_res {
                    Ok(bytes) => match PaymentHashEntry::decode(&bytes) {
                        Ok(entry) => PeekRead::Found(entry),
                        Err(e) => {
                            log_error!(
                                self.logger,
                                "Malformed payment hash index value for {}/{}/{}: {}",
                                PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE,
                                PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE,
                                key,
                                e
                            );
                            PeekRead::Corrupt
                        }
                    },
                    Err(e) if e.kind() == ErrorKind::NotFound => PeekRead::Absent,
                    Err(e) => {
                        log_error!(
                            self.logger,
                            "Failed to read payment hash index key {}/{}/{}: {}",
                            PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE,
                            PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE,
                            key,
                            e
                        );
                        match DataStoreReadError::from_io_error_kind(e.kind()) {
                            DataStoreReadError::Corrupt => PeekRead::Corrupt,
                            DataStoreReadError::PersistenceFailed => {
                                return Err(Error::PersistenceFailed);
                            }
                        }
                    }
                };
                Ok(())
            },
            |e| {
                log_error!(
                    self.logger,
                    "Failed to join payment hash index read task: {}",
                    e
                );
                Error::PersistenceFailed
            },
        )
        .await?;

        Ok(unique_hashes.into_iter().zip(slots).collect())
    }

    async fn write_entry_locked(
        &self,
        _claim_guard: &tokio::sync::MutexGuard<'_, ()>,
        payment_hash: &PaymentHash,
        entry: Option<PaymentHashEntry>,
    ) -> Result<(), Error> {
        // Evict before writing so an ambiguous store error forces the next read through to KVStore.
        self.pre_evict(payment_hash);
        let key = hex_utils::to_string(&payment_hash.0);
        match entry.and_then(|e| e.encode().map(|buf| (e, buf))) {
            Some((entry, buf)) => {
                KVStore::write(
                    &*self.kv_store,
                    PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE,
                    PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE,
                    &key,
                    buf,
                )
                .await
                .map_err(|e| {
                    log_error!(
                        self.logger,
                        "Failed to persist payment hash index key {}/{}/{}: {}",
                        PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE,
                        PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE,
                        key,
                        e
                    );
                    Error::PersistenceFailed
                })?;
                self.commit_entry(*payment_hash, Some(entry));
            }
            None => {
                KVStore::remove(
                    &*self.kv_store,
                    PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE,
                    PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE,
                    &key,
                    false,
                )
                .await
                .map_err(|e| {
                    log_error!(
                        self.logger,
                        "Failed to remove payment hash index key {}/{}/{}: {}",
                        PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE,
                        PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE,
                        key,
                        e
                    );
                    Error::PersistenceFailed
                })?;
            }
        }
        Ok(())
    }

    /// Computes whether `entry.inbound` should be updated to `Some(payment_id)` while preserving
    /// `entry.outbound` and never clobbering an already-qualifying `Claimed` BOLT 11 record.
    pub(crate) async fn plan_inbound_update_with_guard<L: Deref>(
        &self,
        claim_guard: &tokio::sync::MutexGuard<'_, ()>,
        payment_guard: &DataStoreWriteGuard<'_, StoredPaymentDetails, L, KeepLeastRecentlyUsed>,
        payment_hash: &PaymentHash,
        payment_id: PaymentId,
    ) -> Result<Option<PaymentHashEntry>, Error>
    where
        L::Target: LdkLogger,
    {
        let existing = self
            .get_locked(claim_guard, payment_hash)
            .await
            .map_err(DataStoreReadError::into_persistence_error)?;
        if let Some(existing_id) = existing.and_then(|e| e.inbound) {
            if existing_id == payment_id {
                return Ok(None);
            }
            if let Some(stored) = payment_guard
                .lookup(&existing_id)
                .await
                .map_err(DataStoreReadError::into_persistence_error)?
            {
                if is_qualifying_inbound_bolt11_claim(&stored.details, payment_hash) {
                    return Ok(None);
                }
            }
        }
        Ok(Some(PaymentHashEntry {
            inbound: Some(payment_id),
            outbound: existing.and_then(|e| e.outbound),
        }))
    }

    /// Whether `indexed`, the record the outbound half of `payment_hash`'s entry names, is a send.
    ///
    /// # Errors
    ///
    /// [`Error::CorruptPaymentRecord`] if it is the send of another hash: the send the entry should
    /// name could be paid again.
    pub(crate) fn names_send(
        &self,
        payment_hash: &PaymentHash,
        indexed: &PaymentDetails,
    ) -> Result<bool, Error> {
        if indexed.direction != PaymentDirection::Outbound || !indexed.kind.is_lightning_payment() {
            return Ok(false);
        }
        let recorded = indexed.kind.payment_hash();
        if recorded != Some(*payment_hash) {
            log_error!(
                self.logger,
                "Payment hash index entry {} names send {} of payment hash {:?}",
                payment_hash,
                indexed.id,
                recorded
            );
            return Err(Error::CorruptPaymentRecord);
        }
        Ok(true)
    }

    /// Computes whether `entry.outbound` should be updated to `Some(record_id)`, a send now at
    /// `status`, while preserving `entry.inbound` and any other send [`replaces_indexed_send`]
    /// keeps.
    pub(crate) async fn plan_outbound_update_with_guard<L: Deref>(
        &self,
        claim_guard: &tokio::sync::MutexGuard<'_, ()>,
        payment_guard: &DataStoreWriteGuard<'_, StoredPaymentDetails, L, KeepLeastRecentlyUsed>,
        payment_hash: &PaymentHash,
        record_id: PaymentId,
        status: PaymentStatus,
    ) -> Result<Option<PaymentHashEntry>, Error>
    where
        L::Target: LdkLogger,
    {
        let existing = self
            .get_locked(claim_guard, payment_hash)
            .await
            .map_err(DataStoreReadError::into_persistence_error)?;
        if let Some(existing_id) = existing.and_then(|e| e.outbound) {
            if existing_id == record_id {
                return Ok(None);
            }
            if let Some(stored) = payment_guard
                .lookup(&existing_id)
                .await
                .map_err(DataStoreReadError::into_persistence_error)?
            {
                if self.names_send(payment_hash, &stored.details)?
                    && !replaces_indexed_send(stored.details.status, status)
                {
                    return Ok(None);
                }
            }
        }
        Ok(Some(PaymentHashEntry {
            inbound: existing.and_then(|e| e.inbound),
            outbound: Some(record_id),
        }))
    }

    /// Plans a partial clear of `entry.inbound` or `entry.outbound` when `payment_id` is removed.
    ///
    /// Returns `Ok(None)` when the index entry does not point to `payment_id` in `direction`,
    /// `Ok(Some(Some(updated)))` to persist a reduced entry, or `Ok(Some(None))` to remove the key.
    pub(crate) async fn plan_partial_remove_locked(
        &self,
        claim_guard: &tokio::sync::MutexGuard<'_, ()>,
        payment_hash: &PaymentHash,
        direction: PaymentDirection,
        payment_id: PaymentId,
    ) -> Result<Option<Option<PaymentHashEntry>>, Error> {
        let Some(mut entry) = self
            .get_locked(claim_guard, payment_hash)
            .await
            .map_err(DataStoreReadError::into_persistence_error)?
        else {
            return Ok(None);
        };
        let changed = match direction {
            PaymentDirection::Inbound => {
                if entry.inbound == Some(payment_id) {
                    entry.inbound = None;
                    true
                } else {
                    false
                }
            }
            PaymentDirection::Outbound => {
                if entry.outbound == Some(payment_id) {
                    entry.outbound = None;
                    true
                } else {
                    false
                }
            }
        };
        if !changed {
            return Ok(None);
        }
        Ok(Some((!entry.is_empty()).then_some(entry)))
    }

    pub(crate) async fn record_if_not_claimed_locked(
        &self,
        claim_guard: &tokio::sync::MutexGuard<'_, ()>,
        payment_store: &PaymentStore,
        payment_hash: &PaymentHash,
        payment_id: PaymentId,
    ) -> Result<(), Error> {
        let existing = self
            .get_locked(claim_guard, payment_hash)
            .await
            .map_err(DataStoreReadError::into_persistence_error)?;
        if let Some(existing_id) = existing.and_then(|e| e.inbound) {
            if existing_id == payment_id {
                return Ok(());
            }
            if let Some(existing_payment) = payment_store.get(&existing_id).await? {
                if is_qualifying_inbound_bolt11_claim(&existing_payment, payment_hash) {
                    return Ok(());
                }
            }
        }
        let updated = PaymentHashEntry {
            inbound: Some(payment_id),
            outbound: existing.and_then(|e| e.outbound),
        };
        self.write_entry_locked(claim_guard, payment_hash, Some(updated))
            .await
    }

    /// [`Self::lookup`] without its write: `None` if a stale barrier has to be cleared first.
    pub(crate) async fn lookup_read_only(
        &self,
        payment_store: &PaymentStore,
        channel_manager: &ChannelManager,
        payment_hash: &PaymentHash,
    ) -> Result<Option<InboundPaymentLookup>, Error> {
        let claim_guard = self.lock_claim().await;
        let read = self
            .read_locked(&claim_guard, payment_store, payment_hash, || {
                channel_manager.has_pending_inbound_payment(payment_hash)
            })
            .await?;
        Ok(match read {
            LockedLookup::Answer(lookup) => Some(lookup),
            LockedLookup::StaleBarrier(_) => None,
        })
    }

    /// Looks `payment_hash` up and clears a stale barrier. Dropping it mid-write freezes a VSS
    /// store's money state, so a caller that can be cancelled runs it on a task of its own.
    pub(crate) async fn lookup(
        &self,
        payment_store: &PaymentStore,
        channel_manager: &ChannelManager,
        payment_hash: &PaymentHash,
    ) -> Result<InboundPaymentLookup, Error> {
        self.lookup_with_pending_check(payment_store, payment_hash, || {
            channel_manager.has_pending_inbound_payment(payment_hash)
        })
        .await
    }

    pub(crate) async fn lookup_with_pending_check<F>(
        &self,
        payment_store: &PaymentStore,
        payment_hash: &PaymentHash,
        has_pending_inbound_payment: F,
    ) -> Result<InboundPaymentLookup, Error>
    where
        F: FnOnce() -> bool,
    {
        let claim_guard = self.lock_claim().await;
        match self
            .read_locked(
                &claim_guard,
                payment_store,
                payment_hash,
                has_pending_inbound_payment,
            )
            .await?
        {
            LockedLookup::Answer(lookup) => Ok(lookup),
            LockedLookup::StaleBarrier(mut entry) => {
                entry.inbound = None;
                let next = (!entry.is_empty()).then_some(entry);
                self.write_entry_locked(&claim_guard, payment_hash, next)
                    .await?;
                Ok(InboundPaymentLookup::None)
            }
        }
    }

    async fn read_locked<F>(
        &self,
        claim_guard: &tokio::sync::MutexGuard<'_, ()>,
        payment_store: &PaymentStore,
        payment_hash: &PaymentHash,
        has_pending_inbound_payment: F,
    ) -> Result<LockedLookup, Error>
    where
        F: FnOnce() -> bool,
    {
        let entry = self
            .get_locked(claim_guard, payment_hash)
            .await
            .map_err(DataStoreReadError::into_payment_error)?;
        let indexed_id = entry.and_then(|e| e.inbound);
        if let Some(id) = indexed_id {
            if let Some(details) = payment_store
                .get_classified(&id)
                .await
                .map_err(DataStoreReadError::into_payment_error)?
            {
                if is_qualifying_inbound_bolt11_claim(&details, payment_hash) {
                    let claimed = InboundPaymentLookup::Claimed { details };
                    return Ok(LockedLookup::Answer(claimed));
                }
            }
        }

        let legacy_id = PaymentId(payment_hash.0);
        if indexed_id != Some(legacy_id) {
            if let Some(details) = payment_store
                .get_classified(&legacy_id)
                .await
                .map_err(DataStoreReadError::into_payment_error)?
            {
                if is_qualifying_inbound_bolt11_claim(&details, payment_hash) {
                    let claimed = InboundPaymentLookup::Claimed { details };
                    return Ok(LockedLookup::Answer(claimed));
                }
            }
        }

        if has_pending_inbound_payment() {
            return Ok(LockedLookup::Answer(
                InboundPaymentLookup::ClaimInProgress {
                    payment_id: indexed_id,
                },
            ));
        }

        Ok(match entry.filter(|entry| entry.inbound.is_some()) {
            None => LockedLookup::Answer(InboundPaymentLookup::None),
            Some(entry) => LockedLookup::StaleBarrier(entry),
        })
    }

    /// The read-only, batched form of [`Self::lookup`]: returns one item per element of
    /// `payment_hashes`, in order, and leaves dangling barriers in place.
    pub(crate) async fn lookup_many(
        &self,
        payment_store: &PaymentStore,
        channel_manager: &ChannelManager,
        payment_hashes: &[PaymentHash],
    ) -> Result<Vec<InboundPaymentBatchItem>, Error> {
        self.lookup_many_with_pending_check(payment_store, payment_hashes, |hash| {
            channel_manager.has_pending_inbound_payment(hash)
        })
        .await
    }

    async fn lookup_many_with_pending_check<F>(
        &self,
        payment_store: &PaymentStore,
        payment_hashes: &[PaymentHash],
        has_pending_inbound_payment: F,
    ) -> Result<Vec<InboundPaymentBatchItem>, Error>
    where
        F: Fn(&PaymentHash) -> bool,
    {
        if payment_hashes.is_empty() {
            return Ok(Vec::new());
        }

        // Without `claim_lock` only `Claimed` can be concluded: a record seen as claimed did
        // qualify during this call, while any miss may predate an in-progress claim.
        let index_reads = self.peek_many(payment_hashes).await?;
        let indexed_ids: Vec<PaymentId> = index_reads
            .values()
            .filter_map(|read| match read {
                PeekRead::Found(entry) => entry.inbound,
                PeekRead::Absent | PeekRead::Corrupt => None,
            })
            .collect();
        let payment_reads = payment_store.peek_many_classified(&indexed_ids).await?;

        let mut resolved = HashMap::with_capacity(index_reads.len());
        let mut unresolved = Vec::new();
        for (hash, index_read) in index_reads {
            let claimed = match index_read {
                PeekRead::Found(PaymentHashEntry {
                    inbound: Some(id), ..
                }) => match &payment_reads[&id] {
                    PeekRead::Found(details)
                        if is_qualifying_inbound_bolt11_claim(details, &hash) =>
                    {
                        Some(details.clone())
                    }
                    PeekRead::Found(_) | PeekRead::Absent | PeekRead::Corrupt => None,
                },
                PeekRead::Found(PaymentHashEntry { inbound: None, .. })
                | PeekRead::Absent
                | PeekRead::Corrupt => None,
            };
            match claimed {
                Some(details) => {
                    let lookup = InboundPaymentLookup::Claimed { details };
                    resolved.insert(hash, InboundPaymentBatchItem::Lookup(lookup));
                }
                None => unresolved.push(hash),
            }
        }

        if !unresolved.is_empty() {
            // Every read below is fresh: a claim may have landed since the reads above.
            let _claim_guard = self.lock_claim().await;
            let index_reads = self.peek_many(&unresolved).await?;

            let mut indexed = Vec::with_capacity(unresolved.len());
            for (hash, index_read) in index_reads {
                match index_read {
                    PeekRead::Found(entry) => indexed.push((hash, entry.inbound)),
                    PeekRead::Absent => indexed.push((hash, None)),
                    PeekRead::Corrupt => {
                        resolved.insert(hash, InboundPaymentBatchItem::CorruptRecord);
                    }
                }
            }

            let candidate_ids: Vec<PaymentId> = indexed
                .iter()
                .flat_map(|(hash, id)| claim_candidates(hash, *id))
                .collect();
            let payment_reads = payment_store.peek_many_classified(&candidate_ids).await?;
            for (hash, indexed_id) in indexed {
                let item = classify_locked_reads(
                    &hash,
                    indexed_id,
                    &payment_reads,
                    &has_pending_inbound_payment,
                );
                resolved.insert(hash, item);
            }
        }

        Ok(payment_hashes
            .iter()
            .map(|hash| resolved[hash].clone())
            .collect())
    }

    pub(crate) async fn lookup_payment_by_hash(
        &self,
        payment_store: &PaymentStore,
        channel_manager: &ChannelManager,
        payment_hash: &PaymentHash,
    ) -> Result<PaymentHashLookup, Error> {
        self.lookup_payment_by_hash_with_pending_check(payment_store, payment_hash, || {
            channel_manager.has_pending_inbound_payment(payment_hash)
        })
        .await
    }

    pub(crate) async fn lookup_payment_by_hash_with_pending_check<F>(
        &self,
        payment_store: &PaymentStore,
        payment_hash: &PaymentHash,
        has_pending_inbound_payment: F,
    ) -> Result<PaymentHashLookup, Error>
    where
        F: FnOnce() -> bool,
    {
        let claim_guard = self.lock_claim().await;
        let entry = self
            .get_locked(&claim_guard, payment_hash)
            .await
            .map_err(DataStoreReadError::into_payment_error)?;
        let legacy_id = PaymentId(payment_hash.0);
        let mut legacy_cache: Option<Option<StoredPaymentDetails>> = None;

        let outbound_stored = match entry.and_then(|e| e.outbound) {
            None => {
                let stored = payment_store
                    .get_stored_classified(&legacy_id)
                    .await
                    .map_err(DataStoreReadError::into_payment_error)?;
                legacy_cache = Some(stored.clone());
                stored
            }
            Some(out_id) => {
                let stored = payment_store
                    .get_stored_classified(&out_id)
                    .await
                    .map_err(DataStoreReadError::into_payment_error)?;
                if out_id == legacy_id {
                    legacy_cache = Some(stored.clone());
                }
                stored
            }
        };
        let outbound = match outbound_stored {
            Some(stored) if self.names_send(payment_hash, &stored.details)? => {
                Some(PaymentRecord::from(stored))
            }
            _ => None,
        };

        let mut has_inbound = false;
        if let Some(in_id) = entry.and_then(|e| e.inbound) {
            let stored = if in_id == legacy_id {
                match legacy_cache.as_ref() {
                    None => {
                        let s = payment_store
                            .get_stored_classified(&legacy_id)
                            .await
                            .map_err(DataStoreReadError::into_payment_error)?;
                        legacy_cache = Some(s.clone());
                        s
                    }
                    Some(cached) => cached.clone(),
                }
            } else {
                payment_store
                    .get_stored_classified(&in_id)
                    .await
                    .map_err(DataStoreReadError::into_payment_error)?
            };
            if stored.is_some_and(|s| s.details.direction == PaymentDirection::Inbound) {
                has_inbound = true;
            }
        }

        if !has_inbound && has_pending_inbound_payment() {
            has_inbound = true;
        }

        if !has_inbound {
            let legacy = match legacy_cache {
                None => payment_store
                    .get_stored_classified(&legacy_id)
                    .await
                    .map_err(DataStoreReadError::into_payment_error)?,
                Some(cached) => cached,
            };
            if legacy.is_some_and(|s| s.details.direction == PaymentDirection::Inbound) {
                has_inbound = true;
            }
        }

        Ok(PaymentHashLookup {
            has_inbound,
            outbound,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use lightning::io;
    use lightning::util::persist::{PageToken, PaginatedKVStore, PaginatedListResponse};
    use lightning_types::payment::PaymentPreimage;
    use tokio::sync::Notify;

    use super::*;
    use crate::fail_stop::{FailStopCell, FailStopOperation};
    use crate::io::test_utils::InMemoryStore;
    use crate::io::{
        LIGHTNING_PAYMENT_PERSISTENCE_PRIMARY_NAMESPACE,
        LIGHTNING_PAYMENT_PERSISTENCE_SECONDARY_NAMESPACE,
    };
    use crate::payment::tombstone::OUTBOUND_TOMBSTONES_PRIMARY_NAMESPACE;
    use crate::types::DynStoreWrapper;

    fn test_stores() -> (Arc<DynStore>, Arc<PaymentStore>, Arc<PaymentHashIndex>) {
        let logger = Arc::new(Logger::new_log_facade());
        let kv_store: Arc<DynStore> = Arc::new(DynStoreWrapper(InMemoryStore::new()));
        let payment_store = Arc::new(PaymentStore::new(
            Vec::new(),
            KeepLeastRecentlyUsed::new(NonZeroUsize::new(16).unwrap()),
            LIGHTNING_PAYMENT_PERSISTENCE_PRIMARY_NAMESPACE.to_string(),
            LIGHTNING_PAYMENT_PERSISTENCE_SECONDARY_NAMESPACE.to_string(),
            Arc::clone(&kv_store),
            Arc::clone(&logger),
        ));
        let hash_index = Arc::new(PaymentHashIndex::new(
            Arc::clone(&kv_store),
            NonZeroUsize::new(16).unwrap(),
            logger,
        ));
        (kv_store, payment_store, hash_index)
    }

    fn bolt11(
        id: PaymentId,
        hash: PaymentHash,
        direction: PaymentDirection,
        status: PaymentStatus,
    ) -> PaymentDetails {
        PaymentDetails {
            id,
            kind: PaymentKind::Bolt11 {
                hash,
                preimage: None,
                secret: None,
                counterparty_skimmed_fee_msat: None,
            },
            amount_msat: Some(25_000),
            fee_paid_msat: None,
            direction,
            status,
            latest_update_timestamp: 1_700_000_000,
        }
    }

    #[test]
    fn payment_hash_entry_v1_round_trips_exact_sizes() {
        let in_id = PaymentId([0x11; 32]);
        let out_id = PaymentId([0x22; 32]);

        let inbound_only = PaymentHashEntry {
            inbound: Some(in_id),
            outbound: None,
        };
        let encoded_in = inbound_only.encode().expect("non-empty");
        assert_eq!(encoded_in.len(), 35);
        assert_eq!(encoded_in[0], PAYMENT_HASH_INDEX_RECORD_VERSION);
        assert_eq!(PaymentHashEntry::decode(&encoded_in), Ok(inbound_only));

        let outbound_only = PaymentHashEntry {
            inbound: None,
            outbound: Some(out_id),
        };
        let encoded_out = outbound_only.encode().expect("non-empty");
        assert_eq!(encoded_out.len(), 35);
        assert_eq!(PaymentHashEntry::decode(&encoded_out), Ok(outbound_only));

        let both = PaymentHashEntry {
            inbound: Some(in_id),
            outbound: Some(out_id),
        };
        let encoded_both = both.encode().expect("non-empty");
        assert_eq!(encoded_both.len(), 67);
        assert_eq!(PaymentHashEntry::decode(&encoded_both), Ok(both));

        let empty = PaymentHashEntry::default();
        assert!(empty.is_empty());
        assert_eq!(empty.encode(), None);
    }

    #[test]
    fn payment_hash_entry_v1_rejects_corrupt_inputs() {
        assert_eq!(
            PaymentHashEntry::decode(&[]),
            Err(PaymentHashEntryDecodeError::EmptyPayload)
        );
        assert_eq!(
            PaymentHashEntry::decode(&[0, 0, 0]),
            Err(PaymentHashEntryDecodeError::UnsupportedVersion(0))
        );
        assert_eq!(
            PaymentHashEntry::decode(&[2, 0, 0]),
            Err(PaymentHashEntryDecodeError::UnsupportedVersion(2))
        );
        assert_eq!(
            PaymentHashEntry::decode(&[1, 0, 0]),
            Err(PaymentHashEntryDecodeError::EmptyEntry)
        );
        assert_eq!(
            PaymentHashEntry::decode(&[1, 2, 0]),
            Err(PaymentHashEntryDecodeError::InvalidOptionTag {
                field: "inbound",
                tag: 2,
            })
        );
        assert_eq!(
            PaymentHashEntry::decode(&[1, 0, 3]),
            Err(PaymentHashEntryDecodeError::InvalidOptionTag {
                field: "outbound",
                tag: 3,
            })
        );
        assert_eq!(
            PaymentHashEntry::decode(&[1]),
            Err(PaymentHashEntryDecodeError::Truncated { field: "inbound" })
        );
        let mut trunc_in = vec![1, 1];
        trunc_in.extend_from_slice(&[0xaa; 31]);
        assert_eq!(
            PaymentHashEntry::decode(&trunc_in),
            Err(PaymentHashEntryDecodeError::Truncated { field: "inbound" })
        );
        assert_eq!(
            PaymentHashEntry::decode(&[1, 0]),
            Err(PaymentHashEntryDecodeError::Truncated { field: "outbound" })
        );
        let mut trunc_out = vec![1, 0, 1];
        trunc_out.extend_from_slice(&[0xbb; 31]);
        assert_eq!(
            PaymentHashEntry::decode(&trunc_out),
            Err(PaymentHashEntryDecodeError::Truncated { field: "outbound" })
        );

        let mut trailing = PaymentHashEntry {
            inbound: Some(PaymentId([0x33; 32])),
            outbound: None,
        }
        .encode()
        .unwrap();
        trailing.push(0);
        assert_eq!(
            PaymentHashEntry::decode(&trailing),
            Err(PaymentHashEntryDecodeError::TrailingBytes(1))
        );
    }

    #[tokio::test]
    async fn stale_barrier_cleanup_clears_only_inbound_and_preserves_outbound() {
        let (_kv, payment_store, hash_index) = test_stores();
        let hash = PaymentHash([0x41; 32]);
        let in_id = PaymentId([0x42; 32]);
        let out_id = PaymentId([0x43; 32]);

        let out_details = bolt11(
            out_id,
            hash,
            PaymentDirection::Outbound,
            PaymentStatus::Failed,
        );
        payment_store
            .insert_stored(StoredPaymentDetails::new_attempt(out_details.clone(), 0))
            .await
            .unwrap();
        {
            let guard = hash_index.lock_claim().await;
            hash_index
                .write_entry_locked(
                    &guard,
                    &hash,
                    Some(PaymentHashEntry {
                        inbound: Some(in_id),
                        outbound: Some(out_id),
                    }),
                )
                .await
                .unwrap();
        }

        // Pending HTLC present -> ClaimInProgress with barrier ID.
        let in_prog = hash_index
            .lookup_with_pending_check(&payment_store, &hash, || true)
            .await
            .unwrap();
        assert_eq!(
            in_prog,
            InboundPaymentLookup::ClaimInProgress {
                payment_id: Some(in_id)
            }
        );

        // No pending HTLC -> clears ONLY entry.inbound, preserving entry.outbound!
        let resolved = hash_index
            .lookup_with_pending_check(&payment_store, &hash, || false)
            .await
            .unwrap();
        assert_eq!(resolved, InboundPaymentLookup::None);

        let guard = hash_index.lock_claim().await;
        assert_eq!(
            hash_index.get_locked(&guard, &hash).await.unwrap(),
            Some(PaymentHashEntry {
                inbound: None,
                outbound: Some(out_id),
            })
        );
    }

    #[tokio::test]
    async fn lookup_payment_by_hash_detects_modern_event_payment_id_inbound_and_outbound() {
        let (_kv, payment_store, hash_index) = test_stores();
        let hash = PaymentHash([0x51; 32]);
        let modern_in_id = PaymentId([0x52; 32]);
        assert_ne!(modern_in_id, PaymentId(hash.0));

        let in_details = bolt11(
            modern_in_id,
            hash,
            PaymentDirection::Inbound,
            PaymentStatus::Succeeded,
        );
        payment_store
            .insert_stored(StoredPaymentDetails::new_unemitted(in_details))
            .await
            .unwrap();
        {
            let guard = hash_index.lock_claim().await;
            hash_index
                .record_if_not_claimed_locked(&guard, &payment_store, &hash, modern_in_id)
                .await
                .unwrap();
        }

        let lookup = hash_index
            .lookup_payment_by_hash_with_pending_check(&payment_store, &hash, || false)
            .await
            .unwrap();
        assert!(lookup.has_inbound);
        assert_eq!(lookup.outbound, None);
    }

    #[tokio::test]
    async fn an_entry_that_names_the_send_of_another_hash_is_corrupt() {
        let (_kv, payment_store, hash_index) = test_stores();
        let hash = PaymentHash([0x53; 32]);
        let other = PaymentHash([0x54; 32]);
        let unrelated = bolt11(
            PaymentId(other.0),
            other,
            PaymentDirection::Outbound,
            PaymentStatus::Succeeded,
        );
        payment_store.insert(unrelated.clone()).await.unwrap();
        let guard = hash_index.lock_claim().await;
        for hash in [hash, other] {
            let entry = PaymentHashEntry {
                inbound: None,
                outbound: Some(unrelated.id),
            };
            hash_index
                .write_entry_locked(&guard, &hash, Some(entry))
                .await
                .unwrap();
        }
        drop(guard);

        assert_eq!(
            hash_index
                .lookup_payment_by_hash_with_pending_check(&payment_store, &hash, || false)
                .await,
            Err(Error::CorruptPaymentRecord)
        );
        let named = hash_index
            .lookup_payment_by_hash_with_pending_check(&payment_store, &other, || false)
            .await
            .unwrap();
        assert_eq!(named.outbound.unwrap().details, unrelated);
    }

    /// Fails or stalls chosen reads; rules name a namespace under `tender` and a key.
    #[derive(Clone)]
    struct FailingStore {
        inner: Arc<InMemoryStore>,
        fail_reads: Arc<AtomicBool>,
        read_errors: Arc<Mutex<HashMap<(String, String), ErrorKind>>>,
        fail_removes: Arc<AtomicBool>,
        read_gates: Arc<Mutex<HashMap<(String, String), ReadGate>>>,
        reads: Arc<AtomicUsize>,
    }

    /// Holds one read after it has taken its value, so the caller sees it as of `entered`.
    #[derive(Clone, Default)]
    struct ReadGate {
        entered: Arc<Notify>,
        release: Arc<Notify>,
    }

    impl FailingStore {
        fn new() -> Self {
            Self {
                inner: Arc::new(InMemoryStore::new()),
                fail_reads: Arc::new(AtomicBool::new(false)),
                read_errors: Arc::new(Mutex::new(HashMap::new())),
                fail_removes: Arc::new(AtomicBool::new(false)),
                read_gates: Arc::new(Mutex::new(HashMap::new())),
                reads: Arc::new(AtomicUsize::new(0)),
            }
        }

        fn gate_read(&self, secondary_namespace: &str, key: &str) -> ReadGate {
            let gate = ReadGate::default();
            self.read_gates.lock().expect("lock").insert(
                (secondary_namespace.to_string(), key.to_string()),
                gate.clone(),
            );
            gate
        }

        fn fail_read(&self, secondary_namespace: &str, key: &str, kind: ErrorKind) {
            self.read_errors
                .lock()
                .expect("lock")
                .insert((secondary_namespace.to_string(), key.to_string()), kind);
        }

        fn clear_read_errors(&self) {
            self.read_errors.lock().expect("lock").clear();
        }
    }

    impl KVStore for FailingStore {
        fn read(
            &self,
            primary_namespace: &str,
            secondary_namespace: &str,
            key: &str,
        ) -> impl Future<Output = Result<Vec<u8>, io::Error>> + Send + 'static {
            let fail = self.fail_reads.load(Ordering::SeqCst);
            let read_error = self
                .read_errors
                .lock()
                .expect("lock")
                .get(&(secondary_namespace.to_string(), key.to_string()))
                .copied();
            self.reads.fetch_add(1, Ordering::SeqCst);
            let gate = self
                .read_gates
                .lock()
                .expect("lock")
                .remove(&(secondary_namespace.to_string(), key.to_string()));
            let inner = Arc::clone(&self.inner);
            let primary = primary_namespace.to_string();
            let secondary = secondary_namespace.to_string();
            let key = key.to_string();
            async move {
                if let Some(kind) = read_error {
                    return Err(io::Error::new(kind, "injected read error"));
                }
                if fail {
                    return Err(io::Error::new(
                        io::ErrorKind::Other,
                        "injected read failure",
                    ));
                }
                let value = inner.read(&primary, &secondary, &key).await;
                if let Some(gate) = gate {
                    gate.entered.notify_one();
                    gate.release.notified().await;
                }
                value
            }
        }

        fn write(
            &self,
            primary_namespace: &str,
            secondary_namespace: &str,
            key: &str,
            buf: Vec<u8>,
        ) -> impl Future<Output = Result<(), io::Error>> + Send + 'static {
            let inner = Arc::clone(&self.inner);
            let primary = primary_namespace.to_string();
            let secondary = secondary_namespace.to_string();
            let key = key.to_string();
            async move { inner.write(&primary, &secondary, &key, buf).await }
        }

        fn remove(
            &self,
            primary_namespace: &str,
            secondary_namespace: &str,
            key: &str,
            lazy: bool,
        ) -> impl Future<Output = Result<(), io::Error>> + Send + 'static {
            let fail = self.fail_removes.load(Ordering::SeqCst);
            let inner = Arc::clone(&self.inner);
            let primary = primary_namespace.to_string();
            let secondary = secondary_namespace.to_string();
            let key = key.to_string();
            async move {
                if fail {
                    return Err(io::Error::new(
                        io::ErrorKind::Other,
                        "injected remove failure",
                    ));
                }
                inner.remove(&primary, &secondary, &key, lazy).await
            }
        }

        fn list(
            &self,
            primary_namespace: &str,
            secondary_namespace: &str,
        ) -> impl Future<Output = Result<Vec<String>, io::Error>> + Send + 'static {
            self.inner.list(primary_namespace, secondary_namespace)
        }
    }

    impl PaginatedKVStore for FailingStore {
        fn list_paginated(
            &self,
            primary_namespace: &str,
            secondary_namespace: &str,
            page_token: Option<PageToken>,
        ) -> impl Future<Output = Result<PaginatedListResponse, io::Error>> + Send + 'static
        {
            self.inner
                .list_paginated(primary_namespace, secondary_namespace, page_token)
        }
    }

    impl crate::io::BatchKVStore for FailingStore {
        fn write_batch(
            &self,
            ops: Vec<BatchOp>,
        ) -> impl Future<Output = io::Result<()>> + Send + 'static {
            let inner = Arc::clone(&self.inner);
            async move { inner.write_batch(ops).await }
        }
    }

    const fn inbound_entry(id: PaymentId) -> PaymentHashEntry {
        PaymentHashEntry {
            inbound: Some(id),
            outbound: None,
        }
    }

    async fn put_inbound(
        index: &PaymentHashIndex,
        claim_guard: &tokio::sync::MutexGuard<'_, ()>,
        hash: &PaymentHash,
        id: PaymentId,
    ) {
        index
            .write_entry_locked(claim_guard, hash, Some(inbound_entry(id)))
            .await
            .unwrap();
    }

    fn make_stores(capacity: usize) -> (FailingStore, Arc<PaymentStore>, Arc<PaymentHashIndex>) {
        let store = FailingStore::new();
        let dyn_store: Arc<DynStore> = Arc::new(DynStoreWrapper(store.clone()));
        let logger = Arc::new(Logger::new_log_facade());
        let payment_store = Arc::new(PaymentStore::new(
            Vec::new(),
            KeepLeastRecentlyUsed::new(NonZeroUsize::new(16).unwrap()),
            LIGHTNING_PAYMENT_PERSISTENCE_PRIMARY_NAMESPACE.to_string(),
            LIGHTNING_PAYMENT_PERSISTENCE_SECONDARY_NAMESPACE.to_string(),
            Arc::clone(&dyn_store),
            Arc::clone(&logger),
        ));
        let index = Arc::new(PaymentHashIndex::new(
            dyn_store,
            NonZeroUsize::new(capacity).unwrap(),
            logger,
        ));
        (store, payment_store, index)
    }

    async fn seed_index_entry(store: &FailingStore, hash: &PaymentHash, id: PaymentId) {
        KVStore::write(
            store,
            PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE,
            PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE,
            &hex_utils::to_string(&hash.0),
            inbound_entry(id).encode().unwrap(),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn lookup_matches_only_qualifying_inbound_bolt11_succeeded() {
        let (raw_store, payment_store, index) = make_stores(8);
        let hash = PaymentHash([1; 32]);
        let id = PaymentId([2; 32]);

        let non_qualifying = [
            bolt11(
                id,
                hash,
                PaymentDirection::Outbound,
                PaymentStatus::Succeeded,
            ),
            bolt11(id, hash, PaymentDirection::Inbound, PaymentStatus::Pending),
            bolt11(id, hash, PaymentDirection::Inbound, PaymentStatus::Failed),
            bolt11(
                id,
                PaymentHash([9; 32]),
                PaymentDirection::Inbound,
                PaymentStatus::Succeeded,
            ),
            PaymentDetails::new(
                id,
                PaymentKind::Spontaneous {
                    hash,
                    preimage: Some(PaymentPreimage([7; 32])),
                },
                Some(50_000),
                None,
                PaymentDirection::Inbound,
                PaymentStatus::Succeeded,
            ),
        ];

        for payment in non_qualifying {
            payment_store.insert(payment).await.unwrap();
            seed_index_entry(&raw_store, &hash, id).await;

            let in_progress = index
                .lookup_with_pending_check(&payment_store, &hash, || true)
                .await
                .unwrap();
            assert_eq!(
                in_progress,
                InboundPaymentLookup::ClaimInProgress {
                    payment_id: Some(id)
                }
            );

            let reconciled = index
                .lookup_with_pending_check(&payment_store, &hash, || false)
                .await
                .unwrap();
            assert_eq!(reconciled, InboundPaymentLookup::None);
        }

        let qualifying = bolt11(
            id,
            hash,
            PaymentDirection::Inbound,
            PaymentStatus::Succeeded,
        );
        payment_store.insert(qualifying.clone()).await.unwrap();
        seed_index_entry(&raw_store, &hash, id).await;

        let claimed = index
            .lookup_with_pending_check(&payment_store, &hash, || false)
            .await
            .unwrap();
        assert_eq!(
            claimed,
            InboundPaymentLookup::Claimed {
                details: qualifying
            }
        );
    }

    #[tokio::test]
    async fn lookup_uses_legacy_probe_and_reconciles_stale_barrier() {
        let (raw_store, payment_store, index) = make_stores(8);
        let legacy_hash = PaymentHash([3; 32]);
        let legacy_id = PaymentId(legacy_hash.0);
        let legacy_payment = bolt11(
            legacy_id,
            legacy_hash,
            PaymentDirection::Inbound,
            PaymentStatus::Succeeded,
        );
        payment_store.insert(legacy_payment.clone()).await.unwrap();

        let res = index
            .lookup_with_pending_check(&payment_store, &legacy_hash, || false)
            .await
            .unwrap();
        assert_eq!(
            res,
            InboundPaymentLookup::Claimed {
                details: legacy_payment
            }
        );

        let fresh_hash = PaymentHash([4; 32]);
        let res = index
            .lookup_with_pending_check(&payment_store, &fresh_hash, || true)
            .await
            .unwrap();
        assert_eq!(
            res,
            InboundPaymentLookup::ClaimInProgress { payment_id: None }
        );

        let stale_id = PaymentId([5; 32]);
        seed_index_entry(&raw_store, &fresh_hash, stale_id).await;

        raw_store.fail_removes.store(true, Ordering::SeqCst);
        let err = index
            .lookup_with_pending_check(&payment_store, &fresh_hash, || false)
            .await
            .unwrap_err();
        assert_eq!(err, Error::PersistenceFailed);
        raw_store.fail_removes.store(false, Ordering::SeqCst);

        let res = index
            .lookup_with_pending_check(&payment_store, &fresh_hash, || false)
            .await
            .unwrap();
        assert_eq!(res, InboundPaymentLookup::None);

        let key = hex_utils::to_string(&fresh_hash.0);
        let read_err = KVStore::read(
            &raw_store,
            PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE,
            PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE,
            &key,
        )
        .await
        .unwrap_err();
        assert_eq!(read_err.kind(), ErrorKind::NotFound);
    }

    #[tokio::test]
    async fn lru_eviction_reads_through_and_errors_fail_closed() {
        let (raw_store, payment_store, index) = make_stores(1);
        let h1 = PaymentHash([10; 32]);
        let id1 = PaymentId([11; 32]);
        let h2 = PaymentHash([12; 32]);
        let id2 = PaymentId([13; 32]);

        let p1 = bolt11(id1, h1, PaymentDirection::Inbound, PaymentStatus::Succeeded);
        let p2 = bolt11(id2, h2, PaymentDirection::Inbound, PaymentStatus::Succeeded);
        payment_store.insert(p1.clone()).await.unwrap();
        payment_store.insert(p2.clone()).await.unwrap();

        seed_index_entry(&raw_store, &h1, id1).await;
        seed_index_entry(&raw_store, &h2, id2).await;

        assert_eq!(
            index
                .lookup_with_pending_check(&payment_store, &h1, || false)
                .await
                .unwrap(),
            InboundPaymentLookup::Claimed {
                details: p1.clone()
            }
        );
        assert_eq!(
            index
                .lookup_with_pending_check(&payment_store, &h2, || false)
                .await
                .unwrap(),
            InboundPaymentLookup::Claimed {
                details: p2.clone()
            }
        );

        raw_store.fail_reads.store(true, Ordering::SeqCst);
        assert_eq!(
            index
                .lookup_with_pending_check(&payment_store, &h2, || false)
                .await
                .unwrap(),
            InboundPaymentLookup::Claimed { details: p2 }
        );
        assert_eq!(
            index
                .lookup_with_pending_check(&payment_store, &h1, || false)
                .await
                .unwrap_err(),
            Error::PersistenceFailed
        );
        raw_store.fail_reads.store(false, Ordering::SeqCst);

        assert_eq!(
            index
                .lookup_with_pending_check(&payment_store, &h1, || false)
                .await
                .unwrap(),
            InboundPaymentLookup::Claimed { details: p1 }
        );

        let h3 = PaymentHash([14; 32]);
        raw_store.fail_reads.store(true, Ordering::SeqCst);
        let err = index
            .lookup_with_pending_check(&payment_store, &h3, || false)
            .await
            .unwrap_err();
        assert_eq!(err, Error::PersistenceFailed);
        raw_store.fail_reads.store(false, Ordering::SeqCst);

        KVStore::write(
            &raw_store,
            PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE,
            PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE,
            &hex_utils::to_string(&h3.0),
            vec![1, 2, 3],
        )
        .await
        .unwrap();
        let err = index
            .lookup_with_pending_check(&payment_store, &h3, || false)
            .await
            .unwrap_err();
        assert_eq!(err, Error::CorruptPaymentRecord);
    }

    #[tokio::test]
    async fn a_partial_remove_clears_only_the_matching_payment_id() {
        let (raw_store, _, index) = make_stores(8);
        let hash = PaymentHash([20; 32]);
        let id_a = PaymentId([21; 32]);
        let id_b = PaymentId([22; 32]);

        seed_index_entry(&raw_store, &hash, id_b).await;

        let guard = index.lock_claim().await;
        let other = index
            .plan_partial_remove_locked(&guard, &hash, PaymentDirection::Inbound, id_a)
            .await;
        assert_eq!(other, Ok(None));
        assert_eq!(
            index.get_locked(&guard, &hash).await.unwrap(),
            Some(inbound_entry(id_b))
        );

        let outbound = index
            .plan_partial_remove_locked(&guard, &hash, PaymentDirection::Outbound, id_b)
            .await;
        assert_eq!(outbound, Ok(None));
        let emptied = index
            .plan_partial_remove_locked(&guard, &hash, PaymentDirection::Inbound, id_b)
            .await;
        assert_eq!(emptied, Ok(Some(None)));
    }

    async fn seed_outbound_entry(store: &FailingStore, hash: &PaymentHash, outbound: PaymentId) {
        let entry = PaymentHashEntry {
            inbound: Some(PaymentId([0x91; 32])),
            outbound: Some(outbound),
        };
        KVStore::write(
            store,
            PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE,
            PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE,
            &hex_utils::to_string(&hash.0),
            entry.encode().unwrap(),
        )
        .await
        .unwrap();
    }

    /// Ends the send `id` of `hash` at `status` as its event does.
    async fn end_send(
        payment_store: &PaymentStore,
        index: &PaymentHashIndex,
        id: PaymentId,
        hash: PaymentHash,
        status: PaymentStatus,
    ) -> Result<(), Error> {
        payment_store
            .mutate_outbound_with_hash_index_guarded(
                &id,
                Some(hash),
                index,
                &FailStopCell::new(None).0,
                FailStopOperation::PaymentFailedWrite,
                |_| {
                    let details = bolt11(id, hash, PaymentDirection::Outbound, status);
                    Some(StoredPaymentDetails::new_attempt(details, 0))
                },
            )
            .await
            .map(|_| ())
    }

    #[tokio::test]
    async fn a_send_replaces_another_of_its_hash_in_the_index_only_if_that_loses_no_outcome() {
        use PaymentStatus::{Failed, Pending, Succeeded};
        let hash = PaymentHash([0x92; 32]);
        let (first, second) = (PaymentId([0x93; 32]), PaymentId([0x94; 32]));
        for (indexed, later, kept) in [
            (Some(Failed), Failed, second),
            (Some(Failed), Pending, second),
            (Some(Failed), Succeeded, second),
            (Some(Pending), Failed, first),
            (Some(Pending), Pending, second),
            (Some(Pending), Succeeded, second),
            (Some(Succeeded), Failed, first),
            (Some(Succeeded), Pending, first),
            (Some(Succeeded), Succeeded, first),
            (None, Failed, second),
        ] {
            let (raw_store, payment_store, index) = make_stores(8);
            if let Some(status) = indexed {
                payment_store
                    .insert(bolt11(first, hash, PaymentDirection::Outbound, status))
                    .await
                    .unwrap();
            }
            seed_outbound_entry(&raw_store, &hash, first).await;

            end_send(&payment_store, &index, second, hash, later)
                .await
                .unwrap();

            let guard = index.lock_claim().await;
            assert_eq!(
                index.get_locked(&guard, &hash).await.unwrap(),
                Some(PaymentHashEntry {
                    inbound: Some(PaymentId([0x91; 32])),
                    outbound: Some(kept),
                }),
                "{indexed:?} then {later:?}"
            );
            let written = payment_store.get(&second).await.unwrap().unwrap();
            assert_eq!(written.status, later);
        }
    }

    #[tokio::test]
    async fn a_send_does_not_replace_an_index_entry_naming_the_send_of_another_hash() {
        let hash = PaymentHash([0x95; 32]);
        let (stray, id) = (PaymentId([0x96; 32]), PaymentId([0x97; 32]));
        let (raw_store, payment_store, index) = make_stores(8);
        payment_store
            .insert(bolt11(
                stray,
                PaymentHash([0x98; 32]),
                PaymentDirection::Outbound,
                PaymentStatus::Failed,
            ))
            .await
            .unwrap();
        seed_outbound_entry(&raw_store, &hash, stray).await;

        assert_eq!(
            end_send(&payment_store, &index, id, hash, PaymentStatus::Succeeded).await,
            Err(Error::CorruptPaymentRecord)
        );

        assert_eq!(payment_store.get(&id).await, Ok(None));
        let guard = index.lock_claim().await;
        let entry = index.get_locked(&guard, &hash).await.unwrap().unwrap();
        assert_eq!(entry.outbound, Some(stray));
    }

    #[tokio::test]
    async fn record_if_not_claimed_preserves_claimed_and_overwrites_stale() {
        let (_, payment_store, index) = make_stores(8);
        let hash = PaymentHash([20; 32]);
        let id_a = PaymentId([21; 32]);
        let id_b = PaymentId([22; 32]);
        let id_c = PaymentId([23; 32]);

        payment_store
            .insert(bolt11(
                id_a,
                hash,
                PaymentDirection::Inbound,
                PaymentStatus::Pending,
            ))
            .await
            .unwrap();
        let guard = index.lock_claim().await;
        index
            .record_if_not_claimed_locked(&guard, &payment_store, &hash, id_a)
            .await
            .unwrap();
        assert_eq!(
            index.get_locked(&guard, &hash).await.unwrap(),
            Some(inbound_entry(id_a))
        );

        index
            .record_if_not_claimed_locked(&guard, &payment_store, &hash, id_b)
            .await
            .unwrap();
        assert_eq!(
            index.get_locked(&guard, &hash).await.unwrap(),
            Some(inbound_entry(id_b))
        );

        payment_store
            .insert(bolt11(
                id_b,
                hash,
                PaymentDirection::Inbound,
                PaymentStatus::Succeeded,
            ))
            .await
            .unwrap();
        index
            .record_if_not_claimed_locked(&guard, &payment_store, &hash, id_c)
            .await
            .unwrap();
        assert_eq!(
            index.get_locked(&guard, &hash).await.unwrap(),
            Some(inbound_entry(id_b))
        );
    }

    #[tokio::test]
    async fn lookup_classifies_corrupt_sources_while_mutation_paths_flatten() {
        let (raw_store, payment_store, index) = make_stores(8);
        let corrupt_index_hash = PaymentHash([60; 32]);
        let corrupt_index_key = hex_utils::to_string(&corrupt_index_hash.0);
        KVStore::write(
            &raw_store,
            PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE,
            PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE,
            &corrupt_index_key,
            vec![1, 2, 3],
        )
        .await
        .unwrap();
        assert_eq!(
            index
                .lookup_with_pending_check(&payment_store, &corrupt_index_hash, || false)
                .await,
            Err(Error::CorruptPaymentRecord)
        );
        let guard = index.lock_claim().await;
        assert_eq!(
            index
                .record_if_not_claimed_locked(
                    &guard,
                    &payment_store,
                    &corrupt_index_hash,
                    PaymentId([61; 32])
                )
                .await,
            Err(Error::PersistenceFailed)
        );
        assert_eq!(
            index
                .plan_partial_remove_locked(
                    &guard,
                    &corrupt_index_hash,
                    PaymentDirection::Inbound,
                    PaymentId([61; 32])
                )
                .await,
            Err(Error::PersistenceFailed)
        );
        drop(guard);

        let invalid_index_hash = PaymentHash([62; 32]);
        let invalid_index_key = hex_utils::to_string(&invalid_index_hash.0);
        raw_store.fail_read(
            PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE,
            &invalid_index_key,
            ErrorKind::InvalidData,
        );
        assert_eq!(
            index
                .lookup_with_pending_check(&payment_store, &invalid_index_hash, || false)
                .await,
            Err(Error::CorruptPaymentRecord)
        );
        let guard = index.lock_claim().await;
        assert_eq!(
            index
                .record_if_not_claimed_locked(
                    &guard,
                    &payment_store,
                    &invalid_index_hash,
                    PaymentId([63; 32])
                )
                .await,
            Err(Error::PersistenceFailed)
        );
        assert_eq!(
            index
                .plan_partial_remove_locked(
                    &guard,
                    &invalid_index_hash,
                    PaymentDirection::Inbound,
                    PaymentId([63; 32])
                )
                .await,
            Err(Error::PersistenceFailed)
        );
        drop(guard);
        raw_store.clear_read_errors();

        let bad_indexed_hash = PaymentHash([64; 32]);
        let bad_indexed_id = PaymentId([65; 32]);
        let bad_indexed_key = hex_utils::to_string(&bad_indexed_id.0);
        seed_index_entry(&raw_store, &bad_indexed_hash, bad_indexed_id).await;
        KVStore::write(
            &raw_store,
            LIGHTNING_PAYMENT_PERSISTENCE_PRIMARY_NAMESPACE,
            LIGHTNING_PAYMENT_PERSISTENCE_SECONDARY_NAMESPACE,
            &bad_indexed_key,
            vec![0xff; 4],
        )
        .await
        .unwrap();
        assert_eq!(
            index
                .lookup_with_pending_check(&payment_store, &bad_indexed_hash, || false)
                .await,
            Err(Error::CorruptPaymentRecord)
        );
        let guard = index.lock_claim().await;
        assert_eq!(
            index
                .record_if_not_claimed_locked(
                    &guard,
                    &payment_store,
                    &bad_indexed_hash,
                    PaymentId([66; 32])
                )
                .await,
            Err(Error::PersistenceFailed)
        );
        drop(guard);

        let invalid_indexed_hash = PaymentHash([67; 32]);
        let invalid_indexed_id = PaymentId([68; 32]);
        let invalid_indexed_key = hex_utils::to_string(&invalid_indexed_id.0);
        seed_index_entry(&raw_store, &invalid_indexed_hash, invalid_indexed_id).await;
        raw_store.fail_read(
            LIGHTNING_PAYMENT_PERSISTENCE_SECONDARY_NAMESPACE,
            &invalid_indexed_key,
            ErrorKind::InvalidData,
        );
        assert_eq!(
            index
                .lookup_with_pending_check(&payment_store, &invalid_indexed_hash, || false)
                .await,
            Err(Error::CorruptPaymentRecord)
        );
        let guard = index.lock_claim().await;
        assert_eq!(
            index
                .record_if_not_claimed_locked(
                    &guard,
                    &payment_store,
                    &invalid_indexed_hash,
                    PaymentId([69; 32])
                )
                .await,
            Err(Error::PersistenceFailed)
        );
        drop(guard);
        raw_store.clear_read_errors();

        let bad_legacy_hash = PaymentHash([70; 32]);
        let bad_legacy_key = hex_utils::to_string(&bad_legacy_hash.0);
        KVStore::write(
            &raw_store,
            LIGHTNING_PAYMENT_PERSISTENCE_PRIMARY_NAMESPACE,
            LIGHTNING_PAYMENT_PERSISTENCE_SECONDARY_NAMESPACE,
            &bad_legacy_key,
            vec![0xaa; 4],
        )
        .await
        .unwrap();
        assert_eq!(
            index
                .lookup_with_pending_check(&payment_store, &bad_legacy_hash, || false)
                .await,
            Err(Error::CorruptPaymentRecord)
        );
        seed_index_entry(&raw_store, &bad_legacy_hash, PaymentId([71; 32])).await;
        assert_eq!(
            index
                .lookup_with_pending_check(&payment_store, &bad_legacy_hash, || false)
                .await,
            Err(Error::CorruptPaymentRecord)
        );

        let invalid_legacy_hash = PaymentHash([72; 32]);
        let invalid_legacy_key = hex_utils::to_string(&invalid_legacy_hash.0);
        raw_store.fail_read(
            LIGHTNING_PAYMENT_PERSISTENCE_SECONDARY_NAMESPACE,
            &invalid_legacy_key,
            ErrorKind::InvalidData,
        );
        assert_eq!(
            index
                .lookup_with_pending_check(&payment_store, &invalid_legacy_hash, || false)
                .await,
            Err(Error::CorruptPaymentRecord)
        );
        raw_store.clear_read_errors();

        let other_hash = PaymentHash([73; 32]);
        let other_key = hex_utils::to_string(&other_hash.0);
        raw_store.fail_read(
            PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE,
            &other_key,
            ErrorKind::Other,
        );
        assert_eq!(
            index
                .lookup_with_pending_check(&payment_store, &other_hash, || false)
                .await,
            Err(Error::PersistenceFailed)
        );
        raw_store.clear_read_errors();

        let other_indexed_hash = PaymentHash([74; 32]);
        let other_indexed_id = PaymentId([75; 32]);
        seed_index_entry(&raw_store, &other_indexed_hash, other_indexed_id).await;
        raw_store.fail_read(
            LIGHTNING_PAYMENT_PERSISTENCE_SECONDARY_NAMESPACE,
            &hex_utils::to_string(&other_indexed_id.0),
            ErrorKind::Other,
        );
        assert_eq!(
            index
                .lookup_with_pending_check(&payment_store, &other_indexed_hash, || false)
                .await,
            Err(Error::PersistenceFailed)
        );
        raw_store.clear_read_errors();

        let other_legacy_hash = PaymentHash([76; 32]);
        raw_store.fail_read(
            LIGHTNING_PAYMENT_PERSISTENCE_SECONDARY_NAMESPACE,
            &hex_utils::to_string(&other_legacy_hash.0),
            ErrorKind::Other,
        );
        assert_eq!(
            index
                .lookup_with_pending_check(&payment_store, &other_legacy_hash, || false)
                .await,
            Err(Error::PersistenceFailed)
        );
    }

    const STALL_TIMEOUT: Duration = Duration::from_secs(5);

    fn claimed_item(details: &PaymentDetails) -> InboundPaymentBatchItem {
        InboundPaymentBatchItem::Lookup(InboundPaymentLookup::Claimed {
            details: details.clone(),
        })
    }

    fn none_item() -> InboundPaymentBatchItem {
        InboundPaymentBatchItem::Lookup(InboundPaymentLookup::None)
    }

    fn claimed_payment(id: PaymentId, hash: PaymentHash) -> PaymentDetails {
        bolt11(
            id,
            hash,
            PaymentDirection::Inbound,
            PaymentStatus::Succeeded,
        )
    }

    /// A payment store over `store` with an empty cache.
    fn payment_store_over(store: &FailingStore, capacity: usize) -> Arc<PaymentStore> {
        Arc::new(PaymentStore::new(
            Vec::new(),
            KeepLeastRecentlyUsed::new(NonZeroUsize::new(capacity).unwrap()),
            LIGHTNING_PAYMENT_PERSISTENCE_PRIMARY_NAMESPACE.to_string(),
            LIGHTNING_PAYMENT_PERSISTENCE_SECONDARY_NAMESPACE.to_string(),
            Arc::new(DynStoreWrapper(store.clone())),
            Arc::new(Logger::new_log_facade()),
        ))
    }

    async fn lookup_batch(
        index: &PaymentHashIndex,
        payment_store: &PaymentStore,
        hashes: &[PaymentHash],
    ) -> Result<Vec<InboundPaymentBatchItem>, Error> {
        index
            .lookup_many_with_pending_check(payment_store, hashes, |_| false)
            .await
    }

    fn spawn_batch(
        index: &Arc<PaymentHashIndex>,
        payment_store: &Arc<PaymentStore>,
        hashes: Vec<PaymentHash>,
        pending: Arc<AtomicBool>,
    ) -> tokio::task::JoinHandle<Result<Vec<InboundPaymentBatchItem>, Error>> {
        let index = Arc::clone(index);
        let payment_store = Arc::clone(payment_store);
        tokio::spawn(async move {
            index
                .lookup_many_with_pending_check(&payment_store, &hashes, |_| {
                    pending.load(Ordering::SeqCst)
                })
                .await
        })
    }

    #[tokio::test]
    async fn batch_answers_empty_and_duplicate_hashes_in_order() {
        let (raw_store, payment_store, index) = make_stores(8);
        let claimed_hash = PaymentHash([90; 32]);
        let id = PaymentId([91; 32]);
        let unknown_hash = PaymentHash([92; 32]);
        let payment = claimed_payment(id, claimed_hash);
        payment_store.insert(payment.clone()).await.unwrap();
        seed_index_entry(&raw_store, &claimed_hash, id).await;

        let reads_before = raw_store.reads.load(Ordering::SeqCst);
        let guard = index.lock_claim().await;
        let empty =
            tokio::time::timeout(STALL_TIMEOUT, lookup_batch(&index, &payment_store, &[])).await;
        assert_eq!(empty.unwrap(), Ok(Vec::new()));
        assert_eq!(raw_store.reads.load(Ordering::SeqCst), reads_before);
        drop(guard);

        let hashes = [claimed_hash, unknown_hash, claimed_hash, unknown_hash];
        assert_eq!(
            lookup_batch(&index, &payment_store, &hashes).await,
            Ok(vec![
                claimed_item(&payment),
                none_item(),
                claimed_item(&payment),
                none_item()
            ])
        );
    }

    #[tokio::test]
    async fn all_claimed_batch_never_takes_claim_lock() {
        let (raw_store, payment_store, index) = make_stores(8);
        let cached_hash = PaymentHash([93; 32]);
        let cached = claimed_payment(PaymentId([94; 32]), cached_hash);
        let uncached_hash = PaymentHash([95; 32]);
        let uncached = claimed_payment(PaymentId([96; 32]), uncached_hash);
        payment_store_over(&raw_store, 16)
            .insert(uncached.clone())
            .await
            .unwrap();
        payment_store.insert(cached.clone()).await.unwrap();

        let guard = index.lock_claim().await;
        put_inbound(&index, &guard, &cached_hash, cached.id).await;
        seed_index_entry(&raw_store, &uncached_hash, uncached.id).await;

        let batch = tokio::time::timeout(
            STALL_TIMEOUT,
            lookup_batch(&index, &payment_store, &[cached_hash, uncached_hash]),
        )
        .await
        .expect("an all-claimed batch must not wait for claim_lock");
        assert_eq!(
            batch,
            Ok(vec![claimed_item(&cached), claimed_item(&uncached)])
        );
        drop(guard);
    }

    #[tokio::test]
    async fn batch_leaves_caches_recency_and_barriers_untouched() {
        let (raw_store, _, index) = make_stores(2);
        let payment_store = payment_store_over(&raw_store, 2);
        let hashes = [
            PaymentHash([97; 32]),
            PaymentHash([98; 32]),
            PaymentHash([99; 32]),
        ];
        let [h1, h2, h3] = hashes;
        let payments = [
            claimed_payment(PaymentId([100; 32]), h1),
            claimed_payment(PaymentId([101; 32]), h2),
            claimed_payment(PaymentId([102; 32]), h3),
        ];
        let [p1, p2, p3] = &payments;

        let guard = index.lock_claim().await;
        put_inbound(&index, &guard, &h1, p1.id).await;
        put_inbound(&index, &guard, &h2, p2.id).await;
        drop(guard);
        payment_store.insert(p1.clone()).await.unwrap();
        payment_store.insert(p2.clone()).await.unwrap();

        let uncached_hash = PaymentHash([103; 32]);
        let uncached = claimed_payment(PaymentId([104; 32]), uncached_hash);
        payment_store_over(&raw_store, 1)
            .insert(uncached.clone())
            .await
            .unwrap();
        seed_index_entry(&raw_store, &uncached_hash, uncached.id).await;
        let dangling_hash = PaymentHash([105; 32]);
        seed_index_entry(&raw_store, &dangling_hash, PaymentId([106; 32])).await;

        assert_eq!(
            lookup_batch(&index, &payment_store, &[h1, uncached_hash, dangling_hash]).await,
            Ok(vec![claimed_item(p1), claimed_item(&uncached), none_item()])
        );

        {
            let cache = index.cache.lock().expect("lock");
            assert_eq!(cache.peek(&uncached_hash), None);
            assert_eq!(cache.peek(&dangling_hash), None);
        }
        let barrier = KVStore::read(
            &raw_store,
            PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE,
            PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE,
            &hex_utils::to_string(&dangling_hash.0),
        )
        .await
        .unwrap();
        assert_eq!(
            PaymentHashEntry::decode(&barrier),
            Ok(inbound_entry(PaymentId([106; 32])))
        );

        // The batch hit on `h1` must leave it the least recently used entry of both caches.
        let guard = index.lock_claim().await;
        put_inbound(&index, &guard, &h3, p3.id).await;
        drop(guard);
        {
            let cache = index.cache.lock().expect("lock");
            assert_eq!(cache.peek(&h1), None);
            assert_eq!(cache.peek(&h2), Some(inbound_entry(p2.id)));
        }
        payment_store.insert(p3.clone()).await.unwrap();
        raw_store.fail_reads.store(true, Ordering::SeqCst);
        assert_eq!(
            payment_store.get(&p1.id).await,
            Err(Error::PersistenceFailed)
        );
        assert_eq!(payment_store.get(&p2.id).await, Ok(Some(p2.clone())));
        assert_eq!(
            payment_store.get(&uncached.id).await,
            Err(Error::PersistenceFailed)
        );
    }

    #[tokio::test]
    async fn claim_landing_between_phases_is_not_reported_as_none() {
        // Stall the first phase on the index miss, then on a not-yet-succeeded payment record.
        for stall_on_payment in [false, true] {
            let (raw_store, payment_store, index) = make_stores(8);
            let payment_store_cold = payment_store_over(&raw_store, 16);
            let hash = PaymentHash([107; 32]);
            let id = PaymentId([108; 32]);
            let gate = if stall_on_payment {
                payment_store
                    .insert(bolt11(
                        id,
                        hash,
                        PaymentDirection::Inbound,
                        PaymentStatus::Pending,
                    ))
                    .await
                    .unwrap();
                seed_index_entry(&raw_store, &hash, id).await;
                raw_store.gate_read(
                    LIGHTNING_PAYMENT_PERSISTENCE_SECONDARY_NAMESPACE,
                    &hex_utils::to_string(&id.0),
                )
            } else {
                raw_store.gate_read(
                    PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE,
                    &hex_utils::to_string(&hash.0),
                )
            };
            let pending = Arc::new(AtomicBool::new(true));
            let batch = spawn_batch(
                &index,
                &payment_store_cold,
                vec![hash],
                Arc::clone(&pending),
            );
            tokio::time::timeout(STALL_TIMEOUT, gate.entered.notified())
                .await
                .unwrap();

            let claimed = claimed_payment(id, hash);
            let guard = index.lock_claim().await;
            payment_store_cold.insert(claimed.clone()).await.unwrap();
            put_inbound(&index, &guard, &hash, id).await;
            pending.store(false, Ordering::SeqCst);
            drop(guard);
            gate.release.notify_one();

            assert_eq!(batch.await.unwrap(), Ok(vec![claimed_item(&claimed)]));
        }
    }

    #[tokio::test]
    async fn removal_during_a_stalled_batch_read_is_seen_by_the_next_batch() {
        let (raw_store, _, index) = make_stores(8);
        let hash = PaymentHash([109; 32]);
        let id = PaymentId([110; 32]);
        let payment = claimed_payment(id, hash);
        payment_store_over(&raw_store, 1)
            .insert(payment.clone())
            .await
            .unwrap();
        seed_index_entry(&raw_store, &hash, id).await;
        let payment_store = payment_store_over(&raw_store, 16);

        let tombstones = crate::types::TombstoneStore::new(crate::data_store::DataStore::new(
            Vec::new(),
            KeepLeastRecentlyUsed::new(NonZeroUsize::new(1).unwrap()),
            OUTBOUND_TOMBSTONES_PRIMARY_NAMESPACE.to_string(),
            String::new(),
            Arc::new(DynStoreWrapper(raw_store.clone())),
            Arc::new(Logger::new_log_facade()),
        ));
        let (fail_stop, _woken) = crate::fail_stop::FailStopCell::new(None);

        let gate = raw_store.gate_read(
            LIGHTNING_PAYMENT_PERSISTENCE_SECONDARY_NAMESPACE,
            &hex_utils::to_string(&id.0),
        );
        let batch = spawn_batch(
            &index,
            &payment_store,
            vec![hash],
            Arc::new(AtomicBool::new(false)),
        );
        tokio::time::timeout(STALL_TIMEOUT, gate.entered.notified())
            .await
            .unwrap();

        tokio::time::timeout(STALL_TIMEOUT, async {
            let guard = index.lock_claim().await;
            payment_store
                .remove_leaving_tombstone(&guard, &id, &index, &tombstones, &fail_stop)
                .await
                .unwrap();
        })
        .await
        .expect("removal must not wait for a batch read");
        gate.release.notify_one();

        // The stalled read saw the record, so the first batch is ordered before the removal.
        assert_eq!(batch.await.unwrap(), Ok(vec![claimed_item(&payment)]));
        assert_eq!(
            lookup_batch(&index, &payment_store, &[hash]).await,
            Ok(vec![none_item()])
        );
    }

    #[tokio::test]
    async fn outbound_write_completes_while_a_batch_read_is_stalled() {
        let (raw_store, payment_store, index) = make_stores(8);
        let hash = PaymentHash([111; 32]);
        let gate = raw_store.gate_read(
            LIGHTNING_PAYMENT_PERSISTENCE_SECONDARY_NAMESPACE,
            &hex_utils::to_string(&hash.0),
        );
        let batch = spawn_batch(
            &index,
            &payment_store,
            vec![hash],
            Arc::new(AtomicBool::new(false)),
        );
        tokio::time::timeout(STALL_TIMEOUT, gate.entered.notified())
            .await
            .unwrap();

        let outbound = bolt11(
            PaymentId([112; 32]),
            PaymentHash([113; 32]),
            PaymentDirection::Outbound,
            PaymentStatus::Pending,
        );
        tokio::time::timeout(STALL_TIMEOUT, payment_store.insert(outbound))
            .await
            .expect("a payment write must not wait for a batch read")
            .unwrap();
        gate.release.notify_one();

        assert_eq!(batch.await.unwrap(), Ok(vec![none_item()]));
    }

    #[derive(Clone, Copy, Debug)]
    enum IndexState {
        Absent,
        Malformed,
        InvalidData,
        Other,
        Legacy,
    }

    #[derive(Clone, Copy, Debug)]
    enum RecordState {
        Absent,
        Undecodable,
        InvalidData,
        Claimed,
        Pending,
    }

    const RECORD_STATES: [RecordState; 5] = [
        RecordState::Absent,
        RecordState::Undecodable,
        RecordState::InvalidData,
        RecordState::Claimed,
        RecordState::Pending,
    ];

    async fn seed_record(
        raw_store: &FailingStore,
        seeder: &PaymentStore,
        id: PaymentId,
        hash: PaymentHash,
        state: RecordState,
    ) {
        let key = hex_utils::to_string(&id.0);
        match state {
            RecordState::Absent => {}
            RecordState::Undecodable => KVStore::write(
                raw_store,
                LIGHTNING_PAYMENT_PERSISTENCE_PRIMARY_NAMESPACE,
                LIGHTNING_PAYMENT_PERSISTENCE_SECONDARY_NAMESPACE,
                &key,
                vec![0xff; 4],
            )
            .await
            .unwrap(),
            RecordState::InvalidData => raw_store.fail_read(
                LIGHTNING_PAYMENT_PERSISTENCE_SECONDARY_NAMESPACE,
                &key,
                ErrorKind::InvalidData,
            ),
            RecordState::Claimed => seeder.insert(claimed_payment(id, hash)).await.unwrap(),
            RecordState::Pending => seeder
                .insert(bolt11(
                    id,
                    hash,
                    PaymentDirection::Inbound,
                    PaymentStatus::Pending,
                ))
                .await
                .unwrap(),
        }
    }

    #[tokio::test]
    async fn batch_matches_single_lookup_across_stored_states() {
        let mut cases = Vec::new();
        for pending in [false, true] {
            for legacy in RECORD_STATES {
                for index_state in [
                    IndexState::Absent,
                    IndexState::Malformed,
                    IndexState::InvalidData,
                ] {
                    cases.push((index_state, RecordState::Absent, legacy, pending));
                }
                cases.push((IndexState::Legacy, RecordState::Absent, legacy, pending));
                for indexed in RECORD_STATES {
                    cases.push((IndexState::Other, indexed, legacy, pending));
                }
            }
        }

        let (raw_store, _, index) = make_stores(8);
        let seeder = payment_store_over(&raw_store, 16);
        let mut hashes = Vec::new();
        let mut pending_hashes = HashSet::new();
        for (case, &(index_state, indexed, legacy, pending)) in cases.iter().enumerate() {
            let case = u8::try_from(case).unwrap();
            let hash = PaymentHash([case; 32]);
            let indexed_id = PaymentId([case + 128; 32]);
            let key = hex_utils::to_string(&hash.0);
            match index_state {
                IndexState::Absent => {}
                IndexState::Malformed => KVStore::write(
                    &raw_store,
                    PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE,
                    PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE,
                    &key,
                    vec![1, 2, 3],
                )
                .await
                .unwrap(),
                IndexState::InvalidData => raw_store.fail_read(
                    PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE,
                    &key,
                    ErrorKind::InvalidData,
                ),
                IndexState::Other => seed_index_entry(&raw_store, &hash, indexed_id).await,
                IndexState::Legacy => seed_index_entry(&raw_store, &hash, PaymentId(hash.0)).await,
            }
            seed_record(&raw_store, &seeder, indexed_id, hash, indexed).await;
            seed_record(&raw_store, &seeder, PaymentId(hash.0), hash, legacy).await;
            hashes.push(hash);
            if pending {
                pending_hashes.insert(hash);
            }
        }

        let payment_store = payment_store_over(&raw_store, 16);
        let batch = index
            .lookup_many_with_pending_check(&payment_store, &hashes, |hash| {
                pending_hashes.contains(hash)
            })
            .await
            .unwrap();
        assert_eq!(batch.len(), cases.len());

        let mut masked_legacy_claims = 0;
        for ((case, hash), item) in cases.iter().zip(&hashes).zip(batch) {
            let single = index
                .lookup_with_pending_check(&payment_store, hash, || pending_hashes.contains(hash))
                .await;
            let expected = match single {
                Ok(lookup) => InboundPaymentBatchItem::Lookup(lookup),
                Err(Error::CorruptPaymentRecord) => InboundPaymentBatchItem::CorruptRecord,
                Err(e) => panic!("unexpected error for {case:?}: {e}"),
            };
            assert_eq!(item, expected, "{case:?}");

            if matches!(
                case,
                (
                    IndexState::Malformed | IndexState::InvalidData,
                    _,
                    RecordState::Claimed,
                    _
                ) | (
                    IndexState::Other,
                    RecordState::Undecodable | RecordState::InvalidData,
                    RecordState::Claimed,
                    _
                )
            ) {
                assert_eq!(item, InboundPaymentBatchItem::CorruptRecord, "{case:?}");
                masked_legacy_claims += 1;
            }
        }
        assert_eq!(masked_legacy_claims, 8);
    }

    #[tokio::test]
    async fn batch_fails_as_a_whole_on_a_store_outage() {
        let hash = PaymentHash([114; 32]);
        let id = PaymentId([115; 32]);
        let healthy_hash = PaymentHash([116; 32]);
        let healthy = claimed_payment(PaymentId([117; 32]), healthy_hash);
        let failing_reads = [
            (PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE, hash.0),
            (LIGHTNING_PAYMENT_PERSISTENCE_SECONDARY_NAMESPACE, id.0),
            // The legacy record, only read under `claim_lock`.
            (LIGHTNING_PAYMENT_PERSISTENCE_SECONDARY_NAMESPACE, hash.0),
        ];

        for (secondary_namespace, key) in failing_reads {
            let (raw_store, _, index) = make_stores(8);
            payment_store_over(&raw_store, 1)
                .insert(healthy.clone())
                .await
                .unwrap();
            seed_index_entry(&raw_store, &healthy_hash, healthy.id).await;
            seed_index_entry(&raw_store, &hash, id).await;
            raw_store.fail_read(
                secondary_namespace,
                &hex_utils::to_string(&key),
                ErrorKind::Other,
            );

            let payment_store = payment_store_over(&raw_store, 16);
            assert_eq!(
                lookup_batch(&index, &payment_store, &[healthy_hash, hash]).await,
                Err(Error::PersistenceFailed),
                "{secondary_namespace}"
            );
        }
    }
}
