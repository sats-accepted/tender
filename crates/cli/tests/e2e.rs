//! Spec 00 end to end on regtest, driving the wallet's CLI against a network of its own:
//! the first receive opens a JIT channel from the LSP, then the wallet pays over it.

use std::error::Error;
use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Child, ChildStdout, Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;
use std::{fs, thread};

use wallet_regtest::{Project, until};

const WAIT: Duration = Duration::from_secs(60);

/// The wallet CLI against one project, with its state in a directory removed on drop.
struct Wallet {
    data_dir: PathBuf,
    env: [(&'static str, String); 4],
}

impl Wallet {
    fn new(project: &Project, lsp_id: &str) -> Result<Self, Box<dyn Error>> {
        let data_dir: PathBuf = [env!("CARGO_TARGET_TMPDIR"), project.name()]
            .iter()
            .collect();
        let env = [
            ("WALLET_DATA_DIR", data_dir.display().to_string()),
            (
                "WALLET_ELECTRUM_URL",
                format!("tcp://{}", project.port("electrs", 60401)?),
            ),
            ("WALLET_LSP_ADDRESS", project.port("lsp", 9735)?.to_string()),
            ("WALLET_LSP_NODE_ID", lsp_id.to_string()),
        ];
        Ok(Self { data_dir, env })
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_wallet"));
        command.envs(self.env.clone()).args(args);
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
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.data_dir);
    }
}

/// A wallet command left running, killed if the test ends before it does: a receive waits
/// for its payment without end.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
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

fn mempool_size(project: &Project) -> Result<u64, wallet_regtest::Error> {
    let output = project.bitcoin_cli(&["getmempoolinfo"])?;
    let info: serde_json::Value =
        serde_json::from_str(&output).map_err(|source| wallet_regtest::Error::Json {
            command: "getmempoolinfo".to_string(),
            output,
            source,
        })?;
    info["size"].as_u64().ok_or(wallet_regtest::Error::Field {
        command: "getmempoolinfo".to_string(),
        field: "size",
    })
}

/// The payer's channel to the LSP, through which it pays the wallet and the wallet pays it.
fn connect_payer(project: &Project, lsp_id: &str) -> Result<(), Box<dyn Error>> {
    project.fund("lsp", 10_000_000)?;
    project.fund("payer", 3_000_000)?;
    until("both nodes to see their funds", WAIT, || {
        let funded = |node| {
            project
                .node(node, &["get-balances"])
                .map(|balances| balances["spendable_onchain_balance_sats"].as_u64() > Some(0))
        };
        Ok(funded("lsp")? && funded("payer")?)
    })?;
    project.node("payer", &["open-channel", lsp_id, "lsp:9735", "1000000sat"])?;
    until("the payer's funding transaction", WAIT, || {
        Ok(mempool_size(project)? > 0)
    })?;
    project.mine(6)?;
    until("the payer's channel to be usable", WAIT, || {
        let channels = project.node("payer", &["list-channels"])?;
        Ok(channels["channels"].as_array().is_some_and(|all| {
            all.iter()
                .any(|channel| channel["is_usable"].as_bool() == Some(true))
        }))
    })?;
    Ok(())
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn the_first_receive_opens_a_jit_channel_and_the_wallet_pays_over_it() -> Result<(), Box<dyn Error>>
{
    let project = Project::up()?;
    project.bootstrap()?;
    let lsp = project.node("lsp", &["get-node-info"])?;
    let lsp_id = lsp["node_id"]
        .as_str()
        .ok_or("the LSP has no node ID")?
        .to_string();
    connect_payer(&project, &lsp_id)?;
    let wallet = Wallet::new(&project, &lsp_id)?;

    // The LSP's terms charge their 1,000 sat minimum for the JIT channel.
    let args = ["receive", "50000000", "--max-liquidity-fee-ppm", "20000"];
    let mut receive = Running(
        wallet
            .command(&args)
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
    assert_eq!(
        received,
        "received 49000000 msat, the LSP withheld 1000000 msat"
    );

    // The send crosses the LSP's hop to the payer, which costs 1,000 msat.
    let invoice = project.node("payer", &["bolt11-receive", "10000sat", "-d", "e2e"])?;
    let invoice = invoice["invoice"]
        .as_str()
        .ok_or("the payer gave no invoice")?;
    let paid = wallet.run(&["pay", invoice, "--max-routing-fee-msat", "5000"])?;
    assert_eq!(paid, "paid 10000000 msat, routing fee 1000 msat");

    // 49,000 sat less the channel's 1,000 sat reserve, less 10,001 sat sent.
    assert_eq!(
        wallet.run(&["balance"])?,
        "37999000 msat spendable, 0 msat pending"
    );
    Ok(())
}
