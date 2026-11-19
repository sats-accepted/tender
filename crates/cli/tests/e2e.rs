//! Spec 00 end to end on regtest, driving the wallet's CLI against its daemon on a network of
//! its own: the first receive opens a JIT channel from the LSP, a second one that fits goes
//! over that channel, then the wallet pays over it.

use std::error::Error;
use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Child, ChildStdout, Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};
use std::{fs, thread};

use wallet_regtest::Project;

const WAIT: Duration = Duration::from_secs(60);

/// The wallet's daemon on one project and the CLI against it, with the daemon's state in a
/// directory removed on drop.
struct Wallet {
    data_dir: PathBuf,
    socket: PathBuf,
    daemon: Running,
}

impl Wallet {
    /// Starts `walletd` on `project` and waits until it serves its socket.
    fn new(project: &Project, lsp_id: &str) -> Result<Self, Box<dyn Error>> {
        let data_dir: PathBuf = [env!("CARGO_TARGET_TMPDIR"), project.name()]
            .iter()
            .collect();
        // A checkout's target dir can be too deep for a socket's 107 bytes; the temp dir is not.
        let socket = std::env::temp_dir()
            .join(project.name())
            .join("walletd.sock");
        // Beside the data dir, which the test removes, so the log outlives the run.
        let log = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("{}.walletd.log", project.name()));
        // `just e2e` builds it beside the CLI.
        let walletd = PathBuf::from(env!("CARGO_BIN_EXE_wallet")).with_file_name("walletd");
        let mut daemon = Running(
            Command::new(walletd)
                .env("WALLET_DATA_DIR", &data_dir)
                .env(
                    "WALLET_ELECTRUM_URL",
                    format!("tcp://{}", project.port("electrs", 60401)?),
                )
                .env("WALLET_LSP_ADDRESS", project.port("lsp", 9735)?.to_string())
                .env("WALLET_LSP_NODE_ID", lsp_id)
                .env("WALLET_SOCKET", &socket)
                .stderr(fs::File::create(&log)?)
                .spawn()?,
        );
        let deadline = Instant::now() + WAIT;
        while !socket.exists() {
            if let Some(status) = daemon.0.try_wait()? {
                let stderr = fs::read_to_string(&log)?;
                return Err(format!("walletd exited {status}: {stderr}").into());
            }
            if Instant::now() > deadline {
                return Err("walletd did not serve its socket in time".into());
            }
            thread::sleep(Duration::from_millis(100));
        }
        Ok(Self {
            data_dir,
            socket,
            daemon,
        })
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_wallet"));
        command.env("WALLET_SOCKET", &self.socket).args(args);
        command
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

impl Drop for Wallet {
    /// Kills the daemon before it removes the dirs the daemon writes to.
    fn drop(&mut self) {
        self.daemon.stop();
        let _ = fs::remove_dir_all(&self.data_dir);
        if let Some(dir) = self.socket.parent() {
            let _ = fs::remove_dir_all(dir);
        }
    }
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

/// Runs `wallet receive amount_msat`, has the payer pay the invoice it prints, and returns
/// what it printed once the payment arrived.
fn receive(
    wallet: &Wallet,
    project: &Project,
    amount_msat: &str,
) -> Result<String, Box<dyn Error>> {
    let mut receive = Running(
        wallet
            .command(&["receive", amount_msat, "--max-liquidity-fee-ppm", "20000"])
            .args(["--max-liquidity-fee-msat", "2000000"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?,
    );
    let printed = lines(receive.0.stdout.take().ok_or("no stdout")?);
    let invoice = printed
        .recv_timeout(WAIT)
        .map_err(|_| "receive printed no invoice")?;
    project.node("payer", &["bolt11-send", &invoice])?;
    let received = printed
        .recv_timeout(WAIT)
        .map_err(|_| "receive printed nothing after the invoice")?;
    if !receive.0.wait()?.success() {
        let mut stderr = String::new();
        receive
            .0
            .stderr
            .take()
            .ok_or("no stderr")?
            .read_to_string(&mut stderr)?;
        return Err(format!("receive failed: {stderr}").into());
    }
    Ok(received)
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
    let project = Project::up()?;
    project.bootstrap()?;
    let lsp_id = project.lsp_id()?;
    project.connect_payer(&lsp_id)?;
    let wallet = Wallet::new(&project, &lsp_id)?;

    // The LSP's terms charge their 1,000 sat minimum for the JIT channel.
    let first = receive(&wallet, &project, "50000000")?;
    assert_eq!(
        first,
        "received 49000000 msat, the LSP withheld 1000000 msat"
    );

    // The LSP over-provisions by 10%, so 2,000 sat fits the channel: no fee, no second one.
    let second = receive(&wallet, &project, "2000000")?;
    assert_eq!(second, "received 2000000 msat, the LSP withheld 0 msat");
    let opened = opened_by_lsp(&project)?;
    assert_eq!(opened.len(), 1);
    assert!(zero_conf_and_zero_fee(&opened[0]), "{:#}", opened[0]);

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
