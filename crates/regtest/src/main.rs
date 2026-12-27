//! A person's regtest network for spec 00's flows: one per checkout, kept up across commands
//! until taken down, with the wallet's settings for it. The recipes `net-*`, `tender` and
//! `tenderd` drive it.

mod payable;

use std::error::Error;
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::process::ExitCode;

use payable::Payable;
use tender_regtest::{Payment, Project, Service, Up};

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../.regtest/net");
const USAGE: &str = "usage: tender-regtest up [seconds] | down | env | mine [blocks] \
                     | pay <invoice or address> [sats] | fund <node> <sats> | cli <node> <args...> \
                     | bitcoin-cli <args...> | stop lsp | start lsp";

fn state() -> PathBuf {
    [ROOT, "net.env"].iter().collect()
}

fn data_dir() -> PathBuf {
    [ROOT, "wallet"].iter().collect()
}

fn number<T: std::str::FromStr<Err = std::num::ParseIntError>>(
    what: &str,
    input: &str,
) -> Result<T, String> {
    input
        .parse()
        .map_err(|error| format!("{what} {input:?} is not a number: {error}"))
}

fn node_service(node: &str) -> Result<Service, String> {
    match node {
        "lsp" => Ok(Service::Lsp),
        "payer" => Ok(Service::Payer),
        _ => Err(format!("{node:?} is not a node: lsp or payer")),
    }
}

/// Pays what `text` holds as a customer would: an invoice from the payer node, an address
/// from the harness's wallet.
fn pay(text: &str, sats: Option<&str>) -> Result<(), Box<dyn Error>> {
    let sats = sats.map(|sats| number::<u64>("sats", sats)).transpose()?;
    match (text.parse::<Payable>()?, sats) {
        (Payable::Address(address), Some(sats)) => {
            let project = Project::open(&state(), &[Service::Bitcoind])?;
            let txid = project.send_to_address(&address, sats)?;
            println!("sent {sats} sats in {txid}");
            println!("it needs a block: from the miner (just net-up <seconds>), or just net-mine");
        }
        (Payable::Address(_), None) => {
            return Err(
                "an address names no amount to pay; give it in sats: just net-pay '<text>' <sats>"
                    .into(),
            );
        }
        (Payable::Invoice(invoice), None) => {
            // The payer's only channel is to the LSP.
            let needs = [Service::Bitcoind, Service::Lsp, Service::Payer];
            match Project::open(&state(), &needs)?.pay(&invoice)? {
                Payment::Failed { reason } => {
                    let reason = reason.as_deref().unwrap_or("no reason given");
                    return Err(format!("the payment failed: {reason}").into());
                }
                Payment::Succeeded => println!("the payment succeeded"),
            }
        }
        (Payable::Invoice(_), Some(_)) => {
            return Err("sats goes with an address only; an invoice is paid as it is".into());
        }
    }
    Ok(())
}

fn print_env() -> Result<(), Box<dyn Error>> {
    let (project, lsp) = Project::open_for_wallet(&state())?;
    println!("export TENDER_NETWORK='regtest'");
    println!("export TENDER_DATA_DIR='{}'", data_dir().display());
    println!(
        "export TENDER_ESPLORA_URL='http://{}'",
        project.port("esplora", 3002)?
    );
    println!("export TENDER_LSP_ADDRESS='{}'", lsp.address);
    println!("export TENDER_LSP_NODE_ID='{}'", lsp.node_id);
    println!(
        "export TENDER_RGS_URL='http://{}'",
        project.port("rgs", 8080)?
    );
    let root = std::fs::canonicalize(ROOT).map_err(|error| format!("resolving {ROOT}: {error}"))?;
    let socket = root.join("api/tenderd.sock");
    // unix(7): a socket's path holds at most 107 bytes.
    let bytes = socket.as_os_str().len();
    if bytes > 107 {
        return Err(format!(
            "the socket path {} is {bytes} bytes, over 107; set TENDER_SOCKET",
            socket.display()
        )
        .into());
    }
    println!("export TENDER_SOCKET='{}'", socket.display());
    Ok(())
}

fn run(args: &[String]) -> Result<(), Box<dyn Error>> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["up", every @ ..] => {
            let every = match every {
                [] => None,
                [seconds] => Some(seconds.parse::<NonZeroU32>().map_err(|error| {
                    format!("{seconds:?} is not a whole number of seconds above zero: {error}")
                })?),
                _ => return Err(USAGE.into()),
            };
            let _lock = Project::lock(&state())?;
            if Project::clear_stopped(&state(), &data_dir())? {
                println!("removed what was left of a stopped network, its wallet included");
            }
            let (project, up) = Project::person(&state())?;
            if up == Up::LspStopped {
                project.mine_every(every)?;
                println!("LSP left stopped; just net-start lsp starts it");
            } else {
                let lsp_id = project.lsp_id()?;
                if up == Up::Fresh {
                    project.bootstrap()?;
                    project.connect_payer(&lsp_id)?;
                    project.ready(&state())?;
                }
                // Holds no state of its own, so every up starts it or leaves it running.
                project.serve_gossip(&lsp_id)?;
                project.mine_every(every)?;
                let lsp = project.record_lsp(&state())?;
                println!("LSP {} at {}", lsp.node_id, lsp.address);
                println!("RGS http://{}", project.port("rgs", 8080)?);
            }
            println!("Esplora http://{}", project.port("esplora", 3002)?);
        }
        ["down"] => {
            let _lock = Project::lock(&state())?;
            // The wallet goes too: its channels lived on this network's chain.
            Project::take_down(&state(), &data_dir())?;
        }
        ["env"] => print_env()?,
        ["mine"] => Project::open(&state(), &[Service::Bitcoind])?.mine(1)?,
        ["mine", blocks] => {
            let blocks = number("blocks", blocks)?;
            Project::open(&state(), &[Service::Bitcoind])?.mine(blocks)?;
        }
        ["pay", text] => pay(text, None)?,
        ["pay", text, sats] => pay(text, Some(sats))?,
        ["fund", node, sats] => {
            let needs = [Service::Bitcoind, node_service(node)?];
            let sats = number("sats", sats)?;
            Project::open(&state(), &needs)?.fund(node, sats)?;
        }
        ["bitcoin-cli", rest @ ..] => {
            let project = Project::open(&state(), &[Service::Bitcoind])?;
            println!("{}", project.bitcoin_cli(rest)?);
        }
        ["cli", node, rest @ ..] => {
            let project = Project::open(&state(), &[node_service(node)?])?;
            let answer = project.node(node, rest)?;
            println!("{}", serde_json::to_string_pretty(&answer)?);
        }
        ["stop", "lsp"] => {
            let _lock = Project::lock(&state())?;
            Project::stop_lsp(&state())?;
        }
        ["start", "lsp"] => {
            let _lock = Project::lock(&state())?;
            let project = Project::start_lsp(&state())?;
            let lsp_id = project.lsp_id()?;
            // The snapshot server resolves its peer once, and a restarted LSP may have moved.
            project.serve_gossip(&lsp_id)?;
            let lsp = project.record_lsp(&state())?;
            println!("LSP {} at {}", lsp.node_id, lsp.address);
            println!("RGS http://{}", project.port("rgs", 8080)?);
        }
        _ => return Err(USAGE.into()),
    }
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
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
