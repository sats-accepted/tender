//! Spec 00 end to end on regtest, driving the wallet's CLI against its daemon on networks of
//! its own. The first receive opens a JIT channel from the LSP; then a second one that fits
//! goes over that channel and the wallet pays over it, or one past its room after the daemon
//! restarts is spliced into it, or one over its limit is refused. One bought before the
//! channel opened and over its limit is failed back by the LSP, which opens no second channel.
//! An LSP withholding more than it quoted is not driven.

use std::error::Error;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;
use std::{fs, thread};

use rustix::process::{Pid, Signal, kill_process};
use wallet_regtest::{Project, until};

const WAIT: Duration = Duration::from_secs(60);

/// The wallet's daemon on one project and the CLI against it.
struct Wallet {
    // Fields drop in order, so the daemon is killed before its dirs go.
    daemon: Running,
    dirs: Dirs,
    log: PathBuf,
    lsp_id: String,
}

/// The daemon's data dir and its socket's dir, removed on drop.
struct Dirs {
    data_dir: PathBuf,
    socket: PathBuf,
}

impl Drop for Dirs {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.data_dir);
        if let Some(dir) = self.socket.parent() {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

impl Wallet {
    /// Creates a wallet with `walletd init`, then starts `walletd` on `project`.
    fn new(project: &Project, lsp_id: &str) -> Result<Self, Box<dyn Error>> {
        let dirs = Dirs {
            data_dir: [env!("CARGO_TARGET_TMPDIR"), project.name()]
                .iter()
                .collect(),
            // A checkout's target dir can be too deep for a socket's 107 bytes; the temp dir is
            // not.
            socket: std::env::temp_dir()
                .join(project.name())
                .join("walletd.sock"),
        };
        // Beside the data dir, which the test removes, so the log outlives the run.
        let log = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("{}.walletd.log", project.name()));
        // Its stdout is not a terminal, so it prints no word.
        let init = Command::new(walletd())
            .arg("init")
            .env("WALLET_DATA_DIR", &dirs.data_dir)
            .stdout(Stdio::null())
            .stderr(fs::File::create(&log)?)
            .status()?;
        if !init.success() {
            let stderr = String::from_utf8_lossy(&fs::read(&log)?).into_owned();
            return Err(format!("walletd init exited {init}: {stderr}").into());
        }
        let daemon = start(project, lsp_id, &dirs, &log)?;
        Ok(Self {
            daemon,
            dirs,
            log,
            lsp_id: lsp_id.to_owned(),
        })
    }

    /// Stops the daemon with SIGTERM, as a service manager does, and starts it again on the
    /// same wallet.
    fn restart(&mut self, project: &Project) -> Result<(), Box<dyn Error>> {
        kill_process(Pid::from_child(&self.daemon.0), Signal::TERM)?;
        let stopped = exited(&mut self.daemon, "walletd", "walletd to stop")?;
        if !stopped.success() {
            let stderr = String::from_utf8_lossy(&fs::read(&self.log)?).into_owned();
            return Err(format!("walletd stopped with {stopped}: {stderr}").into());
        }
        self.daemon = start(project, &self.lsp_id, &self.dirs, &self.log)?;
        Ok(())
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_wallet"));
        command.env("WALLET_SOCKET", &self.dirs.socket).args(args);
        command
    }

    /// Starts `wallet receive amount_msat` with its output piped.
    fn spawn_receive(&self, amount_msat: &str) -> Result<Running, std::io::Error> {
        self.command(&["receive", amount_msat])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map(Running)
    }

    /// Runs a command to its end and returns what it printed, failing on any error or
    /// warning, which a wallet writes to stderr.
    fn run(&self, args: &[&str]) -> Result<String, Box<dyn Error>> {
        let Output {
            status,
            stdout,
            stderr,
        } = self.command(args).output()?;
        let stderr = String::from_utf8_lossy(&stderr);
        if !status.success() || !stderr.is_empty() {
            return Err(format!("wallet {} exited {status}: {stderr}", args.join(" ")).into());
        }
        Ok(String::from_utf8_lossy(&stdout).trim().to_string())
    }
}

/// `just e2e` builds it beside the CLI.
fn walletd() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_wallet")).with_file_name("walletd")
}

/// Starts `walletd` on `project` and the wallet in `dirs`, logging to `log`, and waits until
/// it serves its socket.
fn start(
    project: &Project,
    lsp_id: &str,
    dirs: &Dirs,
    log: &Path,
) -> Result<Running, Box<dyn Error>> {
    let mut daemon = Running(
        Command::new(walletd())
            .env("WALLET_DATA_DIR", &dirs.data_dir)
            .env(
                "WALLET_ELECTRUM_URL",
                format!("tcp://{}", project.port("electrum", 50001)?),
            )
            .env("WALLET_LSP_ADDRESS", project.port("lsp", 9735)?.to_string())
            .env("WALLET_LSP_NODE_ID", lsp_id)
            .env("WALLET_MAX_LIQUIDITY_FEE_MSAT", "2000000")
            .env("WALLET_SOCKET", &dirs.socket)
            .stderr(fs::OpenOptions::new().append(true).open(log)?)
            .spawn()?,
    );
    let mut died = None;
    until("walletd to serve its socket", WAIT, || {
        died = status(&mut daemon, "walletd")?;
        Ok(died.is_some() || dirs.socket.exists())
    })?;
    if let Some(status) = died {
        let stderr = String::from_utf8_lossy(&fs::read(log)?).into_owned();
        return Err(format!("walletd exited {status}: {stderr}").into());
    }
    Ok(daemon)
}

/// Waits up to `WAIT` for `running`, the process `command`, to exit.
fn exited(running: &mut Running, command: &str, what: &str) -> Result<ExitStatus, Box<dyn Error>> {
    until(what, WAIT, || Ok(status(running, command)?.is_some()))?;
    Ok(running.0.wait()?)
}

/// `running`'s exit status, if the process `command` has exited.
fn status(
    running: &mut Running,
    command: &str,
) -> Result<Option<ExitStatus>, wallet_regtest::Error> {
    running
        .0
        .try_wait()
        .map_err(|source| wallet_regtest::Error::Spawn {
            command: command.to_string(),
            source,
        })
}

/// The daemon, or a wallet command left running, killed if the test ends before it does: a
/// receive waits for its payment without end.
struct Running(Child);

impl Running {
    fn stop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.stop();
    }
}

/// `stdout`'s lines as they come, so a read can give up after a deadline.
fn lines(stdout: ChildStdout) -> Receiver<String> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        BufReader::new(stdout)
            .lines()
            .map_while(Result::ok)
            .try_for_each(|line| sender.send(line))
    });
    receiver
}

/// A `wallet receive` that printed its invoice and waits for the payment.
struct Receiving {
    invoice: String,
    printed: Receiver<String>,
    receive: Running,
}

impl Receiving {
    /// Runs `wallet receive amount_msat` until it prints its invoice.
    fn new(wallet: &Wallet, amount_msat: &str) -> Result<Self, Box<dyn Error>> {
        let mut receive = wallet.spawn_receive(amount_msat)?;
        let printed = lines(receive.0.stdout.take().ok_or("no stdout")?);
        let invoice = printed
            .recv_timeout(WAIT)
            .map_err(|_| "receive printed no invoice")?;
        Ok(Self {
            invoice,
            printed,
            receive,
        })
    }

    /// Has the payer pay the invoice, and returns what the receive printed once the payment
    /// arrived.
    fn paid(mut self, project: &Project) -> Result<String, Box<dyn Error>> {
        project.node("payer", &["bolt11-send", &self.invoice])?;
        let received = self
            .printed
            .recv_timeout(WAIT)
            .map_err(|_| "receive printed nothing after the invoice")?;
        if !self.receive.0.wait()?.success() {
            let mut stderr = String::new();
            self.receive
                .0
                .stderr
                .take()
                .ok_or("no stderr")?
                .read_to_string(&mut stderr)?;
            return Err(format!("receive failed: {stderr}").into());
        }
        Ok(received)
    }
}

/// Runs `wallet receive amount_msat`, has the payer pay the invoice it prints, and returns
/// what it printed once the payment arrived.
fn receive(
    wallet: &Wallet,
    project: &Project,
    amount_msat: &str,
) -> Result<String, Box<dyn Error>> {
    Receiving::new(wallet, amount_msat)?.paid(project)
}

/// Has the payer pay `invoice`, and waits for the payment to fail.
fn payment_fails(project: &Project, invoice: &str) -> Result<(), Box<dyn Error>> {
    let sent = project.node("payer", &["bolt11-send", invoice])?;
    let id = sent["payment_id"]
        .as_str()
        .ok_or("the payer gave no payment id")?;
    let mut succeeded = false;
    until("the payer's payment to fail back", WAIT, || {
        let details = project.node("payer", &["get-payment-details", id])?;
        let status = details["payment"]["status"].as_str();
        succeeded = status == Some("SUCCEEDED");
        Ok(succeeded || status == Some("FAILED"))
    })?;
    if succeeded {
        return Err("the payer's payment succeeded".into());
    }
    Ok(())
}

/// The channels the LSP opened, which are the wallet's: the payer opened its own.
fn opened_by_lsp(project: &Project) -> Result<Vec<serde_json::Value>, Box<dyn Error>> {
    let channels = project.node("lsp", &["list-channels"])?;
    let channels = channels["channels"]
        .as_array()
        .ok_or("the LSP listed no channels")?;
    Ok(channels
        .iter()
        .filter(|channel| channel["is_outbound"].as_bool() == Some(true))
        .cloned()
        .collect())
}

/// A network with a wallet on it that has no channel yet.
fn fresh() -> Result<(Project, Wallet), Box<dyn Error>> {
    let project = Project::up()?;
    project.bootstrap()?;
    let lsp_id = project.lsp_id()?;
    project.connect_payer(&lsp_id)?;
    let wallet = Wallet::new(&project, &lsp_id)?;
    Ok((project, wallet))
}

/// The first receive, of 50,000 sat.
const FIRST_MSAT: &str = "50000000";
/// What it prints: the LSP's terms charge their 1,000 sat minimum for the JIT channel.
const FIRST_RECEIVED: &str = "received 49000000 msat, the LSP withheld 1000000 msat";

/// A network with the wallet on it, after a first receive of 50,000 sat opened its channel.
fn with_a_channel() -> Result<(Project, Wallet), Box<dyn Error>> {
    let (project, wallet) = fresh()?;
    assert_eq!(receive(&wallet, &project, FIRST_MSAT)?, FIRST_RECEIVED);
    Ok((project, wallet))
}

/// Waits until the LSP has seen bitcoind's tip, so it can spend what the tip confirmed.
fn lsp_at_tip(project: &Project) -> Result<(), Box<dyn Error>> {
    until("the LSP to see the tip", WAIT, || {
        let tip = project.bitcoin_cli(&["getblockcount"])?;
        let info = project.node("lsp", &["get-node-info"])?;
        Ok(info["current_best_block"]["height"]
            .as_u64()
            .map(|height| height.to_string())
            == Some(tip))
    })?;
    Ok(())
}

/// Runs `wallet receive amount_msat`, which must be refused before it prints an invoice, and
/// returns what it wrote to stderr.
fn refused(wallet: &Wallet, amount_msat: &str) -> Result<String, Box<dyn Error>> {
    let mut receive = wallet.spawn_receive(amount_msat)?;
    let status = exited(
        &mut receive,
        "wallet receive",
        &format!("the refusal of receive {amount_msat}"),
    )?;
    let (mut stdout, mut stderr) = (String::new(), String::new());
    receive
        .0
        .stdout
        .take()
        .ok_or("no stdout")?
        .read_to_string(&mut stdout)?;
    receive
        .0
        .stderr
        .take()
        .ok_or("no stderr")?
        .read_to_string(&mut stderr)?;
    if status.success() || !stdout.is_empty() {
        return Err(format!("receive {amount_msat} exited {status}, printing {stdout:?}").into());
    }
    Ok(stderr)
}

/// The value of the one channel the LSP opened to the wallet.
fn the_channels_value(project: &Project) -> Result<u64, Box<dyn Error>> {
    value(&the_channel(project)?)
}

/// The one channel the LSP opened to the wallet, as the LSP lists it.
fn the_channel(project: &Project) -> Result<serde_json::Value, Box<dyn Error>> {
    <[_; 1]>::try_from(opened_by_lsp(project)?)
        .map(|[channel]| channel)
        .map_err(|channels| format!("the LSP opened {} channels", channels.len()).into())
}

/// `channel`'s value in satoshis, as the LSP lists it.
fn value(channel: &serde_json::Value) -> Result<u64, Box<dyn Error>> {
    Ok(channel["channel_value_sats"]
        .as_u64()
        .ok_or("the channel has no value")?)
}

/// The output of its funding transaction that funds `channel`, as the LSP lists it.
fn funding_vout(channel: &serde_json::Value) -> Result<u64, Box<dyn Error>> {
    Ok(channel["funding_txo"]["vout"]
        .as_u64()
        .ok_or("the channel has no funding output")?)
}

/// The txid of the transaction that funds `channel`, as the LSP lists it.
fn funding_txid(channel: &serde_json::Value) -> Result<&str, Box<dyn Error>> {
    Ok(channel["funding_txo"]["txid"]
        .as_str()
        .ok_or("the channel has no funding transaction")?)
}

/// Whether `txid` is in no block yet, once bitcoind knows the transaction.
fn unconfirmed(project: &Project, txid: &str) -> Result<bool, Box<dyn Error>> {
    let mut known = None;
    until("the transaction to reach bitcoind", WAIT, || {
        match project.bitcoin_cli(&["getrawtransaction", txid, "true"]) {
            Ok(output) => known = Some(output),
            // RPC_INVALID_ADDRESS_OR_KEY: bitcoind has not seen it yet.
            Err(wallet_regtest::Error::Failed { stderr, .. })
                if stderr.contains("error code: -5") => {}
            Err(error) => return Err(error),
        }
        Ok(known.is_some())
    })?;
    let transaction: serde_json::Value =
        serde_json::from_str(&known.ok_or("bitcoind printed no transaction")?)?;
    Ok(transaction.get("blockhash").is_none())
}

/// The one channel the wallet lists, as `wallet channels` prints it.
fn the_wallets_channel(wallet: &Wallet) -> Result<String, Box<dyn Error>> {
    let listed = wallet.run(&["channels"])?;
    match listed.lines().collect::<Vec<_>>().as_slice() {
        [channel] => Ok((*channel).to_string()),
        channels => Err(format!("the wallet lists {} channels: {listed}", channels.len()).into()),
    }
}

/// Whether `channel`, as the LSP lists it, is zero-conf with zero-fee commitments.
fn zero_conf_and_zero_fee(channel: &serde_json::Value) -> bool {
    let zero_fee = channel["channel_type"].as_object().is_some_and(|features| {
        features
            .values()
            .any(|feature| feature["name"] == "AnchorZeroFeeCommitments")
    });
    zero_fee
        && channel["confirmations_required"].as_u64() == Some(0)
        && channel["feerate_sat_per_1000_weight"].as_u64() == Some(0)
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn the_first_receive_opens_a_jit_channel_and_the_wallet_pays_over_it() -> Result<(), Box<dyn Error>>
{
    let (project, wallet) = with_a_channel()?;

    // The LSP over-provisions by 10%, so 2,000 sat fits the channel: no fee, no second one.
    let second = receive(&wallet, &project, "2000000")?;
    assert_eq!(second, "received 2000000 msat, the LSP withheld 0 msat");
    let opened = opened_by_lsp(&project)?;
    assert_eq!(opened.len(), 1);
    assert!(zero_conf_and_zero_fee(&opened[0]), "{:#}", opened[0]);
    // The same from the wallet's side, its funding still unmined.
    let channel = the_wallets_channel(&wallet)?;
    assert!(
        channel.contains(": usable, 53900000 msat capacity,")
            && channel.ends_with(&format!(
                "funding {}:{} unconfirmed, zero-conf, zero-fee commitments",
                funding_txid(&opened[0])?,
                funding_vout(&opened[0])?
            )),
        "{channel}"
    );

    // The send crosses the LSP's hop to the payer, which costs 1,000 msat.
    let invoice = project.node("payer", &["bolt11-receive", "10000sat", "-d", "e2e"])?;
    let invoice = invoice["invoice"]
        .as_str()
        .ok_or("the payer gave no invoice")?;
    let paid = wallet.run(&["pay", invoice, "--max-routing-fee-msat", "5000"])?;
    assert_eq!(paid, "paid 10000000 msat, routing fee 1000 msat");

    // 51,000 sat received less 10,001 sat sent: the LSP holds no reserve against the wallet.
    assert_eq!(
        wallet.run(&["balance"])?,
        "40999000 msat spendable, 0 msat pending"
    );
    Ok(())
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn a_receive_past_the_channels_room_after_a_restart_is_spliced_into_it()
-> Result<(), Box<dyn Error>> {
    let (project, mut wallet) = with_a_channel()?;
    // 49,000 sat forwarded plus the LSP's 10% over-provisioning.
    let opened = the_channel(&project)?;
    assert_eq!(value(&opened)?, 53_900);
    // The open spent the harness LSP's one coin; a splice spends only confirmed ones.
    project.mine(1)?;
    lsp_at_tip(&project)?;
    // The splice's HTLC is skimmed, which the channel takes only if its config outlasts the
    // restart.
    wallet.restart(&project)?;

    // Past the 3,900 sat of room and within the limit: the LSP splices in 19,000 sat forwarded
    // plus 10%, for the same 1,000 sat minimum fee.
    let second = receive(&wallet, &project, "20000000")?;
    assert_eq!(
        second,
        "received 19000000 msat, the LSP withheld 1000000 msat"
    );
    // At least: LDK's splice-in adds no less than asked, and its coin selection can add more.
    let spliced = the_channel(&project)?;
    let spliced_value = value(&spliced)?;
    assert!(spliced_value >= 53_900 + 20_900, "{spliced_value}");
    // LDK lists a splice as the funding only once both ends have sent splice_locked.
    let txid = funding_txid(&spliced)?;
    assert_ne!(txid, funding_txid(&opened)?);
    assert!(
        unconfirmed(&project, txid)?,
        "the splice confirmed before this check"
    );
    // The wallet's side lists the splice as its one channel's funding too.
    let channel = the_wallets_channel(&wallet)?;
    assert!(
        channel.contains(&format!(
            ": usable, {} msat capacity,",
            spliced_value * 1_000
        )) && channel.ends_with(&format!(
            "funding {txid}:{} unconfirmed, zero-conf, zero-fee commitments",
            funding_vout(&spliced)?
        )),
        "{channel}"
    );
    assert_eq!(
        wallet.run(&["balance"])?,
        "68000000 msat spendable, 0 msat pending"
    );
    Ok(())
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn a_receive_over_the_channels_limit_is_refused_without_a_splice() -> Result<(), Box<dyn Error>> {
    let (project, wallet) = with_a_channel()?;

    let stderr = refused(&wallet, "60000000")?;
    assert!(stderr.contains("/problems/above-channel-limit"), "{stderr}");
    // The 53,900 sat channel less the 1,000 sat reserve the wallet asks of the LSP.
    assert!(stderr.contains("\n  limit_msat: 52900000\n"), "{stderr}");
    assert_eq!(the_channels_value(&project)?, 53_900);
    Ok(())
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn a_buy_made_before_the_channel_and_over_its_limit_fails_back_without_a_second_channel()
-> Result<(), Box<dyn Error>> {
    let (project, wallet) = fresh()?;
    // Both are bought while the wallet has no channel, so it refuses neither.
    let first = Receiving::new(&wallet, FIRST_MSAT)?;
    let second = Receiving::new(&wallet, "60000000")?;
    assert_eq!(first.paid(&project)?, FIRST_RECEIVED);
    // Confirmed coins, so only the LSP's splice_fallback keeps it from a second channel.
    project.mine(1)?;
    lsp_at_tip(&project)?;

    // Over the channel's 52,900,000 msat HTLC maximum, which the LSP checks before splicing.
    payment_fails(&project, &second.invoice)?;
    assert_eq!(the_channels_value(&project)?, 53_900);
    let channel = the_wallets_channel(&wallet)?;
    assert!(
        channel.contains(": usable, 53900000 msat capacity,"),
        "{channel}"
    );
    assert_eq!(
        wallet.run(&["balance"])?,
        "49000000 msat spendable, 0 msat pending"
    );
    Ok(())
}
