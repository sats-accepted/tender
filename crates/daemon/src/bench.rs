//! Spec 01, The API: reproducible hot-path benchmarks for `GET /balance`, `GET /invoices/{unknown}`,
//! `tender_api::hex::bytes32`, and `Bolt11Invoice` parse and re-encode overhead.

use std::fmt::Write as _;
use std::fs;
use std::hint::black_box;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::http::header::CONTENT_TYPE;
use axum::http::{Request, StatusCode};
use serde_json::json;
use tender_api::hex::bytes32;
use tender_api::{Balance as WireBalance, ProblemDetails};
use tender_core::fee_limit::MaxLiquidityFee;
use tender_core::invoice::DEFAULT_EXPIRY_SECS;
use tender_core::network::Network;
use tender_ldk_engine::bitcoin::Network as BitcoinNetwork;
use tender_ldk_engine::bitcoin::consensus::encode::serialize;
use tender_ldk_engine::bitcoin::constants::genesis_block;
use tender_ldk_engine::bitcoin::secp256k1::{Secp256k1, SecretKey};
use tender_ldk_engine::lightning_invoice::{Bolt11Invoice, Currency, InvoiceBuilder};
use tender_ldk_engine::lightning_types::payment::{PaymentHash, PaymentSecret};
use tender_node::{DataDir, Lsp, Mnemonic, Settings, Wallet};
use tokio::sync::watch;
use tower::ServiceExt;

use crate::api::{Served, router};

const LSP_NODE_ID: &str = "02eec7245d6b7d2ccb30380bfbe2a3648cd7a942653f5aa340edcea1f283686619";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Summary {
    samples: usize,
    min_ns: u128,
    p50_ns: u128,
    p95_ns: u128,
    max_ns: u128,
}

impl Summary {
    fn from_nanos(mut nanos: Vec<u128>) -> Self {
        assert!(!nanos.is_empty(), "at least one sample is required");
        nanos.sort_unstable();
        let n = nanos.len();
        let rank = |pct: usize| (n * pct).div_ceil(100) - 1;
        Self {
            samples: n,
            min_ns: nanos[0],
            p50_ns: nanos[rank(50)],
            p95_ns: nanos[rank(95)],
            max_ns: nanos[n - 1],
        }
    }
}

fn measure_batched(warmup: usize, samples: usize, batch: usize, mut op: impl FnMut()) -> Summary {
    assert!(samples > 0 && batch > 0, "samples and batch must be > 0");
    for _ in 0..warmup {
        for _ in 0..batch {
            op();
        }
    }
    let batch_u128 = batch as u128;
    let mut per_op_ns = Vec::with_capacity(samples);
    for _ in 0..samples {
        let start = Instant::now();
        for _ in 0..batch {
            op();
        }
        per_op_ns.push(start.elapsed().as_nanos() / batch_u128);
    }
    Summary::from_nanos(per_op_ns)
}

fn hex_bytes(bytes: &[u8]) -> String {
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        })
}

fn tagged_bytes(tag: u8, index: usize) -> [u8; 32] {
    let mut bytes = [0_u8; 32];
    bytes[0] = tag;
    bytes[24..32].copy_from_slice(&(index as u64).to_be_bytes());
    bytes
}

fn sample_invoice(
    hash: PaymentHash,
    secret: PaymentSecret,
    timestamp: SystemTime,
) -> Bolt11Invoice {
    let secp = Secp256k1::new();
    let key = SecretKey::from_slice(&[0x42; 32]).unwrap();
    InvoiceBuilder::new(Currency::Regtest)
        .description("coffee order #42".to_string())
        .payment_hash(hash)
        .payment_secret(secret)
        .amount_milli_satoshis(50_000_000)
        .timestamp(timestamp)
        .expiry_time(Duration::from_secs(u64::from(DEFAULT_EXPIRY_SECS)))
        .min_final_cltv_expiry_delta(144)
        .build_signed(|digest| secp.sign_ecdsa_recoverable(digest, &key))
        .unwrap()
}

/// In-process Esplora HTTP API stub bound to `127.0.0.1:0`, a regtest chain of the genesis block
/// alone: enough for LDK Node to start and sync.
pub(crate) struct StubEsplora {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl StubEsplora {
    pub(crate) fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let genesis = genesis_block(BitcoinNetwork::Regtest);
        let header = genesis.header;
        let blocks = json!([{
            "id": genesis.block_hash().to_string(),
            "height": 0,
            "version": header.version.to_consensus(),
            "timestamp": header.time,
            "tx_count": genesis.txdata.len(),
            "size": serialize(&genesis).len(),
            "weight": genesis.weight().to_wu(),
            "merkle_root": header.merkle_root.to_string(),
            "previousblockhash": null,
            "mediantime": header.time,
            "nonce": header.nonce,
            "bits": header.bits.to_consensus(),
            "difficulty": 0.0,
        }]);
        let chain = Arc::new(GenesisChain {
            hash: genesis.block_hash().to_string(),
            header_hex: hex_bytes(&serialize(&header)),
            blocks: blocks.to_string(),
        });
        let thread = thread::spawn(move || {
            for stream in listener.incoming() {
                if flag.load(Ordering::Relaxed) {
                    break;
                }
                if let Ok(stream) = stream {
                    let chain = Arc::clone(&chain);
                    let stop_conn = Arc::clone(&flag);
                    thread::spawn(move || serve_esplora(stream, &chain, &stop_conn));
                }
            }
        });
        Self {
            addr,
            stop,
            thread: Some(thread),
        }
    }

    pub(crate) fn url(&self) -> String {
        format!("http://{}", self.addr)
    }
}

impl Drop for StubEsplora {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(self.addr);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

struct GenesisChain {
    hash: String,
    header_hex: String,
    /// `/blocks`: the genesis block's summary, as esplora-client's `BlockInfo` reads it.
    blocks: String,
}

/// The stub's status and body for `method` on `path`.
fn esplora_reply(method: &str, path: &str, chain: &GenesisChain) -> (u16, String) {
    let block = path
        .strip_prefix("/block/")
        .and_then(|rest| rest.split_once('/'));
    match (method, path, block) {
        ("GET", "/blocks", _) => (200, chain.blocks.clone()),
        ("GET", "/blocks/tip/hash" | "/block-height/0", _) => (200, chain.hash.clone()),
        ("GET", "/blocks/tip/height", _) => (200, "0".to_string()),
        ("GET", "/fee-estimates", _) => (200, json!({"1": 1.0, "144": 1.0}).to_string()),
        ("GET", _, Some((hash, "header"))) if hash == chain.hash => (200, chain.header_hex.clone()),
        ("GET", _, Some((hash, "status"))) if hash == chain.hash => (
            200,
            json!({"in_best_chain": true, "height": 0, "next_best": null}).to_string(),
        ),
        ("GET", _, _) if path.starts_with("/scripthash/") => (200, "[]".to_string()),
        // LDK Node's check that the server relays zero-fee commitment packages.
        ("POST", "/txs/package", _) => (
            200,
            json!({"package_msg": "success", "tx-results": {}}).to_string(),
        ),
        _ => (404, "not found".to_string()),
    }
}

/// Serves HTTP/1.1 requests on `stream` until the client closes it or the stub stops.
fn serve_esplora(stream: TcpStream, chain: &GenesisChain, stop: &AtomicBool) {
    let Ok(mut writer) = stream.try_clone() else {
        return;
    };
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    while !stop.load(Ordering::Relaxed) {
        line.clear();
        if reader.read_line(&mut line).unwrap_or(0) == 0 {
            break;
        }
        let mut parts = line.split_whitespace();
        let (method, path) = (
            parts.next().unwrap_or_default().to_string(),
            parts.next().unwrap_or_default().to_string(),
        );
        let mut content_length = 0;
        loop {
            line.clear();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            let header = line.trim_end();
            if header.is_empty() {
                break;
            }
            if let Some((name, value)) = header.split_once(':')
                && name.eq_ignore_ascii_case("content-length")
            {
                content_length = value.trim().parse().unwrap_or(0);
            }
        }
        let mut body = vec![0; content_length];
        if std::io::Read::read_exact(&mut reader, &mut body).is_err() {
            break;
        }
        let (status, reply) = esplora_reply(&method, &path, chain);
        let response = format!(
            "HTTP/1.1 {status} {}\r\nContent-Length: {}\r\n\r\n{reply}",
            if status == 200 { "OK" } else { "Not Found" },
            reply.len()
        );
        if writer.write_all(response.as_bytes()).is_err() || writer.flush().is_err() {
            break;
        }
    }
}

struct TempBenchDir(PathBuf);

impl TempBenchDir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("tender-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn data_dir(&self) -> DataDir {
        self.0.display().to_string().parse().unwrap()
    }
}

impl Drop for TempBenchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn get_body(app: &Router, path: &str, expected: StatusCode) -> (Option<String>, Vec<u8>) {
    let request = Request::builder()
        .method("GET")
        .uri(path)
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), expected, "GET {path}");
    let content_type = response
        .headers()
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap()
        .to_vec();
    (content_type, body)
}

async fn bench_http_endpoints(
    esplora_url: &str,
    runtime: tokio::runtime::Handle,
    samples: usize,
    dirs: &mut Vec<TempBenchDir>,
) {
    let dir = TempBenchDir::new("bench-api");
    let data_dir = dir.data_dir();
    let network_dir = data_dir.network_dir(Network::Regtest);
    fs::create_dir_all(&network_dir).unwrap();
    let mnemonic = Mnemonic::create(&network_dir).unwrap();
    dirs.push(dir);

    let settings = Settings {
        network: Network::Regtest,
        esplora_url: esplora_url.parse().unwrap(),
        esplora_limits: tender_node::EsploraLimits::default(),
        lightning_sync_interval: None,
        onchain_sync_interval: None,
        log: tender_node::LogSink::default(),
        lsp: Lsp {
            address: "127.0.0.1:9735".parse().unwrap(),
            node_id: LSP_NODE_ID.parse().unwrap(),
        },
        rgs_url: "http://127.0.0.1:1".parse().unwrap(),
        rgs_timeout: None,
        rgs_limits: tender_node::RgsLimits::default(),
        network_graph_capacity: None,
        persist_network_graph: true,
        our_to_self_delay: tender_node::ToSelfDelay::default(),
        max_liquidity_fee: MaxLiquidityFee::default(),
        max_routing_fee: None,
        max_splice_in_fee_rate: tender_node::MaxSpliceInFeeRate::default(),
        max_onchain_send_fee_rate: tender_node::MaxOnchainSendFeeRate::default(),
        max_splice_in_fee_share: tender_node::MaxSpliceInFeeShare::default(),
        max_sweep_fee_rate: tender_node::MaxSweepFeeRate::default(),
        max_sweep_fee_share: tender_node::MaxSweepFeeShare::default(),
        max_close_fee_rate: tender_node::MaxCloseFeeRate::default(),
        allow_close_fee_above_limit: true,
        max_activity_entries: tender_node::MaxActivityEntries::default(),
        stuck_send_after: tender_node::StuckSendAfter::default(),
    };
    let wallet = Arc::new(
        Wallet::start(
            &settings,
            &data_dir,
            mnemonic,
            runtime,
            crate::unexpected_fail_stop,
        )
        .await
        .unwrap(),
    );
    let (stop_tx, stop_rx) = watch::channel(false);
    let (served, _released) = Served::new(Arc::clone(&wallet), stop_rx);
    let app = router(served).unwrap();

    let (_, balance_body) = get_body(&app, "/balance", StatusCode::OK).await;
    let _: WireBalance = serde_json::from_slice(&balance_body).unwrap();
    for _ in 0..5 {
        let _ = black_box(get_body(&app, "/balance", StatusCode::OK).await);
    }
    let mut balance_nanos = Vec::with_capacity(samples);
    for _ in 0..samples {
        let start = Instant::now();
        let (_, bytes) = get_body(&app, "/balance", StatusCode::OK).await;
        balance_nanos.push(start.elapsed().as_nanos());
        black_box(bytes);
    }
    report_us("GET /balance", Summary::from_nanos(balance_nanos));

    let unknown_path = format!("/invoices/{}", hex_bytes(&tagged_bytes(0xee, 1)));
    let (content_type, not_found_body) = get_body(&app, &unknown_path, StatusCode::NOT_FOUND).await;
    assert_eq!(content_type.as_deref(), Some("application/problem+json"));
    let _: ProblemDetails = serde_json::from_slice(&not_found_body).unwrap();
    for _ in 0..5 {
        let _ = black_box(get_body(&app, &unknown_path, StatusCode::NOT_FOUND).await);
    }
    let mut invoice_nanos = Vec::with_capacity(samples);
    for _ in 0..samples {
        let start = Instant::now();
        let (_, bytes) = get_body(&app, &unknown_path, StatusCode::NOT_FOUND).await;
        invoice_nanos.push(start.elapsed().as_nanos());
        black_box(bytes);
    }
    report_us(
        "GET /invoices/{unknown} (404)",
        Summary::from_nanos(invoice_nanos),
    );

    drop(stop_tx);
    drop(app);
    Arc::into_inner(wallet).unwrap().stop().await.unwrap();
}

fn report_ns(name: &str, summary: Summary) {
    println!(
        "op={name:<32} samples={:<4} min_ns={:<9} p50_ns={:<9} p95_ns={:<9} max_ns={:<9}",
        summary.samples, summary.min_ns, summary.p50_ns, summary.p95_ns, summary.max_ns,
    );
}

fn report_us(name: &str, summary: Summary) {
    println!(
        "op={name:<32} samples={:<4} min_us={:<9} p50_us={:<9} p95_us={:<9} max_us={:<9}",
        summary.samples,
        summary.min_ns / 1_000,
        summary.p50_ns / 1_000,
        summary.p95_ns / 1_000,
        summary.max_ns / 1_000,
    );
}

#[test]
#[ignore = "performance benchmark; run with `just bench-api`"]
fn hot_path() {
    println!("# tender-daemon hot-path API / crypto / decode benchmark");

    let valid_hex = hex_bytes(&tagged_bytes(0xab, 42));
    let invalid_cases = [
        "07",
        "0G00000000000000000000000000000000000000000000000000000000000000",
        "AB00000000000000000000000000000000000000000000000000000000000000",
        "000000000000000000000000000000000000000000000000000000000000000000",
    ];

    let valid_summary = measure_batched(10, 101, 2_000, || {
        assert!(black_box(bytes32(black_box(&valid_hex))).is_some());
    });
    report_ns("bytes32 (valid)", valid_summary);

    let mut invalid_idx = 0;
    let invalid_summary = measure_batched(10, 101, 2_000, || {
        let input = invalid_cases[invalid_idx % invalid_cases.len()];
        invalid_idx += 1;
        assert!(black_box(bytes32(black_box(input))).is_none());
    });
    report_ns("bytes32 (invalid)", invalid_summary);

    let invoice = sample_invoice(
        PaymentHash(tagged_bytes(7, 1)),
        PaymentSecret(tagged_bytes(8, 1)),
        SystemTime::now(),
    );
    let encoded = invoice.to_string();

    let parse_summary = measure_batched(5, 51, 50, || {
        let parsed = Bolt11Invoice::from_str(black_box(&encoded)).unwrap();
        black_box(parsed);
    });
    report_ns("Bolt11Invoice::from_str", parse_summary);

    let encode_summary = measure_batched(5, 51, 50, || {
        let text = black_box(&invoice).to_string();
        black_box(text);
    });
    report_ns("Bolt11Invoice::to_string", encode_summary);

    let roundtrip_summary = measure_batched(5, 51, 50, || {
        let parsed = Bolt11Invoice::from_str(black_box(&encoded)).unwrap();
        let text = parsed.to_string();
        black_box(text);
    });
    report_ns("Bolt11Invoice parse+re-encode", roundtrip_summary);

    // Dropped after runtime shuts down and drains any in-flight LDK Node writes (spec 01).
    let mut dirs = Vec::new();
    let esplora = StubEsplora::start();
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    let handle = runtime.handle().clone();
    runtime.block_on(bench_http_endpoints(&esplora.url(), handle, 51, &mut dirs));
    drop(runtime);
    drop(esplora);
    drop(dirs);
}

#[test]
fn hot_path_percentiles_use_nearest_rank() {
    let twenty = Summary::from_nanos((1..=20).map(|v| v * 1_000).collect());
    assert_eq!(twenty.min_ns, 1_000);
    assert_eq!(twenty.p50_ns, 10_000);
    assert_eq!(twenty.p95_ns, 19_000);
    assert_eq!(twenty.max_ns, 20_000);

    let hundred = Summary::from_nanos((1..=100).map(|v| v * 1_000).collect());
    assert_eq!(hundred.p50_ns, 50_000);
    assert_eq!(hundred.p95_ns, 95_000);
}
