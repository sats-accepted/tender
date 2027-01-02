//! The harness for spec 00's flows on regtest: one network from `compose.yaml`, run as a
//! Docker Compose project of its own and taken down when dropped. A test asks its bitcoind
//! over RPC on a loopback port; everything else goes through the docker CLI, whose failures
//! carry the command line and stderr. The compose files stay the one definition of the network.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io::Write;
use std::net::{SocketAddr, TcpStream};
use std::num::NonZeroU32;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant, SystemTime};
use std::{fs, io};

pub use rpc::{Endpoint, Params};
use serde_json::{Value, json};
pub use slot::CAP;
use slot::Slot;
pub use status::Service;
use status::{Needs, Recorded, Seen, Status, status};

mod rpc;
mod slot;
mod status;

const COMPOSE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/compose.yaml");
const COMPOSE_TEST: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/compose.test.yaml");
const IMAGES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../.regtest-images/images.env"
);
const POLL: Duration = Duration::from_millis(250);
const LSP_ADDRESS: &str = "TENDER_REGTEST_LSP_ADDRESS";
const LSP_ID: &str = "TENDER_REGTEST_LSP_ID";
const LSP_STOPPED: &str = "TENDER_REGTEST_LSP_STOPPED";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error(
        "{path} was made with another Docker, or records none: run this where it was made, \
         or remove .regtest/net by hand"
    )]
    Elsewhere { path: PathBuf },
    #[error(
        "bitcoind paid no exact {sat_per_vb} sat/vB in {attempts} builds; it last accepted {last}"
    )]
    ExactFeeRate {
        sat_per_vb: u64,
        attempts: u32,
        last: String,
    },
    #[error("`{command}` failed with {status}: {stderr}")]
    Failed {
        command: String,
        status: ExitStatus,
        stderr: String,
    },
    #[error("bitcoind estimated no {sat_per_vb} sat/vB after {rounds} rounds; it last said {last}")]
    FeeEstimate {
        sat_per_vb: u64,
        rounds: u32,
        last: String,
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
    #[error("`{command}` printed {output:?}, not JSON")]
    Json {
        command: String,
        output: String,
        #[source]
        source: serde_json::Error,
    },
    #[error("another net-up or net-down holds {path}")]
    Locked { path: PathBuf },
    #[error("the LSP is stopped on purpose ({path}); just net-start lsp starts it")]
    LspStopped { path: PathBuf },
    #[error("no slot was free in {waited:?} of {cap}; docker last said: {refused}")]
    NoSlot {
        cap: usize,
        waited: Duration,
        refused: String,
    },
    #[error(
        "the network {path} names is not ready: a net-up is running or failed; just net-down clears it"
    )]
    NotReady { path: PathBuf },
    #[error("no person's network is up here ({path} is missing); just net-up starts one")]
    NotUp { path: PathBuf },
    #[error("`{command}` printed {output:?}, not an address")]
    Port { command: String, output: String },
    #[error("bitcoind refused {method} with code {code}: {message}")]
    Rpc {
        method: String,
        code: i64,
        message: String,
    },
    #[error("{action} bitcoind at {address} for {method}")]
    RpcIo {
        action: &'static str,
        method: String,
        address: SocketAddr,
        #[source]
        source: io::Error,
    },
    #[error("bitcoind answered {method} with {response:?}")]
    RpcReply { method: String, response: String },
    #[error("bitcoind refused a fee-history sample: {reply}")]
    SampleRefused { reply: String },
    #[error("running `{command}`")]
    Spawn {
        command: String,
        #[source]
        source: io::Error,
    },
    #[error("{action} {path}")]
    State {
        action: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("{path} has no valid {field}")]
    StateField { path: PathBuf, field: &'static str },
    #[error("this checkout's network has stopped ({path}); just net-up starts a fresh one")]
    Stopped { path: PathBuf },
    #[error("waited {after:?} for {what}")]
    Timeout { what: String, after: Duration },
}

/// Who a project is for: a test's is taken down when dropped, a person's outlives the
/// process that started it and is never touched by e2e-clean.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Kind {
    Person,
    Test,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Self::Person => "person",
            Self::Test => "test",
        }
    }
}

/// How the payer's payment ended.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Payment {
    Failed { reason: Option<String> },
    Succeeded,
}

/// Where a wallet finds the LSP.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Lsp {
    pub address: SocketAddr,
    pub node_id: String,
}

/// What a net-up found.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Up {
    /// Just started, for the caller to set up and then call `ready`.
    Fresh,
    Kept,
    /// Kept, with its LSP left stopped.
    LspStopped,
}

/// The compose files for a project of `kind`: tests overlay bounded tmpfs mounts over `/data`.
fn compose_files(kind: Kind) -> &'static [&'static str] {
    match kind {
        Kind::Person => &[COMPOSE],
        Kind::Test => &[COMPOSE, COMPOSE_TEST],
    }
}

/// A running regtest network of its own, in a slot.
pub struct Project {
    kind: Kind,
    name: String,
    env: Vec<(String, String)>,
    /// Where the host reaches a test's bitcoind, once asked for.
    bitcoind: OnceLock<SocketAddr>,
    // A test's slot, dropped after `Project::drop` has taken the project down; a person's
    // project holds its slot by name in its state file instead.
    slot: Option<Slot>,
}

impl Project {
    /// Starts a test's network under a name no other project has; sandboxes have their own
    /// PID namespaces, so the name takes random bits rather than a PID.
    ///
    /// # Errors
    ///
    /// images.env is missing, no slot comes free, or a service does not come up healthy.
    pub fn up() -> Result<Self, Error> {
        Self::up_with(&[])
    }

    /// Starts a test's network like [`Self::up`], adding `extra` to the compose environment.
    ///
    /// # Errors
    ///
    /// images.env is missing, no slot comes free, or a service does not come up healthy.
    pub fn up_with(extra: &[(&str, &str)]) -> Result<Self, Error> {
        Self::test(extra, &[])
    }

    /// Like [`Self::up`] with no payer, so nothing that asks the payer works on the network.
    ///
    /// # Errors
    ///
    /// As [`Self::up`].
    pub fn up_without_payer() -> Result<Self, Error> {
        let services = [Service::Bitcoind, Service::Esplora, Service::Lsp];
        Self::test(&[], &services.map(Service::name))
    }

    /// A test's network running `services`, or every service if none is named.
    fn test(extra: &[(&str, &str)], services: &[&str]) -> Result<Self, Error> {
        // Stamped once the slot is held, so time spent waiting for one does not age it.
        let slot = Slot::take(Kind::Test)?;
        let mut env = env(Kind::Test, now(), slot.name())?;
        env.extend(
            extra
                .iter()
                .map(|&(key, value)| (key.to_string(), value.to_string())),
        );
        // Made before `up`, so a failed start is still taken down on drop.
        let project = Self {
            kind: Kind::Test,
            name: random_name(),
            env,
            bitcoind: OnceLock::new(),
            slot: Some(slot),
        };
        project.start(&[], services, 3)?;
        Ok(project)
    }

    /// A person's network, which `state` follows across processes: its name and Docker first,
    /// created exclusively so two net-ups cannot both start one, then its slot and start time,
    /// then a mark once it is ready. A running one is left as it is, with the same labels, so
    /// compose recreates only what changed images replace; an LSP stopped on purpose stays so.
    ///
    /// # Errors
    ///
    /// `state` exists but its network is not intact, it or images.env cannot be read or
    /// written, no slot comes free, or a service does not come up healthy.
    pub fn person(state: &Path) -> Result<(Self, Up), Error> {
        if state.exists() {
            let saved = Saved::read(state)?;
            let project = saved.open(Needs::Intact)?;
            let (services, up): (&[Service], _) = if saved.lsp_stopped {
                (
                    &[Service::Bitcoind, Service::Esplora, Service::Payer],
                    Up::LspStopped,
                )
            } else {
                (&[], Up::Kept)
            };
            let services: Vec<&str> = services.iter().map(|service| service.name()).collect();
            project.start(&[], &services, 3)?;
            return Ok((project, up));
        }
        let name = random_name();
        let daemon = daemon_id()?;
        let fail = |action| {
            move |source| Error::State {
                action,
                path: state.to_path_buf(),
                source,
            }
        };
        fs::create_dir_all(state.parent().unwrap_or(Path::new(".")))
            .map_err(fail("creating the directory of"))?;
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(state)
            .map_err(fail("creating"))?;
        writeln!(
            file,
            "TENDER_REGTEST_PROJECT={name}\nTENDER_REGTEST_DAEMON={daemon}"
        )
        .map_err(fail("writing"))?;
        let slot = Slot::take(Kind::Person)?;
        let started = now();
        let env = env(Kind::Person, started, slot.name())?;
        writeln!(
            file,
            "TENDER_REGTEST_NETWORK={}\nTENDER_REGTEST_NETWORK_ID={}\n\
             TENDER_REGTEST_STARTED={started}",
            slot.name(),
            slot.id()
        )
        .map_err(fail("writing"))?;
        // Kept only once `state` names it, so net-down can always free it.
        slot.keep();
        let project = Self {
            kind: Kind::Person,
            name,
            env,
            bitcoind: OnceLock::new(),
            slot: None,
        };
        project.start(&[], &[], 3)?;
        Ok((project, Up::Fresh))
    }

    /// Marks the person's network `state` follows as set up.
    ///
    /// # Errors
    ///
    /// `state` cannot be written.
    pub fn ready(&self, state: &Path) -> Result<(), Error> {
        let fail = |source| Error::State {
            action: "writing",
            path: state.to_path_buf(),
            source,
        };
        let mut file = fs::OpenOptions::new()
            .append(true)
            .open(state)
            .map_err(fail)?;
        writeln!(file, "TENDER_REGTEST_READY=1").map_err(fail)
    }

    /// The person's network that `state` names, with `needs` running.
    ///
    /// # Errors
    ///
    /// `state` is missing, unreadable or incomplete, its network was made with another Docker,
    /// is not set up, has stopped or has a needed LSP stopped on purpose, or images.env is
    /// unreadable.
    pub fn open(state: &Path, needs: &[Service]) -> Result<Self, Error> {
        Saved::read(state)?.open(Needs::Services(needs))
    }

    /// The person's network that `state` names, open for a wallet, and its LSP: asked if it
    /// runs, as last recorded if it was stopped on purpose.
    ///
    /// # Errors
    ///
    /// As `open` with bitcoind and Esplora needed; or the running LSP does not answer, or the
    /// stopped one was never recorded.
    pub fn open_for_wallet(state: &Path) -> Result<(Self, Lsp), Error> {
        let needs = [Service::Bitcoind, Service::Esplora, Service::Lsp];
        match Self::open(state, &needs) {
            Err(Error::LspStopped { .. }) => {
                let saved = Saved::read(state)?;
                let project =
                    saved.open(Needs::Services(&[Service::Bitcoind, Service::Esplora]))?;
                Ok((project, saved.lsp()?))
            }
            opened => {
                let project = opened?;
                let lsp = project.lsp()?;
                Ok((project, lsp))
            }
        }
    }

    /// Records the running LSP in `state`, for while it is stopped. Call it holding `lock`.
    ///
    /// # Errors
    ///
    /// The LSP does not answer, or `state` cannot be written.
    pub fn record_lsp(&self, state: &Path) -> Result<Lsp, Error> {
        let lsp = self.lsp()?;
        record(
            state,
            &[
                (LSP_ADDRESS, Some(&lsp.address.to_string())),
                (LSP_ID, Some(&lsp.node_id)),
            ],
        )?;
        Ok(lsp)
    }

    fn lsp(&self) -> Result<Lsp, Error> {
        Ok(Lsp {
            address: self.port(Service::Lsp.name(), 9735)?,
            node_id: self.lsp_id()?,
        })
    }

    /// Kills the LSP of the person's network `state` follows, recording first that it was
    /// meant, so that no net-up takes the network for a stopped one. Call it holding `lock`.
    ///
    /// # Errors
    ///
    /// The network is not open to bitcoind commands, `state` cannot be written, or Docker fails.
    pub fn stop_lsp(state: &Path) -> Result<(), Error> {
        let project = Self::open(state, &[Service::Bitcoind])?;
        record(state, &[(LSP_STOPPED, Some("1"))])?;
        project.stop(Service::Lsp.name())
    }

    /// Starts the LSP of the person's network `state` follows and clears the record of its
    /// stop. Call it holding `lock`.
    ///
    /// # Errors
    ///
    /// The network is not open to bitcoind commands, the LSP does not come up healthy, or
    /// `state` cannot be written.
    pub fn start_lsp(state: &Path) -> Result<Self, Error> {
        let project = Self::open(state, &[Service::Bitcoind])?;
        project.start(&[], &["--no-deps", Service::Lsp.name()], 3)?;
        record(state, &[(LSP_STOPPED, None)])?;
        Ok(project)
    }

    /// Held by a net-up or net-down of the network `state` follows until dropped, so that
    /// neither takes down what another has just made.
    ///
    /// # Errors
    ///
    /// Another holds it, or its file beside `state` cannot be made.
    pub fn lock(state: &Path) -> Result<fs::File, Error> {
        let path = state.with_extension("lock");
        let fail = |action| {
            let path = path.clone();
            move |source| Error::State {
                action,
                path,
                source,
            }
        };
        fs::create_dir_all(path.parent().unwrap_or(Path::new(".")))
            .map_err(fail("creating the directory of"))?;
        let file = fs::File::create(&path).map_err(fail("creating"))?;
        match file.try_lock() {
            Ok(()) => Ok(file),
            Err(fs::TryLockError::WouldBlock) => Err(Error::Locked { path }),
            Err(fs::TryLockError::Error(source)) => Err(fail("locking")(source)),
        }
    }

    /// Takes down the network `state` names if it has stopped, and says whether it did.
    ///
    /// # Errors
    ///
    /// `state` is unreadable, its network was made with another Docker, or `take_down` fails.
    pub fn clear_stopped(state: &Path, data: &Path) -> Result<bool, Error> {
        if !state.exists() {
            return Ok(false);
        }
        match Saved::read(state)?.status(Needs::Intact)? {
            Status::Elsewhere => Err(Error::Elsewhere {
                path: state.to_path_buf(),
            }),
            Status::LspStopped | Status::Running | Status::Unfinished => Ok(false),
            Status::Stopped => Self::take_down(state, data).map(|()| true),
        }
    }

    /// Takes a person's network down for good, however far its net-up got or whatever is left
    /// of it: its containers and volumes, its slot if still its own, the wallet in `data`, and
    /// `state` last. Without a `state`, only `data` is left to remove.
    ///
    /// # Errors
    ///
    /// The network was made with another Docker, and nothing is removed; or `state` is
    /// unreadable, or docker or a removal fails, and `state` is kept for a retry.
    pub fn take_down(state: &Path, data: &Path) -> Result<(), Error> {
        let fail = |path: &Path| {
            let path = path.to_path_buf();
            move |source| Error::State {
                action: "removing",
                path,
                source,
            }
        };
        let saved = state.exists().then(|| Saved::read(state)).transpose()?;
        if let Some(saved) = &saved {
            if saved.status(Needs::Intact)? == Status::Elsewhere {
                return Err(Error::Elsewhere {
                    path: state.to_path_buf(),
                });
            }
            match saved.project() {
                // A net-up that got no further than its name started nothing.
                Err(Error::StateField { .. }) => {}
                project => project?.down().map(drop)?,
            }
            // By ID, so a later network under the same name is left alone.
            if let Some(id) = &saved.network_id {
                let line = format!("docker network rm {id}");
                match run(Command::new("docker").args(["network", "rm", id]), &line) {
                    Err(Error::Failed { stderr, .. }) if stderr.contains("not found") => {}
                    removed => removed.map(drop)?,
                }
            }
        }
        if data.exists() {
            fs::remove_dir_all(data).map_err(fail(data))?;
        }
        if saved.is_some() {
            fs::remove_file(state).map_err(fail(state))?;
        }
        Ok(())
    }

    /// The LSP's node ID.
    ///
    /// # Errors
    ///
    /// The LSP does not answer with one.
    pub fn lsp_id(&self) -> Result<String, Error> {
        let info = self.node("lsp", &["get-node-info"])?;
        info.get("node_id")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .ok_or(Error::Field {
                command: "lsp get-node-info".to_string(),
                field: "node_id",
            })
    }

    /// Funds both nodes and opens the payer's announced channel to the LSP, through which the
    /// payer pays the wallet and the wallet pays it, then waits for the channel to be usable
    /// and in the LSP's graph both ways.
    ///
    /// # Errors
    ///
    /// A command fails, or a step does not happen within a minute.
    pub fn connect_payer(&self, lsp_id: &str) -> Result<(), Error> {
        self.open_payer_channel(lsp_id, &["--announce-channel"])?;
        // LDK announces a channel at 6 confirmations and drops invoice route hints at 7.
        self.mine(7)?;
        let scid = self.usable_payer_channel()?;
        until(
            "the payer's channel in the LSP's graph",
            Duration::from_secs(60),
            || self.in_lsp_graph(scid),
        )
    }

    /// As [`Self::connect_payer`] with an unannounced channel: the payer can pay the wallet
    /// over it, but no snapshot holds it, so the wallet cannot route to the payer on one.
    ///
    /// # Errors
    ///
    /// A command fails, or a step does not happen within a minute.
    pub fn connect_payer_direct(&self, lsp_id: &str) -> Result<(), Error> {
        self.open_payer_channel(lsp_id, &[])?;
        self.mine(6)?;
        self.usable_payer_channel().map(drop)
    }

    /// Funds both nodes and broadcasts the payer's channel to the LSP, opened with `flags`.
    fn open_payer_channel(&self, lsp_id: &str, flags: &[&str]) -> Result<(), Error> {
        let wait = Duration::from_secs(60);
        // Ten coins: a splice spends only confirmed ones, so with one a second waits for a block.
        let funds = std::iter::repeat_n(("lsp", 1_000_000), 10)
            .chain([("payer", 3_000_000)])
            .map(|(node, sats)| Ok((self.onchain_address(node)?, sats)))
            .collect::<Result<Vec<_>, Error>>()?;
        self.send_many(&funds)?;
        self.mine(1)?;
        until("both nodes to see their funds", wait, || {
            let funded = |node| {
                self.node(node, &["get-balances"]).map(|balances| {
                    balances
                        .get("spendable_onchain_balance_sats")
                        .and_then(Value::as_u64)
                        > Some(0)
                })
            };
            Ok(funded("lsp")? && funded("payer")?)
        })?;
        let open = ["open-channel", lsp_id, "lsp:9735", "1000000sat"];
        self.node("payer", &[&open[..], flags].concat())?;
        until("the payer's funding transaction", wait, || {
            Ok(self.mempool_size()? > 0)
        })
    }

    /// Waits for the payer's channel to be usable and returns its short channel ID.
    fn usable_payer_channel(&self) -> Result<u64, Error> {
        let mut scid = None;
        until(
            "the payer's channel to be usable",
            Duration::from_secs(60),
            || {
                let channels = self.node("payer", &["list-channels"])?;
                scid = channels
                    .get("channels")
                    .and_then(Value::as_array)
                    .and_then(|all| {
                        all.iter()
                            .filter(|channel| {
                                channel.get("is_usable").and_then(Value::as_bool) == Some(true)
                            })
                            .find_map(|channel| {
                                channel.get("short_channel_id").and_then(Value::as_u64)
                            })
                    });
                Ok(scid.is_some())
            },
        )?;
        scid.ok_or(Error::Field {
            command: "payer list-channels".to_string(),
            field: "short_channel_id",
        })
    }

    /// Whether the LSP's graph holds channel `scid` with an update in each direction.
    fn in_lsp_graph(&self, scid: u64) -> Result<bool, Error> {
        let listed = self.node("lsp", &["graph-list-channels"])?;
        let known = listed
            .get("short_channel_ids")
            .and_then(Value::as_array)
            .is_some_and(|ids| ids.iter().any(|id| id.as_u64() == Some(scid)));
        if !known {
            return Ok(false);
        }
        let graph = self.node("lsp", &["graph-get-channel", &scid.to_string()])?;
        let updated = |direction| graph.pointer(direction).is_some_and(Value::is_object);
        Ok(updated("/channel/one_to_two") && updated("/channel/two_to_one"))
    }

    /// Starts the snapshot server afresh on the LSP's gossip and waits for its first snapshot.
    /// It snapshots once its peer's gossip settles and then every three hours, so it starts
    /// once the payer's channel is in the LSP's graph both ways: after `connect_payer`.
    ///
    /// # Errors
    ///
    /// The server does not come up healthy.
    pub fn serve_gossip(&self, lsp_id: &str) -> Result<(), Error> {
        let peer = format!("{lsp_id}@lsp:9735");
        // The server resolves its peer's address once, so a recreated LSP needs a new one.
        let args = ["--no-deps", "--force-recreate", "rgs"];
        self.start(&[("TENDER_RGS_PEER", &peer)], &args, 3)
    }

    /// How many transactions bitcoind's mempool holds.
    ///
    /// # Errors
    ///
    /// The bitcoind call fails, or its answer has no size.
    pub fn mempool_size(&self) -> Result<u64, Error> {
        let output = self.rpc_raw(
            Endpoint::Node,
            "getmempoolinfo",
            &Params::Positional(Vec::new()),
        )?;
        let command = "getmempoolinfo".to_string();
        let info: Value = serde_json::from_str(&output).map_err(|source| Error::Json {
            command: command.clone(),
            output,
            source,
        })?;
        info.get("size")
            .and_then(Value::as_u64)
            .ok_or(Error::Field {
                command,
                field: "size",
            })
    }

    /// Runs `up` with `args` and `env` added. Docker can publish a port that another
    /// project's start takes first; the start is then refused as "address already in use",
    /// and run again. The running services keep the slot held meanwhile.
    fn start(&self, env: &[(&str, &str)], args: &[&str], tries: u32) -> Result<(), Error> {
        let up = [&["up", "--wait", "--quiet-pull"][..], args].concat();
        match self.compose_with(env, &up) {
            Err(Error::Failed { stderr, .. })
                if tries > 1 && stderr.contains("address already in use") =>
            {
                self.start(env, args, tries - 1)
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

    /// Asks bitcoind and returns its result's JSON, amounts with the decimals it wrote. A test's
    /// network is asked over RPC; a person's publishes no RPC port and runs bitcoin-cli, which
    /// prints a string result bare.
    ///
    /// # Errors
    ///
    /// bitcoind refuses, or cannot be asked.
    pub fn rpc_raw(
        &self,
        endpoint: Endpoint,
        method: &str,
        params: &Params,
    ) -> Result<String, Error> {
        match self.kind {
            Kind::Person => {
                let args = rpc::cli_args(endpoint, method, params);
                self.bitcoin_cli(&args.iter().map(String::as_str).collect::<Vec<_>>())
            }
            Kind::Test => rpc::call(self.bitcoind()?, endpoint, method, params),
        }
    }

    /// Asks bitcoind for a result that is a string, such as an address or a hash.
    ///
    /// # Errors
    ///
    /// As `rpc_raw`, or the result is not a string.
    pub fn rpc_str(
        &self,
        endpoint: Endpoint,
        method: &str,
        params: &Params,
    ) -> Result<String, Error> {
        let result = self.rpc_raw(endpoint, method, params)?;
        match self.kind {
            Kind::Person => Ok(result),
            Kind::Test => rpc::unquoted(method, result),
        }
    }

    fn bitcoind(&self) -> Result<SocketAddr, Error> {
        if let Some(address) = self.bitcoind.get() {
            return Ok(*address);
        }
        let address = self.port(Service::Bitcoind.name(), 18443)?;
        Ok(*self.bitcoind.get_or_init(|| address))
    }

    /// Runs ldk-server-cli against `node` (lsp or payer) and returns its JSON answer.
    ///
    /// # Errors
    ///
    /// The command fails or does not print JSON.
    pub fn node(&self, node: &str, args: &[&str]) -> Result<Value, Error> {
        let (mut command, line) = self.node_command(node, args);
        let output = run(&mut command, &line)?;
        serde_json::from_str(&output).map_err(|source| Error::Json {
            command: format!("{node} {}", args.join(" ")),
            output,
            source,
        })
    }

    /// Has the payer pay the BOLT11 `invoice` and waits up to a minute for how it ends.
    ///
    /// # Errors
    ///
    /// The payer refuses the invoice, or the payment has not ended within the minute.
    pub fn pay(&self, invoice: &str) -> Result<Payment, Error> {
        // Only the event `--wait` prints carries the reason: LDK Node does not store it.
        let pay = ["pay", invoice, "--wait", "--wait-timeout", "60"];
        let (mut command, line) = self.node_command("payer", &pay);
        let output = output(&mut command, &line)?;
        // ldk-server-cli exits 2 for a failed payment, and for a usage error, which prints no
        // event (`ldk-server-cli/src/event_wait.rs` at 3c4a656).
        match (
            output.status.code(),
            serde_json::from_slice::<Value>(&output.stdout),
        ) {
            (Some(2), Ok(event)) => Ok(Payment::Failed {
                reason: event
                    .get("reason")
                    .and_then(Value::as_str)
                    .map(ToString::to_string),
            }),
            _ => succeeded(&output, line).map(|_| Payment::Succeeded),
        }
    }

    /// Kills `service`'s container, which stays down.
    ///
    /// # Errors
    ///
    /// Docker fails.
    pub fn stop(&self, service: &str) -> Result<(), Error> {
        self.compose(&["stop", "-t", "0", service]).map(drop)
    }

    /// Mines `blocks` to the harness's own wallet.
    ///
    /// # Errors
    ///
    /// The bitcoind call fails.
    pub fn mine(&self, blocks: u32) -> Result<(), Error> {
        let address = self.new_address()?;
        self.rpc_raw(
            Endpoint::Node,
            "generatetoaddress",
            &Params::Positional(vec![json!(blocks), json!(address)]),
        )
        .map(drop)
    }

    /// Makes the harness's wallet and matures coinbase for it, then waits for the Esplora server
    /// to serve bitcoind's tip: the mined blocks take bitcoind out of initial block download,
    /// which the server waits out before it serves at all.
    ///
    /// # Errors
    ///
    /// The bitcoind call fails, or the server does not catch up within a minute.
    pub fn bootstrap(&self) -> Result<(), Error> {
        // Loaded again if bitcoind restarts, for the miner and a person's sends.
        let wallet = Params::Named(vec![
            ("wallet_name", json!("harness")),
            ("load_on_startup", json!(true)),
        ]);
        self.rpc_raw(Endpoint::Node, "createwallet", &wallet)?;
        self.mine(101)?;
        let tip = self.rpc_raw(
            Endpoint::Node,
            "getblockcount",
            &Params::Positional(Vec::new()),
        )?;
        self.esplora_at(&tip)
    }

    /// Waits until the Esplora server serves the block at height `tip` as its last.
    fn esplora_at(&self, tip: &str) -> Result<(), Error> {
        let esplora = self.port("esplora", 3002)?;
        until(
            "the Esplora server to serve bitcoind's tip",
            Duration::from_secs(60),
            || Ok(esplora_height(esplora).is_some_and(|height| height.to_string() == tip)),
        )
    }

    /// Builds bitcoind a fee history all at `sat_per_vb` until its 6 and 12-block estimates, which
    /// the Esplora server serves, are exactly that rate.
    ///
    /// Call it before anything reads the Esplora server's `/fee-estimates`: electrs caches that
    /// map, an empty one included, for 60 s (`src/new_index/query.rs:27` at `a5e1bd6ed`).
    ///
    /// # Errors
    ///
    /// The bitcoind call fails, or the estimate is not `sat_per_vb` after 6 rounds.
    pub fn settle_fee_estimate(&self, sat_per_vb: u64) -> Result<(), Error> {
        const SENDS: usize = 10;
        const ROUNDS: u32 = 6;
        // Confirmed coins for the rounds' minconf-1 sends: bitcoind counts no transaction with a
        // mempool parent toward its estimate (`src/validation.cpp:1306-1307` at v32.1).
        self.send_at_exact_rate(SENDS, 50_000_000, sat_per_vb)?;
        self.mine(1)?;
        let round = || {
            (0..SENDS).try_for_each(|_| self.send_at_exact_rate(1, 100_000, sat_per_vb))?;
            self.mine(1)?;
            [6, 12]
                .into_iter()
                .map(|target| {
                    self.rpc_raw(
                        Endpoint::Node,
                        "estimatesmartfee",
                        &Params::Positional(vec![
                            json!(target),
                            json!("economical"),
                            json!({"fee_rate_estimator": "block_policy"}),
                        ]),
                    )
                })
                .collect::<Result<Vec<_>, _>>()
        };
        let want = sat_per_vb.checked_mul(1_000);
        let settled = (0..ROUNDS).try_fold(String::new(), |_, _| match round() {
            Err(err) => ControlFlow::Break(Err(err)),
            Ok(replies) => match replies
                .into_iter()
                .find(|reply| want.is_none() || btc_in_sats(reply, "feerate") != want)
            {
                None => ControlFlow::Break(Ok(())),
                Some(unsettled) => ControlFlow::Continue(unsettled),
            },
        });
        match settled {
            ControlFlow::Break(result) => result,
            ControlFlow::Continue(last) => Err(Error::FeeEstimate {
                sat_per_vb,
                rounds: ROUNDS,
                last,
            }),
        }
    }

    /// Sends `sats` from the harness wallet to each of `outputs` fresh addresses at exactly
    /// `sat_per_vb`, rebuilding a send that signs shorter than bitcoind priced it
    /// (`src/wallet/spend.cpp:1330-1353` at v32.1).
    ///
    /// # Errors
    ///
    /// The bitcoind call fails, bitcoind refuses a build, or no build in 10 pays exactly
    /// `sat_per_vb`.
    fn send_at_exact_rate(&self, outputs: usize, sats: u64, sat_per_vb: u64) -> Result<(), Error> {
        const ATTEMPTS: u32 = 10;
        let node =
            |method, params| self.rpc_raw(Endpoint::Node, method, &Params::Positional(params));
        let json_of = |command: &str, output: String| {
            serde_json::from_str::<Value>(&output).map_err(|source| Error::Json {
                command: command.to_string(),
                output,
                source,
            })
        };
        let attempt = || -> Result<Option<String>, Error> {
            let to = (0..outputs)
                .map(|_| {
                    self.new_address()
                        .map(|address| json!({ address: btc(sats) }))
                })
                .collect::<Result<Vec<_>, _>>()?;
            let send = Params::Named(vec![
                ("outputs", Value::Array(to)),
                ("fee_rate", json!(sat_per_vb)),
                (
                    "options",
                    json!({"add_to_wallet": false, "lock_unspents": true, "minconf": 1}),
                ),
            ]);
            let built = json_of("send", self.rpc_raw(Endpoint::Wallet, "send", &send)?)?;
            let hex = built
                .get("hex")
                .and_then(Value::as_str)
                .ok_or(Error::Field {
                    command: "send".to_string(),
                    field: "hex",
                })?;
            let accepted = node("testmempoolaccept", vec![json!([hex])])?;
            if pays_exactly(&accepted, sat_per_vb)? {
                return node("sendrawtransaction", vec![json!(hex)]).map(|_| None);
            }
            let inputs = spent_outpoints(&node("decoderawtransaction", vec![json!(hex)])?)?;
            let unlock = Params::Named(vec![("unlock", json!(true)), ("transactions", inputs)]);
            self.rpc_raw(Endpoint::Wallet, "lockunspent", &unlock)?;
            Ok(Some(accepted))
        };
        let sent = (0..ATTEMPTS).try_fold(String::new(), |_, _| match attempt() {
            Err(err) => ControlFlow::Break(Err(err)),
            Ok(None) => ControlFlow::Break(Ok(())),
            Ok(Some(accepted)) => ControlFlow::Continue(accepted),
        });
        match sent {
            ControlFlow::Break(result) => result,
            ControlFlow::Continue(last) => Err(Error::ExactFeeRate {
                sat_per_vb,
                attempts: ATTEMPTS,
                last,
            }),
        }
    }

    /// Sends `sats` from the harness wallet to `address` and returns the transaction ID.
    ///
    /// # Errors
    ///
    /// The bitcoind call fails.
    pub fn send_to_address(&self, address: &str, sats: u64) -> Result<String, Error> {
        self.rpc_str(
            Endpoint::Wallet,
            "sendtoaddress",
            &Params::Positional(vec![json!(address), json!(btc(sats))]),
        )
    }

    /// Pays each address of `outputs` its satoshis in one transaction from the harness wallet.
    fn send_many(&self, outputs: &[(String, u64)]) -> Result<(), Error> {
        let amounts = outputs
            .iter()
            .map(|(address, sats)| (address.clone(), json!(btc(*sats))))
            .collect();
        let amounts = Params::Named(vec![("amounts", Value::Object(amounts))]);
        self.rpc_raw(Endpoint::Wallet, "sendmany", &amounts)
            .map(drop)
    }

    fn new_address(&self) -> Result<String, Error> {
        self.rpc_str(
            Endpoint::Wallet,
            "getnewaddress",
            &Params::Positional(Vec::new()),
        )
    }

    fn onchain_address(&self, node: &str) -> Result<String, Error> {
        let receive = self.node(node, &["onchain-receive"])?;
        receive
            .get("address")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .ok_or(Error::Field {
                command: format!("{node} onchain-receive"),
                field: "address",
            })
    }

    /// Sends `node` `sats` on chain and confirms them.
    ///
    /// # Errors
    ///
    /// A command fails, or the node gives no address.
    pub fn fund(&self, node: &str, sats: u64) -> Result<(), Error> {
        self.send_to_address(&self.onchain_address(node)?, sats)?;
        self.mine(6)
    }

    /// Has the miner make a block every `every` seconds, or removes it. It mines to the
    /// harness's wallet, so call it after `bootstrap`.
    ///
    /// # Errors
    ///
    /// Docker fails.
    pub fn mine_every(&self, every: Option<NonZeroU32>) -> Result<(), Error> {
        match every {
            None => self
                .compose(&["rm", "--stop", "--force", "miner"])
                .map(drop),
            Some(seconds) => self.start(
                &[("TENDER_MINE_EVERY", &seconds.to_string())],
                &["--no-deps", "miner"],
                1,
            ),
        }
    }

    /// Removes the project's containers and volumes. With the compose file, `down` leaves out the
    /// services of a profile that is not active, the RGS server's among them.
    fn down(&self) -> Result<String, Error> {
        self.compose_with(
            &[("COMPOSE_PROFILES", "*")],
            &["down", "-v", "--remove-orphans", "-t", "0"],
        )
    }

    /// The `docker exec` that runs ldk-server-cli against `node`, and the line that shows it.
    fn node_command(&self, node: &str, args: &[&str]) -> (Command, String) {
        let exec = node_exec(&self.name, node, args);
        let line = format!("docker {}", exec.join(" "));
        let mut command = Command::new("docker");
        command.args(exec);
        (command, line)
    }

    fn compose(&self, args: &[&str]) -> Result<String, Error> {
        self.compose_with(&[], args)
    }

    fn compose_with(&self, env: &[(&str, &str)], args: &[&str]) -> Result<String, Error> {
        let (mut command, line) = self.compose_command(env, args);
        run(&mut command, &line)
    }

    /// The compose call for `args` with `env` added, and the line that shows it.
    fn compose_command(&self, env: &[(&str, &str)], args: &[&str]) -> (Command, String) {
        let mut command = Command::new("docker");
        command.arg("compose");
        for file in compose_files(self.kind) {
            command.args(["-f", file]);
        }
        command
            .args(["-p", &self.name])
            .args(args)
            .envs(self.env.clone())
            .envs(env.iter().copied());
        let env: String = env
            .iter()
            .flat_map(|&(key, value)| [key, "=", value, " "])
            .collect();
        let line = format!("{env}docker compose -p {} {}", self.name, args.join(" "));
        (command, line)
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        if self.slot.is_none() {
            return;
        }
        if let Err(error) = self.down() {
            // Past libtest's capture, which keeps eprintln! from a test that passed.
            let _ = writeln!(
                io::stderr(),
                "taking down {name} failed; docker compose -p {name} down -v --remove-orphans removes it: {error}",
                name = self.name,
            );
        }
    }
}

/// What a person's network's state file holds, as far as its net-up got.
struct Saved {
    path: PathBuf,
    name: Option<String>,
    daemon: Option<String>,
    network: Option<String>,
    network_id: Option<String>,
    started: Option<u64>,
    lsp_address: Option<SocketAddr>,
    lsp_id: Option<String>,
    lsp_stopped: bool,
    ready: bool,
}

impl Saved {
    fn read(path: &Path) -> Result<Self, Error> {
        if !path.exists() {
            return Err(Error::NotUp {
                path: path.to_path_buf(),
            });
        }
        let text = fs::read_to_string(path).map_err(|source| Error::State {
            action: "reading",
            path: path.to_path_buf(),
            source,
        })?;
        Ok(Self::parse(path, &text))
    }

    fn parse(path: &Path, text: &str) -> Self {
        let lines: Vec<_> = env_lines(text).collect();
        let get = |key: &str| lines.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone());
        Self {
            path: path.to_path_buf(),
            name: get("TENDER_REGTEST_PROJECT"),
            daemon: get("TENDER_REGTEST_DAEMON"),
            network: get("TENDER_REGTEST_NETWORK"),
            network_id: get("TENDER_REGTEST_NETWORK_ID"),
            started: get("TENDER_REGTEST_STARTED").and_then(|v| v.parse().ok()),
            lsp_address: get(LSP_ADDRESS).and_then(|v| v.parse().ok()),
            lsp_id: get(LSP_ID),
            lsp_stopped: get(LSP_STOPPED).is_some(),
            ready: get("TENDER_REGTEST_READY").is_some(),
        }
    }

    /// The LSP as last recorded.
    fn lsp(&self) -> Result<Lsp, Error> {
        let missing = |field| Error::StateField {
            path: self.path.clone(),
            field,
        };
        Ok(Lsp {
            address: self.lsp_address.ok_or_else(|| missing(LSP_ADDRESS))?,
            node_id: self.lsp_id.clone().ok_or_else(|| missing(LSP_ID))?,
        })
    }

    fn open(&self, needs: Needs) -> Result<Project, Error> {
        let path = self.path.clone();
        match self.status(needs)? {
            Status::Elsewhere => Err(Error::Elsewhere { path }),
            Status::LspStopped => Err(Error::LspStopped { path }),
            Status::Running => self.project(),
            Status::Stopped => Err(Error::Stopped { path }),
            Status::Unfinished => Err(Error::NotReady { path }),
        }
    }

    /// Asks Docker about the network, and only if it is the Docker that made it.
    fn status(&self, needs: Needs) -> Result<Status, Error> {
        let recorded = Recorded {
            daemon: self.daemon.as_deref(),
            lsp_stopped: self.lsp_stopped,
            network: self.network_id.as_deref(),
            ready: self.ready,
        };
        let daemon = daemon_id()?;
        let ours = self.daemon.as_ref() == Some(&daemon);
        let network = match &self.network {
            Some(name) if ours => network_id(name)?,
            _ => None,
        };
        let running = match &self.name {
            Some(name) if ours => running_services(name)?,
            _ => Vec::new(),
        };
        Ok(status(
            &recorded,
            &Seen {
                daemon,
                network,
                running,
            },
            needs,
        ))
    }

    fn project(&self) -> Result<Project, Error> {
        let missing = |field| Error::StateField {
            path: self.path.clone(),
            field,
        };
        let name = self
            .name
            .clone()
            .ok_or_else(|| missing("TENDER_REGTEST_PROJECT"))?;
        let network = self
            .network
            .as_ref()
            .ok_or_else(|| missing("TENDER_REGTEST_NETWORK"))?;
        let started = self
            .started
            .ok_or_else(|| missing("TENDER_REGTEST_STARTED"))?;
        Ok(Project {
            kind: Kind::Person,
            name,
            env: env(Kind::Person, started, network)?,
            bitcoind: OnceLock::new(),
            slot: None,
        })
    }
}

/// `state`'s text with each of `entries` set to its value, or removed.
fn with_entries(state: &str, entries: &[(&str, Option<&str>)]) -> String {
    let kept = state.lines().filter(|line| {
        line.split_once('=')
            .is_none_or(|(key, _)| entries.iter().all(|&(set, _)| set != key))
    });
    let set = entries
        .iter()
        .filter_map(|&(key, value)| value.map(|value| format!("{key}={value}")));
    kept.map(str::to_string)
        .chain(set)
        .map(|line| line + "\n")
        .collect()
}

fn record(state: &Path, entries: &[(&str, Option<&str>)]) -> Result<(), Error> {
    let fail = |action| {
        move |source| Error::State {
            action,
            path: state.to_path_buf(),
            source,
        }
    };
    let text = fs::read_to_string(state).map_err(fail("reading"))?;
    // Renamed over `state`: a write cut short in place would lose the network's name.
    let next = state.with_extension("next");
    fs::write(&next, with_entries(&text, entries)).map_err(fail("writing"))?;
    fs::rename(&next, state).map_err(fail("replacing"))
}

/// The compose file's variables for a project of `kind` in `network`, started at `started`.
fn env(kind: Kind, started: u64, network: &str) -> Result<Vec<(String, String)>, Error> {
    let images = fs::read_to_string(IMAGES).map_err(|source| Error::Images {
        path: PathBuf::from(IMAGES),
        source,
    })?;
    Ok(env_lines(&images)
        .chain([
            ("TENDER_REGTEST".to_string(), kind.label().to_string()),
            ("TENDER_REGTEST_STARTED".to_string(), started.to_string()),
            ("TENDER_REGTEST_NETWORK".to_string(), network.to_string()),
        ])
        .collect())
}

fn docker(args: &[&str]) -> Result<String, Error> {
    run(
        Command::new("docker").args(args),
        &format!("docker {}", args.join(" ")),
    )
}

/// The ID of the Docker engine the CLI talks to, which stays across restarts: it is kept in
/// the data directory (moby `daemon/id.go` at docker-v29.10.1).
fn daemon_id() -> Result<String, Error> {
    let args = ["info", "--format", "{{.ID}}"];
    let id = docker(&args)?.trim().to_string();
    if id.is_empty() {
        return Err(Error::Field {
            command: format!("docker {}", args.join(" ")),
            field: "ID",
        });
    }
    Ok(id)
}

/// The ID of the network called `name`, if there is one.
fn network_id(name: &str) -> Result<Option<String>, Error> {
    let listed = docker(&[
        "network",
        "ls",
        "--no-trunc",
        "--format",
        "{{.ID}} {{.Name}}",
    ])?;
    Ok(listed
        .lines()
        .filter_map(|line| line.split_once(' '))
        .find(|(_, listed)| *listed == name)
        .map(|(id, _)| id.to_string()))
}

/// The services of compose project `name` that have a running container.
fn running_services(name: &str) -> Result<Vec<String>, Error> {
    let project = format!("label=com.docker.compose.project={name}");
    let listed = docker(&[
        "ps",
        "--filter",
        &project,
        "--filter",
        "status=running",
        "--format",
        r#"{{.Label "com.docker.compose.service"}}"#,
    ])?;
    Ok(listed.lines().map(str::to_string).collect())
}

fn random_name() -> String {
    format!(
        "tender-regtest-{:016x}",
        RandomState::new().build_hasher().finish()
    )
}

/// The `docker` arguments that run ldk-server-cli against `node` of compose project `project`.
fn node_exec(project: &str, node: &str, args: &[&str]) -> Vec<String> {
    // Compose names a service's single container `<project>-<service>-1`.
    let container = format!("{project}-{node}-1");
    // The CLI defaults to the config's 0.0.0.0, which the certificate does not name.
    [
        "exec",
        "-i",
        &container,
        "ldk-server-cli",
        "-c",
        "/config.toml",
        "-b",
        "localhost:3536",
    ]
    .iter()
    .chain(args)
    .map(ToString::to_string)
    .collect()
}

/// `sats` as the BTC amount bitcoind reads, with its 8 decimals.
fn btc(sats: u64) -> String {
    format!("{}.{:08}", sats / 100_000_000, sats % 100_000_000)
}

/// Runs `command`, which `line` shows, and returns what it printed.
fn run(command: &mut Command, line: &str) -> Result<String, Error> {
    succeeded(&output(command, line)?, line.to_string())
}

fn output(command: &mut Command, line: &str) -> Result<Output, Error> {
    command.output().map_err(|source| Error::Spawn {
        command: line.to_string(),
        source,
    })
}

/// What `command` printed, if it succeeded.
fn succeeded(output: &Output, command: String) -> Result<String, Error> {
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    } else {
        Err(Error::Failed {
            command,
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

/// The tip the Esplora server at `address` serves, if it answers.
fn esplora_height(address: SocketAddr) -> Option<u64> {
    let mut stream = TcpStream::connect_timeout(&address, Duration::from_secs(2)).ok()?;
    stream.set_read_timeout(Some(Duration::from_secs(2))).ok()?;
    write!(
        stream,
        "GET /blocks/tip/height HTTP/1.0\r\nHost: {address}\r\n\r\n"
    )
    .ok()?;
    let mut response = String::new();
    io::Read::read_to_string(&mut stream, &mut response).ok()?;
    ok_body(&response)?.trim().parse().ok()
}

/// The body of an HTTP response whose status is 200.
fn ok_body(response: &str) -> Option<&str> {
    let (head, body) = response.split_once("\r\n\r\n")?;
    (head.split_whitespace().nth(1) == Some("200")).then_some(body)
}

/// images.env's `KEY=value` lines.
fn env_lines(images: &str) -> impl Iterator<Item = (String, String)> + '_ {
    images
        .lines()
        .filter_map(|line| line.split_once('='))
        .map(|(key, value)| (key.to_string(), value.to_string()))
}

/// Whether the transaction `testmempoolaccept`'s `reply` accepts pays a base fee of exactly its
/// vsize at `sat_per_vb`.
///
/// # Errors
///
/// The reply is not JSON, refuses the transaction, or lacks its vsize or base fee.
fn pays_exactly(reply: &str, sat_per_vb: u64) -> Result<bool, Error> {
    const COMMAND: &str = "testmempoolaccept";
    let parsed: Value = serde_json::from_str(reply).map_err(|source| Error::Json {
        command: COMMAND.to_string(),
        output: reply.to_string(),
        source,
    })?;
    let accepted = parsed.get(0);
    if accepted.and_then(|tx| tx.get("allowed")) != Some(&Value::Bool(true)) {
        return Err(Error::SampleRefused {
            reply: reply.to_string(),
        });
    }
    let field = |field| Error::Field {
        command: COMMAND.to_string(),
        field,
    };
    let vsize = accepted
        .and_then(|tx| tx.get("vsize"))
        .and_then(Value::as_u64)
        .ok_or_else(|| field("vsize"))?;
    let fee = btc_in_sats(reply, "base").ok_or_else(|| field("fees.base"))?;
    Ok(vsize.checked_mul(sat_per_vb) == Some(fee))
}

/// The outpoints the transaction `decoderawtransaction`'s `reply` spends, as `lockunspent` takes
/// them.
///
/// # Errors
///
/// The reply is not JSON, or lacks the inputs or an input's txid or vout.
fn spent_outpoints(reply: &str) -> Result<Value, Error> {
    const COMMAND: &str = "decoderawtransaction";
    let parsed: Value = serde_json::from_str(reply).map_err(|source| Error::Json {
        command: COMMAND.to_string(),
        output: reply.to_string(),
        source,
    })?;
    let field = |field| Error::Field {
        command: COMMAND.to_string(),
        field,
    };
    parsed
        .get("vin")
        .and_then(Value::as_array)
        .ok_or_else(|| field("vin"))?
        .iter()
        .map(|input| match (input.get("txid"), input.get("vout")) {
            (Some(txid), Some(vout)) => Ok(serde_json::json!({"txid": txid, "vout": vout})),
            (None, _) => Err(field("txid")),
            (Some(_), None) => Err(field("vout")),
        })
        .collect()
}

/// The amount bitcoind prints for `key` in `reply`, in BTC (or BTC/kvB) with 8 decimals, in
/// sat (or sat/kvB).
fn btc_in_sats(reply: &str, key: &str) -> Option<u64> {
    let (_, rest) = reply.split_once(&format!("\"{key}\":"))?;
    let number = rest
        .trim_start()
        .split(|c: char| c == ',' || c == '}' || c.is_whitespace())
        .next()?;
    let (whole, fraction) = number.split_once('.')?;
    if fraction.len() != 8 {
        return None;
    }
    whole
        .parse::<u64>()
        .ok()?
        .checked_mul(100_000_000)?
        .checked_add(fraction.parse().ok()?)
}

/// `docker compose port`'s answer, such as `127.0.0.1:32768`.
fn parse_port(output: &str) -> Option<SocketAddr> {
    output.trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ok_body_is_the_body_of_a_200_only() {
        assert_eq!(ok_body("HTTP/1.0 200 OK\r\nA: b\r\n\r\n101"), Some("101"));
        assert_eq!(
            ok_body("HTTP/1.1 503 Service Unavailable\r\n\r\nsyncing"),
            None
        );
        assert_eq!(ok_body("HTTP/1.1 200 OK"), None);
    }

    #[test]
    fn images_env_gives_each_image_its_tag() {
        let images = "BITCOIND_IMAGE=tender-regtest-bitcoind:abc\nESPLORA_IMAGE=e:1\n";
        let env: Vec<_> = env_lines(images).collect();
        assert_eq!(
            env[0],
            (
                "BITCOIND_IMAGE".to_string(),
                "tender-regtest-bitcoind:abc".to_string()
            )
        );
        assert_eq!(env.len(), 2);
    }

    #[test]
    fn a_fee_rate_estimate_is_read_in_sat_per_kvb() {
        let sat_per_kvb = |reply| btc_in_sats(reply, "feerate");
        assert_eq!(
            sat_per_kvb("{\n  \"feerate\": 0.00005000,\n  \"blocks\": 7\n}"),
            Some(5_000)
        );
        assert_eq!(sat_per_kvb(r#"{"feerate": 1.00000001}"#), Some(100_000_001));
        assert_eq!(
            sat_per_kvb(
                "{\n  \"errors\": [\n    \"Insufficient data or no feerate found\"\n  ],\n  \"blocks\": 7\n}"
            ),
            None
        );
        assert_eq!(sat_per_kvb(r#"{"feerate": 0.0001}"#), None);
    }

    #[test]
    fn a_sample_pays_exactly_its_rate_only_at_its_signed_vsize() {
        let accepted = |vsize: u64, base: &str| {
            format!(r#"[{{"allowed": true, "vsize": {vsize}, "fees": {{"base": {base}}}}}]"#)
        };
        assert!(matches!(
            pays_exactly(&accepted(141, "0.00000705"), 5),
            Ok(true)
        ));
        assert!(matches!(
            pays_exactly(&accepted(140, "0.00000705"), 5),
            Ok(false)
        ));
        assert!(matches!(
            pays_exactly(
                r#"[{"allowed": false, "reject-reason": "txn-mempool-conflict"}]"#,
                5
            ),
            Err(Error::SampleRefused { .. })
        ));
        assert!(matches!(
            pays_exactly("error: no such transaction", 5),
            Err(Error::Json { .. })
        ));
        assert!(matches!(
            pays_exactly(r#"[{"allowed": true, "vsize": 141}]"#, 5),
            Err(Error::Field {
                field: "fees.base",
                ..
            })
        ));
    }

    #[test]
    fn a_decoded_sample_gives_its_outpoints_or_fails_at_once() {
        assert_eq!(
            spent_outpoints(r#"{"vin": [{"txid": "ab", "vout": 1, "sequence": 0}]}"#).ok(),
            Some(serde_json::json!([{"txid": "ab", "vout": 1}]))
        );
        assert!(matches!(
            spent_outpoints(r#"{"txid": "cd"}"#),
            Err(Error::Field { field: "vin", .. })
        ));
        assert!(matches!(
            spent_outpoints(r#"{"vin": [{"txid": "ab"}]}"#),
            Err(Error::Field { field: "vout", .. })
        ));
        assert!(matches!(
            spent_outpoints(r#"{"vin": [{"vout": 1}]}"#),
            Err(Error::Field { field: "txid", .. })
        ));
        assert!(matches!(
            spent_outpoints("error: TX decode failed"),
            Err(Error::Json { .. })
        ));
    }

    #[test]
    fn a_recorded_lsp_stop_is_read_back_and_cleared_by_a_start() {
        let state = "TENDER_REGTEST_PROJECT=p\nTENDER_REGTEST_READY=1\n";
        let stopped = with_entries(state, &[(LSP_STOPPED, Some("1"))]);
        assert!(Saved::parse(Path::new("net.env"), &stopped).lsp_stopped);
        assert_eq!(with_entries(&stopped, &[(LSP_STOPPED, Some("1"))]), stopped);
        let started = with_entries(&stopped, &[(LSP_STOPPED, None)]);
        assert_eq!(started, state);
        assert!(!Saved::parse(Path::new("net.env"), &started).lsp_stopped);
    }

    #[test]
    fn the_last_recorded_lsp_is_read_back() {
        let record = |state: &str, address, id| {
            with_entries(state, &[(LSP_ADDRESS, Some(address)), (LSP_ID, Some(id))])
        };
        let first = record("TENDER_REGTEST_READY=1\n", "127.0.0.1:1", "aa");
        let second = record(&first, "127.0.0.1:2", "bb");
        let lsp = |state| Saved::parse(Path::new("net.env"), state).lsp().ok();
        assert_eq!(
            lsp(&second),
            "127.0.0.1:2".parse().ok().map(|address| Lsp {
                address,
                node_id: "bb".to_string()
            })
        );
        assert!(matches!(
            Saved::parse(Path::new("net.env"), "").lsp(),
            Err(Error::StateField {
                field: LSP_ADDRESS,
                ..
            })
        ));
    }

    #[test]
    fn a_published_port_is_read_back() {
        assert_eq!(
            parse_port("127.0.0.1:32768\n"),
            "127.0.0.1:32768".parse().ok()
        );
        assert_eq!(parse_port(""), None);
    }

    /// The lines of `service`'s block in a compose file's `services`.
    fn service<'a>(compose: &'a str, service: &str) -> Vec<&'a str> {
        compose
            .lines()
            .skip_while(|line| *line != format!("  {service}:"))
            .skip(1)
            .take_while(|line| line.starts_with("    "))
            .map(str::trim)
            .collect()
    }

    #[test]
    fn a_test_networks_services_are_probed_fast_while_starting_and_seldom_after() {
        let overlay = include_str!("../compose.test.yaml");
        for name in ["bitcoind", "lsp", "payer", "rgs"] {
            let block = service(overlay, name);
            for setting in ["interval: 10s", "retries: 3", "start_interval: 200ms"] {
                assert!(block.contains(&setting), "{name} lacks {setting}");
            }
        }
        // The others keep the start period compose.yaml gives them.
        assert!(service(overlay, "bitcoind").contains(&"start_period: 30s"));
    }

    #[test]
    fn only_a_test_network_publishes_bitcoinds_rpc_port_and_only_on_loopback() {
        let published = r#"ports: ["127.0.0.1::18443"]"#;
        let overlay = include_str!("../compose.test.yaml");
        assert!(service(overlay, "bitcoind").contains(&published));
        let base = include_str!("../compose.yaml");
        assert!(
            !service(base, "bitcoind")
                .iter()
                .any(|line| line.starts_with("ports:"))
        );
    }

    #[test]
    fn a_node_command_runs_the_cli_in_the_services_container() {
        assert_eq!(
            node_exec("p", "payer", &["onchain-receive"]),
            [
                "exec",
                "-i",
                "p-payer-1",
                "ldk-server-cli",
                "-c",
                "/config.toml",
                "-b",
                "localhost:3536",
                "onchain-receive",
            ]
        );
    }

    #[test]
    fn satoshis_are_written_as_btc_with_8_decimals() {
        assert_eq!(btc(20_000), "0.00020000");
        assert_eq!(btc(100_000_001), "1.00000001");
    }

    #[test]
    fn test_projects_apply_the_tmpfs_overlay_and_person_projects_do_not() {
        assert_eq!(compose_files(Kind::Person), &[COMPOSE]);
        assert_eq!(compose_files(Kind::Test), &[COMPOSE, COMPOSE_TEST]);
    }
}
