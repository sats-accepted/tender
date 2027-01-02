//! Spec 04, Key layout and schema versioning: the rewrite of a store on schema 6 or older into
//! schema 7's payment namespaces.

use std::collections::{BTreeMap, HashMap, VecDeque};

use tender_core::network::Network;
use tender_core::report;
use tender_ldk_engine::io::BatchOp;
use tender_ldk_engine::lightning::io;
use tender_ldk_engine::lightning::ln::channelmanager::PaymentId;
use tender_ldk_engine::lightning_types::payment::PaymentHash;
use tender_ldk_engine::payment::PaymentDirection;
use tender_ldk_engine::payment::migration::{
    DecodedStoredPayment, ONCHAIN_TX_RECORDS_PRIMARY_NAMESPACE,
    ONCHAIN_TX_RECORDS_SECONDARY_NAMESPACE, PaymentHashEntry, StoredPaymentDecodeError,
    replaces_indexed_send,
};
use tokio::task::JoinHandle;

use crate::kv::{
    KvError, KvOperation, KvStore, META_SECONDARY, MIGRATION_KEY, MigrationMarker,
    PAYMENT_HASHES_SECONDARY, PAYMENTS_SECONDARY, PRIMARY, RecordDecodeError, SCHEMA_VERSION,
    SCHEMA_VERSION_KEY, SENDS_SECONDARY, SchemaVersion, decode_send_failure, kv_io,
    parse_payment_hash_key, payment_hash_key, put_op, read_error_in, remove_op, write_schema,
};

const LEGACY_INBOUND_PRIMARY: &str = "inbound_payments_by_hash";
const LEGACY_INBOUND_META_SECONDARY: &str = "meta";
const LEGACY_INBOUND_VERSION_KEY: &str = "version";
const LEGACY_PAYMENTS_PRIMARY: &str = "payments";
const NO_SECONDARY: &str = "";

/// Operations in one batch: it bounds the encrypted VSS request a device holds in RAM.
const CHUNK_OPS: usize = 400;
/// Reads in flight at once.
const CONCURRENT_READS: usize = 50;

/// How far an earlier build or an interrupted migration took the store.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum MigrationStart {
    FromBelowV6,
    FromV6,
    Resuming,
}

struct LegacyRow {
    buf: Vec<u8>,
    key: String,
}

/// Every record the migration reads, as the store holds it.
#[derive(Default)]
struct LegacyStore {
    /// `inbound_payments_by_hash / ""`.
    inbound: Vec<LegacyRow>,
    /// `payments / ""`, oldest first.
    payments: Vec<LegacyRow>,
    /// `tender / sends`; a value the backend cannot decrypt is an error.
    sends: Vec<(String, Result<Vec<u8>, RecordDecodeError>)>,
}

/// What schema 7 holds of a [`LegacyStore`], in the order it is written.
struct Plan {
    onchain: Vec<BatchOp>,
    /// Keys of `tender / sends` records that name no reason, and why.
    passed_over: Vec<(String, RecordDecodeError)>,
    tender: Vec<BatchOp>,
}

struct LightningRow {
    buf: Vec<u8>,
    id: PaymentId,
    key: String,
    payment: DecodedStoredPayment,
}

fn corrupt(
    primary: &'static str,
    secondary: &'static str,
    key: &str,
    source: RecordDecodeError,
) -> KvError {
    KvError::CorruptRecord {
        key: key.into(),
        primary,
        secondary,
        source,
    }
}

fn decode_inbound(row: &LegacyRow) -> Result<(PaymentHash, PaymentId), KvError> {
    let refused = |source| corrupt(LEGACY_INBOUND_PRIMARY, NO_SECONDARY, &row.key, source);
    let hash =
        parse_payment_hash_key(&row.key).ok_or_else(|| refused(RecordDecodeError::InvalidKey))?;
    let id = <[u8; 32]>::try_from(row.buf.as_slice()).map_err(|_| {
        refused(RecordDecodeError::InvalidLength {
            expected: 32,
            found: row.buf.len(),
        })
    })?;
    Ok((hash, PaymentId(id)))
}

fn decode_payment(row: LegacyRow) -> Result<LightningRow, KvError> {
    let refused = |source| corrupt(LEGACY_PAYMENTS_PRIMARY, NO_SECONDARY, &row.key, source);
    let id = parse_payment_hash_key(&row.key)
        .map(|hash| PaymentId(hash.0))
        .ok_or_else(|| refused(RecordDecodeError::InvalidKey))?;
    let payment = DecodedStoredPayment::decode(&row.buf).map_err(|source| {
        refused(match source {
            StoredPaymentDecodeError::Invalid(source) => RecordDecodeError::InvalidPayment(source),
            StoredPaymentDecodeError::TrailingBytes(count) => {
                RecordDecodeError::TrailingBytes { count }
            }
        })
    })?;
    if payment.id() != id {
        return Err(refused(RecordDecodeError::MismatchedPaymentId {
            expected: Box::new(id),
            recorded: Box::new(payment.id()),
        }));
    }
    Ok(LightningRow {
        id,
        payment,
        buf: row.buf,
        key: row.key,
    })
}

/// Moves a reason `tender / sends` holds into the record of the failed send it is for; a record
/// that takes none keeps its bytes.
fn merge_send(
    lightning: &mut [LightningRow],
    positions: &HashMap<PaymentId, usize>,
    key: &str,
    buf: Result<Vec<u8>, RecordDecodeError>,
) -> Result<(), RecordDecodeError> {
    let hash = parse_payment_hash_key(key).ok_or(RecordDecodeError::InvalidKey)?;
    let reason = decode_send_failure(&buf?)?;
    let sent = positions
        .get(&PaymentId(hash.0))
        .and_then(|&position| lightning.get_mut(position));
    if let Some(row) = sent
        && row
            .payment
            .apply_legacy_send_failure(reason.to_ldk_failure_reason())
    {
        row.buf = row.payment.encode();
    }
    Ok(())
}

/// The index of `lightning`, which is oldest first, keeping every pre-claim barrier of `pointers`.
fn index(
    lightning: &[LightningRow],
    positions: &HashMap<PaymentId, usize>,
    pointers: BTreeMap<PaymentHash, PaymentId>,
) -> BTreeMap<PaymentHash, PaymentHashEntry> {
    let payment = |id: &PaymentId| {
        positions
            .get(id)
            .and_then(|&position| lightning.get(position))
            .map(|row| &row.payment)
    };
    let claimed = |hash: &PaymentHash, id: &PaymentId| {
        payment(id).is_some_and(|payment| payment.is_qualifying_inbound_bolt11_claim(hash))
    };
    let hashed = || {
        lightning
            .iter()
            .filter_map(|row| row.payment.payment_hash().map(|hash| (hash, row)))
    };
    // A later row replaces an earlier one, so the newest claim is the one kept.
    let newest_claims: BTreeMap<PaymentHash, PaymentId> = hashed()
        .filter(|(hash, row)| row.payment.is_qualifying_inbound_bolt11_claim(hash))
        .map(|(hash, row)| (hash, row.id))
        .filter(|(hash, _)| !pointers.get(hash).is_some_and(|id| claimed(hash, id)))
        .collect();
    let inbound = pointers.into_iter().chain(newest_claims);
    let outbound =
        hashed().filter(|(_, row)| row.payment.direction() == PaymentDirection::Outbound);

    let mut entries: BTreeMap<PaymentHash, PaymentHashEntry> = BTreeMap::new();
    for (hash, id) in inbound {
        entries.entry(hash).or_default().inbound = Some(id);
    }
    for (hash, row) in outbound {
        let entry = entries.entry(hash).or_default();
        let indexed = entry.outbound.as_ref().and_then(payment);
        if indexed
            .is_none_or(|indexed| replaces_indexed_send(indexed.status(), row.payment.status()))
        {
            entry.outbound = Some(row.id);
        }
    }
    entries
}

/// Decides every record of schema 7 from `legacy`.
///
/// # Errors
///
/// A payment or a pre-claim barrier cannot be decoded: dropping either could pay or claim twice.
fn plan(legacy: LegacyStore) -> Result<Plan, KvError> {
    let pointers = legacy
        .inbound
        .iter()
        .map(decode_inbound)
        .collect::<Result<BTreeMap<_, _>, _>>()?;
    let (mut lightning, onchain): (Vec<_>, Vec<_>) = legacy
        .payments
        .into_iter()
        .map(decode_payment)
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .partition(|row| row.payment.is_lightning());
    let positions: HashMap<PaymentId, usize> = lightning
        .iter()
        .enumerate()
        .map(|(position, row)| (row.id, position))
        .collect();
    let passed_over = legacy
        .sends
        .into_iter()
        .filter_map(|(key, buf)| {
            merge_send(&mut lightning, &positions, &key, buf)
                .err()
                .map(|source| (key, source))
        })
        .collect();
    let entries = index(&lightning, &positions, pointers);

    Ok(Plan {
        onchain: onchain
            .into_iter()
            .map(|row| BatchOp::Put {
                primary_namespace: ONCHAIN_TX_RECORDS_PRIMARY_NAMESPACE.to_string(),
                secondary_namespace: ONCHAIN_TX_RECORDS_SECONDARY_NAMESPACE.to_string(),
                key: row.key,
                buf: row.buf,
            })
            .collect(),
        passed_over,
        tender: lightning
            .into_iter()
            .map(|row| put_op(PAYMENTS_SECONDARY, row.key, row.buf))
            .chain(entries.into_iter().filter_map(|(hash, entry)| {
                entry
                    .encode()
                    .map(|buf| put_op(PAYMENT_HASHES_SECONDARY, payment_hash_key(hash), buf))
            }))
            .collect(),
    })
}

async fn list(store: &KvStore, primary: &str, secondary: &str) -> Result<Vec<String>, KvError> {
    store.list(primary, secondary).await.map_err(|source| {
        kv_io(
            KvOperation::List {
                primary: primary.to_string(),
                secondary: secondary.to_string(),
            },
            source,
        )
    })
}

/// Every key of `payments / ""`, oldest first.
async fn list_payments_oldest_first(store: &KvStore) -> Result<Vec<String>, KvError> {
    let mut keys = Vec::new();
    let mut page = None;
    loop {
        let listed = store
            .list_page(LEGACY_PAYMENTS_PRIMARY, NO_SECONDARY, page)
            .await
            .map_err(|source| {
                kv_io(
                    KvOperation::List {
                        primary: LEGACY_PAYMENTS_PRIMARY.to_string(),
                        secondary: NO_SECONDARY.to_string(),
                    },
                    source,
                )
            })?;
        keys.extend(listed.keys);
        page = listed.next_page_token;
        if page.is_none() {
            keys.reverse();
            return Ok(keys);
        }
    }
}

type ReadValue = Result<Option<Vec<u8>>, io::Error>;

/// Reads `keys` a few at a time, returning each value in the place of its key; a read whose task
/// did not finish carries the [`tokio::task::JoinError`].
async fn read_all(store: &KvStore, keys: &[(&str, &str, &str)]) -> Vec<ReadValue> {
    let mut waiting = keys.iter();
    let mut reading: VecDeque<JoinHandle<ReadValue>> = VecDeque::new();
    let mut values = Vec::with_capacity(keys.len());
    loop {
        let free = CONCURRENT_READS.saturating_sub(reading.len());
        for &(primary, secondary, key) in waiting.by_ref().take(free) {
            let store = store.clone();
            let (primary, secondary, key) =
                (primary.to_string(), secondary.to_string(), key.to_string());
            reading.push_back(tokio::spawn(async move {
                store.read_optional(&primary, &secondary, &key).await
            }));
        }
        let Some(read) = reading.pop_front() else {
            return values;
        };
        let value = read
            .await
            .unwrap_or_else(|source| Err(io::Error::new(io::ErrorKind::Other, source)));
        values.push(value);
    }
}

/// Reads every listed key of one namespace, each value with its key.
async fn read_rows(
    store: &KvStore,
    primary: &'static str,
    secondary: &'static str,
    keys: Vec<String>,
) -> Vec<(String, Result<Vec<u8>, KvError>)> {
    let wanted: Vec<(&str, &str, &str)> = keys
        .iter()
        .map(|key| (primary, secondary, key.as_str()))
        .collect();
    let values = read_all(store, &wanted).await;
    keys.into_iter()
        .zip(values)
        .map(|(key, value)| {
            let value = value
                .and_then(|value| value.ok_or_else(|| io::ErrorKind::NotFound.into()))
                .map_err(|source| read_error_in(primary, secondary, &key, source));
            (key, value)
        })
        .collect()
}

fn all_readable(rows: Vec<(String, Result<Vec<u8>, KvError>)>) -> Result<Vec<LegacyRow>, KvError> {
    rows.into_iter()
        .map(|(key, buf)| buf.map(|buf| LegacyRow { buf, key }))
        .collect()
}

async fn read_legacy(store: &KvStore) -> Result<LegacyStore, KvError> {
    let payment_keys = list_payments_oldest_first(store).await?;
    let inbound_keys = list(store, LEGACY_INBOUND_PRIMARY, NO_SECONDARY).await?;
    let send_keys = list(store, PRIMARY, SENDS_SECONDARY).await?;
    let payments = read_rows(store, LEGACY_PAYMENTS_PRIMARY, NO_SECONDARY, payment_keys).await;
    let inbound = read_rows(store, LEGACY_INBOUND_PRIMARY, NO_SECONDARY, inbound_keys).await;
    let sends = read_rows(store, PRIMARY, SENDS_SECONDARY, send_keys).await;
    Ok(LegacyStore {
        inbound: all_readable(inbound)?,
        payments: all_readable(payments)?,
        sends: sends
            .into_iter()
            .map(|(key, buf)| match buf {
                Err(KvError::CorruptRecord { source, .. }) => Ok((key, Err(source))),
                Err(error) => Err(error),
                Ok(buf) => Ok((key, Ok(buf))),
            })
            .collect::<Result<_, _>>()?,
    })
}

/// Those of `chunk` the store does not already hold.
async fn missing(store: &KvStore, chunk: Vec<BatchOp>) -> Result<Vec<BatchOp>, KvError> {
    let keys: Vec<(&str, &str, &str)> = chunk.iter().map(BatchOp::key_parts).collect();
    let held = read_all(store, &keys).await;
    chunk
        .into_iter()
        .zip(held)
        .filter_map(|(op, held)| match held {
            Err(source) => {
                let (primary, secondary, key) = op.key_parts();
                let operation = KvOperation::Read {
                    primary: primary.to_string(),
                    secondary: secondary.to_string(),
                    key: key.to_string(),
                };
                Some(Err(kv_io(operation, source)))
            }
            Ok(held) => {
                let written = matches!(&op, BatchOp::Put { buf, .. } if held.as_ref() == Some(buf));
                (!written).then_some(Ok(op))
            }
        })
        .collect()
}

async fn write_chunks(
    store: &KvStore,
    ops: Vec<BatchOp>,
    start: MigrationStart,
) -> Result<(), KvError> {
    let mut ops = ops.into_iter();
    loop {
        let chunk: Vec<BatchOp> = ops.by_ref().take(CHUNK_OPS).collect();
        if chunk.is_empty() {
            return Ok(());
        }
        let chunk = match start {
            MigrationStart::FromBelowV6 | MigrationStart::FromV6 => chunk,
            MigrationStart::Resuming => missing(store, chunk).await?,
        };
        store.write_batch_kv(chunk).await?;
    }
}

/// Removes what schema 7 no longer reads.
async fn remove_legacy(store: &KvStore) -> Result<(), KvError> {
    for key in list(store, PRIMARY, SENDS_SECONDARY).await? {
        // Lazy: on VSS a failed durable removal under `tender` freezes all later money-state writes.
        store
            .remove_lazily(PRIMARY, SENDS_SECONDARY, &key)
            .await
            .map_err(|source| {
                kv_io(
                    KvOperation::Remove {
                        primary: PRIMARY.to_string(),
                        secondary: SENDS_SECONDARY.to_string(),
                        key: key.clone(),
                    },
                    source,
                )
            })?;
    }
    for (primary, secondary) in [
        (LEGACY_INBOUND_PRIMARY, NO_SECONDARY),
        (LEGACY_INBOUND_PRIMARY, LEGACY_INBOUND_META_SECONDARY),
        (LEGACY_PAYMENTS_PRIMARY, NO_SECONDARY),
    ] {
        let ops = list(store, primary, secondary)
            .await?
            .into_iter()
            .filter(|key| {
                secondary != LEGACY_INBOUND_META_SECONDARY || key == LEGACY_INBOUND_VERSION_KEY
            })
            .map(|key| BatchOp::Remove {
                primary_namespace: primary.to_string(),
                secondary_namespace: secondary.to_string(),
                key,
            })
            .collect();
        write_chunks(store, ops, MigrationStart::FromV6).await?;
    }
    Ok(())
}

/// Rewrites a store on schema 6 or older into schema 7. Every legacy record is decoded before the
/// first write, so one that cannot be leaves the store to the build that wrote it.
pub(crate) async fn migrate_v6_to_v7(
    store: &KvStore,
    network: Network,
    start: MigrationStart,
) -> Result<(), KvError> {
    let Plan {
        onchain,
        passed_over,
        tender,
    } = plan(read_legacy(store).await?)?;
    for (key, source) in passed_over {
        log::warn!("passing over undecodable record {PRIMARY}/{SENDS_SECONDARY}/{key}: {source}");
    }

    if start == MigrationStart::FromBelowV6 {
        write_schema(
            store,
            SchemaVersion {
                network,
                version: 6,
            },
        )
        .await?;
    }
    if start != MigrationStart::Resuming {
        let marker = MigrationMarker {
            from_version: 6,
            to_version: SCHEMA_VERSION,
        };
        store
            .write_batch_kv(vec![put_op(META_SECONDARY, MIGRATION_KEY, marker.encode())])
            .await?;
    }
    write_chunks(store, onchain, start).await?;
    write_chunks(store, tender, start).await?;
    let current = SchemaVersion {
        network,
        version: SCHEMA_VERSION,
    };
    store
        .write_batch_kv(vec![
            put_op(META_SECONDARY, SCHEMA_VERSION_KEY, current.encode()),
            remove_op(META_SECONDARY, MIGRATION_KEY),
        ])
        .await?;

    if let Err(error) = remove_legacy(store).await {
        log::warn!(
            "the payment records of schema 6 were not all removed: {}",
            report::causes(&error)
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tender_ldk_engine::bitcoin::Txid;
    use tender_ldk_engine::bitcoin::hashes::Hash as _;
    use tender_ldk_engine::io::BatchKVStoreSync;
    use tender_ldk_engine::lightning::events::PaymentFailureReason;
    use tender_ldk_engine::lightning::ln::msgs::DecodeError;
    use tender_ldk_engine::lightning::util::persist::{
        KVStoreSync, PageToken, PaginatedKVStoreSync, PaginatedKVStoreSyncWrapper,
        PaginatedListResponse,
    };
    use tender_ldk_engine::lightning::util::ser::{BigSize, Readable, Writeable};
    use tender_ldk_engine::payment::{
        ConfirmationStatus, PaymentDetails, PaymentKind, PaymentStatus,
    };

    use super::*;
    use crate::kv::{Memory, encode_send_failure, init_schema};
    use crate::pay::Reason;
    use crate::temp_data_dir::TempDataDir;

    const ONCHAIN: &str = ONCHAIN_TX_RECORDS_PRIMARY_NAMESPACE;

    fn block_on<F: Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(future)
    }

    fn kv_of<S>(store: Arc<S>) -> KvStore
    where
        S: PaginatedKVStoreSync + BatchKVStoreSync + Send + Sync + 'static,
    {
        KvStore::from_store(PaginatedKVStoreSyncWrapper(store))
    }

    fn hex(bytes: [u8; 32]) -> String {
        payment_hash_key(PaymentHash(bytes))
    }

    /// 32 bytes that differ for each `n` and sort in no useful order.
    fn bytes(tag: u8, n: u16) -> [u8; 32] {
        let [high, low] = n.to_be_bytes();
        let mut bytes = [tag; 32];
        bytes[0] = low.wrapping_mul(91);
        bytes[1] = high;
        bytes[2] = low;
        bytes
    }

    fn details(
        id: [u8; 32],
        kind: PaymentKind,
        direction: PaymentDirection,
        status: PaymentStatus,
    ) -> PaymentDetails {
        PaymentDetails {
            id: PaymentId(id),
            kind,
            amount_msat: Some(1_000),
            fee_paid_msat: None,
            direction,
            status,
            latest_update_timestamp: 1_700_000_000,
        }
    }

    fn bolt11(
        id: [u8; 32],
        hash: [u8; 32],
        direction: PaymentDirection,
        status: PaymentStatus,
    ) -> Vec<u8> {
        let kind = PaymentKind::Bolt11 {
            hash: PaymentHash(hash),
            preimage: None,
            secret: None,
            counterparty_skimmed_fee_msat: None,
        };
        details(id, kind, direction, status).encode()
    }

    fn claimed(id: [u8; 32], hash: [u8; 32]) -> Vec<u8> {
        bolt11(
            id,
            hash,
            PaymentDirection::Inbound,
            PaymentStatus::Succeeded,
        )
    }

    fn sent(hash: [u8; 32], status: PaymentStatus) -> Vec<u8> {
        bolt11(hash, hash, PaymentDirection::Outbound, status)
    }

    fn spontaneous(id: [u8; 32], hash: [u8; 32]) -> Vec<u8> {
        let kind = PaymentKind::Spontaneous {
            hash: PaymentHash(hash),
            preimage: None,
        };
        details(
            id,
            kind,
            PaymentDirection::Inbound,
            PaymentStatus::Succeeded,
        )
        .encode()
    }

    fn onchain(id: [u8; 32]) -> Vec<u8> {
        let kind = PaymentKind::Onchain {
            txid: Txid::from_byte_array(id),
            status: ConfirmationStatus::Unconfirmed,
            tx_type: None,
        };
        details(id, kind, PaymentDirection::Inbound, PaymentStatus::Pending).encode()
    }

    /// `record` with a field this build does not know.
    fn with_unknown_field(record: &[u8]) -> Vec<u8> {
        let mut fields = record;
        let _: BigSize = Readable::read(&mut fields).unwrap();
        let mut fields = fields.to_vec();
        BigSize(1_000_999).write(&mut fields).unwrap();
        BigSize(1).write(&mut fields).unwrap();
        fields.push(7);
        let mut out = BigSize(fields.len() as u64).encode();
        out.extend(fields);
        out
    }

    /// `record` as a build that kept no timestamp wrote it.
    fn without_timestamp(record: &[u8]) -> Vec<u8> {
        const TIMESTAMP: u64 = 5;
        let mut rest = record;
        let _: BigSize = Readable::read(&mut rest).unwrap();
        let mut fields = Vec::new();
        while !rest.is_empty() {
            let kind: BigSize = Readable::read(&mut rest).unwrap();
            let length: BigSize = Readable::read(&mut rest).unwrap();
            let (value, after) = rest.split_at(usize::try_from(length.0).unwrap());
            rest = after;
            if kind.0 != TIMESTAMP {
                kind.write(&mut fields).unwrap();
                length.write(&mut fields).unwrap();
                fields.extend(value);
            }
        }
        let mut out = BigSize(fields.len() as u64).encode();
        out.extend(fields);
        out
    }

    fn failed_with(hash: [u8; 32], reason: Option<PaymentFailureReason>) -> Vec<u8> {
        let mut payment = DecodedStoredPayment::decode(&sent(hash, PaymentStatus::Failed)).unwrap();
        assert!(payment.apply_legacy_send_failure(reason));
        payment.encode()
    }

    fn send_reason(reason: Option<PaymentFailureReason>) -> Vec<u8> {
        encode_send_failure(Reason::from_ldk(reason))
    }

    fn schema(version: u32) -> Vec<u8> {
        SchemaVersion {
            network: Network::Regtest,
            version,
        }
        .encode()
    }

    fn store_on(version: u32) -> Arc<Memory> {
        let memory = Arc::new(Memory::default());
        memory
            .write(PRIMARY, META_SECONDARY, SCHEMA_VERSION_KEY, schema(version))
            .unwrap();
        memory
    }

    fn write(store: &impl KVStoreSync, at: (&str, &str), id: [u8; 32], buf: Vec<u8>) {
        store.write(at.0, at.1, &hex(id), buf).unwrap();
    }

    const PAYMENTS: (&str, &str) = (LEGACY_PAYMENTS_PRIMARY, NO_SECONDARY);
    const INBOUND: (&str, &str) = (LEGACY_INBOUND_PRIMARY, NO_SECONDARY);
    const SENDS: (&str, &str) = (PRIMARY, SENDS_SECONDARY);

    fn migrate(store: &Arc<Memory>) -> Result<(), KvError> {
        block_on(init_schema(
            &kv_of(Arc::clone(store)),
            Network::Regtest,
            true,
        ))
    }

    fn payment(store: &Memory, id: [u8; 32]) -> Option<Vec<u8>> {
        store.read(PRIMARY, PAYMENTS_SECONDARY, &hex(id)).ok()
    }

    fn entry(store: &Memory, hash: [u8; 32]) -> Option<PaymentHashEntry> {
        store
            .read(PRIMARY, PAYMENT_HASHES_SECONDARY, &hex(hash))
            .ok()
            .map(|buf| PaymentHashEntry::decode(&buf).unwrap())
    }

    const fn indexed(inbound: Option<[u8; 32]>, outbound: Option<[u8; 32]>) -> PaymentHashEntry {
        const fn id(bytes: Option<[u8; 32]>) -> Option<PaymentId> {
            match bytes {
                None => None,
                Some(bytes) => Some(PaymentId(bytes)),
            }
        }
        PaymentHashEntry {
            inbound: id(inbound),
            outbound: id(outbound),
        }
    }

    /// Every key of one namespace with its value, newest first.
    fn rows(kv: &KvStore, primary: &str, secondary: &str) -> Vec<(String, Vec<u8>)> {
        block_on(async {
            let mut rows = Vec::new();
            let mut page = None;
            loop {
                let listed = kv.list_page(primary, secondary, page).await.unwrap();
                for key in listed.keys {
                    let value = kv.read_optional(primary, secondary, &key).await.unwrap();
                    rows.push((key, value.unwrap()));
                }
                page = listed.next_page_token;
                if page.is_none() {
                    return rows;
                }
            }
        })
    }

    /// Everything schema 7 reads.
    fn migrated(kv: &KvStore) -> [Vec<(String, Vec<u8>)>; 4] {
        [
            rows(kv, PRIMARY, META_SECONDARY),
            rows(kv, PRIMARY, PAYMENTS_SECONDARY),
            rows(kv, PRIMARY, PAYMENT_HASHES_SECONDARY),
            rows(kv, ONCHAIN, NO_SECONDARY),
        ]
    }

    /// A store on schema 6 whose every rewrite takes more than one batch.
    fn full_store() -> Arc<Memory> {
        let memory = store_on(6);
        let records = u16::try_from(CHUNK_OPS + 5).unwrap();
        for n in 0..records {
            let (id, hash) = (bytes(1, n), bytes(2, n));
            write(&*memory, PAYMENTS, id, claimed(id, hash));
            write(&*memory, INBOUND, hash, id.to_vec());
            write(&*memory, PAYMENTS, bytes(3, n), onchain(bytes(3, n)));
        }
        let failed = bytes(4, 0);
        write(
            &*memory,
            PAYMENTS,
            failed,
            sent(failed, PaymentStatus::Failed),
        );
        write(
            &*memory,
            SENDS,
            failed,
            send_reason(Some(PaymentFailureReason::RouteNotFound)),
        );
        memory
            .write(
                LEGACY_INBOUND_PRIMARY,
                LEGACY_INBOUND_META_SECONDARY,
                LEGACY_INBOUND_VERSION_KEY,
                vec![1],
            )
            .unwrap();
        memory
    }

    #[derive(Clone, Copy, Debug)]
    enum Crash {
        AfterCommit,
        BeforeCommit,
    }

    /// Fails its `left`-th write and every one after, as a store does for a process that is gone.
    struct Crashing {
        crash: Crash,
        left: AtomicUsize,
        memory: Arc<Memory>,
    }

    impl Crashing {
        fn mutate(&self, commit: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
            let gone = || Err(io::Error::new(io::ErrorKind::Other, "the process is gone"));
            match self.left.load(Ordering::SeqCst) {
                0 => gone(),
                left => {
                    self.left.store(left - 1, Ordering::SeqCst);
                    match (left, self.crash) {
                        (1, Crash::AfterCommit) => commit().and_then(|()| gone()),
                        (1, Crash::BeforeCommit) => gone(),
                        _ => commit(),
                    }
                }
            }
        }
    }

    impl KVStoreSync for Crashing {
        fn read(&self, p: &str, s: &str, k: &str) -> io::Result<Vec<u8>> {
            self.memory.read(p, s, k)
        }
        fn write(&self, p: &str, s: &str, k: &str, buf: Vec<u8>) -> io::Result<()> {
            self.mutate(|| self.memory.write(p, s, k, buf))
        }
        fn remove(&self, p: &str, s: &str, k: &str, lazy: bool) -> io::Result<()> {
            self.mutate(|| self.memory.remove(p, s, k, lazy))
        }
        fn list(&self, p: &str, s: &str) -> io::Result<Vec<String>> {
            self.memory.list(p, s)
        }
    }

    impl PaginatedKVStoreSync for Crashing {
        fn list_paginated(
            &self,
            p: &str,
            s: &str,
            token: Option<PageToken>,
        ) -> io::Result<PaginatedListResponse> {
            self.memory.list_paginated(p, s, token)
        }
    }

    impl BatchKVStoreSync for Crashing {
        fn write_batch(&self, ops: Vec<BatchOp>) -> io::Result<()> {
            self.mutate(|| self.memory.write_batch(ops))
        }
    }

    #[test]
    fn a_crash_at_any_write_of_the_migration_resumes_to_the_same_store() {
        let clean = full_store();
        let before = clean.mutations();
        migrate(&clean).unwrap();
        let writes = clean.mutations() - before;
        let expected = migrated(&kv_of(Arc::clone(&clean)));
        assert_eq!(expected[0], [(SCHEMA_VERSION_KEY.to_string(), schema(7))]);
        for legacy in [PAYMENTS, INBOUND, SENDS] {
            assert_eq!(clean.list(legacy.0, legacy.1).unwrap(), [""; 0]);
        }
        // Marker, two batches on chain, three under `tender`, and the version that ends it.
        let committed_by = 7;
        assert!(writes > committed_by);

        for crash in [Crash::AfterCommit, Crash::BeforeCommit] {
            for left in 1..=writes {
                let memory = full_store();
                let crashed = block_on(init_schema(
                    &kv_of(Arc::new(Crashing {
                        crash,
                        left: AtomicUsize::new(left),
                        memory: Arc::clone(&memory),
                    })),
                    Network::Regtest,
                    true,
                ));
                // Past the new version only the removal of what is left behind can fail.
                assert_eq!(crashed.is_ok(), left > committed_by, "{crash:?} at {left}");

                let resumed_from = memory.mutations();
                let version = memory
                    .read(PRIMARY, META_SECONDARY, SCHEMA_VERSION_KEY)
                    .unwrap();
                migrate(&memory).unwrap();
                assert_eq!(
                    migrated(&kv_of(Arc::clone(&memory))),
                    expected,
                    "{crash:?} at {left}"
                );
                if version == schema(7) {
                    assert_eq!(memory.mutations(), resumed_from, "{crash:?} at {left}");
                }
            }
        }
    }

    #[test]
    fn a_resumed_migration_writes_no_record_twice() {
        let memory = full_store();
        // Everything but the batch that ends the migration.
        let crashed = block_on(init_schema(
            &kv_of(Arc::new(Crashing {
                crash: Crash::BeforeCommit,
                left: AtomicUsize::new(7),
                memory: Arc::clone(&memory),
            })),
            Network::Regtest,
            true,
        ));
        assert!(matches!(crashed, Err(KvError::Io { .. })), "{crashed:?}");
        let kv = kv_of(Arc::clone(&memory));
        let legacy = block_on(read_legacy(&kv)).unwrap();
        let Plan {
            onchain, tender, ..
        } = plan(legacy).unwrap();
        let before = memory.mutations();
        block_on(write_chunks(&kv, onchain, MigrationStart::Resuming)).unwrap();
        block_on(write_chunks(&kv, tender, MigrationStart::Resuming)).unwrap();
        assert_eq!(memory.mutations(), before);
    }

    #[test]
    fn a_reason_merged_into_a_record_without_a_timestamp_encodes_no_clock() {
        let id = bytes(4, 1);
        let reason = Some(PaymentFailureReason::RouteNotFound);
        let record = failed_with(id, reason);
        let memory = store_on(6);
        let legacy = without_timestamp(&sent(id, PaymentStatus::Failed));
        write(&*memory, PAYMENTS, id, legacy);
        write(&*memory, SENDS, id, send_reason(reason));

        migrate(&memory).unwrap();

        let merged = payment(&memory, id).unwrap();
        assert_eq!(without_timestamp(&merged), without_timestamp(&record));
        let read: PaymentDetails = Readable::read(&mut &merged[..]).unwrap();
        assert_eq!(read.latest_update_timestamp, 0);
    }

    #[test]
    fn an_undecodable_payment_or_barrier_leaves_the_store_to_the_older_build() {
        let id = bytes(1, 0);
        let bad_key = "not-hex".to_string();
        for (at, key, buf, expected) in [
            (
                PAYMENTS,
                hex(id),
                vec![0xff, 0x00],
                RecordDecodeError::InvalidPayment(DecodeError::ShortRead),
            ),
            (
                PAYMENTS,
                hex(id),
                [sent(id, PaymentStatus::Succeeded), vec![0; 3]].concat(),
                RecordDecodeError::TrailingBytes { count: 3 },
            ),
            (
                PAYMENTS,
                hex(id),
                [onchain(id), vec![0]].concat(),
                RecordDecodeError::TrailingBytes { count: 1 },
            ),
            (
                PAYMENTS,
                hex(id),
                sent(bytes(1, 1), PaymentStatus::Succeeded),
                RecordDecodeError::MismatchedPaymentId {
                    expected: Box::new(PaymentId(id)),
                    recorded: Box::new(PaymentId(bytes(1, 1))),
                },
            ),
            (
                PAYMENTS,
                hex(id),
                onchain(bytes(1, 1)),
                RecordDecodeError::MismatchedPaymentId {
                    expected: Box::new(PaymentId(id)),
                    recorded: Box::new(PaymentId(bytes(1, 1))),
                },
            ),
            (
                PAYMENTS,
                bad_key.clone(),
                onchain(id),
                RecordDecodeError::InvalidKey,
            ),
            (
                INBOUND,
                hex(id),
                vec![1; 31],
                RecordDecodeError::InvalidLength {
                    expected: 32,
                    found: 31,
                },
            ),
            (INBOUND, bad_key, vec![1; 32], RecordDecodeError::InvalidKey),
        ] {
            for version in [5, 6] {
                let memory = store_on(version);
                write(&*memory, PAYMENTS, bytes(3, 1), onchain(bytes(3, 1)));
                memory.write(at.0, at.1, &key, buf.clone()).unwrap();
                let before = memory.mutations();
                let refused = migrate(&memory);
                assert!(
                    matches!(
                        &refused,
                        Err(KvError::CorruptRecord { key: k, primary, secondary, source })
                            if **k == *key
                                && (*primary, *secondary) == at
                                && *source == expected
                    ),
                    "{refused:?}"
                );
                assert_eq!(memory.mutations(), before);
                assert_eq!(
                    memory
                        .read(PRIMARY, META_SECONDARY, SCHEMA_VERSION_KEY)
                        .unwrap(),
                    schema(version)
                );
            }
        }
    }

    #[test]
    fn a_legacy_send_reason_moves_only_into_the_failed_record_it_is_for() {
        use PaymentFailureReason::{PaymentExpired, RouteNotFound};

        let [routed, unknown, numbered, pending, succeeded, garbled] =
            [0, 1, 2, 3, 4, 5].map(|n| bytes(5, n));
        let received = bytes(6, 0);
        let memory = store_on(6);
        for (id, record, reason) in [
            (
                routed,
                sent(routed, PaymentStatus::Failed),
                send_reason(Some(RouteNotFound)),
            ),
            (
                unknown,
                sent(unknown, PaymentStatus::Failed),
                send_reason(None),
            ),
            (
                numbered,
                failed_with(numbered, Some(PaymentExpired)),
                send_reason(Some(RouteNotFound)),
            ),
            (
                pending,
                sent(pending, PaymentStatus::Pending),
                send_reason(Some(RouteNotFound)),
            ),
            (
                succeeded,
                sent(succeeded, PaymentStatus::Succeeded),
                send_reason(Some(RouteNotFound)),
            ),
            (garbled, sent(garbled, PaymentStatus::Failed), vec![1, 0xff]),
            (
                received,
                claimed(received, received),
                send_reason(Some(RouteNotFound)),
            ),
        ] {
            write(&*memory, PAYMENTS, id, with_unknown_field(&record));
            write(&*memory, SENDS, id, reason);
        }
        memory
            .write(SENDS.0, SENDS.1, "not-hex", send_reason(None))
            .unwrap();

        migrate(&memory).unwrap();

        // Only a record that takes a reason is encoded again.
        assert_eq!(
            payment(&memory, routed),
            Some(failed_with(routed, Some(RouteNotFound)))
        );
        assert_eq!(payment(&memory, unknown), Some(failed_with(unknown, None)));
        for (id, record) in [
            (numbered, failed_with(numbered, Some(PaymentExpired))),
            (pending, sent(pending, PaymentStatus::Pending)),
            (succeeded, sent(succeeded, PaymentStatus::Succeeded)),
            (garbled, sent(garbled, PaymentStatus::Failed)),
            (received, claimed(received, received)),
        ] {
            assert_eq!(payment(&memory, id), Some(with_unknown_field(&record)));
        }
        assert_eq!(memory.list(SENDS.0, SENDS.1).unwrap(), [""; 0]);
    }

    #[test]
    fn the_index_keeps_every_barrier_and_prefers_a_claim_to_one() {
        let [pointed, unpointed, barred, mixed, keysend, both] =
            [0, 1, 2, 3, 4, 5].map(|n| bytes(7, n));
        let [older, newer, stray, attempt] = [0, 1, 2, 3].map(|n| bytes(8, n));
        let id = |n| bytes(9, n);
        let memory = store_on(6);
        let pending =
            |id, hash| bolt11(id, hash, PaymentDirection::Inbound, PaymentStatus::Pending);
        for (id, record) in [
            (older, claimed(older, pointed)),
            (newer, claimed(newer, pointed)),
            (id(0), claimed(id(0), unpointed)),
            (id(1), claimed(id(1), unpointed)),
            (id(2), claimed(id(2), mixed)),
            (attempt, pending(attempt, mixed)),
            (id(3), spontaneous(id(3), keysend)),
            (id(4), claimed(id(4), both)),
            (both, sent(both, PaymentStatus::Failed)),
        ] {
            write(&*memory, PAYMENTS, id, record);
        }
        for (hash, id) in [(pointed, older), (barred, stray), (mixed, attempt)] {
            write(&*memory, INBOUND, hash, id.to_vec());
        }

        migrate(&memory).unwrap();

        assert_eq!(entry(&memory, pointed), Some(indexed(Some(older), None)));
        assert_eq!(entry(&memory, unpointed), Some(indexed(Some(id(1)), None)));
        assert_eq!(entry(&memory, barred), Some(indexed(Some(stray), None)));
        assert_eq!(entry(&memory, mixed), Some(indexed(Some(id(2)), None)));
        assert_eq!(entry(&memory, keysend), None);
        assert_eq!(entry(&memory, both), Some(indexed(Some(id(4)), Some(both))));
    }

    #[test]
    fn the_index_names_the_send_of_a_hash_whose_outcome_matters_most() {
        use PaymentStatus::{Failed, Pending, Succeeded};
        for (n, (older, newer, newer_is_named)) in (0..).zip([
            (Failed, Failed, true),
            (Failed, Pending, true),
            (Failed, Succeeded, true),
            (Pending, Failed, false),
            (Pending, Pending, true),
            (Pending, Succeeded, true),
            (Succeeded, Failed, false),
            (Succeeded, Pending, false),
            (Succeeded, Succeeded, false),
        ]) {
            let [hash, first, second] = [10, 11, 12].map(|tag| bytes(tag, n));
            let memory = store_on(6);
            for (id, status) in [(first, older), (second, newer)] {
                let record = bolt11(id, hash, PaymentDirection::Outbound, status);
                write(&*memory, PAYMENTS, id, record);
            }

            migrate(&memory).unwrap();

            let named = if newer_is_named { second } else { first };
            assert_eq!(
                entry(&memory, hash),
                Some(indexed(None, Some(named))),
                "{older:?} then {newer:?}"
            );
        }
    }

    #[test]
    fn a_sqlite_store_lists_its_migrated_payments_in_the_order_they_were_made() {
        let dir = TempDataDir::new("migration-order");
        for resumed in [false, true] {
            let path = std::path::Path::new(dir.0.as_ref()).join(if resumed {
                "resumed"
            } else {
                "clean"
            });
            let sqlite = tender_ldk_engine::io::sqlite_store::SqliteStore::new(path, None, None);
            let (_, kv) = crate::kv::SharedStore::pair(sqlite.unwrap());
            let ids = |tag| [0, 1, 2, 3, 4].map(|n| bytes(tag, n));
            block_on(async {
                kv.write(PRIMARY, META_SECONDARY, SCHEMA_VERSION_KEY, schema(6))
                    .await
                    .unwrap();
                for (paid, deposited) in ids(1).into_iter().zip(ids(2)) {
                    for (id, record) in
                        [(paid, claimed(paid, paid)), (deposited, onchain(deposited))]
                    {
                        kv.write(PAYMENTS.0, PAYMENTS.1, &hex(id), record)
                            .await
                            .unwrap();
                    }
                }
                if resumed {
                    let marker = MigrationMarker {
                        from_version: 6,
                        to_version: 7,
                    };
                    kv.write(PRIMARY, META_SECONDARY, MIGRATION_KEY, marker.encode())
                        .await
                        .unwrap();
                    let Plan {
                        mut onchain,
                        mut tender,
                        ..
                    } = plan(read_legacy(&kv).await.unwrap()).unwrap();
                    onchain.truncate(2);
                    tender.truncate(3);
                    kv.write_batch(onchain).await.unwrap();
                    kv.write_batch(tender).await.unwrap();
                }
                init_schema(&kv, Network::Regtest, true).await.unwrap();
            });
            let newest_first = |tag| {
                let mut keys = ids(tag).map(hex).to_vec();
                keys.reverse();
                keys
            };
            for (primary, secondary, tag) in
                [(PRIMARY, PAYMENTS_SECONDARY, 1), (ONCHAIN, NO_SECONDARY, 2)]
            {
                let listed: Vec<String> = rows(&kv, primary, secondary)
                    .into_iter()
                    .map(|(key, _)| key)
                    .collect();
                assert_eq!(listed, newest_first(tag), "resumed: {resumed}");
            }
        }
    }

    /// Panics on every read.
    struct Panicking;

    impl KVStoreSync for Panicking {
        fn read(&self, _: &str, _: &str, _: &str) -> io::Result<Vec<u8>> {
            panic!("the read panicked")
        }
        fn write(&self, _: &str, _: &str, _: &str, _: Vec<u8>) -> io::Result<()> {
            unreachable!()
        }
        fn remove(&self, _: &str, _: &str, _: &str, _: bool) -> io::Result<()> {
            unreachable!()
        }
        fn list(&self, _: &str, _: &str) -> io::Result<Vec<String>> {
            unreachable!()
        }
    }

    impl PaginatedKVStoreSync for Panicking {
        fn list_paginated(
            &self,
            _: &str,
            _: &str,
            _: Option<PageToken>,
        ) -> io::Result<PaginatedListResponse> {
            unreachable!()
        }
    }

    impl BatchKVStoreSync for Panicking {
        fn write_batch(&self, _: Vec<BatchOp>) -> io::Result<()> {
            unreachable!()
        }
    }

    #[test]
    fn a_read_whose_task_panics_keeps_the_join_error() {
        let values = block_on(read_all(
            &kv_of(Arc::new(Panicking)),
            &[(PRIMARY, "test", "key")],
        ));
        let [Err(error)] = &values[..] else {
            panic!("{values:?}");
        };
        let cause = error.get_ref().unwrap();
        let join = cause.downcast_ref::<tokio::task::JoinError>().unwrap();
        assert!(join.is_panic());
    }

    #[test]
    fn concurrent_reads_return_each_value_in_the_place_of_its_key() {
        let memory = Arc::new(Memory::default());
        let keys: Vec<String> = (0..120).map(|n| hex(bytes(1, n))).collect();
        for key in keys.iter().step_by(2) {
            memory
                .write(PRIMARY, "test", key, key.clone().into_bytes())
                .unwrap();
        }
        let wanted: Vec<_> = keys
            .iter()
            .map(|key| (PRIMARY, "test", key.as_str()))
            .collect();
        let values = block_on(read_all(&kv_of(memory), &wanted));
        for (n, (key, value)) in keys.iter().zip(values).enumerate() {
            let expected = (n % 2 == 0).then(|| key.clone().into_bytes());
            assert_eq!(value.unwrap(), expected);
        }
    }
}
