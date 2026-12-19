//! Spec 01, Invoices and sends: reproducible scaling benchmark for `SqliteStore` and
//! `wallet.sqlite` across payment and invoice counts.

use std::fmt::Write as _;
use std::fs;
use std::hint::black_box;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use ldk_node::Builder;
use ldk_node::bitcoin::Network as BitcoinNetwork;
use ldk_node::bitcoin::secp256k1::{Secp256k1, SecretKey};
use ldk_node::config::Config;
use ldk_node::io::sqlite_store::{KV_TABLE_NAME, SQLITE_DB_FILE_NAME, SqliteStore};
use ldk_node::lightning::ln::channelmanager::PaymentId;
use ldk_node::lightning::util::ser::Writeable;
use ldk_node::lightning_invoice::{Bolt11Invoice, Currency, InvoiceBuilder};
use ldk_node::lightning_types::payment::{PaymentHash, PaymentPreimage, PaymentSecret};
use ldk_node::payment::{PaymentDetails, PaymentDirection, PaymentKind, PaymentStatus};
use rusqlite::{Connection, params};
use tender_core::amount::Msat;
use tender_core::invoice::{DEFAULT_EXPIRY_SECS, deadline};

use crate::invoices::{self, Change, ExpiryOutcome, InvoiceState};
use crate::kv::{KvStore, SharedStore};
use crate::mnemonic::Mnemonic;
use crate::store;
use crate::temp_data_dir::TempDataDir;
use crate::wait::FailedBack;

const SCALES: [usize; 3] = [100, 1_000, 5_000];
const OPEN_INVOICES: usize = 20;
const DUE_INVOICES: usize = 20;
const OVERCHARGED: FailedBack = FailedBack::Overcharged {
    withheld: Msat(2_000_000),
    quoted: Msat(1_000_000),
};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Summary {
    samples: usize,
    min_ns: u128,
    p50_ns: u128,
    p95_ns: u128,
    max_ns: u128,
}

impl Summary {
    fn from_durations(mut durations: Vec<Duration>) -> Self {
        assert!(!durations.is_empty(), "at least one sample is required");
        durations.sort_unstable();
        let n = durations.len();
        let rank = |pct: usize| (n * pct).div_ceil(100) - 1;
        Self {
            samples: n,
            min_ns: durations[0].as_nanos(),
            p50_ns: durations[rank(50)].as_nanos(),
            p95_ns: durations[rank(95)].as_nanos(),
            max_ns: durations[n - 1].as_nanos(),
        }
    }
}

/// Linux `/proc/self/io` counters: `syscr`/`syscw` calls, `rchar` bytes.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct IoCounters {
    syscr: u64,
    syscw: u64,
    rchar: u64,
}

impl IoCounters {
    fn read() -> Option<Self> {
        let text = fs::read_to_string("/proc/self/io").ok()?;
        let mut out = Self::default();
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("syscr:") {
                out.syscr = rest.trim().parse().ok()?;
            } else if let Some(rest) = line.strip_prefix("syscw:") {
                out.syscw = rest.trim().parse().ok()?;
            } else if let Some(rest) = line.strip_prefix("rchar:") {
                out.rchar = rest.trim().parse().ok()?;
            }
        }
        Some(out)
    }

    fn delta(self, earlier: Self) -> Self {
        Self {
            syscr: self.syscr.saturating_sub(earlier.syscr),
            syscw: self.syscw.saturating_sub(earlier.syscw),
            rchar: self.rchar.saturating_sub(earlier.rchar),
        }
    }
}

#[expect(
    clippy::disallowed_macros,
    reason = "benchmark harness writes tabular measurements to stdout"
)]
fn emit(line: &str) {
    println!("{line}");
}

fn hex32(bytes: [u8; 32]) -> String {
    bytes
        .iter()
        .fold(String::with_capacity(64), |mut out, byte| {
            let _ = write!(out, "{byte:02x}");
            out
        })
}

fn tagged_bytes(tag: u8, index: usize) -> [u8; 32] {
    let mut bytes = [0_u8; 32];
    bytes[0] = tag;
    let encoded = (index as u64).to_be_bytes();
    bytes[24..32].copy_from_slice(&encoded);
    bytes
}

fn signed_invoice(
    secp: &Secp256k1<ldk_node::bitcoin::secp256k1::All>,
    key: &SecretKey,
    hash: PaymentHash,
    secret: PaymentSecret,
    timestamp: SystemTime,
) -> Bolt11Invoice {
    InvoiceBuilder::new(Currency::Regtest)
        .description("bench invoice".to_string())
        .payment_hash(hash)
        .payment_secret(secret)
        .amount_milli_satoshis(50_000_000)
        .timestamp(timestamp)
        .expiry_time(Duration::from_secs(u64::from(DEFAULT_EXPIRY_SECS)))
        .min_final_cltv_expiry_delta(144)
        .build_signed(|digest| secp.sign_ecdsa_recoverable(digest, key))
        .unwrap()
}

/// Returns `(pages, total_payments)` across a full `list_payments` scan.
fn page_count(node: &ldk_node::Node) -> (usize, usize) {
    let mut pages = 0;
    let mut total = 0;
    let mut token = None;
    loop {
        let page = node.list_payments(token).unwrap();
        pages += 1;
        total += page.payments.len();
        match page.next_page_token {
            Some(next) => token = Some(next),
            None => return (pages, total),
        }
    }
}

/// Seeds LDK Node's `SqliteStore` schema v3 (`ldk-node` `src/io/sqlite_store/mod.rs:324-350`).
fn seed_node_sqlite(path: &std::path::Path, rows: &[(String, Vec<u8>)]) {
    let mut conn = Connection::open(path).unwrap();
    conn.pragma_update(None, "user_version", 3_u16).unwrap();
    let tx = conn.transaction().unwrap();
    tx.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS {KV_TABLE_NAME} (
            primary_namespace TEXT NOT NULL,
            secondary_namespace TEXT DEFAULT \"\" NOT NULL,
            key TEXT NOT NULL CHECK (key <> ''),
            value BLOB,
            sort_order INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY ( primary_namespace, secondary_namespace, key )
        );
        CREATE INDEX IF NOT EXISTS idx_{KV_TABLE_NAME}_paginated
            ON {KV_TABLE_NAME} (primary_namespace, secondary_namespace, sort_order DESC, key ASC);"
    ))
    .unwrap();
    {
        let mut stmt = tx
            .prepare(&format!(
                "INSERT INTO {KV_TABLE_NAME} (primary_namespace, secondary_namespace, key, value, sort_order)
                 VALUES ('payments', '', ?1, ?2, ?3)"
            ))
            .unwrap();
        for (idx, (key, value)) in rows.iter().enumerate() {
            let order = i64::try_from(idx + 1).unwrap();
            stmt.execute(params![key, value, order]).unwrap();
        }
    }
    tx.commit().unwrap();
}

struct Seeded {
    node: ldk_node::Node,
    kv: KvStore,
    paid_hash: PaymentHash,
    open_hash: PaymentHash,
    due_hashes: Vec<(PaymentHash, Duration)>,
    payment_rows: usize,
    invoice_rows: usize,
    list_pages: usize,
    // Dropped last, after node and store close their handles.
    _dir: TempDataDir,
}

fn seed(scale: usize, runtime: &tokio::runtime::Handle) -> Seeded {
    assert!(scale > 0, "scale must be at least 1");
    let dir = TempDataDir::new(&format!("bench-store-{scale}"));
    fs::create_dir_all(&dir.0).unwrap();
    let entropy = Mnemonic::create(&dir.0).unwrap().entropy();

    let secp = Secp256k1::new();
    let key = SecretKey::from_slice(&[0x42; 32]).unwrap();
    let now = SystemTime::now();
    let historical_ts = now - Duration::from_hours(24);
    let due_ts = now - Duration::from_hours(6);
    let open_ts = now;
    let base_secs = historical_ts.duration_since(UNIX_EPOCH).unwrap().as_secs();

    let mut payment_entries = Vec::with_capacity(scale);
    let mut historical_invoices = Vec::with_capacity(scale);
    let mut paid_hash = PaymentHash([0; 32]);
    for i in 0..scale {
        let hash = PaymentHash(tagged_bytes(1, i));
        let id = PaymentId(tagged_bytes(2, i));
        let preimage = PaymentPreimage(tagged_bytes(3, i));
        let secret = PaymentSecret(tagged_bytes(4, i));
        if i == 0 {
            paid_hash = hash;
        }
        let payment = PaymentDetails {
            id,
            kind: PaymentKind::Bolt11 {
                hash,
                preimage: Some(preimage),
                secret: Some(secret),
                counterparty_skimmed_fee_msat: None,
            },
            amount_msat: Some(50_000_000),
            fee_paid_msat: None,
            direction: PaymentDirection::Inbound,
            status: PaymentStatus::Succeeded,
            latest_update_timestamp: base_secs + i as u64,
        };
        payment_entries.push((hex32(id.0), payment.encode()));
        let bolt11 = signed_invoice(&secp, &key, hash, secret, historical_ts);
        historical_invoices.push((hash, bolt11.to_string()));
    }

    seed_node_sqlite(&dir.0.file(SQLITE_DB_FILE_NAME), &payment_entries);
    store::restrict_sqlite_files(&dir.0, SQLITE_DB_FILE_NAME).unwrap();
    let sqlite = SqliteStore::new(
        dir.0.as_ref().to_path_buf(),
        Some(SQLITE_DB_FILE_NAME.to_string()),
        Some(KV_TABLE_NAME.to_string()),
    )
    .unwrap();
    let (shared, kv) = SharedStore::pair(sqlite);

    let mut open_hash = PaymentHash([0; 32]);
    let mut due_hashes = Vec::with_capacity(DUE_INVOICES);
    runtime.block_on(async {
        for (hash, bolt11) in historical_invoices {
            kv.write_invoice(hash, &bolt11, None).await.unwrap();
        }
        for i in 0..OPEN_INVOICES {
            let hash = PaymentHash(tagged_bytes(5, i));
            let secret = PaymentSecret(tagged_bytes(6, i));
            if i == 0 {
                open_hash = hash;
            }
            let bolt11 = signed_invoice(&secp, &key, hash, secret, open_ts);
            invoices::record(&kv, &bolt11).await.unwrap();
        }
        for i in 0..DUE_INVOICES {
            let hash = PaymentHash(tagged_bytes(7, i));
            let secret = PaymentSecret(tagged_bytes(8, i));
            let bolt11 = signed_invoice(&secp, &key, hash, secret, due_ts);
            let ends = bolt11.expires_at().and_then(deadline).unwrap();
            due_hashes.push((hash, ends));
            kv.write_invoice(hash, &bolt11.to_string(), None)
                .await
                .unwrap();
        }
    });

    let config = Config {
        storage_dir_path: dir.0.to_string(),
        network: BitcoinNetwork::Regtest,
        listening_addresses: None,
        ..Config::default()
    };
    let mut builder = Builder::from_config(config);
    builder.set_runtime(runtime.clone()).unwrap();
    builder.set_chain_source_esplora("http://127.0.0.1:1".to_string(), None);
    let node = builder.build_with_store(entropy, shared).unwrap();

    let stored_invoices = scale + OPEN_INVOICES + DUE_INVOICES;
    let (list_pages, listed_payments) = page_count(&node);
    assert_eq!(listed_payments, scale);

    Seeded {
        node,
        kv,
        paid_hash,
        open_hash,
        due_hashes,
        payment_rows: listed_payments,
        invoice_rows: stored_invoices,
        list_pages,
        _dir: dir,
    }
}

fn measure_with_setup(
    warmup: usize,
    samples: usize,
    mut setup: impl FnMut(),
    mut op: impl FnMut(),
) -> (Summary, Option<IoCounters>) {
    assert!(samples > 0, "at least one sample is required");
    for _ in 0..warmup {
        setup();
        op();
    }
    let mut durations = Vec::with_capacity(samples);
    let mut io_total = IoCounters::read().map(|_| IoCounters {
        syscr: 0,
        syscw: 0,
        rchar: 0,
    });
    for _ in 0..samples {
        setup();
        let io_before = IoCounters::read();
        let start = Instant::now();
        op();
        durations.push(start.elapsed());
        if let (Some(total), Some(before), Some(after)) =
            (io_total.as_mut(), io_before, IoCounters::read())
        {
            let delta = after.delta(before);
            total.syscr += delta.syscr;
            total.syscw += delta.syscw;
            total.rchar += delta.rchar;
        }
    }
    let denom = samples as u64;
    let io_per_sample = io_total.map(|total| IoCounters {
        syscr: total.syscr / denom,
        syscw: total.syscw / denom,
        rchar: total.rchar / denom,
    });
    (Summary::from_durations(durations), io_per_sample)
}

fn measure(warmup: usize, samples: usize, op: impl FnMut()) -> (Summary, Option<IoCounters>) {
    measure_with_setup(warmup, samples, || {}, op)
}

fn report_row(scale: usize, op: &str, summary: Summary, io: Option<IoCounters>, seeded: &Seeded) {
    let read_calls = io.map_or_else(|| "-".to_string(), |c| c.syscr.to_string());
    let write_calls = io.map_or_else(|| "-".to_string(), |c| c.syscw.to_string());
    let read_kib = io.map_or_else(|| "-".to_string(), |c| (c.rchar / 1024).to_string());
    emit(&format!(
        "P={scale:<5} op={op:<18} samples={:<3} min_us={:<9} p50_us={:<9} p95_us={:<9} max_us={:<9} payments={} rows={} pages={} syscr/op={read_calls} syscw/op={write_calls} rchar_kib/op={read_kib}",
        summary.samples,
        summary.min_ns / 1_000,
        summary.p50_ns / 1_000,
        summary.p95_ns / 1_000,
        summary.max_ns / 1_000,
        seeded.payment_rows,
        seeded.invoice_rows,
        seeded.list_pages,
    ));
}

fn env_scales() -> Vec<usize> {
    std::env::var("TENDER_BENCH_P").map_or_else(
        |_| SCALES.to_vec(),
        |raw| {
            raw.split(',')
                .filter(|part| !part.trim().is_empty())
                .map(|part| part.trim().parse::<usize>().unwrap())
                .collect()
        },
    )
}

fn env_samples(default: usize) -> usize {
    std::env::var("TENDER_BENCH_SAMPLES")
        .ok()
        .map_or(default, |raw| raw.trim().parse::<usize>().unwrap())
}

fn matches_op(op: &str) -> bool {
    std::env::var("TENDER_BENCH_OP")
        .ok()
        .is_none_or(|wanted| wanted.split(',').any(|entry| entry.trim() == op))
}

fn bench_expiry(
    runtime: &tokio::runtime::Runtime,
    seeded: &Seeded,
    due_slice: &[(PaymentHash, Duration)],
    now: Duration,
    samples: usize,
) -> (Summary, Option<IoCounters>) {
    let hashes: Vec<PaymentHash> = due_slice.iter().map(|(h, _)| *h).collect();
    measure_with_setup(
        1,
        samples,
        || {
            runtime.block_on(async {
                for &(hash, ends) in due_slice {
                    seeded.kv.write_open_invoice(hash, ends).await.unwrap();
                }
            });
        },
        || {
            let node = &seeded.node;
            let outcomes = runtime
                .block_on(invoices::expire_due_with(
                    &seeded.kv,
                    &hashes,
                    || Ok(now),
                    |valid| async move {
                        Ok(valid
                            .into_iter()
                            .map(|bolt11| {
                                let lookup = node
                                    .inbound_payment_by_hash(&bolt11.payment_hash())
                                    .unwrap();
                                (bolt11, lookup)
                            })
                            .collect())
                    },
                ))
                .unwrap();
            assert_eq!(outcomes.len(), hashes.len());
            assert!(outcomes.iter().all(|(_, o)| *o == ExpiryOutcome::Expired));
            black_box(outcomes);
        },
    )
}

#[test]
#[ignore = "performance benchmark; run with `just bench-store`"]
fn store_scaling() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();

    emit("# tender-node store scaling benchmark (SqliteStore + wallet.sqlite)");
    for scale in env_scales() {
        let seed_start = Instant::now();
        let seeded = seed(scale, runtime.handle());
        let seed_ms = seed_start.elapsed().as_millis();
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
        emit(&format!(
            "# seeded P={scale} payment_rows={} invoice_rows={} list_pages={} in {seed_ms}ms",
            seeded.payment_rows, seeded.invoice_rows, seeded.list_pages
        ));

        let (single_samples, burst_samples) = match scale {
            0..=500 => (env_samples(21), env_samples(11)),
            501..=2_000 => (env_samples(15), env_samples(7)),
            _ => (env_samples(9), env_samples(5)),
        };

        if matches_op("open_deadlines") {
            let (summary, io) = measure(1, single_samples, || {
                let open = runtime
                    .block_on(invoices::repair_open_invoices(
                        &seeded.node,
                        &seeded.kv,
                        now,
                    ))
                    .unwrap();
                assert_eq!(open.len(), OPEN_INVOICES);
                black_box(open);
            });
            report_row(scale, "open_deadlines", summary, io, &seeded);
        }

        if matches_op("read") {
            let (summary, io) = measure(1, single_samples, || {
                let invoice = runtime
                    .block_on(invoices::read(&seeded.node, &seeded.kv, seeded.paid_hash))
                    .unwrap();
                assert!(matches!(
                    invoice.as_ref().map(invoices::Invoice::state),
                    Some(InvoiceState::Paid(_))
                ));
                black_box(invoice);
            });
            report_row(scale, "read", summary, io, &seeded);
        }

        if matches_op("change") {
            let mut toggle = false;
            let change_samples = env_samples(21);
            let (summary, io) = measure(2, change_samples, || {
                let update = if toggle {
                    Change::Received
                } else {
                    Change::FailedBack(OVERCHARGED)
                };
                toggle = !toggle;
                runtime
                    .block_on(invoices::change(&seeded.kv, seeded.open_hash, update))
                    .unwrap();
            });
            report_row(scale, "change", summary, io, &seeded);
        }

        if matches_op("expired_1") {
            let (summary, io) = bench_expiry(
                &runtime,
                &seeded,
                &seeded.due_hashes[..1],
                now,
                single_samples,
            );
            report_row(scale, "expired_1", summary, io, &seeded);
        }

        if matches_op("expired_20") {
            let (summary, io) =
                bench_expiry(&runtime, &seeded, &seeded.due_hashes, now, burst_samples);
            report_row(scale, "expired_20", summary, io, &seeded);
        }

        assert_eq!(page_count(&seeded.node).1, scale);
    }
}

#[test]
fn percentiles_use_nearest_rank_without_floats() {
    let twenty = Summary::from_durations((1..=20).map(Duration::from_micros).collect());
    assert_eq!(twenty.samples, 20);
    assert_eq!(twenty.min_ns, 1_000);
    assert_eq!(twenty.p50_ns, 10_000);
    assert_eq!(twenty.p95_ns, 19_000);
    assert_eq!(twenty.max_ns, 20_000);

    let hundred = Summary::from_durations((1..=100).map(Duration::from_micros).collect());
    assert_eq!(hundred.p50_ns, 50_000);
    assert_eq!(hundred.p95_ns, 95_000);
}
