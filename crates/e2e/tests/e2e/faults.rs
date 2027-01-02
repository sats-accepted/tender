//! Spec 01, Failure modes: the node's fail-stop; spec 03, Receives and the splice slot: a buy
//! held open; spec 03, Failure modes: a lock record that no longer decodes; and spec 03, Records
//! and restarts: killing `tenderd` at each write of an on-chain send. All are driven by store
//! calls the `fault-injection` build of `tenderd` fails or holds; `just e2e-faults` runs these
//! against that build.

use std::io::Write as _;
use std::os::unix::net::UnixStream as StdUnixStream;

use tender_ldk_engine::io::sqlite_store::{KV_TABLE_NAME, SQLITE_DB_FILE_NAME, SqliteStore};
use tender_ldk_engine::lightning::util::persist::KVStore;

use super::*;

/// sysexits' `EX_IOERR`, which `tenderd` exits with once its node fail-stops.
const FAIL_STOP_EXIT: i32 = 74;

/// The network and wallet `setup` makes, and the wallet's fault files; refused unless
/// `just e2e-faults` named the `fault-injection` build of `tenderd`.
fn faulty(
    setup: impl FnOnce() -> Result<(Project, Wallet), Box<dyn Error>>,
) -> Result<(Project, Wallet, Faults), Box<dyn Error>> {
    if std::env::var_os(TENDERD_VAR).is_none() {
        return Err(format!("{TENDERD_VAR} is unset; run with just e2e-faults").into());
    }
    let (project, wallet) = setup()?;
    let faults = Faults::new(&wallet)?;
    Ok((project, wallet, faults))
}

/// [`faulty`] on [`with_a_channel`].
fn faulty_wallet() -> Result<(Project, Wallet, Faults), Box<dyn Error>> {
    faulty(with_a_channel)
}

/// [`faulty`] on [`with_a_channel_and_rgs`].
fn faulty_wallet_with_rgs() -> Result<(Project, Wallet, Faults), Box<dyn Error>> {
    faulty(with_a_channel_and_rgs)
}

/// Where a wallet's gates signal, and its node's log.
struct Faults {
    dir: String,
    ldk_log: PathBuf,
}

/// How a fail-stop's cause reads on `tenderd`'s stderr.
enum Cause<'a> {
    /// The store call's future was dropped.
    Cancelled,
    /// The plan failed the call of `op` on `path`.
    Injected { op: &'a str, path: &'a str },
}

impl Faults {
    fn new(wallet: &Wallet) -> Result<Self, Box<dyn Error>> {
        let dir = wallet.dirs.data_dir.join("faults");
        fs::create_dir_all(&dir)?;
        Ok(Self {
            dir: dir
                .to_str()
                .ok_or("the fault dir is not UTF-8")?
                .to_string(),
            ldk_log: wallet.dirs.data_dir.join("regtest").join("ldk_node.log"),
        })
    }

    /// The environment that gives `tenderd` `plan`.
    fn env<'a>(&'a self, plan: &'a str) -> [(&'a str, &'a str); 2] {
        [("TENDER_FAULTS", plan), ("TENDER_FAULTS_DIR", &self.dir)]
    }

    /// Waits until a call reaches `gate`.
    fn parked(&self, gate: &str) -> Result<(), Box<dyn Error>> {
        let parked = Path::new(&self.dir).join(format!("{gate}.parked"));
        until(&format!("a call to park at {gate}"), WAIT, || {
            Ok(parked.exists())
        })?;
        Ok(())
    }

    /// Lets the call held at `gate` reach the store, or fails it.
    fn release(&self, gate: &str, into_the_store: bool) -> std::io::Result<()> {
        let release = if into_the_store { "call" } else { "error" };
        fs::write(
            Path::new(&self.dir).join(format!("{gate}.release")),
            release,
        )
    }

    /// How long the node's log is, so a run's own lines can be read after it.
    fn log_len(&self) -> Result<usize, Box<dyn Error>> {
        Ok(fs::read(&self.ldk_log)?.len())
    }

    /// Waits for `wallet`'s daemon to exit 74, with the fail-stop of `operation` on `hash`'s
    /// record and its `cause` last on stderr. With `log_from`, the node logged past that offset
    /// neither the injected call's failure nor a stop: the handler exits before either.
    fn fail_stopped(
        &self,
        wallet: &mut Wallet,
        operation: &str,
        hash: &str,
        cause: &Cause<'_>,
        log_from: Option<usize>,
    ) -> Result<(), Box<dyn Error>> {
        let status = exited(&mut wallet.daemon, "tenderd", "tenderd to fail-stop")?;
        let stderr = String::from_utf8_lossy(&fs::read(&wallet.log)?).into_owned();
        assert_eq!(status.code(), Some(FAIL_STOP_EXIT), "{stderr}");
        let last = stderr.lines().last().unwrap_or_default();
        let stopped = format!(
            "tenderd: error: the node stopped: its {operation} for payment {hash} has an unknown outcome: "
        );
        let (reads, failed_path) = match cause {
            Cause::Cancelled => (
                "the store call was abandoned before it completed".to_string(),
                None,
            ),
            Cause::Injected { op, path } => (format!("injected fault: {op} {path}"), Some(path)),
        };
        assert!(
            last.starts_with(&stopped) && last.contains(&reads),
            "{stderr}"
        );
        if let Some(from) = log_from {
            let log = fs::read(&self.ldk_log)?;
            let appended = String::from_utf8_lossy(log.get(from..).unwrap_or_default());
            let failed = failed_path.map(|path| format!("for key {path} failed"));
            assert!(
                !appended.contains("Shutting down LDK Node")
                    && failed.is_none_or(|failed| !appended.contains(&failed)),
                "{appended}"
            );
        }
        Ok(())
    }
}

/// Stops `wallet`'s daemon with SIGTERM, as a service manager does, and waits for it.
fn terminated(wallet: &mut Wallet) -> Result<ExitStatus, Box<dyn Error>> {
    kill_process(Pid::from_child(&wallet.daemon.0), Signal::TERM)?;
    exited(&mut wallet.daemon, "tenderd", "tenderd to stop")
}

#[test]
#[ignore = "needs Docker, just images and the fault-injection tenderd; run with just e2e-faults"]
fn a_failed_rollback_write_exits_74_and_a_later_build_releases_the_send()
-> Result<(), Box<dyn Error>> {
    let (project, mut wallet, faults) = faulty_wallet_with_rgs()?;
    let (invoice, hash) = payer_invoice(&project, WHOLE_BALANCE)?;
    let record = format!("tender/payments/{hash}");
    // The reserve writes the record Pending, then the rollback writes it Failed.
    let plan = format!("write {record} 2 fail");
    wallet.restart(&project, &faults.env(&plan))?;
    let from = faults.log_len()?;
    let posted = wallet.api_post("/payments", &serde_json::json!({ "bolt11": invoice }));
    assert!(posted.is_err(), "the daemon answered: {posted:?}");
    let write = Cause::Injected {
        op: "write",
        path: &record,
    };
    faults.fail_stopped(&mut wallet, "rollback write", &hash, &write, Some(from))?;

    // The record is still Pending at attempt 0 with nothing in LDK, which the build fails.
    let plan = format!("write {record} 1 fail");
    let from = faults.log_len()?;
    let stderr = fs::OpenOptions::new().append(true).open(&wallet.log)?;
    wallet.spawn_again(&project, stderr.into(), &faults.env(&plan))?;
    faults.fail_stopped(
        &mut wallet,
        "build reconcile write",
        &hash,
        &write,
        Some(from),
    )?;

    wallet.start_again(&project, &[])?;
    let failed = wallet.api_get::<tender_api::Payment>(&format!("/payments/{hash}"))?;
    assert_eq!(
        (failed.state, failed.failure.map(|failure| failure.reason)),
        (
            tender_api::PaymentState::Failed,
            Some("unknown".to_string())
        )
    );
    // Spec 01: a retry's own refusal is recorded with its reason.
    let (status, _, refused) =
        wallet.api_post("/payments", &serde_json::json!({ "bolt11": invoice }))?;
    assert_eq!(
        (
            status,
            refused.get("type").and_then(serde_json::Value::as_str)
        ),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Some("/problems/send-refused")
        ),
        "{refused}"
    );
    let failed = wallet.api_get::<tender_api::Payment>(&format!("/payments/{hash}"))?;
    assert_eq!(
        (failed.state, failed.failure.map(|failure| failure.reason)),
        (
            tender_api::PaymentState::Failed,
            Some("route_not_found".to_string())
        )
    );
    Ok(())
}

#[test]
#[ignore = "needs Docker, just images and the fault-injection tenderd; run with just e2e-faults"]
fn a_failure_write_that_fails_as_the_node_starts_exits_74() -> Result<(), Box<dyn Error>> {
    let (project, mut wallet, faults) = faulty_wallet_with_rgs()?;
    let (_, held_id) = held_send(&project, &wallet)?;
    let record = format!("tender/payments/{HELD_HASH}");
    // The failure LDK reports is the record's first write in this run.
    let plan = format!("write {record} 1 gate:r2");
    wallet.restart(&project, &faults.env(&plan))?;
    project.node("payer", &["bolt11-fail-for-id", &held_id])?;
    faults.parked("r2")?;
    // Killed with the failure unrecorded, so the next start handles it again.
    wallet.daemon.stop();

    let plan = format!("write {record} 1 fail");
    let from = faults.log_len()?;
    let stderr = fs::OpenOptions::new().append(true).open(&wallet.log)?;
    wallet.spawn_again(&project, stderr.into(), &faults.env(&plan))?;
    let write = Cause::Injected {
        op: "write",
        path: &record,
    };
    faults.fail_stopped(
        &mut wallet,
        "payment failure write",
        HELD_HASH,
        &write,
        Some(from),
    )
}

#[test]
#[ignore = "needs Docker, just images and the fault-injection tenderd; run with just e2e-faults"]
fn a_failure_write_its_stop_abandons_exits_74_as_cancelled() -> Result<(), Box<dyn Error>> {
    let (project, mut wallet, faults) = faulty_wallet_with_rgs()?;
    let (_, held_id) = held_send(&project, &wallet)?;
    let plan = format!("write tender/payments/{HELD_HASH} 1 gate:r2");
    // One worker, so the stop's abort of the event handler runs before `main` is woken.
    let env = faults.env(&plan);
    let limits = [env[0], env[1], ("TOKIO_WORKER_THREADS", "1")];
    wallet.restart(&project, &limits)?;
    project.node("payer", &["bolt11-fail-for-id", &held_id])?;
    faults.parked("r2")?;
    // The stop waits out its 30 s timeout on the held write, then aborts it.
    kill_process(Pid::from_child(&wallet.daemon.0), Signal::TERM)?;
    faults.fail_stopped(
        &mut wallet,
        "payment failure write",
        HELD_HASH,
        &Cause::Cancelled,
        None,
    )
}

#[test]
#[ignore = "needs Docker, just images and the fault-injection tenderd; run with just e2e-faults"]
fn a_rollback_write_failing_while_the_only_worker_is_held_exits_74() -> Result<(), Box<dyn Error>> {
    let (project, mut wallet, faults) = faulty_wallet_with_rgs()?;
    let (invoice, hash) = payer_invoice(&project, WHOLE_BALANCE)?;
    let record = format!("tender/payments/{hash}");
    let plan = format!("write {record} 2 gate:r1");
    let env = faults.env(&plan);
    let limits = [env[0], env[1], ("TOKIO_WORKER_THREADS", "1")];
    wallet.restart(&project, &limits)?;
    let _paying = wallet.spawn(&["pay", &invoice])?;
    faults.parked("r1")?;
    // The send's rollback waits on a blocking thread; this request holds the only worker.
    let mut blocking = StdUnixStream::connect(&wallet.dirs.socket)?;
    blocking
        .write_all(b"POST /faults/block HTTP/1.1\r\nHost: tenderd\r\nContent-Length: 0\r\n\r\n")?;
    faults.parked("block")?;
    let from = faults.log_len()?;
    faults.release("r1", false)?;
    let write = Cause::Injected {
        op: "write",
        path: &record,
    };
    faults.fail_stopped(&mut wallet, "rollback write", &hash, &write, Some(from))
}

#[test]
#[ignore = "needs Docker, just images and the fault-injection tenderd; run with just e2e-faults"]
fn a_fail_stop_with_stderr_closed_still_exits_74() -> Result<(), Box<dyn Error>> {
    let (project, mut wallet, faults) = faulty_wallet_with_rgs()?;
    let (invoice, hash) = payer_invoice(&project, WHOLE_BALANCE)?;
    let plan = format!("write tender/payments/{hash} 2 fail");
    let stopped = terminated(&mut wallet)?;
    assert!(stopped.success(), "tenderd stopped with {stopped}");
    wallet.spawn_again(&project, Stdio::piped(), &faults.env(&plan))?;
    serving(&mut wallet.daemon, &wallet.dirs, &wallet.log)?;
    drop(wallet.daemon.0.stderr.take());
    let posted = wallet.api_post("/payments", &serde_json::json!({ "bolt11": invoice }));
    assert!(posted.is_err(), "the daemon answered: {posted:?}");
    let status = exited(&mut wallet.daemon, "tenderd", "tenderd to fail-stop")?;
    assert_eq!(status.code(), Some(FAIL_STOP_EXIT));
    Ok(())
}

#[test]
#[ignore = "needs Docker, just images and the fault-injection tenderd; run with just e2e-faults"]
fn a_failed_publish_or_cold_tombstone_read_is_record_failed_and_the_daemon_serves_on()
-> Result<(), Box<dyn Error>> {
    let (project, mut wallet, faults) = faulty_wallet_with_rgs()?;
    let (refused, refused_hash) = payer_invoice(&project, WHOLE_BALANCE)?;
    let (fresh, fresh_hash) = payer_invoice(&project, "1000sat")?;
    // The rollback's failed-send activity write, then the reserve's read of an uncached tombstone.
    let plan = format!(
        "write tender/activity/ls_{refused_hash} 1 fail; read outbound_tombstones//{fresh_hash} 1 fail"
    );
    wallet.restart(&project, &faults.env(&plan))?;
    for (invoice, hash) in [(&refused, &refused_hash), (&fresh, &fresh_hash)] {
        let (status, _, problem) =
            wallet.api_post("/payments", &serde_json::json!({ "bolt11": invoice }))?;
        assert_eq!(
            (
                status,
                problem.get("type").and_then(serde_json::Value::as_str)
            ),
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Some("/problems/record-failed")
            ),
            "{hash}: {problem}"
        );
        assert!(status_of(&mut wallet)?.is_none(), "{hash}: tenderd exited");
    }
    let failed = wallet.api_get::<tender_api::Payment>(&format!("/payments/{refused_hash}"))?;
    assert_eq!(failed.state, tender_api::PaymentState::Failed);
    let (status, _, _) = wallet.api(
        Method::GET,
        &format!("/payments/{fresh_hash}"),
        Bytes::new(),
    )?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    Ok(())
}

#[test]
#[ignore = "needs Docker, just images and the fault-injection tenderd; run with just e2e-faults"]
fn a_splice_in_due_during_a_buy_starts_once_the_buy_ends() -> Result<(), Box<dyn Error>> {
    let (project, mut wallet, faults) = faulty_wallet()?;
    // A buy holds the splice slot until its invoice is recorded.
    let plan = "write tender/open_invoices/* 1 gate:buy";
    wallet.restart(&project, &faults.env(plan))?;
    let mut events = wallet.subscribe()?;
    let mut buying = wallet.spawn_receive("60000000")?;
    faults.parked("buy")?;

    project.send_to_address(&wallet.run(&["address"])?, 50_000)?;
    events.wait_for(&wallet, tender_api::EVENT_ONCHAIN_RECEIVED)?;
    project.mine(1)?;
    lsp_at_tip(&project)?;
    let (_, before) = events.wait_past(&wallet, tender_api::EVENT_ONCHAIN_RECEIVED)?;
    assert_eq!(before, Vec::<String>::new());
    // The driver decides just after that event; a whole sync later, it has queued its start.
    let synced = wallet
        .api_get::<tender_api::Balance>("/balance")?
        .onchain_synced_at;
    until("another on-chain sync", WAIT, || {
        Ok(wallet
            .api_get::<tender_api::Balance>("/balance")
            .is_ok_and(|now| now.onchain_synced_at != synced))
    })?;
    let refused = |wallet: &Wallet| -> Result<(StatusCode, String), Box<dyn Error>> {
        let request = serde_json::json!({ "amount_msat": "60000000", "description": "" });
        let (status, _, problem) = wallet.api_post("/invoices", &request)?;
        Ok((status, problem["type"].as_str().unwrap_or_default().into()))
    };
    // Only a queued start makes a second buy wait.
    assert_eq!(
        refused(&wallet)?,
        (
            StatusCode::SERVICE_UNAVAILABLE,
            "/problems/splice-starting".to_string()
        )
    );

    // Failed, so no bought invoice is left open.
    let height = tip_height(&project)?;
    faults.release("buy", false)?;
    let bought = ended(&mut buying)?;
    assert!(!bought.status.success(), "{}", bought.stdout);
    assert!(
        bought.stderr.contains("/problems/invoice-unrecorded"),
        "{}",
        bought.stderr
    );
    let (_, before) = events.wait_past(&wallet, tender_api::EVENT_SPLICE_IN_STARTED)?;
    assert_eq!(before, Vec::<String>::new());
    assert_eq!(tip_height(&project)?, height);
    assert_eq!(
        refused(&wallet)?,
        (
            StatusCode::CONFLICT,
            "/problems/splice-unlocked".to_string()
        )
    );
    Ok(())
}

/// Whether `wallet`'s daemon has exited, and how.
fn status_of(wallet: &mut Wallet) -> Result<Option<ExitStatus>, Box<dyn Error>> {
    Ok(status(&mut wallet.daemon, "tenderd")?)
}

/// Overwrites the stopped wallet's `input_owners` record with bytes that do not decode.
fn damage_the_lock_record(wallet: &Wallet) -> Result<(), Box<dyn Error>> {
    let store = SqliteStore::new(
        wallet.dirs.data_dir.join("regtest"),
        Some(SQLITE_DB_FILE_NAME.to_string()),
        Some(KV_TABLE_NAME.to_string()),
    )?;
    wallet.runtime.block_on(KVStore::write(
        &store,
        "input_owners",
        "",
        "input_owners",
        vec![0xff],
    ))?;
    Ok(())
}

/// What `tenderd` warned on stderr past the first `from` bytes of its log.
fn warnings(wallet: &Wallet, from: usize) -> Result<Vec<String>, Box<dyn Error>> {
    let log = fs::read(&wallet.log)?;
    Ok(String::from_utf8_lossy(log.get(from..).unwrap_or_default())
        .lines()
        .filter_map(|line| line.strip_prefix("tenderd: warning: "))
        .map(str::to_string)
        .collect())
}

#[test]
#[ignore = "needs Docker, just images and the fault-injection tenderd; run with just e2e-faults"]
fn a_broken_lock_record_warns_and_splices_in() -> Result<(), Box<dyn Error>> {
    const HELD: &str = "50000 sat are still yours but are kept out of payments and splices, and \
                        may stay so";
    let (project, mut wallet, faults) = faulty_wallet()?;
    let opened = the_channel(&project)?;
    let opened_txid = funding_txid(&opened)?;
    // After this start the record's first write is the splice-in's reservation, so the kill
    // leaves its coin locked.
    let plan = "write input_owners//input_owners 1 gate:owners";
    wallet.restart(&project, &faults.env(plan))?;
    let address = wallet.run(&["address"])?;
    project.send_to_address(&address, 50_000)?;
    project.mine(1)?;
    faults.parked("owners")?;
    wallet.daemon.stop();
    damage_the_lock_record(&wallet)?;

    let from = fs::read(&wallet.log)?.len();
    wallet.start_again(&project, &[])?;
    let rebuilt = format!(
        "the wallet lost its record of which coins are in use (its 1 bytes do not decode: Packet \
         extended beyond the provided bytes) and has rebuilt it; {HELD}"
    );
    assert_eq!(warnings(&wallet, from)?, [rebuilt]);
    let held: tender_api::Balance = wallet.api_get("/balance")?;
    assert!(held.uncounted, "{held:?}");
    assert_eq!(held.pending, [], "{held:?}");

    let from = fs::read(&wallet.log)?.len();
    wallet.restart(&project, &[])?;
    assert_eq!(warnings(&wallet, from)?, [HELD]);

    let address = wallet.run(&["address"])?;
    project.send_to_address(&address, 40_000)?;
    project.mine(1)?;
    lsp_at_tip(&project)?;
    let splice_txid = wait_for_mempool_tx(&project, opened_txid)?;
    project.mine(1)?;
    lsp_at_tip(&project)?;
    let spliced = wait_for_spliced_channel(&project, opened_txid)?;
    assert_eq!(funding_txid(&spliced)?, splice_txid);
    // The fresh coin alone, less its fee.
    let added = value(&spliced)? - value(&opened)?;
    assert!(added > 39_000 && added < 40_000, "added {added} sat");
    let spendable = 49_500_000 + added * 1_000;
    let mut after = None;
    until("the wallet to spend what it spliced in", WAIT, || {
        let balance = wallet.api_get::<tender_api::Balance>("/balance");
        let done = balance
            .as_ref()
            .map_or(true, |balance| balance.spendable_msat.0.0 == spendable);
        after = Some(balance);
        Ok(done)
    })?;
    let after = after.ok_or("no balance was read")??;
    assert_eq!(after.spendable_msat.0.0, spendable);
    assert_eq!(after.pending, [], "{after:?}");
    assert!(after.uncounted, "{after:?}");
    Ok(())
}

struct KillPoint<'a> {
    address: &'a str,
    amount_msat: &'a str,
    gate: &'a str,
    id: &'a str,
    nth: usize,
}

fn kill_at_onchain_write(
    project: &Project,
    wallet: &mut Wallet,
    faults: &Faults,
    point: &KillPoint<'_>,
) -> Result<(), Box<dyn Error>> {
    let plan = format!(
        "write tender/onchain_payments/{} {} gate:{}",
        point.id, point.nth, point.gate
    );
    wallet.restart(project, &faults.env(&plan))?;
    let mut paying = wallet.spawn(&["pay", point.address, point.amount_msat, "--id", point.id])?;
    faults.parked(point.gate)?;
    wallet.daemon.stop();
    // Once POST returns Negotiating, `tender pay` waits out a daemon restart instead of exiting.
    paying.stop();
    wallet.start_again(project, &[])
}

fn confirm_onchain_send(
    project: &Project,
    wallet: &Wallet,
    events: &mut EventStream,
    prev_funding_txid: &str,
    path: &str,
    address: &str,
    expected_btc: &str,
) -> Result<(), Box<dyn Error>> {
    project.mine(1)?;
    lsp_at_tip(project)?;
    wait_for_onchain_event(
        events,
        wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMED,
        path,
    )?;
    let confirmed: tender_api::OnchainPayment = wallet.api_get(path)?;
    assert_eq!(
        confirmed.state,
        tender_api::OnchainPaymentState::Confirmed,
        "{confirmed:?}"
    );
    let txid = confirmed
        .txid
        .as_deref()
        .ok_or_else(|| format!("confirmed send has no txid: {confirmed:?}"))?;
    wait_for_splice_locked(project, wallet, prev_funding_txid, txid)?;
    assert_eq!(received_confirmed_btc(project, address)?, expected_btc);
    Ok(())
}

/// Write 1 (begin): before the `Negotiating` record commits and before LDK is called.
fn verify_kill_at_write_one(
    project: &Project,
    wallet: &mut Wallet,
    faults: &Faults,
) -> Result<(), Box<dyn Error>> {
    let prev = funding_txid(&the_channel(project)?)?.to_string();
    let id = "a1".repeat(32);
    let path = format!("/onchain-payments/{id}");
    let addr = new_harness_address(project)?;
    kill_at_onchain_write(
        project,
        wallet,
        faults,
        &KillPoint {
            address: &addr,
            amount_msat: "15000000",
            gate: "w1",
            id: &id,
            nth: 1,
        },
    )?;
    let (status, _, _) = wallet.api(Method::GET, &path, Bytes::new())?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let mut events = wallet.subscribe()?;
    let out = wallet.run(&["pay", &addr, "15000000", "--id", &id])?;
    let _ = parse_onchain_pay_output(&out)?;
    wait_for_onchain_event(
        &mut events,
        wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMING,
        &path,
    )?;
    confirm_onchain_send(
        project,
        wallet,
        &mut events,
        &prev,
        &path,
        &addr,
        "0.00015000",
    )
}

/// The kind of the first event of any of `kinds` for the send at `path`.
fn wait_for_onchain_any(
    events: &mut EventStream,
    wallet: &Wallet,
    kinds: &[&str],
    path: &str,
) -> Result<String, Box<dyn Error>> {
    loop {
        let (kind, seen, _) = events.wait_past_any(wallet, kinds)?;
        if seen.path == path {
            return Ok(kind);
        }
    }
}

/// Posts the send `id`, last read `negotiating`, again and waits until it is confirming. It may
/// have failed since that read, or fail later, and a POST of a failed send retries it.
fn post_while_negotiating(
    wallet: &Wallet,
    events: &mut EventStream,
    id: &str,
    address: &str,
) -> Result<(), Box<dyn Error>> {
    let path = format!("/onchain-payments/{id}");
    let (status, location, body) = wallet.api_post(
        "/onchain-payments",
        &serde_json::json!({ "id": id, "address": address, "amount_msat": "10000000" }),
    )?;
    match status {
        StatusCode::CONFLICT => {
            assert_eq!(
                (
                    location.as_deref(),
                    body.get("type").and_then(serde_json::Value::as_str)
                ),
                (
                    Some(path.as_str()),
                    Some(tender_api::PROBLEM_ONCHAIN_PAYMENT_EXISTS)
                ),
                "{body}"
            );
            let kinds = [
                tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMING,
                tender_api::EVENT_ONCHAIN_PAYMENT_FAILED,
            ];
            if wait_for_onchain_any(events, wallet, &kinds, &path)?
                == tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMING
            {
                return Ok(());
            }
            wallet.run(&["pay", address, "10000000", "--id", id])?;
        }
        StatusCode::OK => {
            assert_eq!(
                (
                    location.as_deref(),
                    body.get("id").and_then(serde_json::Value::as_str)
                ),
                (Some(path.as_str()), Some(id)),
                "{body}"
            );
        }
        _ => {
            return Err(format!("POST of {id} answered {status} {location:?}: {body}").into());
        }
    }
    wait_for_onchain_event(
        events,
        wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMING,
        &path,
    )
}

/// Write 2 (built): after LDK accepted the splice, before its built contribution commits.
fn verify_kill_at_write_two(
    project: &Project,
    wallet: &mut Wallet,
    faults: &Faults,
) -> Result<(), Box<dyn Error>> {
    let prev = funding_txid(&the_channel(project)?)?.to_string();
    let id = "a2".repeat(32);
    let path = format!("/onchain-payments/{id}");
    let addr = new_harness_address(project)?;
    kill_at_onchain_write(
        project,
        wallet,
        faults,
        &KillPoint {
            address: &addr,
            amount_msat: "10000000",
            gate: "w2",
            id: &id,
            nth: 2,
        },
    )?;
    let mut events = wallet.subscribe()?;
    let after: tender_api::OnchainPayment = wallet.api_get(&path)?;
    match after.state {
        tender_api::OnchainPaymentState::Confirming => {
            assert_onchain_conflict(
                wallet,
                &id,
                &addr,
                "10000000",
                tender_api::PROBLEM_ONCHAIN_PAYMENT_EXISTS,
                &path,
            )?;
        }
        tender_api::OnchainPaymentState::Failed => {
            wallet.run(&["pay", &addr, "10000000", "--id", &id])?;
            wait_for_onchain_event(
                &mut events,
                wallet,
                tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMING,
                &path,
            )?;
        }
        tender_api::OnchainPaymentState::Negotiating => {
            post_while_negotiating(wallet, &mut events, &id, &addr)?;
        }
        other => {
            return Err(format!("unexpected state after kill at write 2: {other:?}").into());
        }
    }
    confirm_onchain_send(
        project,
        wallet,
        &mut events,
        &prev,
        &path,
        &addr,
        "0.00010000",
    )
}

/// Write 3 (signed): on `SpliceNegotiated`, before `Signed` commits or is acknowledged.
fn verify_kill_at_write_three(
    project: &Project,
    wallet: &mut Wallet,
    faults: &Faults,
) -> Result<(), Box<dyn Error>> {
    let prev = funding_txid(&the_channel(project)?)?.to_string();
    let id = "a3".repeat(32);
    let path = format!("/onchain-payments/{id}");
    let addr = new_harness_address(project)?;
    kill_at_onchain_write(
        project,
        wallet,
        faults,
        &KillPoint {
            address: &addr,
            amount_msat: "10000000",
            gate: "w3",
            id: &id,
            nth: 3,
        },
    )?;
    let mut events = wallet.subscribe()?;
    let after: tender_api::OnchainPayment = wallet.api_get(&path)?;
    if after.state == tender_api::OnchainPaymentState::Negotiating {
        wait_for_onchain_event(
            &mut events,
            wallet,
            tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMING,
            &path,
        )?;
    } else {
        assert_eq!(
            after.state,
            tender_api::OnchainPaymentState::Confirming,
            "{after:?}"
        );
    }
    assert_onchain_conflict(
        wallet,
        &id,
        &addr,
        "10000000",
        tender_api::PROBLEM_ONCHAIN_PAYMENT_EXISTS,
        &path,
    )?;
    confirm_onchain_send(
        project,
        wallet,
        &mut events,
        &prev,
        &path,
        &addr,
        "0.00010000",
    )
}

#[test]
#[ignore = "needs Docker, just images and the fault-injection tenderd; run with just e2e-faults"]
fn a_kill_at_each_write_of_an_onchain_send_recovers_and_pays_once() -> Result<(), Box<dyn Error>> {
    let (project, mut wallet, faults) = faulty_wallet()?;
    verify_kill_at_write_one(&project, &mut wallet, &faults)?;
    verify_kill_at_write_two(&project, &mut wallet, &faults)?;
    verify_kill_at_write_three(&project, &mut wallet, &faults)
}

fn faulty_direct_wallet() -> Result<(Project, Wallet, Faults), Box<dyn Error>> {
    let msat = |v| tender_api::MsatString(tender_core::amount::Msat(v));
    let (project, wallet, faults) = faulty(no_payer)?;
    let mut events = wallet.subscribe()?;
    project.send_to_address(&wallet.run(&["address"])?, 200_000)?;
    events.wait_past(&wallet, tender_api::EVENT_ONCHAIN_RECEIVED)?;
    project.mine(1)?;
    lsp_at_tip(&project)?;
    events.wait_past(&wallet, tender_api::EVENT_ONCHAIN_RECEIVED)?;
    balance_once(&wallet, 200_000_000, "funded direct wallet", |b| {
        b.spendable_msat.0.0 == 0
            && b.pending
                == [tender_api::PendingPart::NoChannel {
                    amount_msat: msat(200_000_000),
                }]
            && !b.uncounted
    })?;
    Ok((project, wallet, faults))
}

struct DirectKill<'a> {
    address: &'a str,
    amount_msat: &'a str,
    gate: &'a str,
    id: &'a str,
    plan: &'a str,
}

fn kill_at_direct_plan(
    project: &Project,
    wallet: &mut Wallet,
    faults: &Faults,
    point: &DirectKill<'_>,
) -> Result<(), Box<dyn Error>> {
    wallet.restart(project, &faults.env(point.plan))?;
    let mut paying = wallet.spawn(&["pay", point.address, point.amount_msat, "--id", point.id])?;
    faults.parked(point.gate)?;
    wallet.daemon.stop();
    paying.stop();
    wallet.start_again(project, &[])
}

const DIRECT_SEND_MSAT: u64 = 20_000_000;
const DIRECT_SEND_STR: &str = "20000000";

fn spent_msat(payment: &tender_api::OnchainPayment) -> Result<u64, Box<dyn Error>> {
    Ok(DIRECT_SEND_MSAT + known_fee_msat(payment)?)
}

/// Write 1: before `Negotiating` commits and before LDK Node prepares the transaction.
fn verify_direct_kill_at_write_one(
    project: &Project,
    wallet: &mut Wallet,
    faults: &Faults,
) -> Result<u64, Box<dyn Error>> {
    let id = "d1".repeat(32);
    let path = format!("/onchain-payments/{id}");
    let addr = new_harness_address(project)?;
    let plan = format!("write tender/onchain_payments/{id} 1 gate:dw1");
    kill_at_direct_plan(
        project,
        wallet,
        faults,
        &DirectKill {
            address: &addr,
            amount_msat: DIRECT_SEND_STR,
            gate: "dw1",
            id: &id,
            plan: &plan,
        },
    )?;
    let (status, _, _) = wallet.api(Method::GET, &path, Bytes::new())?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let mut events = wallet.subscribe()?;
    let out = wallet.run(&["pay", &addr, DIRECT_SEND_STR, "--id", &id])?;
    let (_, txid) = parse_onchain_pay_output(&out)?;
    wait_for_onchain_event(
        &mut events,
        wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMING,
        &path,
    )?;
    let confirmed = confirm_direct_payment(
        project,
        wallet,
        &mut events,
        &path,
        &txid,
        &addr,
        DIRECT_SEND_MSAT,
    )?;
    spent_msat(&confirmed)
}

/// Write 2: after `Negotiating` commits, before `prepared_onchain_txs` commits.
fn verify_direct_kill_at_prepared_write(
    project: &Project,
    wallet: &mut Wallet,
    faults: &Faults,
) -> Result<u64, Box<dyn Error>> {
    let id = "d2".repeat(32);
    let path = format!("/onchain-payments/{id}");
    let addr = new_harness_address(project)?;
    let plan = "write prepared_onchain_txs//* 1 gate:dw2";
    kill_at_direct_plan(
        project,
        wallet,
        faults,
        &DirectKill {
            address: &addr,
            amount_msat: DIRECT_SEND_STR,
            gate: "dw2",
            id: &id,
            plan,
        },
    )?;
    let after: tender_api::OnchainPayment = wallet.api_get(&path)?;
    assert_eq!(
        after.state,
        tender_api::OnchainPaymentState::Failed,
        "{after:?}"
    );
    assert_eq!(
        after.failure.as_ref().map(|f| f.reason.as_str()),
        Some("interrupted"),
        "{after:?}"
    );
    let mut events = wallet.subscribe()?;
    let (status, location, body) = wallet.api_post(
        "/onchain-payments",
        &serde_json::json!({
            "id": id,
            "address": addr,
            "amount_msat": DIRECT_SEND_STR,
        }),
    )?;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(location.as_deref(), Some(path.as_str()));
    let retried: tender_api::OnchainPayment = serde_json::from_value(body)?;
    let txid = retried
        .txid
        .as_deref()
        .ok_or_else(|| format!("retried direct send has no txid: {retried:?}"))?;
    wait_for_onchain_event(
        &mut events,
        wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMING,
        &path,
    )?;
    let confirmed = confirm_direct_payment(
        project,
        wallet,
        &mut events,
        &path,
        txid,
        &addr,
        DIRECT_SEND_MSAT,
    )?;
    spent_msat(&confirmed)
}

/// Kills after `prepared_onchain_txs` committed: before BDK persist, before payment-store persist,
/// or before Tender's `Signed` record commits. Restart repair reconciles `Signed` and broadcasts.
fn verify_direct_kill_after_prepared(
    project: &Project,
    wallet: &mut Wallet,
    faults: &Faults,
    id_byte: &str,
    plan_template: &str,
    gate: &str,
) -> Result<u64, Box<dyn Error>> {
    let id = id_byte.repeat(32);
    let path = format!("/onchain-payments/{id}");
    let addr = new_harness_address(project)?;
    let plan = plan_template.replace("{id}", &id);
    kill_at_direct_plan(
        project,
        wallet,
        faults,
        &DirectKill {
            address: &addr,
            amount_msat: DIRECT_SEND_STR,
            gate,
            id: &id,
            plan: &plan,
        },
    )?;
    let mut events = wallet.subscribe()?;
    let after: tender_api::OnchainPayment = wallet.api_get(&path)?;
    assert_eq!(
        after.state,
        tender_api::OnchainPaymentState::Confirming,
        "{after:?}"
    );
    let txid = after
        .txid
        .as_deref()
        .ok_or_else(|| format!("reconciled direct send has no txid: {after:?}"))?;
    assert_onchain_conflict(
        wallet,
        &id,
        &addr,
        DIRECT_SEND_STR,
        tender_api::PROBLEM_ONCHAIN_PAYMENT_EXISTS,
        &path,
    )?;
    let confirmed = confirm_direct_payment(
        project,
        wallet,
        &mut events,
        &path,
        txid,
        &addr,
        DIRECT_SEND_MSAT,
    )?;
    spent_msat(&confirmed)
}

/// `fail-after` on `prepared_onchain_txs`: the record lands, LDK Node fail-stops (exit 74), and
/// restart repair reconciles `Signed` and broadcasts it once.
fn verify_direct_fail_after_prepared(
    project: &Project,
    wallet: &mut Wallet,
    faults: &Faults,
) -> Result<u64, Box<dyn Error>> {
    let id = "d6".repeat(32);
    let path = format!("/onchain-payments/{id}");
    let addr = new_harness_address(project)?;
    wallet.restart(
        project,
        &faults.env("write prepared_onchain_txs//* 1 fail-after"),
    )?;
    let mut paying = wallet.spawn(&["pay", &addr, DIRECT_SEND_STR, "--id", &id])?;
    let key_path = format!("prepared_onchain_txs//{id}_00000000");
    faults.fail_stopped(
        wallet,
        "prepared on-chain transaction write",
        &id,
        &Cause::Injected {
            op: "write",
            path: &key_path,
        },
        None,
    )?;
    paying.stop();
    wallet.start_again(project, &[])?;

    let mut events = wallet.subscribe()?;
    let after: tender_api::OnchainPayment = wallet.api_get(&path)?;
    assert_eq!(
        after.state,
        tender_api::OnchainPaymentState::Confirming,
        "{after:?}"
    );
    let txid = after
        .txid
        .as_deref()
        .ok_or_else(|| format!("reconciled direct send has no txid: {after:?}"))?;
    assert_onchain_conflict(
        wallet,
        &id,
        &addr,
        DIRECT_SEND_STR,
        tender_api::PROBLEM_ONCHAIN_PAYMENT_EXISTS,
        &path,
    )?;
    let confirmed = confirm_direct_payment(
        project,
        wallet,
        &mut events,
        &path,
        txid,
        &addr,
        DIRECT_SEND_MSAT,
    )?;
    spent_msat(&confirmed)
}

/// `fail-after` on Tender's `Signed` write: `Signed` lands on disk, POST returns 500 without
/// broadcasting, and the next start rebroadcasts the signed transaction once.
fn verify_direct_signed_landed_never_broadcast(
    project: &Project,
    wallet: &mut Wallet,
    faults: &Faults,
) -> Result<u64, Box<dyn Error>> {
    let id = "d7".repeat(32);
    let path = format!("/onchain-payments/{id}");
    let addr = new_harness_address(project)?;
    let plan = format!("write tender/onchain_payments/{id} 2 fail-after");
    wallet.restart(project, &faults.env(&plan))?;
    let (status, location, problem) = wallet.api_post(
        "/onchain-payments",
        &serde_json::json!({
            "id": id,
            "address": addr,
            "amount_msat": DIRECT_SEND_STR,
        }),
    )?;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{problem}");
    assert_eq!(location, None);
    assert_eq!(
        problem.get("type").and_then(serde_json::Value::as_str),
        Some("/problems/record-failed"),
        "{problem}"
    );
    let before: tender_api::OnchainPayment = wallet.api_get(&path)?;
    assert_eq!(
        before.state,
        tender_api::OnchainPaymentState::Confirming,
        "{before:?}"
    );
    let txid = before
        .txid
        .clone()
        .ok_or_else(|| format!("signed direct send has no txid: {before:?}"))?;
    let mempool: Vec<String> = serde_json::from_str(&rpc(project, "getrawmempool", Vec::new())?)?;
    assert!(
        !mempool.contains(&txid),
        "SignedUnrecorded broadcast before restart: {mempool:?}"
    );

    wallet.restart(project, &[])?;
    let mut events = wallet.subscribe()?;
    let after: tender_api::OnchainPayment = wallet.api_get(&path)?;
    assert_eq!(
        after.state,
        tender_api::OnchainPaymentState::Confirming,
        "{after:?}"
    );
    assert_eq!(after.txid.as_deref(), Some(txid.as_str()));
    until("startup repair to rebroadcast the signed tx", WAIT, || {
        Ok(rpc(project, "getrawmempool", Vec::new())?.contains(&txid))
    })?;
    assert_onchain_conflict(
        wallet,
        &id,
        &addr,
        DIRECT_SEND_STR,
        tender_api::PROBLEM_ONCHAIN_PAYMENT_EXISTS,
        &path,
    )?;
    let confirmed = confirm_direct_payment(
        project,
        wallet,
        &mut events,
        &path,
        &txid,
        &addr,
        DIRECT_SEND_MSAT,
    )?;
    spent_msat(&confirmed)
}

#[test]
#[ignore = "needs Docker, just images and the fault-injection tenderd; run with just e2e-faults"]
fn a_kill_at_each_write_of_a_direct_send_recovers_and_pays_once() -> Result<(), Box<dyn Error>> {
    let msat = |v| tender_api::MsatString(tender_core::amount::Msat(v));
    let (project, mut wallet, faults) = faulty_direct_wallet()?;
    let mut spent = 0_u64;
    spent += verify_direct_kill_at_write_one(&project, &mut wallet, &faults)?;
    spent += verify_direct_kill_at_prepared_write(&project, &mut wallet, &faults)?;
    spent += verify_direct_kill_after_prepared(
        &project,
        &mut wallet,
        &faults,
        "d3",
        "write bdk_wallet//tx_graph 1 gate:dw3",
        "dw3",
    )?;
    spent += verify_direct_kill_after_prepared(
        &project,
        &mut wallet,
        &faults,
        "d4",
        "write onchain_tx_records//* 1 gate:dw3b",
        "dw3b",
    )?;
    spent += verify_direct_kill_after_prepared(
        &project,
        &mut wallet,
        &faults,
        "d5",
        "write tender/onchain_payments/{id} 2 gate:dw4",
        "dw4",
    )?;
    spent += verify_direct_fail_after_prepared(&project, &mut wallet, &faults)?;
    spent += verify_direct_signed_landed_never_broadcast(&project, &mut wallet, &faults)?;

    let remaining = 200_000_000 - spent;
    balance_once(&wallet, remaining, "exact remaining direct balance", |b| {
        b.spendable_msat.0.0 == 0
            && b.pending
                == [tender_api::PendingPart::NoChannel {
                    amount_msat: msat(remaining),
                }]
            && !b.uncounted
    })?;
    Ok(())
}

fn start_low_direct_send(
    project: &Project,
    wallet: &Wallet,
    id: &str,
    addr: &str,
) -> Result<(String, String), Box<dyn Error>> {
    let mut events = wallet.subscribe()?;
    let path = format!("/onchain-payments/{id}");
    let out = wallet.run(&[
        "pay",
        addr,
        DIRECT_SEND_STR,
        "--id",
        id,
        "--fee-rate",
        "1",
        "--below-estimate",
    ])?;
    let (_, v0_txid) = parse_onchain_pay_output(&out)?;
    wait_for_onchain_event(
        &mut events,
        wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMING,
        &path,
    )?;
    wait_for_tx_in_mempool(project, &v0_txid)?;
    Ok((path, v0_txid))
}

fn verify_direct_bump_kill_after_pending(
    project: &Project,
    wallet: &mut Wallet,
    faults: &Faults,
) -> Result<u64, Box<dyn Error>> {
    let id = "b1".repeat(32);
    let addr = new_harness_address(project)?;
    let (path, v0_txid) = start_low_direct_send(project, wallet, &id, &addr)?;

    wallet.restart(
        project,
        &faults.env("write prepared_onchain_txs//* 1 gate:bw1"),
    )?;
    let mut bumping = wallet.spawn(&["bump", &id, "5"])?;
    faults.parked("bw1")?;
    wallet.daemon.stop();
    bumping.stop();
    wallet.start_again(project, &[])?;

    let after: tender_api::OnchainPayment = wallet.api_get(&path)?;
    assert_eq!(after.state, tender_api::OnchainPaymentState::Confirming);
    assert_eq!(after.txid.as_deref(), Some(v0_txid.as_str()));
    assert_eq!(after.fee_rate_sat_per_kvb, 1_000);
    wait_for_tx_in_mempool(project, &v0_txid)?;

    let mut events = wallet.subscribe()?;
    let bump_out = wallet.run(&["bump", &id, "5"])?;
    let v2_txid = parse_onchain_sent_txid(&bump_out)?;
    assert_ne!(v2_txid, v0_txid);
    wait_for_tx_in_mempool(project, &v2_txid)?;
    let confirmed = confirm_direct_payment(
        project,
        wallet,
        &mut events,
        &path,
        &v2_txid,
        &addr,
        DIRECT_SEND_MSAT,
    )?;
    assert_eq!(confirmed.fee_rate_sat_per_kvb, 5_000);
    spent_msat(&confirmed)
}

fn verify_reconciled_direct_bump(
    project: &Project,
    wallet: &Wallet,
    path: &str,
    addr: &str,
    v0_txid: &str,
) -> Result<u64, Box<dyn Error>> {
    let mut events = wallet.subscribe()?;
    let after: tender_api::OnchainPayment = wallet.api_get(path)?;
    assert_eq!(after.state, tender_api::OnchainPaymentState::Confirming);
    assert_eq!(after.fee_rate_sat_per_kvb, 5_000);
    let v1_txid = after
        .txid
        .as_deref()
        .ok_or_else(|| format!("reconciled direct bump has no txid: {after:?}"))?;
    assert_ne!(v1_txid, v0_txid);
    wait_for_tx_in_mempool(project, v1_txid)?;
    let confirmed = confirm_direct_payment(
        project,
        wallet,
        &mut events,
        path,
        v1_txid,
        addr,
        DIRECT_SEND_MSAT,
    )?;
    assert_eq!(confirmed.fee_rate_sat_per_kvb, 5_000);
    spent_msat(&confirmed)
}

fn verify_direct_bump_kill_after_prepared(
    project: &Project,
    wallet: &mut Wallet,
    faults: &Faults,
) -> Result<u64, Box<dyn Error>> {
    let id = "b2".repeat(32);
    let addr = new_harness_address(project)?;
    let (path, v0_txid) = start_low_direct_send(project, wallet, &id, &addr)?;

    let plan = format!("write tender/onchain_payments/{id} 2 gate:bw2");
    wallet.restart(project, &faults.env(&plan))?;
    let mut bumping = wallet.spawn(&["bump", &id, "5"])?;
    faults.parked("bw2")?;
    wallet.daemon.stop();
    bumping.stop();
    wallet.start_again(project, &[])?;

    verify_reconciled_direct_bump(project, wallet, &path, &addr, &v0_txid)
}

fn verify_direct_bump_fail_after_prepared(
    project: &Project,
    wallet: &mut Wallet,
    faults: &Faults,
) -> Result<u64, Box<dyn Error>> {
    let id = "b3".repeat(32);
    let addr = new_harness_address(project)?;
    let (path, v0_txid) = start_low_direct_send(project, wallet, &id, &addr)?;

    wallet.restart(
        project,
        &faults.env("write prepared_onchain_txs//* 1 fail-after"),
    )?;
    let mut bumping = wallet.spawn(&["bump", &id, "5"])?;
    let key_path = format!("prepared_onchain_txs//{id}_00000001");
    faults.fail_stopped(
        wallet,
        "prepared on-chain transaction write",
        &id,
        &Cause::Injected {
            op: "write",
            path: &key_path,
        },
        None,
    )?;
    bumping.stop();
    wallet.start_again(project, &[])?;

    verify_reconciled_direct_bump(project, wallet, &path, &addr, &v0_txid)
}

fn verify_direct_bump_signed_landed_never_broadcast(
    project: &Project,
    wallet: &mut Wallet,
    faults: &Faults,
) -> Result<u64, Box<dyn Error>> {
    let id = "b4".repeat(32);
    let addr = new_harness_address(project)?;
    let (path, v0_txid) = start_low_direct_send(project, wallet, &id, &addr)?;

    let plan = format!("write tender/onchain_payments/{id} 2 fail-after");
    wallet.restart(project, &faults.env(&plan))?;
    let (status, location, problem) = wallet.api_post(
        &format!("{path}/bump"),
        &serde_json::json!({ "fee_rate_sat_per_kvb": 5_000 }),
    )?;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{problem}");
    assert_eq!(location, None);
    assert_eq!(
        problem.get("type").and_then(serde_json::Value::as_str),
        Some("/problems/record-failed"),
        "{problem}"
    );
    let before: tender_api::OnchainPayment = wallet.api_get(&path)?;
    assert_eq!(before.state, tender_api::OnchainPaymentState::Confirming);
    assert_eq!(before.fee_rate_sat_per_kvb, 5_000);
    let v1_txid = before
        .txid
        .clone()
        .ok_or_else(|| format!("signed direct bump has no txid: {before:?}"))?;
    assert_ne!(v1_txid, v0_txid);
    let mempool: Vec<String> = serde_json::from_str(&rpc(project, "getrawmempool", Vec::new())?)?;
    assert!(
        mempool.contains(&v0_txid),
        "expected v0 to remain in mempool before restart: {mempool:?}"
    );
    assert!(
        !mempool.contains(&v1_txid),
        "SignedUnrecorded bump broadcast before restart: {mempool:?}"
    );

    wallet.restart(project, &[])?;
    let mut events = wallet.subscribe()?;
    let after: tender_api::OnchainPayment = wallet.api_get(&path)?;
    assert_eq!(after.state, tender_api::OnchainPaymentState::Confirming);
    assert_eq!(after.txid.as_deref(), Some(v1_txid.as_str()));
    wait_for_tx_in_mempool(project, &v1_txid)?;
    let confirmed = confirm_direct_payment(
        project,
        wallet,
        &mut events,
        &path,
        &v1_txid,
        &addr,
        DIRECT_SEND_MSAT,
    )?;
    assert_eq!(confirmed.fee_rate_sat_per_kvb, 5_000);
    spent_msat(&confirmed)
}

#[test]
#[ignore = "needs Docker, just images and the fault-injection tenderd; run with just e2e-faults"]
fn a_kill_at_each_write_of_a_direct_bump_recovers_and_pays_once() -> Result<(), Box<dyn Error>> {
    let msat = |v| tender_api::MsatString(tender_core::amount::Msat(v));
    let (project, mut wallet, faults) = faulty_direct_wallet()?;
    let mut spent = 0_u64;
    spent += verify_direct_bump_kill_after_pending(&project, &mut wallet, &faults)?;
    spent += verify_direct_bump_kill_after_prepared(&project, &mut wallet, &faults)?;
    spent += verify_direct_bump_fail_after_prepared(&project, &mut wallet, &faults)?;
    spent += verify_direct_bump_signed_landed_never_broadcast(&project, &mut wallet, &faults)?;

    let remaining = 200_000_000 - spent;
    balance_once(&wallet, remaining, "exact remaining direct balance", |b| {
        b.spendable_msat.0.0 == 0
            && b.pending
                == [tender_api::PendingPart::NoChannel {
                    amount_msat: msat(remaining),
                }]
            && !b.uncounted
    })?;
    Ok(())
}
