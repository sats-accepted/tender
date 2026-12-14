//! A person's regtest network for spec 00's flows: one per checkout, kept up across commands
//! until taken down, with the wallet's settings for it. The recipes `net-*`, `tender` and
//! `tenderd` drive it.

use std::error::Error;
use std::path::PathBuf;
use std::process::ExitCode;

use tender_regtest::Project;

const ROOT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../.regtest/net");
const USAGE: &str = "usage: tender-regtest up | down | env | mine [blocks] | fund <node> <sats> \
                     | cli <node> <args...> | bitcoin-cli <args...>";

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

fn run(args: &[String]) -> Result<(), Box<dyn Error>> {
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["up"] => {
            let (project, fresh) = Project::person(&state())?;
            let lsp_id = project.lsp_id()?;
            if fresh {
                project.bootstrap()?;
                project.connect_payer(&lsp_id)?;
                project.ready(&state())?;
            }
            // Holds no state of its own, so every up starts it or leaves it running.
            project.serve_gossip(&lsp_id)?;
            println!("LSP {lsp_id} at {}", project.port("lsp", 9735)?);
            println!("Electrum tcp://{}", project.port("electrum", 50001)?);
            println!("Esplora http://{}", project.port("esplora", 3002)?);
            println!("RGS http://{}", project.port("rgs", 8080)?);
        }
        ["down"] => {
            Project::take_down(&state())?;
            // The wallet's channels lived on this network's chain.
            let dir = data_dir();
            if dir.exists() {
                std::fs::remove_dir_all(&dir)
                    .map_err(|error| format!("removing {}: {error}", dir.display()))?;
            }
        }
        ["env"] => {
            let project = Project::open(&state())?;
            println!("export TENDER_NETWORK='regtest'");
            println!("export TENDER_DATA_DIR='{}'", data_dir().display());
            println!(
                "export TENDER_ELECTRUM_URL='tcp://{}'",
                project.port("electrum", 50001)?
            );
            println!("export TENDER_LSP_ADDRESS='{}'", project.port("lsp", 9735)?);
            println!("export TENDER_LSP_NODE_ID='{}'", project.lsp_id()?);
            println!(
                "export TENDER_RGS_URL='http://{}'",
                project.port("rgs", 8080)?
            );
            let root = std::fs::canonicalize(ROOT)
                .map_err(|error| format!("resolving {ROOT}: {error}"))?;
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
        }
        ["mine"] => Project::open(&state())?.mine(1)?,
        ["mine", blocks] => Project::open(&state())?.mine(number("blocks", blocks)?)?,
        ["fund", node, sats] => Project::open(&state())?.fund(node, number("sats", sats)?)?,
        ["bitcoin-cli", rest @ ..] => println!("{}", Project::open(&state())?.bitcoin_cli(rest)?),
        ["cli", node, rest @ ..] => {
            let answer = Project::open(&state())?.node(node, rest)?;
            println!("{}", serde_json::to_string_pretty(&answer)?);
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
