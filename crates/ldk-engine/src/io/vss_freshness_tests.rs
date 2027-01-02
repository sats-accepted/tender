// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lightning::io::{self, ErrorKind};
use lightning::util::persist::{
    KVStore, MigratableKVStore, PaginatedKVStore, MONITOR_UPDATING_PERSISTER_PREPEND_SENTINEL,
};
use lightning::util::ser::Writeable;
use vss_client::types::{
    AcquireLeaseRequest, DeleteObjectRequest, ErrorCode, KeyValue, LeaseState, PutObjectRequest,
};

use crate::io::freshness::{
    FreshnessCell, FreshnessCellError, FreshnessCellState, FreshnessHandoffState, FreshnessMark,
    FreshnessMismatch, FreshnessOptions, FreshnessStartMode, KeyMismatch, StoreIdentity,
};
use crate::io::vss_lease_tests::{no_renewal, open, refused, Fault, MockVss};
use crate::io::vss_manifest::{
    check_before_acquire, check_lineage, latest_update_id, AttachedCell, Body, CellWriteFailed,
    CellWritePolicy, Expected, GateFrozen, Manifest, ManifestError, Slot, MANIFEST_KEY,
};
use crate::io::vss_store::{VssOptions, VssRuntime, VssStartMode, VssStore, VssStoreBuildError};

#[derive(Clone, Copy, PartialEq)]
enum CellFault {
    Read,
    Write,
    Panic,
}

/// A cell in memory that notes how many writes the server had seen at each of its own.
struct MemoryCell {
    server: Arc<MockVss>,
    state: Mutex<Option<FreshnessCellState>>,
    writes: Mutex<Vec<(FreshnessCellState, usize)>>,
    fault: Mutex<Option<CellFault>>,
}

impl MemoryCell {
    fn new(server: &Arc<MockVss>) -> Arc<Self> {
        Arc::new(Self {
            server: Arc::clone(server),
            state: Mutex::default(),
            writes: Mutex::default(),
            fault: Mutex::default(),
        })
    }

    fn state(&self) -> Option<FreshnessCellState> {
        *self.state.lock().unwrap()
    }

    fn seq(&self) -> u64 {
        self.state().unwrap().mark.freshness_seq
    }

    fn set(&self, state: Option<FreshnessCellState>) {
        *self.state.lock().unwrap() = state;
    }

    fn hand_off(&self) {
        let mut state = self.state().unwrap();
        state.handoff = FreshnessHandoffState::HandedOff;
        self.set(Some(state));
    }

    fn fail(&self, fault: CellFault) {
        *self.fault.lock().unwrap() = Some(fault);
    }
}

impl FreshnessCell for MemoryCell {
    fn read<'a>(
        &'a self,
        _: &'a StoreIdentity,
    ) -> Pin<
        Box<
            dyn Future<Output = Result<Option<FreshnessCellState>, FreshnessCellError>> + Send + 'a,
        >,
    > {
        let fault = *self.fault.lock().unwrap();
        let state = self.state();
        Box::pin(async move {
            if fault == Some(CellFault::Read) {
                return Err(FreshnessCellError::Storage {
                    message: "unreadable".to_string(),
                });
            }
            Ok(state)
        })
    }

    fn write<'a>(
        &'a self,
        _: &'a StoreIdentity,
        state: &'a FreshnessCellState,
    ) -> Pin<Box<dyn Future<Output = Result<(), FreshnessCellError>> + Send + 'a>> {
        let state = *state;
        Box::pin(async move {
            let fault = *self.fault.lock().unwrap();
            match fault {
                Some(CellFault::Write) => Err(FreshnessCellError::Storage {
                    message: "full".to_string(),
                }),
                Some(CellFault::Panic) => panic!("cell storage broke"),
                Some(CellFault::Read) | None => {
                    let puts = self.server.count("/putObjects");
                    self.writes.lock().unwrap().push((state, puts));
                    self.set(Some(state));
                    Ok(())
                }
            }
        })
    }
}

fn options(cell: Option<&Arc<MemoryCell>>, mode: FreshnessStartMode) -> VssOptions {
    let (mut options, _lost) = no_renewal();
    options.lease.start_mode = VssStartMode::InitializeEmpty;
    options.freshness = cell.map(|cell| FreshnessOptions {
        cell: Arc::clone(cell) as Arc<dyn FreshnessCell>,
        mode,
    });
    options
}

fn start(server: &MockVss, cell: Option<&Arc<MemoryCell>>) -> VssStore {
    open(server, options(cell, FreshnessStartMode::Normal)).unwrap()
}

/// Has the server report the lease the last start took as released.
fn release_lease(server: &MockVss) {
    let acquires = server.requests::<AcquireLeaseRequest>("/acquireLease");
    let epoch = acquires
        .last()
        .map_or(0, |acquire| acquire.expected_epoch + 1);
    server.observed(LeaseState::Released, epoch, true);
}

fn restart(server: &MockVss, cell: Option<&Arc<MemoryCell>>) -> VssStore {
    release_lease(server);
    start(server, cell)
}

fn refused_restart(
    server: &MockVss,
    cell: Option<&Arc<MemoryCell>>,
    mode: FreshnessStartMode,
) -> VssStoreBuildError {
    release_lease(server);
    let releases = server.count("/releaseLease");
    let error = refused(server, options(cell, mode));
    assert_eq!(server.count("/releaseLease"), releases + 1, "{error}");
    error
}

fn mismatch_of(error: VssStoreBuildError) -> FreshnessMismatch {
    match error {
        VssStoreBuildError::FreshnessMismatch { mismatch, .. } => mismatch,
        other => panic!("expected a freshness mismatch, got {other}"),
    }
}

fn key_mismatch(path: Path, mismatch: KeyMismatch) -> FreshnessMismatch {
    let (primary, secondary, key) = path;
    FreshnessMismatch::Key {
        primary_namespace: primary.to_string(),
        secondary_namespace: secondary.to_string(),
        key: key.to_string(),
        mismatch,
    }
}

type Path = (&'static str, &'static str, &'static str);

const MANAGER: Path = ("", "", "manager");
const MONITOR: Path = ("monitors", "", "m");
const METRICS: Path = ("", "", "node_metrics");

fn update_path(update_id: &'static str) -> Path {
    ("monitor_updates", "m", update_id)
}

fn monitor(latest_update_id: u64) -> Vec<u8> {
    [
        MONITOR_UPDATING_PERSISTER_PREPEND_SENTINEL,
        &[1, 1],
        &latest_update_id.to_be_bytes(),
    ]
    .concat()
}

async fn put(store: &VssStore, (p, s, k): Path, value: &[u8]) -> io::Result<()> {
    KVStore::write(store, p, s, k, value.to_vec()).await
}

async fn delete(store: &VssStore, (p, s, k): Path, lazy: bool) -> io::Result<()> {
    KVStore::remove(store, p, s, k, lazy).await
}

async fn get(store: &VssStore, (p, s, k): Path) -> io::Result<Vec<u8>> {
    KVStore::read(store, p, s, k).await
}

fn name(store: &VssStore, (p, s, k): Path) -> String {
    store.inner.build_obfuscated_key(p, s, k)
}

fn object(server: &MockVss, store: &VssStore, path: Path) -> KeyValue {
    server.script.lock().unwrap().objects[&name(store, path)].clone()
}

fn drop_object(server: &MockVss, store: &VssStore, path: Path) {
    server
        .script
        .lock()
        .unwrap()
        .objects
        .remove(&name(store, path))
        .unwrap();
}

fn serve_object(server: &MockVss, object: KeyValue) {
    server
        .script
        .lock()
        .unwrap()
        .objects
        .insert(object.key.clone(), object);
}

fn snapshot(server: &MockVss) -> HashMap<String, KeyValue> {
    server.script.lock().unwrap().objects.clone()
}

fn puts(server: &MockVss) -> Vec<PutObjectRequest> {
    server.requests("/putObjects")
}

/// The items written and removed by each request after the first `skip`.
fn shapes(server: &MockVss, skip: usize) -> Vec<(usize, usize)> {
    puts(server)
        .iter()
        .skip(skip)
        .map(|put| (put.transaction_items.len(), put.delete_items.len()))
        .collect()
}

fn assert_frozen(result: io::Result<()>) {
    let error = result.expect_err("the gate is frozen");
    let frozen = error.get_ref().and_then(|e| e.downcast_ref::<GateFrozen>());
    assert_eq!(frozen, Some(&GateFrozen), "{error}");
}

#[test]
fn a_cell_state_is_fifty_canonical_bytes() {
    let mark = FreshnessMark {
        lease_epoch: 0x0102,
        freshness_seq: 0x0304,
        lineage_hash: [9; 32],
    };
    for (handoff, byte) in [
        (FreshnessHandoffState::Active, 0),
        (FreshnessHandoffState::HandedOff, 1),
    ] {
        let state = FreshnessCellState { handoff, mark };
        let bytes = state.encode();
        let expected = [
            &[1, byte][..],
            &[0, 0, 0, 0, 0, 0, 1, 2],
            &[0, 0, 0, 0, 0, 0, 3, 4],
            &[9; 32],
        ]
        .concat();
        assert_eq!(bytes.to_vec(), expected);
        assert_eq!(FreshnessCellState::decode(&bytes), Ok(state));
    }

    let valid = FreshnessCellState {
        handoff: FreshnessHandoffState::Active,
        mark,
    }
    .encode();
    for length in [0, 49, 51] {
        let bytes = vec![1; length];
        assert_eq!(
            FreshnessCellState::decode(&bytes),
            Err(FreshnessCellError::InvalidLength { found: length })
        );
    }
    let mut format = valid;
    format[0] = 2;
    assert_eq!(
        FreshnessCellState::decode(&format),
        Err(FreshnessCellError::UnknownFormat { found: 2 })
    );
    let mut handoff = valid;
    handoff[1] = 2;
    assert_eq!(
        FreshnessCellState::decode(&handoff),
        Err(FreshnessCellError::UnknownHandoffState { found: 2 })
    );
}

#[test]
fn the_identity_ignores_url_spelling_and_binds_server_and_store() {
    let identity = StoreIdentity::derive("https://vss.example/api", "store");
    for url in ["HTTPS://VSS.Example:443/api/", "https://vss.example/api//"] {
        assert_eq!(StoreIdentity::derive(url, "store"), identity, "{url}");
    }
    for (url, store_id) in [
        ("http://vss.example/api", "store"),
        ("https://vss.example:8443/api", "store"),
        ("https://vss.example/API", "store"),
        ("https://vss.example/api", "other"),
    ] {
        assert_ne!(
            StoreIdentity::derive(url, store_id),
            identity,
            "{url} {store_id}"
        );
    }
}

fn update(update_id: u64) -> Slot {
    Slot::Update {
        monitor: "m".to_string(),
        update_id,
    }
}

#[test]
fn only_money_state_is_routed() {
    let route = |p, s, k| Slot::route(p, s, k).unwrap();
    assert_eq!(route("", "", "manager"), Some(Slot::Manager));
    assert_eq!(
        route("monitors", "", "m"),
        Some(Slot::Monitor("m".to_string()))
    );
    assert_eq!(route("monitor_updates", "m", "7"), Some(update(7)));
    assert_eq!(
        route("tender", "", "schema_version"),
        Some(Slot::TenderSchema)
    );
    assert_eq!(
        route("tender", "", "migration"),
        Some(Slot::TenderMigration)
    );
    assert_eq!(route("tender", "invoices", "a"), Some(Slot::Unlisted));
    assert_eq!(route("prepared_onchain_txs", "", "a"), Some(Slot::Unlisted));
    assert_eq!(route("input_owners", "", "a"), Some(Slot::Unlisted));
    assert_eq!(
        route("outbound_reservations", "", "a"),
        Some(Slot::Unlisted)
    );
    assert_eq!(route("outbound_tombstones", "", "a"), Some(Slot::Unlisted));
    for (primary, secondary, key) in [
        ("", "", "node_metrics"),
        ("", "", "network_graph"),
        ("archived_monitors", "", "m"),
        ("bdk_wallet", "", "tx_graph"),
        ("monitors", "sub", "m"),
    ] {
        assert_eq!(
            route(primary, secondary, key),
            None,
            "{primary}/{secondary}/{key}"
        );
    }
    for key in ["x", "01", "+1", "00"] {
        let error = Slot::route("monitor_updates", "m", key).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData, "{key}");
    }
}

#[test]
fn a_monitor_supersedes_the_updates_it_has_reached() {
    let mut body = Body::default();
    let slot = Slot::Monitor("m".to_string());
    for update_id in [2, 3, 4] {
        body.put(&update(update_id), 1, b"update").unwrap();
    }
    assert_eq!(body.expected(&update(3)), Expected::Any);

    body.put(&slot, 1, &monitor(2)).unwrap();
    assert_eq!(body.expected(&update(2)), Expected::Any);
    assert!(matches!(body.expected(&update(3)), Expected::Is(_)));

    body.put(&slot, 2, &monitor(3)).unwrap();
    assert!(body.is_superseded(&update(3), false));
    assert!(matches!(body.expected(&update(4)), Expected::Is(_)));

    // The high-water mark never goes back.
    body.put(&slot, 3, &monitor(1)).unwrap();
    assert!(body.is_superseded(&update(3), false));
    assert!(!body.is_superseded(&update(4), false));
    assert_eq!(body.expected(&update(5)), Expected::Absent);

    body.remove(&slot);
    assert!(body.is_superseded(&update(4), true));
    assert!(!body.is_superseded(&update(4), false));
}

#[test]
fn a_real_monitor_gives_up_its_update_id() {
    use lightning::get_monitor;
    use lightning::ln::functional_test_utils::{
        create_announced_chan_between_nodes, create_chanmon_cfgs, create_network, create_node_cfgs,
        create_node_chanmgrs, send_payment,
    };

    let chanmon_cfgs = create_chanmon_cfgs(2);
    let node_cfgs = create_node_cfgs(2, &chanmon_cfgs);
    let node_chanmgrs = create_node_chanmgrs(2, &node_cfgs, &[None, None]);
    let nodes = create_network(2, &node_cfgs, &node_chanmgrs);
    let channel_id = create_announced_chan_between_nodes(&nodes, 0, 1).2;
    send_payment(&nodes[0], &[&nodes[1]], 1_000);

    let monitor = get_monitor!(nodes[0], channel_id);
    let update_id = monitor.get_latest_update_id();
    assert!(update_id > 0);
    let plain = monitor.encode();
    let prefixed = [MONITOR_UPDATING_PERSISTER_PREPEND_SENTINEL, &plain].concat();
    assert_eq!(latest_update_id(&plain).unwrap(), update_id);
    assert_eq!(latest_update_id(&prefixed).unwrap(), update_id);
}

#[test]
fn an_unknown_monitor_format_is_refused() {
    for bytes in [
        &[][..],
        &[1, 1, 0],
        &[2, 2, 0, 0, 0, 0, 0, 0, 0, 1],
        &[0, 1, 0, 0, 0, 0, 0, 0, 0, 1],
    ] {
        assert_eq!(
            latest_update_id(bytes).unwrap_err().kind(),
            ErrorKind::InvalidData
        );
    }
}

#[test]
fn a_manifest_decodes_only_as_written_at_its_version() {
    let mut body = Body::default();
    body.put(&Slot::Manager, 3, b"manager").unwrap();
    body.put(&update(1), 1, b"update").unwrap();
    body.put(&Slot::Monitor("n".to_string()), 2, &monitor(0))
        .unwrap();
    let genesis = Manifest::genesis(4);
    let manifest = genesis.next(5, body);
    assert_eq!(manifest.freshness_seq, 2);
    assert_eq!(manifest.prev_lineage_hash, genesis.lineage_hash);

    let bytes = manifest.encode();
    assert_eq!(Manifest::decode(&bytes, 2), Ok(manifest));
    assert_eq!(
        Manifest::decode(&bytes, 3),
        Err(ManifestError::VersionMismatch {
            served: 3,
            freshness_seq: 2
        })
    );
    let mut format = bytes.clone();
    format[0] = 2;
    assert_eq!(
        Manifest::decode(&format, 2),
        Err(ManifestError::UnknownFormat { found: 2 })
    );
    let mut epoch = bytes.clone();
    epoch[8] ^= 1;
    assert_eq!(
        Manifest::decode(&epoch, 2),
        Err(ManifestError::LineageHashMismatch)
    );
    let longer = [&bytes[..], &[0]].concat();
    assert_eq!(
        Manifest::decode(&longer, 2),
        Err(ManifestError::NonCanonical)
    );
    assert_eq!(
        Manifest::decode(&bytes[..40], 2),
        Err(ManifestError::Undecodable)
    );
    let unleased = Manifest::genesis(0).encode();
    assert_eq!(
        Manifest::decode(&unleased, 1),
        Err(ManifestError::ZeroLeaseEpoch)
    );
}

#[test]
fn only_the_cell_mark_or_its_successor_continues_the_lineage() {
    let first = Manifest::genesis(2);
    let second = first.next(3, Body::default());
    let third = second.next(3, Body::default());
    assert_eq!(check_lineage(&first.mark(), &first, 2), Ok(()));
    assert_eq!(check_lineage(&first.mark(), &second, 3), Ok(()));
    let diverged = |store: &Manifest| {
        Err(FreshnessMismatch::Diverged {
            store: store.mark(),
        })
    };
    assert_eq!(check_lineage(&first.mark(), &third, 3), diverged(&third));
    assert_eq!(check_lineage(&second.mark(), &first, 3), diverged(&first));
    let fork = first.next(4, Body::default());
    assert_eq!(check_lineage(&second.mark(), &fork, 4), diverged(&fork));
    assert_eq!(
        check_lineage(&second.mark(), &second, 2),
        Err(FreshnessMismatch::ManifestAheadOfLease {
            manifest_epoch: 3,
            store_epoch: 2
        })
    );
}

#[test]
fn a_cell_refuses_before_the_lease_what_it_can() {
    let mark = Manifest::genesis(3).mark();
    let active = FreshnessCellState {
        handoff: FreshnessHandoffState::Active,
        mark,
    };
    let handed_off = FreshnessCellState {
        handoff: FreshnessHandoffState::HandedOff,
        mark,
    };

    assert_eq!(
        check_before_acquire(None, Some(LeaseState::Empty), 0),
        Ok(())
    );
    assert_eq!(
        check_before_acquire(Some(&active), Some(LeaseState::Released), 3),
        Ok(())
    );
    assert_eq!(check_before_acquire(Some(&active), None, 4), Ok(()));
    assert_eq!(
        check_before_acquire(Some(&handed_off), None, 3),
        Err(FreshnessMismatch::HandedOff)
    );
    assert_eq!(
        check_before_acquire(Some(&active), Some(LeaseState::Empty), 0),
        Err(FreshnessMismatch::StoreEmpty)
    );
    assert_eq!(
        check_before_acquire(Some(&active), Some(LeaseState::Held), 2),
        Err(FreshnessMismatch::LeaseEpochBehind { store_epoch: 2 })
    );
}

#[tokio::test]
async fn an_empty_store_gets_its_schema_and_manifest_in_one_write() {
    let server = MockVss::start();
    let cell = MemoryCell::new(&server);
    let store = start(&server, Some(&cell));

    let written = puts(&server);
    assert_eq!(written.len(), 1);
    let stamps: Vec<_> = written[0]
        .transaction_items
        .iter()
        .map(|kv| (kv.version, kv.key_seq))
        .collect();
    assert_eq!(stamps, [(0, Some(1)), (0, Some(1))]);
    assert_eq!(
        written[0].transaction_items[1].key,
        name(&store, ("", "", MANIFEST_KEY))
    );
    assert_eq!(written[0].lease_epoch, Some(1));
    let mark = Manifest::genesis(1).mark();
    let active = FreshnessCellState {
        handoff: FreshnessHandoffState::Active,
        mark,
    };
    assert_eq!(cell.state(), Some(active));
    assert!(store.is_freshness_proven());

    let cell_less = MockVss::start();
    assert!(start(&cell_less, None).is_freshness_proven());
}

#[tokio::test]
async fn the_manifest_is_in_no_listing() {
    let server = MockVss::start();
    let store = start(&server, None);
    put(&store, ("", "", "events"), b"events").await.unwrap();

    let listed = ["vss_schema_version", "events"];
    let mut keys = KVStore::list(&store, "", "").await.unwrap();
    keys.sort_by_key(|key| key != "vss_schema_version");
    assert_eq!(keys, listed);
    let mut page = PaginatedKVStore::list_paginated(&store, "", "", None)
        .await
        .unwrap()
        .keys;
    page.sort_by_key(|key| key != "vss_schema_version");
    assert_eq!(page, listed);
    let all = MigratableKVStore::list_all_keys(&store).await.unwrap();
    assert_eq!(all, [(String::new(), String::new(), "events".to_string())]);
}

#[tokio::test]
async fn money_state_is_committed_with_the_manifest_and_nothing_else_is() {
    let server = MockVss::start();
    let cell = MemoryCell::new(&server);
    let store = start(&server, Some(&cell));

    put(&store, MANAGER, b"one").await.unwrap();
    put(&store, ("tender", "invoices", "h"), b"invoice")
        .await
        .unwrap();
    assert_eq!(cell.seq(), 3);
    put(&store, METRICS, b"metrics").await.unwrap();
    delete(&store, METRICS, false).await.unwrap();
    delete(&store, ("tender", "invoices", "h"), true)
        .await
        .unwrap();
    server.wait_for("/deleteObject", 2).await;
    assert_eq!(cell.seq(), 3);
    delete(&store, MANAGER, false).await.unwrap();
    assert_eq!(cell.seq(), 4);
    // Removing what is not there changes no money state.
    delete(&store, MANAGER, false).await.unwrap();
    assert_eq!(cell.seq(), 4);

    assert_eq!(shapes(&server, 1), [(2, 0), (2, 0), (1, 0), (1, 1)]);
    assert_eq!(server.count("/deleteObject"), 3);
    let manifest = name(&store, ("", "", MANIFEST_KEY));
    let commit = &puts(&server)[4];
    assert_eq!(
        (
            &commit.transaction_items[0].key,
            commit.transaction_items[0].version
        ),
        (&manifest, 3)
    );
    assert_eq!(commit.delete_items[0].version, 1);
}

#[tokio::test]
async fn unlisted_records_advance_the_manifest_without_growing_it() {
    let server = MockVss::start();
    let cell = MemoryCell::new(&server);
    let store = start(&server, Some(&cell));
    let manifest_len = || object(&server, &store, ("", "", MANIFEST_KEY)).value.len();
    let empty = manifest_len();
    let before = snapshot(&server);

    for (seq, path) in [
        (2, ("prepared_onchain_txs", "", "a")),
        (3, ("prepared_onchain_txs", "", "b")),
        (4, ("input_owners", "", "input_owners")),
        (5, ("input_owners", "", "input_owners_written")),
        (6, ("outbound_reservations", "", "a")),
        (7, ("outbound_tombstones", "", "a")),
    ] {
        put(&store, path, b"record").await.unwrap();
        assert_eq!((cell.seq(), manifest_len()), (seq, empty), "{path:?}");
    }
    assert_eq!(shapes(&server, 1), [(2, 0); 6]);

    server.script.lock().unwrap().objects = before;
    let error = refused_restart(&server, Some(&cell), FreshnessStartMode::Normal);
    assert!(
        matches!(mismatch_of(error), FreshnessMismatch::Diverged { store } if store.freshness_seq == 1)
    );
}

#[tokio::test]
async fn a_new_store_knows_its_single_keys_are_absent() {
    let server = MockVss::start();
    let store = start(&server, None);
    let lookups = server.count("/listKeyVersions");
    put(&store, MANAGER, b"one").await.unwrap();
    put(&store, ("tender", "", "schema_version"), b"one")
        .await
        .unwrap();
    put(&store, ("tender", "", "migration"), b"one")
        .await
        .unwrap();
    assert_eq!(server.count("/listKeyVersions"), lookups);
}

#[tokio::test]
async fn manifest_key_seqs_are_in_the_order_of_their_commits() {
    let server = MockVss::start();
    let store = start(&server, None);
    server.delay("/putObjects", Duration::from_millis(20));
    let tender = ("tender", "sends", "h");
    let first = monitor(0);
    let (a, b, c) = tokio::join!(
        put(&store, MANAGER, b"one"),
        put(&store, MONITOR, &first),
        put(&store, tender, b"send")
    );
    (a.unwrap(), b.unwrap(), c.unwrap());

    let commits: Vec<_> = puts(&server)[1..]
        .iter()
        .map(|put| {
            let manifest = put.transaction_items.last().unwrap();
            (manifest.version, manifest.key_seq.unwrap())
        })
        .collect();
    let versions: Vec<_> = commits.iter().map(|(version, _)| *version).collect();
    assert_eq!(versions, [1, 2, 3]);
    assert!(
        commits.windows(2).all(|pair| pair[0].1 < pair[1].1),
        "{commits:?}"
    );
}

#[tokio::test]
async fn late_and_orphaned_updates_bypass_the_manifest() {
    let server = MockVss::start();
    let cell = MemoryCell::new(&server);
    let store = start(&server, Some(&cell));
    put(&store, MONITOR, &monitor(3)).await.unwrap();

    put(&store, update_path("2"), b"late").await.unwrap();
    delete(&store, update_path("2"), false).await.unwrap();
    delete(&store, ("monitor_updates", "gone", "9"), false)
        .await
        .unwrap();
    assert_eq!(cell.seq(), 2);
    assert_eq!(shapes(&server, 2), [(1, 0)]);
    assert_eq!(
        server
            .requests::<DeleteObjectRequest>("/deleteObject")
            .len(),
        2
    );

    put(&store, update_path("4"), b"next").await.unwrap();
    delete(&store, MONITOR, false).await.unwrap();
    assert_eq!(cell.seq(), 4);
    delete(&store, update_path("4"), false).await.unwrap();
    assert_eq!(cell.seq(), 4);
    assert_eq!(shapes(&server, 3), [(2, 0), (1, 1)]);
}

#[tokio::test]
async fn a_key_rolled_back_alone_is_refused() {
    for path in [
        MANAGER,
        MONITOR,
        update_path("1"),
        ("tender", "", "schema_version"),
        ("tender", "", "migration"),
    ] {
        let server = MockVss::start();
        let store = start(&server, None);
        put(&store, MONITOR, &monitor(0)).await.unwrap();
        let value = if path == MONITOR { monitor(0) } else { vec![1] };
        if path != MONITOR {
            put(&store, path, &value).await.unwrap();
        }
        let old = object(&server, &store, path);
        put(&store, path, &value).await.unwrap();
        serve_object(&server, old);

        let error = refused_restart(&server, None, FreshnessStartMode::Normal);
        let changed = KeyMismatch::Changed {
            expected_version: 2,
            found_version: 1,
        };
        assert_eq!(mismatch_of(error), key_mismatch(path, changed), "{path:?}");
    }
}

#[tokio::test]
async fn a_missing_key_is_refused() {
    for path in [
        MANAGER,
        MONITOR,
        update_path("1"),
        ("tender", "", "schema_version"),
    ] {
        let server = MockVss::start();
        let store = start(&server, None);
        put(&store, MONITOR, &monitor(0)).await.unwrap();
        if path != MONITOR {
            put(&store, path, b"value").await.unwrap();
        }
        drop_object(&server, &store, path);

        let error = refused_restart(&server, None, FreshnessStartMode::Normal);
        assert_eq!(
            mismatch_of(error),
            key_mismatch(path, KeyMismatch::Missing),
            "{path:?}"
        );
    }
}

#[tokio::test]
async fn a_key_the_manifest_does_not_list_is_refused() {
    for path in [
        MANAGER,
        ("monitors", "", "other"),
        update_path("2"),
        ("tender", "", "migration"),
    ] {
        let server = MockVss::start();
        let store = start(&server, None);
        put(&store, MONITOR, &monitor(0)).await.unwrap();
        let value = if path.0 == "monitors" {
            monitor(0)
        } else {
            vec![1]
        };
        put(&store, path, &value).await.unwrap();
        let removed = object(&server, &store, path);
        delete(&store, path, false).await.unwrap();
        serve_object(&server, removed);

        let error = refused_restart(&server, None, FreshnessStartMode::Normal);
        assert_eq!(
            mismatch_of(error),
            key_mismatch(path, KeyMismatch::Unexpected),
            "{path:?}"
        );
    }
}

#[tokio::test]
async fn a_superseded_update_that_was_left_behind_is_accepted() {
    let server = MockVss::start();
    let store = start(&server, None);
    put(&store, MONITOR, &monitor(0)).await.unwrap();
    put(&store, update_path("1"), b"update").await.unwrap();
    put(&store, MONITOR, &monitor(1)).await.unwrap();

    let store = restart(&server, None);
    let listed = KVStore::list(&store, "monitor_updates", "m").await.unwrap();
    assert_eq!(listed, ["1"]);
}

#[tokio::test]
async fn a_lazy_removal_leaves_a_key_the_manifest_requires() {
    let server = MockVss::start();
    let store = start(&server, None);
    put(&store, MONITOR, &monitor(0)).await.unwrap();
    put(&store, update_path("1"), b"update").await.unwrap();

    delete(&store, update_path("1"), true).await.unwrap();
    // The lazy removals take turns, so the second having been sent means the first is over.
    delete(&store, METRICS, true).await.unwrap();
    server.wait_for("/deleteObject", 1).await;
    assert_eq!(server.count("/deleteObject"), 1);
    let store = restart(&server, None);
    assert_eq!(get(&store, update_path("1")).await.unwrap(), b"update");
}

#[tokio::test]
async fn a_lazy_removal_leaves_a_staged_update() {
    let server = MockVss::start();
    let store = start(&server, None);
    put(&store, update_path("1"), b"update").await.unwrap();

    delete(&store, update_path("1"), true).await.unwrap();
    // The lazy removals take turns, so the second having been sent means the first is over.
    delete(&store, METRICS, true).await.unwrap();
    server.wait_for("/deleteObject", 1).await;
    assert_eq!(server.count("/deleteObject"), 1);
    put(&store, MONITOR, &monitor(0)).await.unwrap();

    let store = restart(&server, None);
    assert_eq!(get(&store, update_path("1")).await.unwrap(), b"update");
}

#[tokio::test]
async fn an_update_ahead_of_its_monitor_is_kept_until_the_monitor_arrives() {
    let server = MockVss::start();
    let cell = MemoryCell::new(&server);
    let store = start(&server, Some(&cell));
    put(&store, update_path("1"), b"one").await.unwrap();
    put(&store, update_path("2"), b"two").await.unwrap();
    assert_eq!(cell.seq(), 3);

    // A crash before the monitor's write.
    let store = restart(&server, Some(&cell));
    put(&store, MONITOR, &monitor(1)).await.unwrap();

    let store = restart(&server, Some(&cell));
    drop_object(&server, &store, update_path("2"));
    let error = refused_restart(&server, Some(&cell), FreshnessStartMode::Normal);
    assert_eq!(
        mismatch_of(error),
        key_mismatch(update_path("2"), KeyMismatch::Missing)
    );
}

#[tokio::test]
async fn an_update_whose_monitor_never_arrived_is_checked_and_may_be_gone() {
    let server = MockVss::start();
    let store = start(&server, None);
    put(&store, update_path("1"), b"one").await.unwrap();
    let old = object(&server, &store, update_path("1"));
    put(&store, update_path("1"), b"two").await.unwrap();
    let current = object(&server, &store, update_path("1"));

    serve_object(&server, old);
    let error = refused_restart(&server, None, FreshnessStartMode::Normal);
    let changed = KeyMismatch::Changed {
        expected_version: 2,
        found_version: 1,
    };
    assert_eq!(mismatch_of(error), key_mismatch(update_path("1"), changed));

    serve_object(&server, current);
    drop_object(&server, &store, update_path("1"));
    let store = restart(&server, None);
    put(&store, MONITOR, &monitor(0)).await.unwrap();
    restart(&server, None);
}

#[tokio::test]
async fn a_removed_update_is_not_handed_to_its_monitor() {
    let server = MockVss::start();
    let cell = MemoryCell::new(&server);
    let store = start(&server, Some(&cell));
    put(&store, update_path("1"), b"one").await.unwrap();
    delete(&store, update_path("1"), false).await.unwrap();
    assert_eq!(cell.seq(), 3);
    put(&store, MONITOR, &monitor(0)).await.unwrap();
    restart(&server, Some(&cell));
}

#[tokio::test]
async fn a_failed_staged_update_removal_freezes_the_gate() {
    let server = MockVss::start();
    let cell = MemoryCell::new(&server);
    let store = start(&server, Some(&cell));
    put(&store, update_path("1"), b"one").await.unwrap();
    server.fault("/putObjects", Fault::Refuse(ErrorCode::ConflictException));
    let error = delete(&store, update_path("1"), false).await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidData, "{error}");
    server.script.lock().unwrap().clear_faults();
    assert_frozen(put(&store, MONITOR, &monitor(0)).await);
    assert_eq!(cell.seq(), 2);
}

#[tokio::test]
async fn what_a_start_verified_is_served_until_it_is_written() {
    let server = MockVss::start();
    let store = start(&server, None);
    put(&store, MONITOR, &monitor(0)).await.unwrap();
    put(&store, MANAGER, b"one").await.unwrap();
    let old = object(&server, &store, MANAGER);
    put(&store, MANAGER, b"two").await.unwrap();

    let store = restart(&server, None);
    serve_object(&server, old.clone());
    drop_object(&server, &store, MONITOR);
    assert_eq!(get(&store, MANAGER).await.unwrap(), b"two");
    assert_eq!(get(&store, MONITOR).await.unwrap(), monitor(0));
    assert_eq!(KVStore::list(&store, "monitors", "").await.unwrap(), ["m"]);

    put(&store, MANAGER, b"three").await.unwrap();
    assert_eq!(get(&store, MANAGER).await.unwrap(), b"three");
    serve_object(&server, old);
    let error = get(&store, MANAGER).await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidData, "{error}");

    put(&store, ("monitors", "", "other"), &monitor(0))
        .await
        .unwrap();
    assert_eq!(
        KVStore::list(&store, "monitors", "").await.unwrap(),
        ["other"]
    );
    assert_eq!(get(&store, MONITOR).await.unwrap(), monitor(0));
}

#[tokio::test]
async fn a_store_without_a_sound_manifest_is_never_adopted() {
    let server = MockVss::start();
    let cell = MemoryCell::new(&server);
    let store = start(&server, Some(&cell));
    let seen = cell.state();

    let mut damaged = object(&server, &store, ("", "", MANIFEST_KEY));
    damaged.value = vec![0xff; 8];
    serve_object(&server, damaged);
    let error = refused_restart(&server, Some(&cell), FreshnessStartMode::Normal);
    assert!(
        matches!(
            mismatch_of(error),
            FreshnessMismatch::CorruptManifest { .. }
        ),
        "a damaged manifest"
    );

    drop_object(&server, &store, ("", "", MANIFEST_KEY));
    for mode in [FreshnessStartMode::Normal, FreshnessStartMode::ResetCell] {
        assert_eq!(
            refused_restart(&server, Some(&cell), mode),
            VssStoreBuildError::MissingFreshnessManifest
        );
    }
    assert_eq!(cell.state(), seen);
}

#[tokio::test]
async fn a_store_rolled_back_as_a_whole_is_refused_by_the_cell_alone() {
    let server = MockVss::start();
    let cell = MemoryCell::new(&server);
    let store = start(&server, Some(&cell));
    put(&store, MANAGER, b"one").await.unwrap();
    let old = snapshot(&server);
    put(&store, MANAGER, b"two").await.unwrap();
    put(&store, MANAGER, b"three").await.unwrap();
    let seen = cell.state();
    server.script.lock().unwrap().objects = old;

    let written = puts(&server).len();
    let error = refused_restart(&server, Some(&cell), FreshnessStartMode::Normal);
    assert!(
        matches!(mismatch_of(error), FreshnessMismatch::Diverged { store } if store.freshness_seq == 2)
    );
    assert_eq!(cell.state(), seen);
    assert_eq!(puts(&server).len(), written);

    let store = restart(&server, None);
    assert!(!store.is_freshness_proven());
    assert_eq!(get(&store, MANAGER).await.unwrap(), b"one");
}

#[tokio::test]
async fn a_commit_the_cell_missed_is_recorded_before_the_next_advance() {
    let server = MockVss::start();
    let cell = MemoryCell::new(&server);
    let store = start(&server, Some(&cell));
    let before = cell.state();
    put(&store, MANAGER, b"one").await.unwrap();
    let missed = cell.state().unwrap();
    // A crash between the acknowledgement and the cell's write.
    cell.set(before);

    let written = puts(&server).len();
    cell.writes.lock().unwrap().clear();
    let store = restart(&server, Some(&cell));
    let writes = cell.writes.lock().unwrap().clone();
    assert_eq!(writes[0], (missed, written));
    assert_eq!(
        (writes[1].0.mark.freshness_seq, writes[1].1),
        (3, written + 1)
    );
    assert_eq!(writes.len(), 2);
    assert!(store.is_freshness_proven());
}

#[tokio::test]
async fn a_cell_refuses_a_start_before_the_lease_is_taken() {
    let server = MockVss::start();
    let cell = MemoryCell::new(&server);
    drop(start(&server, Some(&cell)));
    let active = cell.state().unwrap();
    let leases = server.count("/acquireLease");
    let refused_unleased = |state, epoch| {
        server.observed(state, epoch, true);
        let error = refused(&server, options(Some(&cell), FreshnessStartMode::Normal));
        assert_eq!(server.count("/acquireLease"), leases);
        error
    };

    for (state, epoch, expected) in [
        (LeaseState::Empty, 0, FreshnessMismatch::StoreEmpty),
        (
            LeaseState::UnleasedNonEmpty,
            0,
            FreshnessMismatch::LeaseEpochBehind { store_epoch: 0 },
        ),
    ] {
        assert_eq!(mismatch_of(refused_unleased(state, epoch)), expected);
    }
    cell.hand_off();
    assert_eq!(
        mismatch_of(refused_unleased(LeaseState::Released, 1)),
        FreshnessMismatch::HandedOff
    );

    cell.set(Some(active));
    cell.fail(CellFault::Read);
    let lease_reads = server.count("/getLease");
    assert_eq!(
        refused(&server, options(Some(&cell), FreshnessStartMode::Normal)),
        VssStoreBuildError::FreshnessCellFailed {
            operation: "read",
            error: FreshnessCellError::Storage {
                message: "unreadable".to_string()
            }
        }
    );
    assert_eq!(server.count("/getLease"), lease_reads);
}

#[tokio::test]
async fn a_cell_that_saw_the_store_refuses_an_uninitialized_one() {
    let server = MockVss::start();
    let cell = MemoryCell::new(&server);
    drop(start(&server, Some(&cell)));
    let seen = cell.state();
    // A server that wiped the store and kept its lease.
    server.script.lock().unwrap().objects.clear();
    server.observed(LeaseState::Released, 1, false);

    let error = refused(&server, options(Some(&cell), FreshnessStartMode::Normal));
    assert_eq!(mismatch_of(error), FreshnessMismatch::Uninitialized);
    assert_eq!(cell.state(), seen);
    assert_eq!(puts(&server).len(), 1);
    assert_eq!(server.count("/releaseLease"), 1);

    server.observed(LeaseState::Released, 2, false);
    let store = open(&server, options(Some(&cell), FreshnessStartMode::ResetCell)).unwrap();
    assert!(store.is_freshness_proven());
    assert_eq!(cell.state().unwrap().mark, Manifest::genesis(3).mark());
}

#[tokio::test]
async fn a_cell_that_has_not_seen_the_store_proves_it_from_the_next_start() {
    let server = MockVss::start();
    put(&start(&server, None), MANAGER, b"one").await.unwrap();
    let cell = MemoryCell::new(&server);

    assert!(!restart(&server, Some(&cell)).is_freshness_proven());
    assert!(restart(&server, Some(&cell)).is_freshness_proven());
    assert!(!restart(&server, None).is_freshness_proven());
}

#[tokio::test]
async fn a_reset_overrides_a_handoff_and_a_server_whose_epochs_restarted() {
    let server = MockVss::start();
    let cell = MemoryCell::new(&server);
    drop(start(&server, Some(&cell)));
    put(&restart(&server, Some(&cell)), MANAGER, b"one")
        .await
        .unwrap();
    cell.hand_off();
    server.observed(LeaseState::Released, 0, true);

    let store = open(&server, options(Some(&cell), FreshnessStartMode::ResetCell)).unwrap();
    assert!(!store.is_freshness_proven());
    let state = cell.state().unwrap();
    assert_eq!(state.handoff, FreshnessHandoffState::Active);
    assert_eq!((state.mark.lease_epoch, state.mark.freshness_seq), (1, 4));
    assert!(restart(&server, Some(&cell)).is_freshness_proven());
}

#[tokio::test]
async fn a_failed_commit_freezes_the_money_state_gate() {
    let server = MockVss::start();
    let cell = MemoryCell::new(&server);
    let store = start(&server, Some(&cell));
    put(&store, ("monitor_updates", "staged", "1"), b"update")
        .await
        .unwrap();
    server.fault("/putObjects", Fault::Refuse(ErrorCode::ConflictException));
    let error = put(&store, MANAGER, b"one").await.unwrap_err();
    assert_eq!(error.kind(), ErrorKind::InvalidData, "{error}");
    server.script.lock().unwrap().clear_faults();
    let sent = puts(&server).len();

    assert_frozen(put(&store, MANAGER, b"two").await);
    assert_frozen(put(&store, MONITOR, &monitor(0)).await);
    assert_frozen(delete(&store, ("tender", "sends", "h"), false).await);
    assert_frozen(delete(&store, ("monitor_updates", "staged", "1"), false).await);
    assert_eq!(puts(&server).len(), sent);
    assert_eq!(cell.seq(), 2);
    put(&store, METRICS, b"metrics").await.unwrap();
    delete(&store, METRICS, false).await.unwrap();

    let store = restart(&server, Some(&cell));
    put(&store, MANAGER, b"two").await.unwrap();
}

#[tokio::test]
async fn a_cell_that_cannot_record_a_commit_freezes_the_gate() {
    for (fault, message) in [(CellFault::Write, "full"), (CellFault::Panic, "panicked")] {
        let server = MockVss::start();
        let cell = MemoryCell::new(&server);
        let store = start(&server, Some(&cell));
        cell.fail(fault);

        let error = put(&store, MANAGER, b"one").await.unwrap_err();
        let failed = error
            .get_ref()
            .and_then(|e| e.downcast_ref::<CellWriteFailed>());
        let failed = failed.expect("a cell failure");
        assert_eq!(failed.mark.freshness_seq, 2);
        match fault {
            CellFault::Write => assert_eq!(
                failed.error,
                FreshnessCellError::Storage {
                    message: message.to_string()
                }
            ),
            _ => assert!(
                matches!(&failed.error, FreshnessCellError::Panicked { message: m } if m.contains(message)),
                "{}",
                failed.error
            ),
        }
        assert_frozen(put(&store, MANAGER, b"two").await);
        assert_eq!(puts(&server).len(), 2);
    }
}

#[tokio::test]
async fn an_abandoned_commit_freezes_the_gate_and_is_still_recorded() {
    let server = MockVss::start();
    let cell = MemoryCell::new(&server);
    let store = start(&server, Some(&cell));
    server.delay("/putObjects", Duration::from_millis(200));
    let abandon = |path, sent| {
        let writer = store.clone();
        let server = Arc::clone(&server);
        async move {
            let caller = tokio::spawn(async move { put(&writer, path, b"one").await });
            server.wait_for("/putObjects", sent).await;
            caller.abort();
            assert!(caller.await.unwrap_err().is_cancelled());
        }
    };

    abandon(METRICS, 2).await;
    put(&store, ("tender", "sends", "h"), b"send")
        .await
        .expect("no money state was abandoned");
    abandon(MANAGER, 4).await;
    assert_frozen(put(&store, MANAGER, b"two").await);

    // The release waits for the abandoned write.
    store.release_if_quiescent(true).await.unwrap();
    assert_eq!(cell.seq(), 3);
    assert_eq!(puts(&server).len(), 4);
}

#[tokio::test]
async fn a_write_abandoned_before_it_was_sent_is_never_sent() {
    let server = MockVss::start();
    let cell = MemoryCell::new(&server);
    let store = start(&server, Some(&cell));
    server.delay("/putObjects", Duration::from_millis(500));
    let spawn = |value: &'static [u8]| {
        let writer = store.clone();
        tokio::spawn(async move { put(&writer, MANAGER, value).await })
    };

    let first = spawn(b"one");
    server.wait_for("/putObjects", 2).await;
    let second = spawn(b"two");
    // Lets the second write queue behind the first.
    tokio::time::sleep(Duration::from_millis(50)).await;
    second.abort();
    assert!(second.await.unwrap_err().is_cancelled());
    first.await.unwrap().unwrap();

    put(&store, ("tender", "sends", "h"), b"send")
        .await
        .expect("the gate is not frozen");
    assert_eq!(puts(&server).len(), 3);
    assert_eq!(cell.seq(), 3);
    assert_eq!(get(&store, MANAGER).await.unwrap(), b"one");
}

#[test]
fn a_takeover_while_opening_fails_the_build_without_renewing() {
    let server = MockVss::start();
    server.fault(
        "/putObjects",
        Fault::Refuse(ErrorCode::LeaseEpochMismatchException),
    );
    server.fault(
        "/renewLease",
        Fault::Refuse(ErrorCode::LeaseEpochMismatchException),
    );
    server.delay("/putObjects", Duration::from_millis(200));
    let (mut options, lost) = no_renewal();
    options.lease.start_mode = VssStartMode::InitializeEmpty;
    options.lease.renew_interval = Duration::from_millis(10);

    assert_eq!(
        refused(&server, options),
        VssStoreBuildError::KVStoreAlreadyInUse {
            lease_epoch: None,
            last_heartbeat_secs: None
        }
    );
    assert_eq!(server.count("/renewLease"), 0);
    assert_eq!(lost.try_iter().count(), 0);
}

#[tokio::test]
async fn a_monotonic_cell_write_refuses_lower_epoch_or_seq_and_freezes_superseded_session() {
    let runtime = VssRuntime::Handle(tokio::runtime::Handle::current());
    let server = MockVss::start();
    let cell = MemoryCell::new(&server);
    let id = StoreIdentity::derive("https://vss.example/monotonic", "lower");
    let attached = AttachedCell::new(Arc::clone(&cell) as Arc<dyn FreshnessCell>, id);

    let current_mark = FreshnessMark {
        lease_epoch: 2,
        freshness_seq: 3,
        lineage_hash: [0x23; 32],
    };
    let current_state = FreshnessCellState {
        handoff: FreshnessHandoffState::Active,
        mark: current_mark,
    };
    attached
        .write(&runtime, current_mark, CellWritePolicy::Monotonic)
        .await
        .unwrap();
    assert_eq!(cell.writes.lock().unwrap().len(), 1);

    for (lease_epoch, freshness_seq, tag) in [(1, 2, 0x12), (2, 2, 0x22), (1, 9, 0x19)] {
        let attempted = FreshnessMark {
            lease_epoch,
            freshness_seq,
            lineage_hash: [tag; 32],
        };
        assert_eq!(
            attached
                .write(&runtime, attempted, CellWritePolicy::Monotonic)
                .await,
            Err(FreshnessCellError::Regressed {
                current: Some(current_state),
                attempted,
            })
        );
        assert_eq!(cell.state(), Some(current_state));
    }
    assert_eq!(cell.writes.lock().unwrap().len(), 1);

    let store_cell = MemoryCell::new(&server);
    let store = start(&server, Some(&store_cell));
    store_cell.set(Some(current_state));

    let error = put(&store, MANAGER, b"stale").await.unwrap_err();
    let failed = error
        .get_ref()
        .and_then(|e| e.downcast_ref::<CellWriteFailed>())
        .expect("a cell write failure");
    assert_eq!((failed.mark.lease_epoch, failed.mark.freshness_seq), (1, 2));
    assert_eq!(
        failed.error,
        FreshnessCellError::Regressed {
            current: Some(current_state),
            attempted: failed.mark,
        }
    );
    assert_eq!(store_cell.state(), Some(current_state));
    assert_frozen(put(&store, MANAGER, b"after").await);
}

#[tokio::test]
async fn a_monotonic_cell_write_checks_lineage_at_equal_position() {
    let runtime = VssRuntime::Handle(tokio::runtime::Handle::current());
    let server = MockVss::start();
    let cell = MemoryCell::new(&server);
    let id = StoreIdentity::derive("https://vss.example/monotonic", "equal");
    let attached = AttachedCell::new(Arc::clone(&cell) as Arc<dyn FreshnessCell>, id);

    let mark = FreshnessMark {
        lease_epoch: 2,
        freshness_seq: 3,
        lineage_hash: [0x11; 32],
    };
    let state = FreshnessCellState {
        handoff: FreshnessHandoffState::Active,
        mark,
    };
    attached
        .write(&runtime, mark, CellWritePolicy::Monotonic)
        .await
        .unwrap();
    assert_eq!(cell.writes.lock().unwrap().len(), 1);

    let divergent = FreshnessMark {
        lineage_hash: [0x22; 32],
        ..mark
    };
    assert_eq!(
        attached
            .write(&runtime, divergent, CellWritePolicy::Monotonic)
            .await,
        Err(FreshnessCellError::Regressed {
            current: Some(state),
            attempted: divergent,
        })
    );
    assert_eq!(cell.state(), Some(state));
    assert_eq!(cell.writes.lock().unwrap().len(), 1);

    assert_eq!(
        attached
            .write(&runtime, mark, CellWritePolicy::Monotonic)
            .await,
        Ok(())
    );
    assert_eq!(cell.state(), Some(state));
    assert_eq!(cell.writes.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn a_monotonic_cell_write_refuses_a_handed_off_cell() {
    let runtime = VssRuntime::Handle(tokio::runtime::Handle::current());
    let server = MockVss::start();
    let cell = MemoryCell::new(&server);
    let id = StoreIdentity::derive("https://vss.example/monotonic", "handed-off");
    let attached = AttachedCell::new(Arc::clone(&cell) as Arc<dyn FreshnessCell>, id);

    let mark = FreshnessMark {
        lease_epoch: 2,
        freshness_seq: 3,
        lineage_hash: [0x11; 32],
    };
    let handed_off = FreshnessCellState {
        handoff: FreshnessHandoffState::HandedOff,
        mark,
    };
    cell.set(Some(handed_off));

    let higher = FreshnessMark {
        lease_epoch: 3,
        freshness_seq: 4,
        lineage_hash: [0x22; 32],
    };
    for attempted in [higher, mark] {
        assert_eq!(
            attached
                .write(&runtime, attempted, CellWritePolicy::Monotonic)
                .await,
            Err(FreshnessCellError::Regressed {
                current: Some(handed_off),
                attempted,
            })
        );
        assert_eq!(cell.state(), Some(handed_off));
    }
    assert_eq!(cell.writes.lock().unwrap().len(), 0);
}

#[tokio::test]
async fn concurrent_cell_writes_never_regress_the_persisted_mark() {
    struct DelayedCell {
        state: Mutex<Option<FreshnessCellState>>,
    }

    impl FreshnessCell for DelayedCell {
        fn read<'a>(
            &'a self,
            _: &'a StoreIdentity,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<Option<FreshnessCellState>, FreshnessCellError>>
                    + Send
                    + 'a,
            >,
        > {
            let state = *self.state.lock().unwrap();
            Box::pin(async move { Ok(state) })
        }

        fn write<'a>(
            &'a self,
            _: &'a StoreIdentity,
            state: &'a FreshnessCellState,
        ) -> Pin<Box<dyn Future<Output = Result<(), FreshnessCellError>> + Send + 'a>> {
            let state = *state;
            Box::pin(async move {
                tokio::time::sleep(Duration::from_millis(2)).await;
                *self.state.lock().unwrap() = Some(state);
                Ok(())
            })
        }
    }

    let runtime = VssRuntime::Handle(tokio::runtime::Handle::current());
    let stale = FreshnessMark {
        lease_epoch: 1,
        freshness_seq: 5,
        lineage_hash: [0x15; 32],
    };
    let newer = FreshnessMark {
        lease_epoch: 2,
        freshness_seq: 6,
        lineage_hash: [0x26; 32],
    };
    let newer_state = FreshnessCellState {
        handoff: FreshnessHandoffState::Active,
        mark: newer,
    };

    for round in 0..16 {
        let cell = Arc::new(DelayedCell {
            state: Mutex::default(),
        });
        let id = StoreIdentity::derive("https://vss.example/race", &format!("round-{round}"));
        let a = AttachedCell::new(Arc::clone(&cell) as Arc<dyn FreshnessCell>, id);
        let b = AttachedCell::new(Arc::clone(&cell) as Arc<dyn FreshnessCell>, id);
        let barrier = Arc::new(tokio::sync::Barrier::new(2));

        let b_a = Arc::clone(&barrier);
        let rt_a = runtime.clone();
        let task_a = tokio::spawn(async move {
            b_a.wait().await;
            a.write(&rt_a, stale, CellWritePolicy::Monotonic).await
        });
        let b_b = Arc::clone(&barrier);
        let rt_b = runtime.clone();
        let task_b = tokio::spawn(async move {
            b_b.wait().await;
            b.write(&rt_b, newer, CellWritePolicy::Monotonic).await
        });

        let (res_a, res_b) = tokio::join!(task_a, task_b);
        assert_eq!(res_b.unwrap(), Ok(()));
        match res_a.unwrap() {
            Ok(()) => {}
            Err(FreshnessCellError::Regressed {
                current: Some(cur),
                attempted,
            }) => {
                assert_eq!(cur, newer_state);
                assert_eq!(attempted, stale);
            }
            other => panic!("unexpected result for stale writer: {other:?}"),
        }
        assert_eq!(*cell.state.lock().unwrap(), Some(newer_state));
    }
}

#[tokio::test]
async fn a_reset_cell_start_refuses_if_the_cell_changed_mid_startup() {
    struct MutateAfterFirstReadCell {
        state: Mutex<Option<FreshnessCellState>>,
        next_after_read: Mutex<Option<Option<FreshnessCellState>>>,
        writes: Mutex<usize>,
    }

    impl FreshnessCell for MutateAfterFirstReadCell {
        fn read<'a>(
            &'a self,
            _: &'a StoreIdentity,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<Option<FreshnessCellState>, FreshnessCellError>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async move {
                let mut state = self.state.lock().unwrap();
                let observed = *state;
                if let Some(replacement) = self.next_after_read.lock().unwrap().take() {
                    *state = replacement;
                }
                Ok(observed)
            })
        }

        fn write<'a>(
            &'a self,
            _: &'a StoreIdentity,
            state: &'a FreshnessCellState,
        ) -> Pin<Box<dyn Future<Output = Result<(), FreshnessCellError>> + Send + 'a>> {
            let state = *state;
            Box::pin(async move {
                *self.writes.lock().unwrap() += 1;
                *self.state.lock().unwrap() = Some(state);
                Ok(())
            })
        }
    }

    let newer = FreshnessCellState {
        handoff: FreshnessHandoffState::Active,
        mark: FreshnessMark {
            lease_epoch: 9,
            freshness_seq: 9,
            lineage_hash: [0x99; 32],
        },
    };

    for concurrent in [Some(newer), None] {
        let server = MockVss::start();
        let seed_cell = MemoryCell::new(&server);
        drop(start(&server, Some(&seed_cell)));
        let initial = seed_cell.state();
        release_lease(&server);

        let racing_cell = Arc::new(MutateAfterFirstReadCell {
            state: Mutex::new(initial),
            next_after_read: Mutex::new(Some(concurrent)),
            writes: Mutex::new(0),
        });
        let (mut opts, _lost) = no_renewal();
        opts.lease.start_mode = VssStartMode::InitializeEmpty;
        opts.freshness = Some(FreshnessOptions {
            cell: Arc::clone(&racing_cell) as Arc<dyn FreshnessCell>,
            mode: FreshnessStartMode::ResetCell,
        });

        let error = refused(&server, opts);
        match error {
            VssStoreBuildError::FreshnessCellFailed {
                operation: "write",
                error: FreshnessCellError::Regressed { current, attempted },
            } => {
                assert_eq!(current, concurrent);
                assert_eq!((attempted.lease_epoch, attempted.freshness_seq), (2, 2));
            }
            other => panic!("expected FreshnessCellFailed::Regressed, got {other}"),
        }
        assert_eq!(*racing_cell.state.lock().unwrap(), concurrent);
        assert_eq!(*racing_cell.writes.lock().unwrap(), 0);
    }
}

#[tokio::test]
async fn a_cancelled_cell_write_and_owned_runtime_drop_completes_and_never_regresses_on_reopen() {
    struct GatedCell {
        state: Mutex<Option<FreshnessCellState>>,
        gate_seq: u64,
        entered: Arc<tokio::sync::Notify>,
        release: Arc<tokio::sync::Notify>,
        completed: Arc<tokio::sync::Notify>,
    }

    impl FreshnessCell for GatedCell {
        fn read<'a>(
            &'a self,
            _: &'a StoreIdentity,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<Option<FreshnessCellState>, FreshnessCellError>>
                    + Send
                    + 'a,
            >,
        > {
            let state = *self.state.lock().unwrap();
            Box::pin(async move { Ok(state) })
        }

        fn write<'a>(
            &'a self,
            _: &'a StoreIdentity,
            state: &'a FreshnessCellState,
        ) -> Pin<Box<dyn Future<Output = Result<(), FreshnessCellError>> + Send + 'a>> {
            let state = *state;
            Box::pin(async move {
                if state.mark.freshness_seq == self.gate_seq {
                    self.entered.notify_one();
                    self.release.notified().await;
                }
                *self.state.lock().unwrap() = Some(state);
                if state.mark.freshness_seq == self.gate_seq {
                    self.completed.notify_one();
                }
                Ok(())
            })
        }
    }

    let server = MockVss::start();
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let completed = Arc::new(tokio::sync::Notify::new());
    let cell = Arc::new(GatedCell {
        state: Mutex::default(),
        gate_seq: 2,
        entered: Arc::clone(&entered),
        release: Arc::clone(&release),
        completed: Arc::clone(&completed),
    });

    let (mut opts, _lost) = no_renewal();
    opts.lease.start_mode = VssStartMode::InitializeEmpty;
    opts.freshness = Some(FreshnessOptions {
        cell: Arc::clone(&cell) as Arc<dyn FreshnessCell>,
        mode: FreshnessStartMode::Normal,
    });
    let store = open(&server, opts).unwrap();
    assert_eq!(cell.state.lock().unwrap().unwrap().mark.freshness_seq, 1);

    {
        let mut fut = Box::pin(put(&store, MANAGER, b"v2"));
        tokio::select! {
            _ = &mut fut => panic!("write finished before cell gate was released"),
            _ = entered.notified() => {}
        }
    }
    drop(store);

    release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), completed.notified())
        .await
        .expect("cell write on owned runtime must finish after store drop");
    assert_eq!(cell.state.lock().unwrap().unwrap().mark.freshness_seq, 2);

    release_lease(&server);
    let other_runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let (mut opts2, _lost2) = no_renewal();
    opts2.runtime_handle = Some(other_runtime.handle().clone());
    opts2.freshness = Some(FreshnessOptions {
        cell: Arc::clone(&cell) as Arc<dyn FreshnessCell>,
        mode: FreshnessStartMode::Normal,
    });
    let reopened = open(&server, opts2).unwrap();
    assert_eq!(cell.state.lock().unwrap().unwrap().mark.freshness_seq, 3);
    assert_eq!(get(&reopened, MANAGER).await.unwrap(), b"v2");
    reopened.release_if_quiescent(true).await.unwrap();
    drop(reopened);
    other_runtime.shutdown_background();
}

#[test]
fn a_saturated_blocking_pool_does_not_deadlock_money_state_vss_and_cell_writes() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .max_blocking_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let server = MockVss::start();
    let cell = MemoryCell::new(&server);
    let (mut opts, _lost) = no_renewal();
    opts.lease.start_mode = VssStartMode::InitializeEmpty;
    opts.runtime_handle = Some(runtime.handle().clone());
    opts.freshness = Some(FreshnessOptions {
        cell: Arc::clone(&cell) as Arc<dyn FreshnessCell>,
        mode: FreshnessStartMode::Normal,
    });
    let store = open(&server, opts).unwrap();

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let release_rx = Arc::new(Mutex::new(release_rx));
    let mut blockers = Vec::new();
    for _ in 0..2 {
        let entered_tx = entered_tx.clone();
        let release_rx = Arc::clone(&release_rx);
        blockers.push(runtime.spawn_blocking(move || {
            entered_tx.send(()).unwrap();
            let _ = release_rx.lock().unwrap().recv();
        }));
    }
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(5), put(&store, MANAGER, b"saturated"))
            .await
            .expect("money-state write deadlocked on saturated blocking pool")
            .unwrap();
    });
    assert_eq!(cell.seq(), 2);

    drop(release_tx);
    runtime.block_on(async {
        for b in blockers {
            b.await.unwrap();
        }
        store.release_if_quiescent(true).await.unwrap();
    });
}

mod node_stop {
    use lightning::util::native_async::FutureSpawner;

    use super::*;
    use crate::config::Config;
    use crate::entropy::NodeEntropy;
    use crate::fail_stop_tests::fake_esplora;
    use crate::runtime::PersisterSpawner;
    use crate::Builder;

    #[test]
    fn a_clean_stop_waits_for_a_monitor_write_in_flight() {
        let server = MockVss::start();
        let store = start(&server, None);
        let mut config = Config::default();
        config.network = bitcoin::Network::Testnet;
        config.listening_addresses = None;
        let mut builder = Builder::from_config(config);
        builder.set_chain_source_esplora(fake_esplora(), None);
        builder.set_log_facade_logger();
        let entropy = NodeEntropy::from_seed_bytes([7; 64]);
        let node = builder.build_with_store(entropy, store.clone()).unwrap();
        node.set_event_sink(crate::event::tests::RecordingEventSink::new())
            .unwrap();
        node.start().unwrap();

        server.delay("/putObjects", Duration::from_millis(300));
        let sent = server.count("/putObjects");
        let writer = store.clone();
        let spawner = PersisterSpawner::new(Arc::clone(&node.runtime));
        let written = spawner.spawn(async move { put(&writer, MONITOR, &monitor(0)).await });
        // Outlasts the processor, which only waits for writes queued ahead of its own.
        let mut outlasting =
            spawner.spawn(async { tokio::time::sleep(Duration::from_secs(2)).await });
        node.runtime
            .block_on(server.wait_for("/putObjects", sent + 1));

        assert_eq!(node.stop_with_quiescence(), Ok(true));
        assert_eq!(
            outlasting.try_recv(),
            Ok(()),
            "stop did not wait for the persister"
        );
        node.runtime.block_on(async {
            written.await.expect("the write was cancelled").unwrap();
            put(&store, MANAGER, b"after")
                .await
                .expect("the gate is frozen");
            assert_eq!(get(&store, MONITOR).await.unwrap(), monitor(0));
        });
    }
}

mod batch_tests {
    use super::*;
    use crate::io::{BatchKVStore, BatchOp, MAX_BATCH_OPS};

    fn batch_put((p, s, k): Path, value: &[u8]) -> BatchOp {
        BatchOp::Put {
            primary_namespace: p.to_string(),
            secondary_namespace: s.to_string(),
            key: k.to_string(),
            buf: value.to_vec(),
        }
    }

    fn batch_remove((p, s, k): Path) -> BatchOp {
        BatchOp::Remove {
            primary_namespace: p.to_string(),
            secondary_namespace: s.to_string(),
            key: k.to_string(),
        }
    }

    #[test]
    fn batch_op_debug_redacts_buf_bytes() {
        let secret = b"top-secret-seed-or-record-payload";
        let op = batch_put(("tender", "invoices", "k"), secret);
        let formatted = format!("{op:?}");
        assert!(
            formatted.contains(&format!("buf_len: {}", secret.len())),
            "{formatted}"
        );
        assert!(!formatted.contains("top-secret"), "{formatted}");
        assert!(
            !formatted.contains(&format!("{:?}", &secret[..4])),
            "{formatted}"
        );
    }

    #[tokio::test]
    async fn single_op_fast_path_and_reserved_key_rejection() {
        let server = MockVss::start();
        let cell = MemoryCell::new(&server);
        let store = start(&server, Some(&cell));

        // Reserved internal keys are rejected in both 1-op and multi-op batches.
        for reserved in [("", "", MANIFEST_KEY), ("", "", "vss_schema_version")] {
            for ops in [
                vec![batch_put(reserved, b"x")],
                vec![batch_remove(reserved)],
                vec![batch_put(METRICS, b"m"), batch_put(reserved, b"x")],
            ] {
                let err = BatchKVStore::write_batch(&store, ops).await.unwrap_err();
                assert_eq!(err.kind(), ErrorKind::InvalidInput, "{reserved:?}");
            }
        }

        // Empty batch is a no-op; oversized and duplicate batches return InvalidInput.
        BatchKVStore::write_batch(&store, Vec::new()).await.unwrap();
        let oversized: Vec<BatchOp> = (0..=MAX_BATCH_OPS)
            .map(|i| BatchOp::Put {
                primary_namespace: "ns".to_string(),
                secondary_namespace: String::new(),
                key: format!("k{i}"),
                buf: vec![1],
            })
            .collect();
        assert_eq!(
            BatchKVStore::write_batch(&store, oversized)
                .await
                .unwrap_err()
                .kind(),
            ErrorKind::InvalidInput
        );
        assert_eq!(
            BatchKVStore::write_batch(
                &store,
                vec![batch_put(METRICS, b"a"), batch_remove(METRICS)],
            )
            .await
            .unwrap_err()
            .kind(),
            ErrorKind::InvalidInput
        );

        // 1-op fast-path: absent money remove sends delete_target tombstone without advancing seq.
        let seq_before = cell.seq();
        let deletes_before = server.count("/deleteObject");
        BatchKVStore::write_batch(&store, vec![batch_remove(MANAGER)])
            .await
            .unwrap();
        assert_eq!(cell.seq(), seq_before);
        assert_eq!(server.count("/deleteObject"), deletes_before + 1);

        // 1-op fast-path & multi-key batch of superseded Slot::Update bypass manifest advancement.
        put(&store, MONITOR, &monitor(3)).await.unwrap();
        let seq_after_mon = cell.seq();
        let puts_before = server.count("/putObjects");
        BatchKVStore::write_batch(&store, vec![batch_put(update_path("2"), b"late")])
            .await
            .unwrap();
        assert_eq!(cell.seq(), seq_after_mon);
        BatchKVStore::write_batch(
            &store,
            vec![
                batch_put(update_path("1"), b"late1"),
                batch_put(update_path("2"), b"late2"),
            ],
        )
        .await
        .unwrap();
        assert_eq!(cell.seq(), seq_after_mon);
        assert_eq!(shapes(&server, puts_before), [(1, 0), (2, 0)]);
    }

    #[tokio::test]
    async fn transaction_items_preserve_caller_op_order_with_manifest_last() {
        let server = MockVss::start();
        let cell = MemoryCell::new(&server);
        let store = start(&server, Some(&cell));

        // Caller order intentionally differs from canonical locking_key alphabetical order.
        let ops = vec![
            batch_put(("tender", "z_sub", "k3"), b"v3"),
            batch_put(("tender", "a_sub", "k1"), b"v1"),
            batch_put(("tender", "m_sub", "k2"), b"v2"),
        ];
        let puts_before = server.count("/putObjects");
        BatchKVStore::write_batch(&store, ops).await.unwrap();

        let all_puts = puts(&server);
        assert_eq!(all_puts.len(), puts_before + 1);
        let items: Vec<&str> = all_puts[puts_before]
            .transaction_items
            .iter()
            .map(|kv| kv.key.as_str())
            .collect();
        assert_eq!(
            items,
            vec![
                name(&store, ("tender", "z_sub", "k3")),
                name(&store, ("tender", "a_sub", "k1")),
                name(&store, ("tender", "m_sub", "k2")),
                name(&store, ("", "", MANIFEST_KEY)),
            ]
        );
        assert_eq!(cell.seq(), 2);
    }

    #[tokio::test]
    async fn call_order_post_race_write_cold_race_abandon_and_cache_eviction() {
        // Part A: batch(k=1, other=1) created before write(k=2), polled in BOTH orders;
        // value 2 always survives and subsequent write(k=3) succeeds without Conflict/freeze.
        for poll_single_first in [true, false] {
            let server = MockVss::start();
            let cell = MemoryCell::new(&server);
            let store = start(&server, Some(&cell));
            let k: Path = ("tender", "s", "k");
            let other: Path = ("tender", "s", "other");

            let batch_fut =
                BatchKVStore::write_batch(&store, vec![batch_put(k, b"1"), batch_put(other, b"1")]);
            let single_fut = KVStore::write(&store, k.0, k.1, k.2, b"2".to_vec());

            if poll_single_first {
                single_fut.await.unwrap();
                batch_fut.await.unwrap();
            } else {
                batch_fut.await.unwrap();
                single_fut.await.unwrap();
            }
            assert_eq!(get(&store, k).await.unwrap(), b"2");
            assert_eq!(get(&store, other).await.unwrap(), b"1");

            put(&store, k, b"3").await.unwrap();
            assert_eq!(get(&store, k).await.unwrap(), b"3");
        }

        // Part B: cold pre-resolution racing a concurrent write(k=2) on uncached keys.
        {
            let server = MockVss::start();
            let cell = MemoryCell::new(&server);
            let store = start(&server, Some(&cell));
            let k: Path = ("tender", "cold", "k");
            let other: Path = ("tender", "cold", "other");
            server.delay("/listKeyVersions", Duration::from_millis(30));

            let batch_fut =
                BatchKVStore::write_batch(&store, vec![batch_put(k, b"1"), batch_put(other, b"1")]);
            let single_fut = KVStore::write(&store, k.0, k.1, k.2, b"2".to_vec());
            let (b_res, s_res) = tokio::join!(batch_fut, single_fut);
            b_res.unwrap();
            s_res.unwrap();
            assert_eq!(get(&store, k).await.unwrap(), b"2");
            put(&store, k, b"3").await.unwrap();
            assert_eq!(get(&store, k).await.unwrap(), b"3");
        }

        // Part C: abandoning an older batch waiting on a lock while a newer batch commits.
        {
            let server = MockVss::start();
            let cell = MemoryCell::new(&server);
            let store = start(&server, Some(&cell));
            let a: Path = ("tender", "ab", "a");
            let b: Path = ("tender", "ab", "b");

            let lock_key = format!("{}#{}#{}", a.0, a.1, a.2);
            let held = store.inner.get_inner_lock_ref(lock_key.clone());
            let guard = held.lock().await;

            let older = tokio::spawn({
                let store = store.clone();
                async move {
                    BatchKVStore::write_batch(
                        &store,
                        vec![batch_put(a, b"old"), batch_put(b, b"old")],
                    )
                    .await
                }
            });
            // Let the older batch register and park on the held lock.
            tokio::time::sleep(Duration::from_millis(30)).await;
            older.abort();
            let _ = older.await;

            let newer = tokio::spawn({
                let store = store.clone();
                async move {
                    BatchKVStore::write_batch(
                        &store,
                        vec![batch_put(a, b"new"), batch_put(b, b"new")],
                    )
                    .await
                }
            });
            drop(guard);
            store.inner.clean_locks(held, lock_key);
            newer.await.unwrap().unwrap();
            assert_eq!(get(&store, a).await.unwrap(), b"new");
            assert_eq!(get(&store, b).await.unwrap(), b"new");
        }

        // Part D: evicting omitted absent money removals from VersionCache (both mixed and all-absent).
        {
            let server = MockVss::start();
            let cell = MemoryCell::new(&server);
            let store = start(&server, Some(&cell));
            let absent1: Path = ("tender", "ev", "absent1");
            let absent2: Path = ("tender", "ev", "absent2");
            let present: Path = ("tender", "ev", "present");

            BatchKVStore::write_batch(
                &store,
                vec![batch_remove(absent1), batch_put(present, b"v")],
            )
            .await
            .unwrap();
            assert_eq!(store.inner.versions.get(&name(&store, absent1)), None);

            let puts_before = server.count("/putObjects");
            let seq_before = cell.seq();
            BatchKVStore::write_batch(&store, vec![batch_remove(absent1), batch_remove(absent2)])
                .await
                .unwrap();
            assert_eq!(server.count("/putObjects"), puts_before);
            assert_eq!(cell.seq(), seq_before);
            assert_eq!(store.inner.versions.get(&name(&store, absent1)), None);
            assert_eq!(store.inner.versions.get(&name(&store, absent2)), None);
        }
    }

    #[tokio::test]
    async fn lock_map_zero_leak_and_shutdown_cancellation() {
        // 1. Rejected lease.admit() after lease release leaks zero locks.
        {
            let server = MockVss::start();
            let store = start(&server, None);
            store.release_if_quiescent(true).await.unwrap();
            let err = BatchKVStore::write_batch(
                &store,
                vec![
                    batch_put(("ns", "", "a"), b"1"),
                    batch_put(("ns", "", "b"), b"2"),
                ],
            )
            .await
            .unwrap_err();
            assert_eq!(err.kind(), ErrorKind::BrokenPipe);
            assert!(store.inner.locks.lock().unwrap().is_empty());
        }

        // 2. Failed cold lookup (invalid version < 1) leaks zero locks.
        {
            let server = MockVss::start();
            let store = start(&server, None);
            let bad_key = name(&store, ("ns", "", "bad"));
            serve_object(
                &server,
                KeyValue {
                    key: bad_key,
                    version: 0,
                    ..Default::default()
                },
            );
            let err = BatchKVStore::write_batch(
                &store,
                vec![
                    batch_put(("ns", "", "bad"), b"1"),
                    batch_put(("ns", "", "ok"), b"2"),
                ],
            )
            .await
            .unwrap_err();
            assert_eq!(err.kind(), ErrorKind::InvalidData);
            assert!(store.inner.locks.lock().unwrap().is_empty());
        }

        // 3. Abandoned cold-lookup PendingAck leaks zero locks and does not freeze the money gate.
        {
            let server = MockVss::start();
            let cell = MemoryCell::new(&server);
            let store = start(&server, Some(&cell));
            server.delay("/listKeyVersions", Duration::from_millis(80));
            let task = tokio::spawn({
                let store = store.clone();
                async move {
                    BatchKVStore::write_batch(
                        &store,
                        vec![
                            batch_put(("tender", "s", "k1"), b"1"),
                            batch_put(("tender", "s", "k2"), b"2"),
                        ],
                    )
                    .await
                }
            });
            tokio::time::sleep(Duration::from_millis(20)).await;
            task.abort();
            let _ = task.await;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while !store.inner.locks.lock().unwrap().is_empty() {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "locks leaked after cold-lookup abandonment"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            server.script.lock().unwrap().clear_faults();
            put(&store, MANAGER, b"still-open").await.unwrap();
        }

        // 4. Dropping VssStore cancels detached non-money and bypassed-update batches cleanly
        // without firing on_lease_lost after lease takeover.
        for bypassed_update in [false, true] {
            let server = MockVss::start();
            let (mut opts, lost_rx) = no_renewal();
            opts.lease.start_mode = VssStartMode::InitializeEmpty;
            let store = open(&server, opts).unwrap();
            if bypassed_update {
                put(&store, MONITOR, &monitor(5)).await.unwrap();
            }
            server.delay("/putObjects", Duration::from_millis(200));
            let ops = if bypassed_update {
                vec![
                    batch_put(update_path("1"), b"u1"),
                    batch_put(update_path("2"), b"u2"),
                ]
            } else {
                vec![
                    batch_put(("bdk_wallet", "", "a"), b"1"),
                    batch_put(("bdk_wallet", "", "b"), b"2"),
                ]
            };
            let task = tokio::spawn({
                let store = store.clone();
                async move { BatchKVStore::write_batch(&store, ops).await }
            });
            tokio::time::sleep(Duration::from_millis(20)).await;
            task.abort();
            let _ = task.await;
            server.fault(
                "/putObjects",
                Fault::Refuse(ErrorCode::LeaseEpochMismatchException),
            );
            drop(store);
            tokio::time::sleep(Duration::from_millis(250)).await;
            assert!(lost_rx.try_recv().is_err(), "unexpected on_lease_lost");
        }
    }

    #[tokio::test]
    async fn non_money_abort_keeps_gate_open_and_lease_loss_propagates() {
        // Part A: Aborting a non-money batch after send never freezes the money gate.
        {
            let server = MockVss::start();
            let cell = MemoryCell::new(&server);
            let store = start(&server, Some(&cell));
            server.delay("/putObjects", Duration::from_millis(120));
            let sent = server.count("/putObjects");
            let task = tokio::spawn({
                let store = store.clone();
                async move {
                    BatchKVStore::write_batch(
                        &store,
                        vec![
                            batch_put(("bdk_wallet", "", "x"), b"1"),
                            batch_put(("bdk_wallet", "", "y"), b"2"),
                        ],
                    )
                    .await
                }
            });
            server.wait_for("/putObjects", sent + 1).await;
            task.abort();
            let _ = task.await;
            // Gate must remain open for subsequent ChannelManager writes.
            put(&store, MANAGER, b"ok").await.unwrap();
        }

        // Part B: LeaseEpochMismatchException fires on_lease_lost and returns BrokenPipe;
        // ordinary transport error returns Other without calling on_lease_lost.
        {
            let server = MockVss::start();
            let (mut opts, lost_rx) = no_renewal();
            opts.lease.start_mode = VssStartMode::InitializeEmpty;
            opts.max_response_body_size = Some(1024);
            let store = open(&server, opts).unwrap();

            server.fault("/putObjects", Fault::Oversized);
            let err = BatchKVStore::write_batch(
                &store,
                vec![
                    batch_put(("bdk_wallet", "", "a"), b"1"),
                    batch_put(("bdk_wallet", "", "b"), b"2"),
                ],
            )
            .await
            .unwrap_err();
            assert_eq!(err.kind(), ErrorKind::Other);
            assert_eq!(store.lease_lost(), None);
            assert!(lost_rx.try_recv().is_err());

            server.fault(
                "/putObjects",
                Fault::Refuse(ErrorCode::LeaseEpochMismatchException),
            );
            let err = BatchKVStore::write_batch(
                &store,
                vec![
                    batch_put(("bdk_wallet", "", "c"), b"1"),
                    batch_put(("bdk_wallet", "", "d"), b"2"),
                ],
            )
            .await
            .unwrap_err();
            assert_eq!(err.kind(), ErrorKind::BrokenPipe);
            assert_eq!(
                lost_rx
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap()
                    .lease_epoch,
                1
            );
            assert_eq!(store.lease_lost().unwrap().lease_epoch, 1);
        }
    }

    #[tokio::test]
    async fn standalone_tombstone_advances_watermark_and_abandonment_skips_delete() {
        // Part A: Absent non-money Remove(k_del) succeeds via delete_target before put_object
        // fails; an earlier queued write(k_del, v < batch_version) polled afterwards is skipped
        // cleanly without ConflictError.
        {
            let server = MockVss::start();
            let store = start(&server, None);
            let k_del: Path = ("bdk_wallet", "", "k_del");
            let k_put: Path = ("bdk_wallet", "", "k_put");

            // Allocate version V1 < batch_version synchronously without polling yet.
            let earlier_write =
                KVStore::write(&store, k_del.0, k_del.1, k_del.2, b"stale".to_vec());

            server.fault("/putObjects", Fault::Refuse(ErrorCode::ConflictException));
            let err = BatchKVStore::write_batch(
                &store,
                vec![batch_remove(k_del), batch_put(k_put, b"val")],
            )
            .await
            .unwrap_err();
            assert_eq!(err.kind(), ErrorKind::InvalidData);
            assert_eq!(server.count("/deleteObject"), 1);

            server.script.lock().unwrap().clear_faults();
            let puts_before = server.count("/putObjects");
            earlier_write.await.unwrap();
            // Superseded write was skipped locally without hitting the server.
            assert_eq!(server.count("/putObjects"), puts_before);
        }

        // Part B: Abandoning PendingAck on a mixed money + absent non-money remove batch before
        // final lock acquisition sends zero DeleteObjectRequests.
        {
            let server = MockVss::start();
            let cell = MemoryCell::new(&server);
            let store = start(&server, Some(&cell));
            let k_del: Path = ("bdk_wallet", "", "absent_del");
            let k_money: Path = ("tender", "s", "m");

            // Hold k_money's lock so the batch blocks on final lock acquisition and is abandoned
            // before sending any DeleteObjectRequest.
            let lock_key = format!("{}#{}#{}", k_money.0, k_money.1, k_money.2);
            let held = store.inner.get_inner_lock_ref(lock_key.clone());
            let guard = held.lock().await;

            let task = tokio::spawn({
                let store = store.clone();
                async move {
                    BatchKVStore::write_batch(
                        &store,
                        vec![batch_remove(k_del), batch_put(k_money, b"v")],
                    )
                    .await
                }
            });
            tokio::time::sleep(Duration::from_millis(30)).await;
            task.abort();
            let _ = task.await;
            drop(guard);
            store.inner.clean_locks(held, lock_key);

            let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while !store.inner.locks.lock().unwrap().is_empty() {
                assert!(tokio::time::Instant::now() < deadline, "locks leaked");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            assert_eq!(server.count("/deleteObject"), 0);
            put(&store, MANAGER, b"still-open").await.unwrap();
        }
    }

    #[tokio::test]
    async fn write_batch_unpins_schema_and_migration_and_reopens_cleanly() {
        let server = MockVss::start();
        let cell = MemoryCell::new(&server);
        let schema: Path = ("tender", "", "schema_version");
        let migration: Path = ("tender", "", "migration");

        // Seed v6 + active migration marker, then drop and reopen so both keys are pinned.
        {
            let store = start(&server, Some(&cell));
            put(&store, schema, b"v6").await.unwrap();
            put(&store, migration, b"m6to7").await.unwrap();
            store.release_if_quiescent(true).await.unwrap();
        }

        {
            let store = restart(&server, Some(&cell));
            assert_eq!(get(&store, schema).await.unwrap(), b"v6");
            assert_eq!(get(&store, migration).await.unwrap(), b"m6to7");

            let puts_before = server.count("/putObjects");
            let seq_before = cell.seq();
            BatchKVStore::write_batch(
                &store,
                vec![batch_put(schema, b"v7"), batch_remove(migration)],
            )
            .await
            .unwrap();
            assert_eq!(server.count("/putObjects"), puts_before + 1);
            assert_eq!(cell.seq(), seq_before + 1);

            // Immediate same-session reads must observe unpinned post-batch state.
            assert_eq!(get(&store, schema).await.unwrap(), b"v7");
            let err = get(&store, migration).await.unwrap_err();
            assert_eq!(err.kind(), ErrorKind::NotFound);
            store.release_if_quiescent(true).await.unwrap();
        }

        // Reopen with the same FreshnessCell and verify manifest + pinned keys agree.
        let reopened = restart(&server, Some(&cell));
        assert_eq!(get(&reopened, schema).await.unwrap(), b"v7");
        let err = get(&reopened, migration).await.unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
    }

    #[tokio::test]
    async fn non_money_onchain_tx_records_batch_preserves_order_with_zero_cell_churn() {
        let server = MockVss::start();
        let cell = MemoryCell::new(&server);
        let store = start(&server, Some(&cell));

        let seq_before = cell.seq();
        let puts_before = server.count("/putObjects");
        let ops = vec![
            batch_put(("onchain_tx_records", "", "z_tx"), b"tx3"),
            batch_put(("onchain_tx_records", "", "a_tx"), b"tx1"),
            batch_put(("onchain_tx_records", "", "m_tx"), b"tx2"),
        ];
        BatchKVStore::write_batch(&store, ops).await.unwrap();

        assert_eq!(cell.seq(), seq_before);
        let all_puts = puts(&server);
        assert_eq!(all_puts.len(), puts_before + 1);
        let items: Vec<&str> = all_puts[puts_before]
            .transaction_items
            .iter()
            .map(|kv| kv.key.as_str())
            .collect();
        assert_eq!(
            items,
            vec![
                name(&store, ("onchain_tx_records", "", "z_tx")),
                name(&store, ("onchain_tx_records", "", "a_tx")),
                name(&store, ("onchain_tx_records", "", "m_tx")),
            ]
        );
    }

    #[tokio::test]
    async fn lightning_payment_batches_update_freshness_once_and_onchain_records_zero() {
        use std::num::NonZeroUsize;

        use bitcoin::hashes::sha256::Hash as Sha256;
        use bitcoin::hashes::Hash as _;
        use lightning::ln::channelmanager::PaymentId;
        use lightning_types::payment::{PaymentHash, PaymentPreimage, PaymentSecret};

        use crate::data_store::{DataStore, KeepAllEntries, KeepLeastRecentlyUsed};
        use crate::fail_stop::FailStopCell;
        use crate::io::{
            LIGHTNING_PAYMENT_PERSISTENCE_PRIMARY_NAMESPACE,
            LIGHTNING_PAYMENT_PERSISTENCE_SECONDARY_NAMESPACE,
            ONCHAIN_TX_RECORDS_PRIMARY_NAMESPACE, ONCHAIN_TX_RECORDS_SECONDARY_NAMESPACE,
        };
        use crate::logger::Logger;
        use crate::payment::reservation::{
            Ended, RepairTemplate, ReservationIndex, OUTBOUND_RESERVATIONS_PRIMARY_NAMESPACE,
        };
        use crate::payment::store::{OnchainTxStore, PaymentStore, StoredPaymentDetails};
        use crate::payment::tombstone::{TombstoneStore, OUTBOUND_TOMBSTONES_PRIMARY_NAMESPACE};
        use crate::payment::{
            ConfirmationStatus, PaymentDetails, PaymentDirection, PaymentKind, PaymentStatus,
        };
        use crate::types::{DynStore, DynStoreWrapper};
        use crate::PaymentHashIndex;

        let server = MockVss::start();
        let cell = MemoryCell::new(&server);
        let store = start(&server, Some(&cell));
        let dyn_store: Arc<DynStore> = Arc::new(DynStoreWrapper(store.clone()));
        let logger = Arc::new(Logger::new_log_facade());

        let payment_store = PaymentStore::new(
            Vec::new(),
            KeepLeastRecentlyUsed::new(NonZeroUsize::new(64).unwrap()),
            LIGHTNING_PAYMENT_PERSISTENCE_PRIMARY_NAMESPACE.to_string(),
            LIGHTNING_PAYMENT_PERSISTENCE_SECONDARY_NAMESPACE.to_string(),
            Arc::clone(&dyn_store),
            Arc::clone(&logger),
        );
        let hash_index = PaymentHashIndex::new(
            Arc::clone(&dyn_store),
            NonZeroUsize::new(64).unwrap(),
            Arc::clone(&logger),
        );
        let tombstones = TombstoneStore::new(DataStore::new(
            Vec::new(),
            KeepLeastRecentlyUsed::new(NonZeroUsize::new(64).unwrap()),
            OUTBOUND_TOMBSTONES_PRIMARY_NAMESPACE.to_string(),
            String::new(),
            Arc::clone(&dyn_store),
            Arc::clone(&logger),
        ));
        let reservations = ReservationIndex::new(DataStore::new(
            Vec::new(),
            KeepAllEntries,
            OUTBOUND_RESERVATIONS_PRIMARY_NAMESPACE.to_string(),
            String::new(),
            Arc::clone(&dyn_store),
            Arc::clone(&logger),
        ));
        let onchain_store = OnchainTxStore::new(
            Vec::new(),
            KeepLeastRecentlyUsed::new(NonZeroUsize::new(64).unwrap()),
            ONCHAIN_TX_RECORDS_PRIMARY_NAMESPACE.to_string(),
            ONCHAIN_TX_RECORDS_SECONDARY_NAMESPACE.to_string(),
            Arc::clone(&dyn_store),
            Arc::clone(&logger),
        );
        let (fail_stop, _wake) = FailStopCell::new(None);

        // 1. BDK on-chain tx record writes produce ZERO FreshnessCell churn.
        let seq_before_onchain = cell.seq();
        let onchain_id = PaymentId([0x11; 32]);
        onchain_store
            .insert_or_update(PaymentDetails::new(
                onchain_id,
                PaymentKind::Onchain {
                    txid: bitcoin::Txid::from_byte_array([0x11; 32]),
                    status: ConfirmationStatus::Unconfirmed,
                    tx_type: None,
                },
                Some(50_000_000),
                Some(250_000),
                PaymentDirection::Inbound,
                PaymentStatus::Pending,
            ))
            .await
            .unwrap();
        assert_eq!(cell.seq(), seq_before_onchain);

        // 2. Lightning outbound reserve (3 keys: reservation + payment + hash_index) -> 1 PUT, 1 cell write.
        let preimage = PaymentPreimage([0x44; 32]);
        let hash = PaymentHash(Sha256::hash(&preimage.0).to_byte_array());
        let out_id = PaymentId(hash.0);
        let template = RepairTemplate {
            record: PaymentDetails::new(
                out_id,
                PaymentKind::Bolt11 {
                    hash,
                    preimage: None,
                    secret: None,
                    counterparty_skimmed_fee_msat: None,
                },
                Some(10_000),
                None,
                PaymentDirection::Outbound,
                PaymentStatus::Pending,
            ),
            invoice_amount_msat: Some(10_000),
        };
        let puts_before_reserve = server.count("/putObjects");
        let seq_before_reserve = cell.seq();
        let crate::payment::reservation::ReserveOutcome::Reserved { attempt } = payment_store
            .reserve(
                &template,
                Some(hash),
                &hash_index,
                &tombstones,
                &reservations,
                &fail_stop,
                Vec::new,
            )
            .await
            .unwrap()
        else {
            panic!("expected fresh reservation");
        };
        assert_eq!(server.count("/putObjects"), puts_before_reserve + 1);
        assert_eq!(cell.seq(), seq_before_reserve + 1);

        // 3. Lightning inbound PaymentClaimable-style batch (2 keys: payment + hash_index) -> 1 PUT, 1 cell write.
        let in_id = PaymentId([0x55; 32]);
        let in_stored = StoredPaymentDetails::new_unemitted(PaymentDetails::new(
            in_id,
            PaymentKind::Bolt11 {
                hash,
                preimage: Some(preimage),
                secret: Some(PaymentSecret([0x56; 32])),
                counterparty_skimmed_fee_msat: None,
            },
            Some(10_000),
            None,
            PaymentDirection::Inbound,
            PaymentStatus::Pending,
        ));
        let puts_before_claimable = server.count("/putObjects");
        let seq_before_claimable = cell.seq();
        {
            let claim_guard = hash_index.lock_claim().await;
            let payment_guard = payment_store.write_lock().await;
            let next_entry = hash_index
                .plan_inbound_update_with_guard(&claim_guard, &payment_guard, &hash, in_id)
                .await
                .unwrap()
                .expect("inbound entry update");
            let ops = vec![
                payment_guard.put_op(&in_stored),
                PaymentHashIndex::entry_op(&hash, Some(&next_entry)),
            ];
            BatchKVStore::write_batch(payment_guard.kv_store(), ops)
                .await
                .unwrap();
            payment_guard.commit_insert(in_stored);
            hash_index.commit_entry(hash, Some(next_entry));
        }
        assert_eq!(server.count("/putObjects"), puts_before_claimable + 1);
        assert_eq!(cell.seq(), seq_before_claimable + 1);

        // Roll back the reservation so outbound can be removed with tombstone.
        assert!(payment_store
            .roll_back(&out_id, attempt, None, &fail_stop)
            .await
            .unwrap());
        assert!(payment_store
            .end_reservation(&out_id, attempt, Ended::Released, &reservations, &fail_stop)
            .await
            .unwrap());

        // 4. Lightning outbound remove_leaving_tombstone (3 keys: tombstone + payment + hash_index) -> 1 PUT, 1 cell write.
        let puts_before_remove = server.count("/putObjects");
        let seq_before_remove = cell.seq();
        {
            let claim_guard = hash_index.lock_claim().await;
            payment_store
                .remove_leaving_tombstone(
                    &claim_guard,
                    &out_id,
                    &hash_index,
                    &tombstones,
                    &fail_stop,
                )
                .await
                .unwrap();
        }
        assert_eq!(server.count("/putObjects"), puts_before_remove + 1);
        assert_eq!(cell.seq(), seq_before_remove + 1);
    }
}
