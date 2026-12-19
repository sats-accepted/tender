//! Spec 04, Key layout and schema versioning: the wallet's `tender` primary namespace in LDK
//! Node's `PaginatedKVStore`, schema checks, and wipe guard.

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use ldk_node::lightning::io;
use ldk_node::lightning::util::persist::{
    KVStore, PageToken, PaginatedKVStore, PaginatedListResponse,
};
use tender_core::network::{Network, NotNetwork};

/// Primary namespace for every wallet record in LDK Node's `PaginatedKVStore`.
pub(crate) const PRIMARY: &str = "tender";
/// Secondary namespace for store metadata (`schema_version`, `migration`).
pub(crate) const META_SECONDARY: &str = "";
pub(crate) const SCHEMA_VERSION_KEY: &str = "schema_version";
pub(crate) const MIGRATION_KEY: &str = "migration";

pub(crate) const RECORD_VERSION: u8 = 1;
pub(crate) const SCHEMA_VERSION: u32 = 1;

/// Known secondary namespaces under `tender` checked for unexpected orphan keys when
/// `schema_version` is absent.
const KNOWN_SECONDARIES: [&str; 5] = [
    "invoices",
    "onchain_payments",
    "open_invoices",
    "sends",
    "splice_ins",
];

/// LDK Node, `rust-lightning`, and `lightning-liquidity` `(primary, secondary)` namespaces
/// checked by the `tender`-wipe guard (spec 04, Evidence).
const LDK_NAMESPACES: [(&str, &str); 21] = [
    ("", ""),
    ("archived_monitors", ""),
    ("bdk_wallet", ""),
    ("channel_tx_facts", ""),
    ("forwarded_payments", "channel_pair_stats"),
    ("forwarded_payments", "channel_stats"),
    ("forwarded_payments", "details"),
    ("forwarded_payments", "replay_markers"),
    ("inbound_payments_by_hash", ""),
    ("lightning_liquidity_state", ""),
    ("lightning_liquidity_state", "lsps1_service"),
    ("lightning_liquidity_state", "lsps2_service"),
    ("lightning_liquidity_state", "lsps5_service"),
    ("lsps2_cache_targets", ""),
    ("lsps2_leases", ""),
    ("monitors", ""),
    ("payments", ""),
    ("pending_payments", ""),
    ("splice_watch", ""),
    ("splice_watch", "settled"),
    ("static_invoices", ""),
];

/// Written by VSS init before `tender / "" / schema_version`; ignored in `("", "")` while
/// `store.mode` is `initializing` (spec 04, Key layout and schema versioning).
const VSS_SCHEMA_VERSION_KEY: &str = "vss_schema_version";

/// Moves one owned `PaginatedKVStore` into a shared `Arc` for LDK Node and `tender`.
pub(crate) struct SharedStore<S>(Arc<S>);

impl<S: PaginatedKVStore + Send + Sync + 'static> SharedStore<S> {
    pub(crate) fn pair(store: S) -> (Self, KvStore) {
        let shared = Arc::new(store);
        (Self(Arc::clone(&shared)), KvStore(shared))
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

    fn list_async(
        &self,
        primary: &str,
        secondary: &str,
    ) -> BoxFuture<Result<Vec<String>, io::Error>>;
}

impl<S: KVStore + Send + Sync + 'static> DynKv for S {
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

    fn list_async(
        &self,
        primary: &str,
        secondary: &str,
    ) -> BoxFuture<Result<Vec<String>, io::Error>> {
        Box::pin(self.list(primary, secondary))
    }
}

#[derive(Clone)]
pub(crate) struct KvStore(Arc<dyn DynKv>);

impl KvStore {
    pub(crate) async fn read_optional(
        &self,
        primary: &str,
        secondary: &str,
        key: &str,
    ) -> Result<Option<Vec<u8>>, io::Error> {
        match self.0.read_async(primary, secondary, key).await {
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
        self.0.write_async(primary, secondary, key, buf).await
    }

    pub(crate) async fn list(
        &self,
        primary: &str,
        secondary: &str,
    ) -> Result<Vec<String>, io::Error> {
        self.0.list_async(primary, secondary).await
    }
}

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum RecordDecodeError {
    #[error("record is empty")]
    Empty,
    #[error("record is {found} bytes; expected {expected}")]
    InvalidLength { expected: usize, found: usize },
    #[error("record text is not valid UTF-8")]
    NotUtf8,
    #[error("record is {len} bytes; expected at least {min_len}")]
    Truncated { len: usize, min_len: usize },
    #[error("record names unknown network")]
    UnknownNetwork(#[source] NotNetwork),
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
    Write {
        primary: String,
        secondary: String,
        key: String,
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
            Self::Write {
                primary,
                secondary,
                key,
            } => write!(f, "writing {primary}/{secondary}/{key}"),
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
        operation: KvOperation,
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

async fn read_migration(store: &KvStore) -> Result<Option<MigrationMarker>, KvError> {
    let bytes = store
        .read_optional(PRIMARY, META_SECONDARY, MIGRATION_KEY)
        .await
        .map_err(|source| KvError::Io {
            operation: KvOperation::Read {
                primary: PRIMARY.to_string(),
                secondary: META_SECONDARY.to_string(),
                key: MIGRATION_KEY.to_string(),
            },
            source: source.into(),
        })?;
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
        let keys = store
            .list(PRIMARY, secondary)
            .await
            .map_err(|source| KvError::Io {
                operation: KvOperation::List {
                    primary: PRIMARY.to_string(),
                    secondary: secondary.to_string(),
                },
                source: source.into(),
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
        let keys = store
            .list(primary, secondary)
            .await
            .map_err(|source| KvError::Io {
                operation: KvOperation::List {
                    primary: primary.to_string(),
                    secondary: secondary.to_string(),
                },
                source: source.into(),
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
) -> Result<(), KvError> {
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
        // Schema 1 is the initial version, so no migration transition exists yet.
        return Err(KvError::UnexpectedMigration {
            current: found.version,
            from: marker.from_version,
            to: marker.to_version,
        });
    }
    Ok(())
}

/// Checks or initializes `tender / "" / schema_version` and `tender / "" / migration` before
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
        .map_err(|source| KvError::Io {
            operation: KvOperation::Read {
                primary: PRIMARY.to_string(),
                secondary: META_SECONDARY.to_string(),
                key: SCHEMA_VERSION_KEY.to_string(),
            },
            source: source.into(),
        })?;

    match schema_bytes {
        None => {
            if migration.is_some() {
                return Err(KvError::OrphanData {
                    secondary: META_SECONDARY.to_string(),
                    key: MIGRATION_KEY.to_string(),
                });
            }
            ensure_fresh_store(store, store_mode_ready).await?;
            let fresh = SchemaVersion {
                version: SCHEMA_VERSION,
                network: expected_network,
            };
            store
                .write(PRIMARY, META_SECONDARY, SCHEMA_VERSION_KEY, fresh.encode())
                .await
                .map_err(|source| KvError::Io {
                    operation: KvOperation::Write {
                        primary: PRIMARY.to_string(),
                        secondary: META_SECONDARY.to_string(),
                        key: SCHEMA_VERSION_KEY.to_string(),
                    },
                    source: source.into(),
                })
        }
        Some(bytes) => verify_existing_schema(&bytes, expected_network, migration),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::collections::btree_map::Entry;
    use std::sync::Mutex;

    use ldk_node::lightning::util::persist::{
        KVStoreSync, PageToken, PaginatedKVStoreSync, PaginatedKVStoreSyncWrapper,
        PaginatedListResponse,
    };

    use super::*;

    type Entries = BTreeMap<[String; 3], (usize, Vec<u8>)>;

    #[derive(Default)]
    struct Memory(Mutex<(usize, Entries)>);

    impl Memory {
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
    }

    impl KVStoreSync for Memory {
        fn read(&self, primary: &str, secondary: &str, key: &str) -> io::Result<Vec<u8>> {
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
            let mut store = self.0.lock().unwrap();
            let (created, entries) = &mut *store;
            match entries.entry([primary.into(), secondary.into(), key.into()]) {
                Entry::Occupied(mut entry) => entry.get_mut().1 = value,
                Entry::Vacant(entry) => {
                    *created += 1;
                    entry.insert((*created, value));
                }
            }
            Ok(())
        }

        fn remove(&self, primary: &str, secondary: &str, key: &str, _lazy: bool) -> io::Result<()> {
            self.0
                .lock()
                .unwrap()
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
            _page_token: Option<PageToken>,
        ) -> io::Result<PaginatedListResponse> {
            let mut keys = self.keys(primary, secondary);
            keys.sort_unstable_by_key(|(created, _)| std::cmp::Reverse(*created));
            Ok(PaginatedListResponse {
                keys: keys.into_iter().map(|(_, key)| key).collect(),
                next_page_token: None,
            })
        }
    }

    fn kv_with(memory: Arc<Memory>) -> KvStore {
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
            ("splice_watch", "settled", "tx1"),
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
            Err(KvError::NewerSchema { found: 2, known: 1 })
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
                to: 2,
                known: 1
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
                    from_version: 1,
                    to_version: 1,
                }
                .encode(),
            )
            .unwrap();
        let kv = kv_with(Arc::clone(&memory));
        assert!(matches!(
            block_on(init_schema(&kv, Network::Regtest, true)),
            Err(KvError::UnexpectedMigration {
                current: 1,
                from: 1,
                to: 1
            })
        ));
    }
}
