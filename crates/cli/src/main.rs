//! Spec 00, Surfaces: the desktop CLI. It parses input and renders output, and
//! decides nothing.

use std::error::Error;
use std::fmt::Display;
use std::io::{self, Write};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use wallet_core::amount::{Msat, Ppm};
use wallet_core::fee_limit::{LiquidityFeeLimits, MaxRoutingFee};
use wallet_node::{
    Bolt11Invoice, DataDir, ElectrumUrl, Lsp, PublicKey, Settings, SocketAddress, Wallet,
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

/// Runs `f` on a started wallet and stops the wallet after it. `f`'s result stands; a failure
/// to stop is printed beside it.
fn with_wallet<T>(
    settings: &Settings,
    f: impl FnOnce(&Wallet) -> Result<T, Box<dyn Error>>,
) -> Result<T, Box<dyn Error>> {
    let wallet = Wallet::start(settings)?;
    let result = f(&wallet);
    if let Err(stop) = wallet.stop() {
        eprintln!("warning: {}", causes(&stop));
    }
    result
}

fn run(cli: Cli) -> Result<(), Box<dyn Error>> {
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
            let report = with_wallet(&settings, |wallet| Ok(wallet.balance()?))?;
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
            let node_id = with_wallet(&settings, |wallet| Ok(wallet.node_id()))?;
            print("the node ID", node_id)?;
        }
        Command::Pay {
            invoice,
            max_routing_fee_msat,
        } => {
            let max_fee = MaxRoutingFee(Msat(max_routing_fee_msat));
            let sent = with_wallet(&settings, |wallet| Ok(wallet.pay(&invoice, max_fee)?))?;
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
            let received = with_wallet(&settings, |wallet| {
                let invoice = wallet.receive(amount, &limits, &description, expiry_secs)?;
                print(format!("the invoice for {amount}"), &invoice)?;
                eprintln!("waiting for the payment; Ctrl-C stops waiting");
                Ok(wallet.wait_for_payment(&invoice)?)
            })?;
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
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {}", causes(&*error));
            ExitCode::FAILURE
        }
    }
}
