//! Spec 00, Surfaces: the desktop CLI. It parses input and renders output, and
//! decides nothing.

use std::error::Error;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use wallet_node::{DataDir, ElectrumUrl, Lsp, PublicKey, Settings, SocketAddress, Wallet};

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
    /// Start the node and print its node ID
    Info,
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
        Command::Info => {
            let wallet = Wallet::start(&settings)?;
            let node_id = wallet.node_id();
            wallet.stop()?;
            println!("{node_id}");
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let causes: Vec<String> = std::iter::successors(Some(&*error), |&e| e.source())
                .map(ToString::to_string)
                .collect();
            eprintln!("error: {}", causes.join(": "));
            ExitCode::FAILURE
        }
    }
}
