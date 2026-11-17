//! The harness for spec 00's flows on regtest: one network from `compose.yaml`, run as a
//! Docker Compose project of its own and taken down when dropped. Commands go through the
//! docker CLI, so the compose file stays the one definition of the network and every
//! failure carries the command line and docker's stderr.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpStream};
use std::path::PathBuf;
use std::process::{Command, ExitStatus};
use std::thread;
use std::time::{Duration, Instant, SystemTime};
use std::{fs, io};

use serde_json::Value;
pub use slot::CAP;
use slot::Slot;

mod slot;

const COMPOSE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/compose.yaml");
const IMAGES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../.regtest-images/images.env"
);
const POLL: Duration = Duration::from_millis(250);

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("`{command}` failed with {status}: {stderr}")]
    Failed {
        command: String,
        status: ExitStatus,
        stderr: String,
    },
    #[error("`{command}` printed no {field}")]
    Field {
        command: String,
        field: &'static str,
    },
    #[error("reading {path}; run just images")]
    Images {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("no slot was free in {waited:?} of {cap}; docker last said: {refused}")]
    NoSlot {
        cap: usize,
        waited: Duration,
        refused: String,
    },
    #[error("`{command}` printed {output:?}, not JSON")]
    Json {
        command: String,
        output: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("`{command}` printed {output:?}, not an address")]
    Port { command: String, output: String },
    #[error("running `{command}`")]
    Spawn {
        command: String,
        #[source]
        source: io::Error,
    },
    #[error("waited {after:?} for {what}")]
    Timeout { what: String, after: Duration },
}

/// A running regtest network of its own, in a slot it holds.
pub struct Project {
    name: String,
    env: Vec<(String, String)>,
    // Dropped after `Project::drop` has taken the project down.
    _slot: Slot,
}

impl Project {
    /// Starts a network under a name no other project has; sandboxes have their own PID
    /// namespaces, so the name takes random bits rather than a PID.
    ///
    /// # Errors
    ///
    /// images.env is missing, no slot comes free, or a service does not come up healthy.
    pub fn up() -> Result<Self, Error> {
        let images = fs::read_to_string(IMAGES).map_err(|source| Error::Images {
            path: PathBuf::from(IMAGES),
            source,
        })?;
        // Stamped once the slot is held, so time spent waiting for one does not age it.
        let slot = Slot::take()?;
        let env = env_lines(&images)
            .chain([
                ("WALLET_REGTEST".to_string(), "test".to_string()),
                ("WALLET_REGTEST_STARTED".to_string(), now().to_string()),
                (
                    "WALLET_REGTEST_NETWORK".to_string(),
                    slot.name().to_string(),
                ),
            ])
            .collect();
        let name = format!(
            "wallet-regtest-{:016x}",
            RandomState::new().build_hasher().finish()
        );
        // Made before `up`, so a failed start is still taken down on drop.
        let project = Self {
            name,
            env,
            _slot: slot,
        };
        project.start(3)?;
        Ok(project)
    }

    /// Docker can publish a port that another project's start takes first; the start is
    /// then refused as "address already in use", and run again. The running services keep
    /// the slot held meanwhile.
    fn start(&self, tries: u32) -> Result<(), Error> {
        match self.compose(&["up", "--wait", "--quiet-pull"]) {
            Err(Error::Failed { stderr, .. })
                if tries > 1 && stderr.contains("address already in use") =>
            {
                self.start(tries - 1)
            }
            started => started.map(drop),
        }
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    /// Where the host reaches `service`'s `port`.
    ///
    /// # Errors
    ///
    /// Docker does not answer, or answers with no address.
    pub fn port(&self, service: &str, port: u16) -> Result<SocketAddr, Error> {
        let output = self.compose(&["port", service, &port.to_string()])?;
        parse_port(&output).ok_or(Error::Port {
            command: format!("port {service} {port}"),
            output,
        })
    }

    /// Runs bitcoin-cli in the bitcoind container and returns what it printed.
    ///
    /// # Errors
    ///
    /// The command fails.
    pub fn bitcoin_cli(&self, args: &[&str]) -> Result<String, Error> {
        let base = [
            "exec",
            "-T",
            "bitcoind",
            "bitcoin-cli",
            "-regtest",
            "-rpcuser=harness",
        ];
        self.compose(&[&base[..], &["-rpcpassword=harness"], args].concat())
            .map(|output| output.trim().to_string())
    }

    /// Runs ldk-server-cli against `node` (lsp or payer) and returns its JSON answer.
    ///
    /// # Errors
    ///
    /// The command fails or does not print JSON.
    pub fn node(&self, node: &str, args: &[&str]) -> Result<Value, Error> {
        // The CLI defaults to the config's 0.0.0.0, which the certificate does not name.
        let base = [
            "exec",
            "-T",
            node,
            "ldk-server-cli",
            "-c",
            "/config.toml",
            "-b",
            "localhost:3536",
        ];
        let output = self.compose(&[&base[..], args].concat())?;
        serde_json::from_str(&output).map_err(|source| Error::Json {
            command: format!("{node} {}", args.join(" ")),
            output,
            source,
        })
    }

    /// Mines `blocks` to the harness's own wallet.
    ///
    /// # Errors
    ///
    /// bitcoin-cli fails.
    pub fn mine(&self, blocks: u32) -> Result<(), Error> {
        let address = self.bitcoin_cli(&["-rpcwallet=harness", "getnewaddress"])?;
        self.bitcoin_cli(&["generatetoaddress", &blocks.to_string(), &address])
            .map(drop)
    }

    /// Makes the harness's wallet and matures coinbase for it, then waits for electrs to
    /// serve bitcoind's tip: the mined blocks take bitcoind out of initial block download,
    /// which electrs waits out before it serves at all.
    ///
    /// # Errors
    ///
    /// bitcoin-cli fails, or electrs does not catch up within a minute.
    pub fn bootstrap(&self) -> Result<(), Error> {
        self.bitcoin_cli(&["createwallet", "harness"])?;
        self.mine(101)?;
        let electrum = self.port("electrs", 60401)?;
        until(
            "electrs to serve bitcoind's tip",
            Duration::from_secs(60),
            || {
                let tip = self.bitcoin_cli(&["getblockcount"])?;
                Ok(electrum_height(electrum).is_some_and(|height| height.to_string() == tip))
            },
        )
    }

    /// Sends `node` `sats` on chain and confirms them.
    ///
    /// # Errors
    ///
    /// A command fails, or the node gives no address.
    pub fn fund(&self, node: &str, sats: u64) -> Result<(), Error> {
        let receive = self.node(node, &["onchain-receive"])?;
        let address = receive["address"].as_str().ok_or(Error::Field {
            command: format!("{node} onchain-receive"),
            field: "address",
        })?;
        let btc = format!("{}.{:08}", sats / 100_000_000, sats % 100_000_000);
        self.bitcoin_cli(&["-rpcwallet=harness", "sendtoaddress", address, &btc])?;
        self.mine(6)
    }

    fn compose(&self, args: &[&str]) -> Result<String, Error> {
        let mut command = Command::new("docker");
        command
            .args(["compose", "-f", COMPOSE, "-p", &self.name])
            .args(args)
            .envs(self.env.clone());
        run(
            &mut command,
            &format!("docker compose -p {} {}", self.name, args.join(" ")),
        )
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        if let Err(error) = self.compose(&["down", "-v", "-t", "0"]) {
            // Past libtest's capture, which keeps eprintln! from a test that passed.
            let _ = writeln!(
                io::stderr(),
                "taking down {name} failed; docker compose -p {name} down -v removes it: {error}",
                name = self.name,
            );
        }
    }
}

/// Runs `command`, which `line` shows, and returns what it printed.
fn run(command: &mut Command, line: &str) -> Result<String, Error> {
    let output = command.output().map_err(|source| Error::Spawn {
        command: line.to_string(),
        source,
    })?;
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(Error::Failed {
            command: line.to_string(),
            status: output.status,
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        })
    }
}

pub(crate) fn now() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// Polls `ready` until it holds, failing at its first error or after `timeout`.
///
/// # Errors
///
/// `ready` fails, or does not hold within `timeout`.
pub fn until(
    what: &str,
    timeout: Duration,
    mut ready: impl FnMut() -> Result<bool, Error>,
) -> Result<(), Error> {
    let deadline = Instant::now() + timeout;
    loop {
        if ready()? {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(Error::Timeout {
                what: what.to_string(),
                after: timeout,
            });
        }
        thread::sleep(POLL);
    }
}

/// The tip electrs serves at `address`, if it answers.
fn electrum_height(address: SocketAddr) -> Option<u64> {
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(2)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    let request = r#"{"jsonrpc":"2.0","id":0,"method":"blockchain.headers.subscribe","params":[]}"#;
    writeln!(stream, "{request}").ok()?;
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).ok()?;
    serde_json::from_str::<Value>(&line).ok()?["result"]["height"].as_u64()
}

/// images.env's `KEY=value` lines.
fn env_lines(images: &str) -> impl Iterator<Item = (String, String)> + '_ {
    images
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.to_string(), value.to_string()))
}

/// `docker compose port`'s answer, such as `127.0.0.1:32768`.
fn parse_port(output: &str) -> Option<SocketAddr> {
    output.trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn images_env_gives_each_image_its_tag() {
        let images = "BITCOIND_IMAGE=wallet-regtest-bitcoind:abc\nELECTRS_IMAGE=e:1\n";
        let env: Vec<_> = env_lines(images).collect();
        assert_eq!(
            env[0],
            (
                "BITCOIND_IMAGE".to_string(),
                "wallet-regtest-bitcoind:abc".to_string()
            )
        );
        assert_eq!(env.len(), 2);
    }

    #[test]
    fn a_published_port_is_read_back() {
        assert_eq!(
            parse_port("127.0.0.1:32768\n"),
            "127.0.0.1:32768".parse().ok()
        );
        assert_eq!(parse_port(""), None);
    }
}
