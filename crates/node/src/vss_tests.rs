//! Specs 05 and 06 as the wallet applies them, against an in-process VSS server. The server is
//! adapted from LDK Node's lease tests (`src/io/vss_lease_tests.rs`, MIT OR Apache-2.0).

use std::collections::{BTreeMap, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use prost::Message;
use tender_ldk_engine::vss_client::types::{
    AcquireLeaseRequest, AcquireLeaseResponse, DeleteObjectRequest, DeleteObjectResponse,
    ErrorCode, ErrorResponse, GetLeaseResponse, GetObjectRequest, GetObjectResponse, KeyValue,
    LeaseState, ListKeyVersionsRequest, ListKeyVersionsResponse, PutObjectRequest,
    PutObjectResponse, ReleaseLeaseRequest, ReleaseLeaseResponse, RenewLeaseResponse,
};

use super::*;
use crate::tests::{StubEsplora, settings, signed_test_invoice, unexpected_fail_stop, vector};

#[derive(Default)]
struct Server {
    /// `LeaseState::Empty` until the first acquisition.
    lease: GetLeaseResponse,
    objects: BTreeMap<String, KeyValue>,
    released: Vec<u64>,
    lose_at_renewal: bool,
    /// Every write from now on conflicts.
    fail_writes: bool,
    /// Every removal under this prefix conflicts.
    kept_prefix: Option<String>,
    /// Removals refused for `kept_prefix`.
    refused_removals: usize,
    /// If `Some((prefix, 0))`, fail the next `/putObjects` touching `prefix` once and clear;
    /// if `Some((prefix, n))`, decrement when a `/putObjects` touches `prefix`.
    fail_prefix_countdown: Option<(String, usize)>,
    /// The key of the last value written over `PROBE_BYTES`.
    probed: Option<String>,
    /// Keys of `transaction_items` in every accepted `/putObjects` request.
    put_batches: Vec<Vec<String>>,
    stall: Option<Stall>,
}

/// Holds the next write under `prefix`: it reports its arrival, then is answered once `resume`
/// yields.
struct Stall {
    prefix: String,
    arrived: mpsc::Sender<()>,
    resume: mpsc::Receiver<()>,
}

const PROBE_BYTES: usize = 64 * 1024;

fn refusal(code: ErrorCode) -> (&'static str, Vec<u8>) {
    let status = match code {
        ErrorCode::NoSuchKeyException => "404 Not Found",
        _ => "409 Conflict",
    };
    let response = ErrorResponse {
        error_code: code.into(),
        message: "refused".to_string(),
    };
    (status, response.encode_to_vec())
}

impl Server {
    /// Refuses a request that removes a key under `kept_prefix`.
    fn keeps(&mut self, removed: &[KeyValue]) -> bool {
        let kept = self
            .kept_prefix
            .as_ref()
            .is_some_and(|prefix| removed.iter().any(|item| item.key.starts_with(prefix)));
        self.refused_removals += usize::from(kept);
        kept
    }

    fn answer(&mut self, path: &str, body: &[u8]) -> (&'static str, Vec<u8>) {
        let reply = match path {
            "/acquireLease" => {
                let request = AcquireLeaseRequest::decode(body).unwrap();
                if self.lease.state == i32::from(LeaseState::Empty) && !request.allow_create {
                    return refusal(ErrorCode::NoSuchKeyException);
                }
                self.lease.state = LeaseState::Held.into();
                self.lease.lease_epoch += 1;
                AcquireLeaseResponse {
                    lease_epoch: self.lease.lease_epoch,
                    initialized: self.lease.initialized,
                }
                .encode_to_vec()
            }
            "/deleteObject" => {
                let request = DeleteObjectRequest::decode(body).unwrap();
                if self.keeps(request.key_value.as_slice()) {
                    return refusal(ErrorCode::ConflictException);
                }
                self.objects.remove(&request.key_value.unwrap().key);
                DeleteObjectResponse::default().encode_to_vec()
            }
            "/getLease" => self.lease.encode_to_vec(),
            "/getObject" => {
                let request = GetObjectRequest::decode(body).unwrap();
                let Some(value) = self.objects.get(&request.key) else {
                    return refusal(ErrorCode::NoSuchKeyException);
                };
                GetObjectResponse {
                    value: Some(value.clone()),
                }
                .encode_to_vec()
            }
            "/listKeyVersions" => self.list(body),
            "/putObjects" => {
                if self.fail_writes {
                    return refusal(ErrorCode::ConflictException);
                }
                let request = PutObjectRequest::decode(body).unwrap();
                if self.keeps(&request.delete_items) {
                    return refusal(ErrorCode::ConflictException);
                }
                if let Some((ref prefix, remaining)) = self.fail_prefix_countdown
                    && request
                        .transaction_items
                        .iter()
                        .any(|item| item.key.starts_with(prefix))
                {
                    if remaining == 0 {
                        self.fail_prefix_countdown = None;
                        return refusal(ErrorCode::ConflictException);
                    }
                    self.fail_prefix_countdown = Some((prefix.clone(), remaining - 1));
                }
                if let Some(probe) = request
                    .transaction_items
                    .iter()
                    .find(|item| item.value.len() > PROBE_BYTES)
                {
                    self.probed = Some(probe.key.clone());
                }
                for removed in &request.delete_items {
                    self.objects.remove(&removed.key);
                }
                self.put_batches.push(
                    request
                        .transaction_items
                        .iter()
                        .map(|item| item.key.clone())
                        .collect(),
                );
                self.objects
                    .extend(request.transaction_items.into_iter().map(|item| {
                        let version = item.version + 1;
                        (item.key.clone(), KeyValue { version, ..item })
                    }));
                self.lease.initialized = true;
                PutObjectResponse::default().encode_to_vec()
            }
            "/releaseLease" => {
                let request = ReleaseLeaseRequest::decode(body).unwrap();
                self.released.push(request.lease_epoch.unsigned_abs());
                self.lease.state = LeaseState::Released.into();
                ReleaseLeaseResponse {}.encode_to_vec()
            }
            "/renewLease" if self.lose_at_renewal => {
                return refusal(ErrorCode::LeaseEpochMismatchException);
            }
            "/renewLease" => RenewLeaseResponse {}.encode_to_vec(),
            _ => panic!("unexpected VSS route {path}"),
        };
        ("200 OK", reply)
    }

    /// Descending, a page at a time.
    fn list(&self, body: &[u8]) -> Vec<u8> {
        let request = ListKeyVersionsRequest::decode(body).unwrap();
        let prefix = request.key_prefix.unwrap_or_default();
        let after = request.page_token.filter(|token| !token.is_empty());
        let mut matching: Vec<KeyValue> = self
            .objects
            .values()
            .rev()
            .filter(|item| item.key.starts_with(&prefix))
            .filter(|item| after.as_ref().is_none_or(|after| item.key < *after))
            .cloned()
            .collect();
        let size = request
            .page_size
            .map_or(matching.len(), |size| usize::try_from(size).unwrap());
        let next_page_token = (matching.len() > size).then(|| matching[size - 1].key.clone());
        matching.truncate(size);
        ListKeyVersionsResponse {
            key_versions: matching,
            next_page_token,
            ..Default::default()
        }
        .encode_to_vec()
    }
}

struct MockVss {
    url: VssUrl,
    server: Arc<Mutex<Server>>,
}

fn serve(stream: TcpStream, server: &Mutex<Server>) {
    let mut writer = stream.try_clone().unwrap();
    // Buffered across requests: the client pipelines its reads and deletes.
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    loop {
        line.clear();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            return;
        }
        let path = line.split_whitespace().nth(1).unwrap().to_string();
        let mut length = 0;
        loop {
            line.clear();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            let Some((name, value)) = line.trim_end().split_once(':') else {
                break;
            };
            if name.eq_ignore_ascii_case("content-length") {
                length = value.trim().parse().unwrap();
            }
        }
        let mut body = vec![0; length];
        if reader.read_exact(&mut body).is_err() {
            return;
        }
        let stall = (path == "/putObjects")
            .then(|| {
                let request = PutObjectRequest::decode(&body[..]).unwrap();
                server.lock().unwrap().stall.take_if(|stall| {
                    request
                        .transaction_items
                        .iter()
                        .chain(&request.delete_items)
                        .any(|item| item.key.starts_with(&stall.prefix))
                })
            })
            .flatten();
        if let Some(stall) = stall {
            stall.arrived.send(()).unwrap();
            stall.resume.recv().unwrap();
        }
        let (status, reply) = server.lock().unwrap().answer(&path, &body);
        let head = format!(
            "HTTP/1.1 {status}\r\ncontent-length: {}\r\nvss-protocol-version: 0\r\n\r\n",
            reply.len()
        );
        if writer
            .write_all(&[head.into_bytes(), reply].concat())
            .is_err()
        {
            return;
        }
    }
}

impl MockVss {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap())
            .parse()
            .unwrap();
        let server = Arc::new(Mutex::new(Server::default()));
        let serving = Arc::clone(&server);
        // Left running: the test process ends it.
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let serving = Arc::clone(&serving);
                std::thread::spawn(move || serve(stream.unwrap(), &serving));
            }
        });
        Self { url, server }
    }

    fn released(&self) -> Vec<u64> {
        self.server.lock().unwrap().released.clone()
    }
}

#[derive(Default)]
struct Cell(Mutex<Option<FreshnessCellState>>);

impl FreshnessCell for Cell {
    fn read<'a>(
        &'a self,
        _: &'a StoreIdentity,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<Option<FreshnessCellState>, FreshnessCellError>>
                + Send
                + 'a,
        >,
    > {
        let state = *self.0.lock().unwrap();
        Box::pin(async move { Ok(state) })
    }

    fn write<'a>(
        &'a self,
        _: &'a StoreIdentity,
        state: &'a FreshnessCellState,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<(), FreshnessCellError>> + Send + 'a>,
    > {
        let state = *state;
        Box::pin(async move {
            *self.0.lock().unwrap() = Some(state);
            Ok(())
        })
    }
}

/// A multi-threaded runtime, an Esplora stub and a VSS server.
struct Host {
    runtime: tokio::runtime::Runtime,
    settings: Settings,
    vss: MockVss,
    _esplora: StubEsplora,
}

impl Host {
    fn new() -> Self {
        let esplora = StubEsplora::start();
        Self {
            runtime: tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap(),
            settings: Settings {
                esplora_url: esplora.url().parse().unwrap(),
                log: LogSink::Facade,
                rgs_url: "http://127.0.0.1:1".parse().unwrap(),
                ..settings()
            },
            vss: MockVss::start(),
            _esplora: esplora,
        }
    }

    fn config(&self, start_mode: VssStartMode) -> VssConfig {
        VssConfig {
            url: self.vss.url.clone(),
            headers: HashMap::new(),
            lease_policy: LeasePolicy::TakeoverOnStart,
            start_mode,
            freshness: None,
            max_response_body_size: None,
        }
    }

    async fn start(
        &self,
        settings: &Settings,
        vss: VssConfig,
        on_lease_lost: Arc<dyn Fn(VssLeaseLost) + Send + Sync>,
    ) -> Result<Wallet, StartError> {
        Wallet::start_with_vss(
            settings,
            vector(),
            vss,
            self.runtime.handle().clone(),
            |_: &FailStop| {},
            on_lease_lost,
        )
        .await
    }

    async fn started(&self, vss: VssConfig) -> Wallet {
        Wallet::start_with_vss(
            &self.settings,
            vector(),
            vss,
            self.runtime.handle().clone(),
            unexpected_fail_stop,
            Arc::new(|_| {}),
        )
        .await
        .unwrap()
    }
}

#[test]
fn a_renewal_alone_reports_the_lost_lease_of_an_idle_wallet() {
    let host = Host::new();
    host.runtime.block_on(async {
        let (sender, lost) = mpsc::channel();
        let wallet = host
            .start(
                &host.settings,
                host.config(VssStartMode::InitializeEmpty),
                Arc::new(move |lease| sender.send(lease).unwrap()),
            )
            .await
            .unwrap();
        assert_eq!(wallet.vss_lease_lost(), None);

        host.vss.server.lock().unwrap().lose_at_renewal = true;
        // LDK Node renews every 10 s.
        let expected = VssLeaseLost { lease_epoch: 1 };
        assert_eq!(lost.recv_timeout(Duration::from_secs(30)), Ok(expected));
        assert_eq!(wallet.vss_lease_lost(), Some(expected));

        // The node's last writes fail, so how its stop ends is not pinned.
        let _ = wallet.stop().await;
        assert_eq!(host.vss.released(), Vec::<u64>::new());
    });
}

#[test]
fn a_start_that_creates_the_store_allows_force_close_and_a_clean_stop_releases_the_lease() {
    let host = Host::new();
    host.runtime.block_on(async {
        let wallet = host
            .started(host.config(VssStartMode::InitializeEmpty))
            .await;
        assert_eq!(wallet.store_freshness, StoreFreshness::VssFreshnessProven);
        assert!(matches!(
            wallet.force_close_channel(None).await,
            Err(CloseError::NoChannel)
        ));
        assert_eq!(host.vss.released(), Vec::<u64>::new());

        wallet.stop().await.unwrap();
        assert_eq!(host.vss.released(), [1]);
    });
}

#[test]
fn a_store_the_cell_has_not_seen_refuses_force_close_until_the_next_verified_start() {
    let host = Host::new();
    let cell = Arc::new(Cell::default());
    let with_cell = |mode| VssConfig {
        freshness: Some((Arc::clone(&cell) as Arc<dyn FreshnessCell>, mode)),
        ..host.config(VssStartMode::Normal)
    };
    host.runtime.block_on(async {
        host.started(host.config(VssStartMode::InitializeEmpty))
            .await
            .stop()
            .await
            .unwrap();
        let wallet = host.started(host.config(VssStartMode::Normal)).await;
        assert_eq!(wallet.store_freshness, StoreFreshness::HostStoreUnproven);
        wallet.stop().await.unwrap();

        for (mode, proven) in [
            // The cell is empty.
            (FreshnessStartMode::Normal, false),
            (FreshnessStartMode::Normal, true),
            (FreshnessStartMode::ResetCell, false),
            (FreshnessStartMode::Normal, true),
        ] {
            let wallet = host.started(with_cell(mode)).await;
            let closed = wallet.force_close_channel(None).await;
            if proven {
                assert!(matches!(closed, Err(CloseError::NoChannel)), "{closed:?}");
            } else {
                assert!(
                    matches!(closed, Err(CloseError::StoreFreshnessUnproven)),
                    "{closed:?}"
                );
            }
            wallet.stop().await.unwrap();
        }
        assert_eq!(host.vss.released(), [1, 2, 3, 4, 5, 6]);
    });
}

#[test]
fn a_migration_reads_its_own_writes_and_leaves_a_store_its_cell_accepts() {
    use tender_ldk_engine::lightning::ln::channelmanager::PaymentId;
    use tender_ldk_engine::lightning::util::ser::Writeable;
    use tender_ldk_engine::payment::{
        PaymentDetails, PaymentDirection, PaymentKind, PaymentStatus,
    };

    let host = Host::new();
    let cell = Arc::new(Cell::default());
    let with_cell = |start_mode| VssConfig {
        freshness: Some((
            Arc::clone(&cell) as Arc<dyn FreshnessCell>,
            FreshnessStartMode::Normal,
        )),
        ..host.config(start_mode)
    };
    let hash = PaymentHash([0x31; 32]);
    let key = kv::payment_hash_key(hash);
    let received = PaymentDetails {
        id: PaymentId(hash.0),
        kind: PaymentKind::Bolt11 {
            hash,
            preimage: None,
            secret: None,
            counterparty_skimmed_fee_msat: None,
        },
        amount_msat: Some(1_000),
        fee_paid_msat: None,
        direction: PaymentDirection::Inbound,
        status: PaymentStatus::Succeeded,
        latest_update_timestamp: 1,
    }
    .encode();
    let schema = |version| {
        kv::SchemaVersion {
            network: Network::Regtest,
            version,
        }
        .encode()
    };
    host.runtime.block_on(async {
        let wallet = host.started(with_cell(VssStartMode::InitializeEmpty)).await;
        for (primary, secondary, key, buf) in [
            ("payments", "", &*key, received.clone()),
            (
                kv::PRIMARY,
                kv::META_SECONDARY,
                kv::SCHEMA_VERSION_KEY,
                schema(6),
            ),
        ] {
            wallet.kv.write(primary, secondary, key, buf).await.unwrap();
        }
        wallet.stop().await.unwrap();

        // The first start migrates and reads on in the same session; the second verifies it.
        for _ in 0..2 {
            let wallet = host.started(with_cell(VssStartMode::Normal)).await;
            assert_eq!(wallet.store_freshness, StoreFreshness::VssFreshnessProven);
            for (primary, secondary, key, expected) in [
                (
                    kv::PRIMARY,
                    kv::META_SECONDARY,
                    kv::SCHEMA_VERSION_KEY,
                    Some(schema(7)),
                ),
                (kv::PRIMARY, kv::META_SECONDARY, kv::MIGRATION_KEY, None),
                (
                    kv::PRIMARY,
                    kv::PAYMENTS_SECONDARY,
                    &*key,
                    Some(received.clone()),
                ),
                ("payments", "", &*key, None),
            ] {
                let read = wallet.kv.read_optional(primary, secondary, key).await;
                assert_eq!(read.unwrap(), expected, "{primary}/{secondary}/{key}");
            }
            wallet.stop().await.unwrap();
        }
    });
}

#[test]
fn a_migration_that_cannot_remove_old_sends_leaves_the_money_state_gate_open() {
    let schema_6 = kv::SchemaVersion {
        network: Network::Regtest,
        version: 6,
    }
    .encode();
    // One key goes out as a removal, several as a batch.
    for count in [1, 2] {
        let host = Host::new();
        let sends = (kv::PRIMARY, kv::SENDS_SECONDARY);
        let keys: Vec<String> = (1..=count)
            .map(|n| kv::payment_hash_key(PaymentHash([n; 32])))
            .collect();
        host.runtime.block_on(async {
            let wallet = host
                .started(host.config(VssStartMode::InitializeEmpty))
                .await;
            // The server sees obfuscated keys, so a probe shows which namespace holds the sends.
            let probe = vec![0; 2 * PROBE_BYTES];
            let old = &wallet.kv;
            old.write(sends.0, sends.1, "probe", probe).await.unwrap();
            old.remove(sends.0, sends.1, "probe").await.unwrap();
            for key in &keys {
                old.write(sends.0, sends.1, key, vec![1, 0]).await.unwrap();
            }
            let version = (kv::PRIMARY, kv::META_SECONDARY, kv::SCHEMA_VERSION_KEY);
            old.write(version.0, version.1, version.2, schema_6.clone())
                .await
                .unwrap();
            wallet.stop().await.unwrap();
            {
                let mut server = host.vss.server.lock().unwrap();
                let probed = server.probed.take().unwrap();
                let (prefix, _) = probed.split_once('#').unwrap();
                server.kept_prefix = Some(format!("{prefix}#"));
            }

            let wallet = host.started(host.config(VssStartMode::Normal)).await;
            tokio::time::timeout(Duration::from_secs(10), async {
                while host.vss.server.lock().unwrap().refused_removals == 0 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("the migration removes the old sends");

            // A frozen gate would refuse this write.
            let manager = wallet
                .kv
                .read_optional("", "", "manager")
                .await
                .unwrap()
                .expect("a started node has written its manager");
            wallet.kv.write("", "", "manager", manager).await.unwrap();
            let mut left = wallet.kv.list(sends.0, sends.1).await.unwrap();
            left.sort();
            assert_eq!(left, keys);
            wallet.stop().await.unwrap();
            assert_eq!(host.vss.released(), [1, 2]);
        });
    }
}

#[test]
fn a_stop_whose_write_tasks_outlast_the_wait_keeps_the_lease() {
    let host = Host::new();
    host.runtime.block_on(async {
        let wallet = host
            .started(host.config(VssStartMode::InitializeEmpty))
            .await;
        drop(
            wallet
                .detached
                .spawn_tracked(host.runtime.handle(), std::future::pending::<()>()),
        );
        let stopped = wallet.stop().await;
        assert!(
            matches!(
                stopped,
                Err(StopError::DetachedTasksTimedOut { remaining: 1, .. })
            ),
            "{stopped:?}"
        );
        assert_eq!(host.vss.released(), Vec::<u64>::new());
    });
}

#[test]
fn a_fail_stopped_wallet_stops_at_once_and_keeps_the_lease() {
    use tender_ldk_engine::bitcoin::secp256k1::{Secp256k1, SecretKey};
    use tender_ldk_engine::lightning_invoice::InvoiceBuilder;
    use tender_ldk_engine::lightning_types::payment::PaymentSecret;

    let host = Host::new();
    let secp = Secp256k1::new();
    let key = SecretKey::from_slice(&[0x42; 32]).unwrap();
    let invoice = InvoiceBuilder::new(Currency::Regtest)
        .description("coffee".to_string())
        .payment_hash(PaymentHash([9; 32]))
        .payment_secret(PaymentSecret([8; 32]))
        .duration_since_epoch(SystemTime::now().duration_since(UNIX_EPOCH).unwrap())
        .min_final_cltv_expiry_delta(144)
        .amount_milli_satoshis(1_000_000)
        .build_signed(|digest| secp.sign_ecdsa_recoverable(digest, &key))
        .unwrap();
    host.runtime.block_on(async {
        let wallet = host
            .start(
                &host.settings,
                host.config(VssStartMode::InitializeEmpty),
                Arc::new(|_| {}),
            )
            .await
            .unwrap();
        // The send's first write reserves its payment id.
        host.vss.server.lock().unwrap().fail_writes = true;
        let sent = wallet
            .blocking(move |node| node.bolt11_payment().send(&invoice, None))
            .await
            .unwrap();
        assert!(
            matches!(sent, Err(NodeError::PersistenceFailed)),
            "{sent:?}"
        );
        let stop = wallet.node.fail_stop().map(|stop| stop.operation);
        assert_eq!(stop, Some(FailStopOperation::ReserveWrite));
        drop(
            wallet
                .detached
                .spawn_tracked(host.runtime.handle(), std::future::pending::<()>()),
        );

        // A stop that waited for that task would take `DETACHED_STOP_WAIT`.
        // `fail_writes` stays on so the background processor's final flush panics, which
        // `is_quiescent()` reports as `false`.
        let stopped = tokio::time::timeout(Duration::from_secs(2), wallet.stop()).await;
        assert!(
            matches!(
                stopped,
                Ok(Err(StopError::Node {
                    quiescent: false,
                    source: NodeError::NotRunning,
                    ..
                }))
            ),
            "{stopped:?}"
        );
        assert_eq!(host.vss.released(), Vec::<u64>::new());
    });
}

#[test]
fn a_fail_stop_during_detached_drain_awaits_stop_and_releases_no_lease() {
    use tender_ldk_engine::bitcoin::secp256k1::{Secp256k1, SecretKey};
    use tender_ldk_engine::lightning_invoice::InvoiceBuilder;
    use tender_ldk_engine::lightning_types::payment::PaymentSecret;

    let host = Host::new();
    let secp = Secp256k1::new();
    let key = SecretKey::from_slice(&[0x43; 32]).unwrap();
    let hash = PaymentHash([11; 32]);
    let invoice = InvoiceBuilder::new(Currency::Regtest)
        .description("drain".to_string())
        .payment_hash(hash)
        .payment_secret(PaymentSecret([12; 32]))
        .duration_since_epoch(SystemTime::now().duration_since(UNIX_EPOCH).unwrap())
        .min_final_cltv_expiry_delta(144)
        .amount_milli_satoshis(1_000_000)
        .build_signed(|digest| secp.sign_ecdsa_recoverable(digest, &key))
        .unwrap();
    let payment_id = PaymentId(hash.0);
    host.runtime.block_on(async {
        let wallet = host
            .start(
                &host.settings,
                host.config(VssStartMode::InitializeEmpty),
                Arc::new(|_| {}),
            )
            .await
            .unwrap();
        // Record a failed outbound payment so `remove_payment` writes a tombstone (`/putObjects`).
        let sent = wallet
            .blocking(move |node| node.bolt11_payment().send(&invoice, None))
            .await
            .unwrap();
        assert!(matches!(sent, Err(NodeError::RouteNotFound)), "{sent:?}");

        let stuck = wallet
            .detached
            .spawn_tracked(host.runtime.handle(), std::future::pending::<()>());
        let node = Arc::clone(&wallet.node);
        let server = Arc::clone(&host.vss.server);
        let runtime = host.runtime.handle().clone();
        drop(
            wallet
                .detached
                .spawn_tracked(host.runtime.handle(), async move {
                    // Wait until `stop_async` has stopped the node and `shut_down` is draining detached.
                    while node.status().is_running || !node.quiescent_for_lease_release() {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    server.lock().unwrap().fail_writes = true;
                    let removed = runtime
                        .spawn_blocking(move || node.remove_payment(&payment_id))
                        .await
                        .unwrap();
                    assert_eq!(removed, Err(NodeError::PersistenceFailed));
                }),
        );

        let stopped = tokio::time::timeout(DETACHED_STOP_WAIT / 2, wallet.stop())
            .await
            .expect("mid-drain fail-stop waited for the stalled detached task");
        stuck.abort();
        assert!(
            matches!(
                stopped,
                Err(StopError::Node {
                    quiescent: true,
                    source: NodeError::NotRunning,
                    unhandled: None,
                })
            ),
            "{stopped:?}"
        );
        assert!(stopped.unwrap_err().is_quiescent());
        assert_eq!(host.vss.released(), Vec::<u64>::new());
    });
}

#[test]
fn a_start_that_fails_after_the_node_is_built_releases_the_lease() {
    let host = Host::new();
    let no_chain = Settings {
        // Nothing listens there.
        esplora_url: "http://127.0.0.1:1".parse().unwrap(),
        ..host.settings.clone()
    };
    host.runtime.block_on(async {
        let started = host
            .start(
                &no_chain,
                host.config(VssStartMode::InitializeEmpty),
                Arc::new(|_| {}),
            )
            .await;
        assert!(matches!(started, Err(StartError::Start { .. })));
        assert_eq!(host.vss.released(), [1]);
    });
}

#[test]
fn a_normal_start_on_an_empty_store_names_the_store_it_did_not_find() {
    let host = Host::new();
    let store_id = vector().vss_store_id(Network::Regtest).unwrap().to_string();
    host.runtime.block_on(async {
        let started = host
            .start(
                &host.settings,
                host.config(VssStartMode::Normal),
                Arc::new(|_| {}),
            )
            .await;
        let Err(StartError::OpenVssStore { url, source }) = started else {
            panic!("the start was not refused by the store");
        };
        assert_eq!(url, host.vss.url);
        assert_eq!(
            *source,
            VssStoreBuildError::RemoteStoreNotFound {
                endpoint: host.vss.url.to_string(),
                store_id,
            }
        );
        assert_eq!(host.vss.released(), Vec::<u64>::new());
    });
}

#[test]
fn a_send_dropped_during_its_activity_write_leaves_the_money_state_gate_open() {
    let host = Host::new();
    host.runtime.block_on(async {
        let wallet = Arc::new(
            host.started(host.config(VssStartMode::InitializeEmpty))
                .await,
        );
        // The server sees obfuscated keys, so a probe shows which namespace is the feed's.
        let probe = vec![0; 2 * PROBE_BYTES];
        wallet
            .kv
            .write("tender", "activity", "probe", probe)
            .await
            .unwrap();
        wallet
            .kv
            .remove("tender", "activity", "probe")
            .await
            .unwrap();
        let (arrived, arrival) = mpsc::channel();
        let (resume, resumed) = mpsc::channel();
        {
            let mut server = host.vss.server.lock().unwrap();
            let probed = server.probed.take().unwrap();
            let (prefix, _) = probed.split_once('#').unwrap();
            server.stall = Some(Stall {
                prefix: format!("{prefix}#"),
                arrived,
                resume: resumed,
            });
        }
        let accept = |byte: u8| move |_: &Node| Ok(PaymentId([byte; 32]));

        let sending = tokio::spawn({
            let wallet = Arc::clone(&wallet);
            async move {
                wallet
                    .hand_over_recorded(PaymentHash([1; 32]), Msat(1_000), accept(1))
                    .await
            }
        });
        arrival.recv_timeout(Duration::from_secs(10)).unwrap();
        sending.abort();
        assert!(sending.await.unwrap_err().is_cancelled());
        // A stop waits for the write the caller left.
        assert_eq!(
            wallet.detached.wait_idle_within(Duration::ZERO).await,
            Err(1)
        );
        resume.send(()).unwrap();

        // A frozen gate would refuse this send's entry.
        wallet
            .hand_over_recorded(PaymentHash([2; 32]), Msat(2_000), accept(2))
            .await
            .unwrap()
            .unwrap();
        wallet
            .detached
            .wait_idle_within(Duration::from_secs(10))
            .await
            .unwrap();
        assert_eq!(recorded_sends(&wallet).await, 2);
        Arc::into_inner(wallet).unwrap().stop().await.unwrap();
        assert_eq!(host.vss.released(), [1]);
    });
}

#[test]
fn an_invoice_read_dropped_while_it_clears_a_barrier_leaves_the_money_state_gate_open() {
    use tender_ldk_engine::lightning::ln::channelmanager::PaymentId;
    use tender_ldk_engine::payment::migration::PaymentHashEntry;

    let host = Host::new();
    host.runtime.block_on(async {
        let wallet = Arc::new(
            host.started(host.config(VssStartMode::InitializeEmpty))
                .await,
        );
        let hash = PaymentHash([0x5b; 32]);
        let key = kv::payment_hash_key(hash);
        wallet
            .kv
            .write_invoice(hash, &signed_test_invoice(hash), None)
            .await
            .unwrap();
        let at = (kv::PRIMARY, kv::PAYMENT_HASHES_SECONDARY);
        // The server sees obfuscated keys, so a probe shows which namespace is the index's.
        let probe = vec![0; 2 * PROBE_BYTES];
        wallet.kv.write(at.0, at.1, "probe", probe).await.unwrap();
        wallet.kv.remove(at.0, at.1, "probe").await.unwrap();
        let barrier = PaymentHashEntry {
            inbound: Some(PaymentId([0x5c; 32])),
            outbound: None,
        };
        wallet
            .kv
            .write(at.0, at.1, &key, barrier.encode().unwrap())
            .await
            .unwrap();
        let (arrived, arrival) = mpsc::channel();
        let (resume, resumed) = mpsc::channel();
        {
            let mut server = host.vss.server.lock().unwrap();
            let probed = server.probed.take().unwrap();
            let (prefix, _) = probed.split_once('#').unwrap();
            server.stall = Some(Stall {
                prefix: format!("{prefix}#"),
                arrived,
                resume: resumed,
            });
        }

        let reading = tokio::spawn({
            let wallet = Arc::clone(&wallet);
            async move { wallet.invoice(hash).await }
        });
        arrival.recv_timeout(Duration::from_secs(10)).unwrap();
        reading.abort();
        assert!(reading.await.unwrap_err().is_cancelled());
        resume.send(()).unwrap();

        // A frozen gate would refuse this write, which waits for the one before it.
        let manager = wallet
            .kv
            .read_optional("", "", "manager")
            .await
            .unwrap()
            .expect("a started node has written its manager");
        wallet.kv.write("", "", "manager", manager).await.unwrap();
        assert_eq!(
            wallet.kv.read_optional(at.0, at.1, &key).await.unwrap(),
            None
        );
        let invoice = wallet.invoice(hash).await.unwrap().unwrap();
        assert_eq!(invoice.state(), crate::InvoiceState::Open { failure: None });
        Arc::into_inner(wallet).unwrap().stop().await.unwrap();
        assert_eq!(host.vss.released(), [1]);
    });
}

async fn recorded_sends(wallet: &Wallet) -> usize {
    wallet.activity(None).await.unwrap().entries.len()
}

#[test]
fn start_with_vss_on_one_worker_spawns_no_vss_or_fail_stop_threads() {
    let esplora = StubEsplora::start();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let settings = Settings {
        esplora_url: esplora.url().parse().unwrap(),
        log: LogSink::Facade,
        rgs_url: "http://127.0.0.1:1".parse().unwrap(),
        ..settings()
    };
    let vss = MockVss::start();
    let config = VssConfig {
        url: vss.url.clone(),
        headers: HashMap::new(),
        lease_policy: LeasePolicy::Strict,
        start_mode: VssStartMode::InitializeEmpty,
        freshness: None,
        max_response_body_size: None,
    };

    runtime.block_on(async {
        let wallet = Wallet::start_with_vss(
            &settings,
            vector(),
            config,
            runtime.handle().clone(),
            unexpected_fail_stop,
            Arc::new(|lost| panic!("unexpected lease loss: {lost}")),
        )
        .await
        .unwrap();

        #[cfg(target_os = "linux")]
        {
            let mut forbidden = Vec::new();
            for entry in std::fs::read_dir("/proc/self/task").unwrap() {
                let path = entry.unwrap().path().join("comm");
                if let Ok(comm) = std::fs::read_to_string(path) {
                    let name = comm.trim();
                    if name.starts_with("ldk-node-vss") || name.starts_with("ldk-node-fail") {
                        forbidden.push(name.to_string());
                    }
                }
            }
            assert!(
                forbidden.is_empty(),
                "unexpected internal runtime/fail-stop threads: {forbidden:?}"
            );
        }

        wallet.stop().await.unwrap();
        assert_eq!(vss.released(), [1]);
    });
}

#[test]
fn a_failed_start_that_fail_stops_quiescently_withholds_the_vss_lease() {
    use tender_ldk_engine::bitcoin::secp256k1::{Secp256k1, SecretKey};
    use tender_ldk_engine::lightning_invoice::InvoiceBuilder;
    use tender_ldk_engine::lightning_types::payment::PaymentSecret;

    let host = Host::new();
    let secp = Secp256k1::new();
    let key = SecretKey::from_slice(&[0x51; 32]).unwrap();
    let invoice = InvoiceBuilder::new(Currency::Regtest)
        .description("reconcile-fail-stop".to_string())
        .payment_hash(PaymentHash([0x51; 32]))
        .payment_secret(PaymentSecret([0x52; 32]))
        .duration_since_epoch(SystemTime::now().duration_since(UNIX_EPOCH).unwrap())
        .min_final_cltv_expiry_delta(144)
        .amount_milli_satoshis(1_000_000)
        .build_signed(|digest| secp.sign_ecdsa_recoverable(digest, &key))
        .unwrap();

    host.runtime.block_on(async {
        // Run 1: learn the obfuscated prefix of the `tender / payments` namespace, then plant an open
        // reservation + Pending payment by letting the Pending write succeed and failing the
        // rollback write to `tender / payments`.
        let wallet = host
            .start(
                &host.settings,
                host.config(VssStartMode::InitializeEmpty),
                Arc::new(|_| {}),
            )
            .await
            .unwrap();
        let probe = vec![0; 2 * PROBE_BYTES];
        wallet
            .kv
            .write(
                crate::kv::PRIMARY,
                crate::kv::PAYMENTS_SECONDARY,
                "probe",
                probe,
            )
            .await
            .unwrap();
        wallet
            .kv
            .remove(crate::kv::PRIMARY, crate::kv::PAYMENTS_SECONDARY, "probe")
            .await
            .unwrap();
        let payments_prefix = {
            let mut server = host.vss.server.lock().unwrap();
            let probed = server.probed.take().unwrap();
            let (prefix, _) = probed.split_once('#').unwrap();
            format!("{prefix}#")
        };
        host.vss.server.lock().unwrap().fail_prefix_countdown = Some((payments_prefix.clone(), 1));
        let sent = wallet
            .blocking(move |node| node.bolt11_payment().send(&invoice, None))
            .await
            .unwrap();
        assert!(
            matches!(sent, Err(NodeError::PersistenceFailed)),
            "{sent:?}"
        );
        assert!(wallet.node.fail_stop().is_some());
        let _ = wallet.stop().await;
        assert_eq!(host.vss.released(), Vec::<u64>::new());

        // Run 2: reclaim the held lease via TakeoverOnStart and fail ONLY the first write to
        // `tender / payments` during Node::start() (ReconcileWrite). Subsequent StopSequence writes
        // succeed, so the fail-stop finishes quiescently, yet build_and_start must await
        // wait_fail_stop_done() and still withhold VSS lease release.
        let observed = Arc::new(Mutex::new(Vec::new()));
        let observed_cb = Arc::clone(&observed);
        host.vss.server.lock().unwrap().fail_prefix_countdown = Some((payments_prefix, 0));
        let mut takeover = host.config(VssStartMode::Normal);
        takeover.lease_policy = LeasePolicy::TakeoverOnStart;
        let second = Wallet::start_with_vss(
            &host.settings,
            vector(),
            takeover,
            host.runtime.handle().clone(),
            move |stop: &FailStop| {
                observed_cb.lock().unwrap().push(stop.operation);
            },
            Arc::new(|_| {}),
        )
        .await;
        let second_err = second.err().expect("second start must fail");
        assert!(
            matches!(second_err, StartError::Start { .. }),
            "{second_err:?}"
        );
        assert_eq!(
            *observed.lock().unwrap(),
            vec![FailStopOperation::ReconcileWrite]
        );
        assert_eq!(host.vss.released(), Vec::<u64>::new());
    });
}

#[test]
fn a_healthy_stop_drains_detached_rollback_before_closing_phase2_and_releases_lease() {
    let host = Host::new();
    let failed_hash = PaymentHash([0x61; 32]);
    host.runtime.block_on(async {
        let wallet = host
            .started(host.config(VssStartMode::InitializeEmpty))
            .await;
        let mut sub = wallet.subscribe();
        let node = Arc::clone(&wallet.node);
        let phase2_slot = wallet.events.phase2_tx_slot().unwrap();

        // Simulate a detached send handoff rolling back AFTER node.stop_async() completes:
        // phase2_tx_slot must stay open until detached finishes draining so PaymentFailed arrives.
        drop(
            wallet
                .detached
                .spawn_tracked(host.runtime.handle(), async move {
                    while node.status().is_running {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                    wait::Events::push_test_event(
                        &phase2_slot,
                        WalletEvent::PaymentFailed {
                            payment_hash: failed_hash,
                            reason: Reason::from_ldk(None),
                        },
                    );
                }),
        );

        wallet.stop().await.unwrap();
        let mut saw_failed = false;
        loop {
            match sub.next().await {
                Next::Event(WalletEvent::PaymentFailed { payment_hash, .. })
                    if payment_hash == failed_hash =>
                {
                    saw_failed = true;
                }
                Next::Event(_) => {}
                Next::Ended => break,
                Next::Lagged(_) => panic!("unexpected lag"),
            }
        }
        assert!(saw_failed);
        assert_eq!(host.vss.released(), [1]);
    });
}

#[test]
fn phase2_drain_timeout_panic_and_eof_timeout_withhold_vss_lease() {
    #[derive(Clone, Copy)]
    enum Fault {
        DropDrainAck,
        PanicOnEof,
        UncleanEof,
    }

    for fault in [Fault::DropDrainAck, Fault::PanicOnEof, Fault::UncleanEof] {
        let host = Host::new();
        host.runtime.block_on(async {
            let mut wallet = host
                .started(host.config(VssStartMode::InitializeEmpty))
                .await;
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<wait::PostEventWork>();
            let slot: wait::Phase2TxSlot = Arc::new(std::sync::Mutex::new(Some(tx)));
            let task = tokio::spawn(async move {
                while let Some(work) = rx.recv().await {
                    if let wait::PostEventWork::Drain(ack_tx) = work {
                        match fault {
                            Fault::DropDrainAck => drop(ack_tx),
                            Fault::PanicOnEof | Fault::UncleanEof => {
                                let _ = ack_tx.send(());
                            }
                        }
                    }
                }
                match fault {
                    Fault::DropDrainAck => true,
                    Fault::PanicOnEof => panic!("injected phase 2 panic"),
                    Fault::UncleanEof => false,
                }
            });
            // End the original Phase 2 worker cleanly before replacing with the faulted one.
            if let Some(end) = wallet.events.end() {
                end.await;
            }
            wallet.events = wait::Events::test_with_phase2(slot, task);

            let stopped = wallet.stop().await;
            assert!(
                matches!(stopped, Err(StopError::NotQuiescent { .. })),
                "{stopped:?}"
            );
            assert_eq!(host.vss.released(), Vec::<u64>::new());
        });
    }
}

#[derive(Default)]
struct RecordingCellState {
    fail_writes: bool,
    state: Option<FreshnessCellState>,
    write_count: usize,
}

#[derive(Default)]
struct RecordingCell(Mutex<RecordingCellState>);

impl FreshnessCell for RecordingCell {
    fn read<'a>(
        &'a self,
        _: &'a StoreIdentity,
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<Option<FreshnessCellState>, FreshnessCellError>>
                + Send
                + 'a,
        >,
    > {
        let state = self.0.lock().unwrap().state;
        Box::pin(async move { Ok(state) })
    }

    fn write<'a>(
        &'a self,
        _: &'a StoreIdentity,
        state: &'a FreshnessCellState,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<(), FreshnessCellError>> + Send + 'a>,
    > {
        let state = *state;
        let fail = {
            let mut inner = self.0.lock().unwrap();
            inner.write_count += 1;
            if inner.fail_writes {
                true
            } else {
                inner.state = Some(state);
                false
            }
        };
        Box::pin(async move {
            if fail {
                return Err(FreshnessCellError::Storage {
                    message: "injected cell write failure".to_string(),
                });
            }
            Ok(())
        })
    }
}

#[test]
fn vss_tender_batch_advances_freshness_seq_and_cell_once() {
    let host = Host::new();
    let cell = Arc::new(RecordingCell::default());
    let mut cfg = host.config(VssStartMode::InitializeEmpty);
    cfg.freshness = Some((
        Arc::clone(&cell) as Arc<dyn FreshnessCell>,
        FreshnessStartMode::Normal,
    ));
    host.runtime.block_on(async {
        let store = cfg
            .open_async(
                Network::Regtest,
                &vector(),
                tokio::runtime::Handle::current(),
                Arc::new(|_| {}),
            )
            .await
            .unwrap();
        let (_, kv) = crate::kv::SharedStore::pair(store.clone());

        let writes_before = cell.0.lock().unwrap().write_count;
        let seq_before = cell.0.lock().unwrap().state.unwrap().mark.freshness_seq;
        host.vss.server.lock().unwrap().put_batches.clear();

        kv.write_batch_kv(vec![
            crate::kv::put_op(crate::kv::INVOICES_SECONDARY, "k1", b"val1".to_vec()),
            crate::kv::put_op(crate::kv::OPEN_INVOICES_SECONDARY, "k2", b"val2".to_vec()),
        ])
        .await
        .unwrap();

        let batches = host.vss.server.lock().unwrap().put_batches.clone();
        assert_eq!(
            batches.len(),
            1,
            "expected one PutObjectRequest: {batches:?}"
        );
        assert_eq!(
            batches[0].len(),
            3,
            "expected 2 tender puts + 1 freshness manifest: {:?}",
            batches[0]
        );
        {
            let cell_state = cell.0.lock().unwrap();
            assert_eq!(cell_state.write_count, writes_before + 1);
            assert_eq!(cell_state.state.unwrap().mark.freshness_seq, seq_before + 1);
        }

        store.release_if_quiescent(true).await.unwrap();
    });
}

#[test]
fn vss_cell_write_failed_on_send_batch_freezes_gate_and_never_broadcasts() {
    struct FailOnNthWrite {
        fail_on: usize,
        inner: Arc<RecordingCell>,
    }
    impl FreshnessCell for FailOnNthWrite {
        fn read<'a>(
            &'a self,
            id: &'a StoreIdentity,
        ) -> std::pin::Pin<
            Box<
                dyn std::future::Future<
                        Output = Result<Option<FreshnessCellState>, FreshnessCellError>,
                    > + Send
                    + 'a,
            >,
        > {
            self.inner.read(id)
        }
        fn write<'a>(
            &'a self,
            id: &'a StoreIdentity,
            state: &'a FreshnessCellState,
        ) -> std::pin::Pin<
            Box<dyn std::future::Future<Output = Result<(), FreshnessCellError>> + Send + 'a>,
        > {
            {
                let mut st = self.inner.0.lock().unwrap();
                if st.write_count + 1 == self.fail_on {
                    st.fail_writes = true;
                }
            }
            self.inner.write(id, state)
        }
    }

    let host = Host::new();
    let cell = Arc::new(RecordingCell::default());
    // Write 1 = init manifest; Write 2 = Negotiating seed; Write 3 = atomic Signed+os_<id> batch.
    let gated_cell = Arc::new(FailOnNthWrite {
        fail_on: 3,
        inner: Arc::clone(&cell),
    });
    let mut cfg = host.config(VssStartMode::InitializeEmpty);
    cfg.freshness = Some((
        gated_cell as Arc<dyn FreshnessCell>,
        FreshnessStartMode::Normal,
    ));
    host.runtime.block_on(async {
        let store = cfg
            .open_async(
                Network::Regtest,
                &vector(),
                tokio::runtime::Handle::current(),
                Arc::new(|_| {}),
            )
            .await
            .unwrap();
        let (_, kv) = crate::kv::SharedStore::pair(store.clone());
        let activity = crate::activity_store::ActivityStore::new(kv.clone());
        let id = crate::onchain_sends::OnchainSendId([0xe7; 32]);

        host.vss.server.lock().unwrap().put_batches.clear();
        let mut out_broadcasts = Vec::new();
        let err = crate::onchain_sends::tests::test_settle_pending_direct_with_defer(
            &kv,
            &activity,
            id,
            &mut out_broadcasts,
        )
        .await
        .unwrap_err();
        assert!(
            matches!(
                err,
                crate::onchain_sends::SettleError::Kv(crate::kv::KvError::Io { .. })
            ),
            "expected KvError from CellWriteFailed, got {err:?}"
        );
        // Never broadcast an unacknowledged prepared tx on CellWriteFailed.
        assert_eq!(out_broadcasts, []);
        // Remote put_object DID commit on VSS server (Negotiating seed + atomic Signed/os_ batch).
        let batches = host.vss.server.lock().unwrap().put_batches.clone();
        assert_eq!(
            batches.len(),
            2,
            "expected seed put + atomic batch put: {batches:?}"
        );
        assert_eq!(
            batches[1].len(),
            3,
            "expected onchain_payments + activity/os_ + freshness manifest: {:?}",
            batches[1]
        );
        // Subsequent money-state write fails because FreezeOnDrop froze the money gate.
        let next_write = kv
            .write_batch_kv(vec![crate::kv::put_op(
                crate::kv::SENDS_SECONDARY,
                "after_freeze",
                b"blocked".to_vec(),
            )])
            .await;
        assert!(
            next_write.is_err(),
            "money gate must remain frozen after CellWriteFailed"
        );
    });
}
