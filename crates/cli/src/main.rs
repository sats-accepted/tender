//! Spec 00, Surfaces: the desktop CLI. It parses input and renders output, and
//! decides nothing.

use std::cell::Cell;
use std::error::Error;
use std::fmt::Display;
use std::io::{self, Write};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use tokio::runtime::Handle;
use tokio::signal::unix::{Signal, SignalKind, signal};
use wallet_core::amount::{Msat, Ppm};
use wallet_core::fee_limit::{LiquidityFeeLimits, MaxRoutingFee};
use wallet_node::{
    Bolt11Invoice, DataDir, ElectrumUrl, Lsp, PaymentHash, PublicKey, Settings, SocketAddress,
    Wallet,
};

#[derive(Parser)]
#[command(about = "A self-custodial Lightning wallet, a client of one LSP")]
struct Cli {
    /// Directory holding the seed and the node's state
    #[arg(long, env = "WALLET_DATA_DIR")]
    data_dir: DataDir,
    /// Electrum server the node syncs from, as `tcp://host:port`
    #[arg(long, env = "WALLET_ELECTRUM_URL")]
    electrum_url: ElectrumUrl,
    /// The LSP's Lightning address, host:port
    #[arg(long, env = "WALLET_LSP_ADDRESS")]
    lsp_address: SocketAddress,
    /// The LSP's node ID
    #[arg(long, env = "WALLET_LSP_NODE_ID")]
    lsp_node_id: PublicKey,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Print what the wallet can spend, and what is on its way beside it
    Balance,
    /// Start the node and print its node ID
    Info,
    /// Pay a BOLT11 invoice, then wait for the payment to settle
    Pay {
        invoice: Bolt11Invoice,
        /// The most to pay in routing fees, in millisatoshis
        #[arg(long, env = "WALLET_MAX_ROUTING_FEE_MSAT")]
        max_routing_fee_msat: u64,
    },
    /// Print an invoice for an amount, then wait for it to be paid
    Receive {
        /// The amount, in millisatoshis
        amount_msat: u64,
        /// The most the LSP may charge for inbound liquidity, as parts per million of the amount
        #[arg(long, env = "WALLET_MAX_LIQUIDITY_FEE_PPM")]
        max_liquidity_fee_ppm: u32,
        /// The most the LSP may charge for inbound liquidity, in millisatoshis
        #[arg(long, env = "WALLET_MAX_LIQUIDITY_FEE_MSAT")]
        max_liquidity_fee_msat: u64,
        #[arg(long, default_value = "")]
        description: String,
        #[arg(long, default_value_t = 3600)]
        expiry_secs: u32,
    },
}

#[derive(Debug, thiserror::Error)]
#[error("printing {what}")]
struct OutputError {
    what: String,
    #[source]
    source: io::Error,
}

fn print(what: impl Into<String>, line: impl Display) -> Result<(), OutputError> {
    writeln!(io::stdout(), "{line}").map_err(|source| OutputError {
        what: what.into(),
        source,
    })
}

/// An error and its sources, outermost first.
fn causes(error: &(dyn Error + 'static)) -> String {
    std::iter::successors(Some(error), |&e| e.source())
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(": ")
}

/// What a Ctrl-C cut short.
#[derive(Debug, thiserror::Error)]
enum Interrupted {
    #[error("interrupted reading the balance")]
    Balance,
    #[error("interrupted reading the node ID")]
    Info,
    #[error("interrupted making an invoice for {amount}")]
    Invoice { amount: Msat },
    #[error("interrupted paying {payment_hash}; if it was sent, it may still settle")]
    Pay { payment_hash: PaymentHash },
    #[error("stopped waiting for payment {payment_hash}")]
    Receive { payment_hash: PaymentHash },
    #[error("interrupted starting the wallet; nothing was done")]
    Start,
}

/// Ctrl-C presses, listened for before the wallet starts, so none is missed.
struct Interrupts(Option<Signal>);

impl Interrupts {
    fn listen() -> Self {
        Self(
            signal(SignalKind::interrupt())
                .inspect_err(|error| {
                    eprintln!("warning: Ctrl-C will kill the wallet, not stop it: {error}");
                })
                .ok(),
        )
    }

    /// `work`'s output, or `None` if Ctrl-C is pressed first.
    async fn unless<T>(&mut self, work: impl Future<Output = T>) -> Option<T> {
        let Some(presses) = &mut self.0 else {
            return Some(work.await);
        };
        tokio::select! {
            biased;
            _ = presses.recv() => None,
            done = work => Some(done),
        }
    }
}

/// Runs `f` on a started wallet, then stops the wallet. Ctrl-C while `f` runs ends it with
/// `interrupted()` and still stops the wallet; while the wallet starts or stops, Ctrl-C quits. `f`'s result stands; a failure to stop is printed beside it.
async fn with_wallet<T>(
    settings: &Settings,
    interrupted: impl Fn() -> Interrupted,
    f: impl AsyncFnOnce(&Wallet) -> Result<T, Box<dyn Error>>,
) -> Result<T, Box<dyn Error>> {
    let mut interrupts = Interrupts::listen();
    let wallet = interrupts
        .unless(Wallet::start(settings, Handle::current()))
        .await
        .ok_or(Interrupted::Start)??;
    let result = interrupts
        .unless(f(&wallet))
        .await
        .unwrap_or_else(|| Err(interrupted().into()));
    match interrupts.unless(wallet.stop()).await {
        Some(Ok(())) => {}
        Some(Err(stop)) => eprintln!("warning: {}", causes(&stop)),
        None => eprintln!("warning: quit before the wallet stopped"),
    }
    result
}

async fn run(cli: Cli) -> Result<(), Box<dyn Error>> {
    let settings = Settings {
        data_dir: cli.data_dir,
        electrum_url: cli.electrum_url,
        lsp: Lsp {
            address: cli.lsp_address,
            node_id: cli.lsp_node_id,
        },
    };
    match cli.command {
        Command::Balance => {
            let report = with_wallet(
                &settings,
                || Interrupted::Balance,
                async |wallet| Ok(wallet.balance().await?),
            )
            .await?;
            let balance = report.balance;
            print(
                "the balance",
                format!(
                    "{} spendable, {} pending",
                    balance.spendable, balance.pending
                ),
            )?;
            if report.uncounted {
                eprintln!(
                    "warning: funds from a closed channel or on chain are not in this balance"
                );
            }
        }
        Command::Info => {
            let node_id = with_wallet(
                &settings,
                || Interrupted::Info,
                async |wallet| Ok(wallet.node_id()),
            )
            .await?;
            print("the node ID", node_id)?;
        }
        Command::Pay {
            invoice,
            max_routing_fee_msat,
        } => {
            let max_fee = MaxRoutingFee(Msat(max_routing_fee_msat));
            let payment_hash = invoice.payment_hash();
            let interrupted = || Interrupted::Pay { payment_hash };
            let sent = with_wallet(&settings, interrupted, async |wallet| {
                Ok(wallet.pay(&invoice, max_fee).await?)
            })
            .await?;
            let fee = sent
                .fee
                .map_or_else(|| "unknown".to_string(), |fee| fee.to_string());
            print(
                "the payment sent",
                format!("paid {}, routing fee {fee}", sent.amount),
            )?;
        }
        Command::Receive {
            amount_msat,
            max_liquidity_fee_ppm,
            max_liquidity_fee_msat,
            description,
            expiry_secs,
        } => {
            let amount = Msat(amount_msat);
            let limits = LiquidityFeeLimits {
                max_proportional: Ppm(max_liquidity_fee_ppm),
                max_total: Msat(max_liquidity_fee_msat),
            };
            let invoiced = Cell::new(None);
            let interrupted = || {
                invoiced
                    .get()
                    .map_or(Interrupted::Invoice { amount }, |payment_hash| {
                        Interrupted::Receive { payment_hash }
                    })
            };
            let received = with_wallet(&settings, interrupted, async |wallet| {
                let invoice = wallet
                    .receive(amount, &limits, &description, expiry_secs)
                    .await?;
                invoiced.set(Some(invoice.payment_hash()));
                print(format!("the invoice for {amount}"), &invoice)?;
                eprintln!("waiting for the payment; Ctrl-C stops waiting");
                Ok(wallet.wait_for_payment(&invoice).await?)
            })
            .await?;
            let line = format!(
                "received {}, the LSP withheld {}",
                received.amount, received.withheld
            );
            print("the payment received", line)?;
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    // Multi-threaded: LDK Node and the wallet's event loop run on it.
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("error: starting a runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    let result = runtime.block_on(run(Cli::parse()));
    if let Err(error) = &result {
        eprintln!("error: {}", causes(&**error));
    }
    // Without dropping the runtime: what a quit left running ends with the process, as in a kill.
    std::process::exit(i32::from(result.is_err()))
}
