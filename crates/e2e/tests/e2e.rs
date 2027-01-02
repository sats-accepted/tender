//! Spec 00, spec 01 and spec 03 end to end on regtest, driving the wallet's CLI against its daemon
//! on networks of its own. The first receive opens a JIT channel from the LSP; then a second one
//! that fits goes over that channel and the wallet pays over it, or one past its room after the
//! daemon restarts is spliced into it, or one over its limit is refused. One bought before the
//! channel opened and over its limit is failed back by the LSP, which opens no second channel. A
//! send retried once its invoice expired is answered with that send, whether it settled or the
//! payer still holds it. A freshly started wallet's send routes on the RGS snapshot alone, as the
//! payer's invoice carries no route hint; with the RGS server down the wallet still receives, and
//! that send is refused naming the server. A receive no quote of the LSP's fits is refused naming
//! what the quotes allow. On-chain addresses belong to the wallet's network, never repeat across
//! restarts, sync once funded, and splice automatically into the channel once confirmed, after
//! which a send above the channel's opening value, refused before, succeeds. A deposit
//! too small for its fee waits, reported once by `splice_in_held`, until a second makes a splice of
//! both worth it, and one while the fee estimate is over the wallet's limit waits and is reported
//! with the estimate and the limit. With the LSP gone and a payment past its expiry, the wallet's
//! own close reaches the chain, paid for by the coins it has or by a deposit made after a restart.
//! With `tenderd` killed by SIGKILL while that close is unconfirmed, the restarted daemon finishes
//! it. An LSP withholding more than it quoted is not driven. Through `tender web`, a page's session
//! receives, and its code presented again closes it; no route of its bridge sends unless it was
//! started with `--allow-send`, where a session checks, estimates and makes a send once. On chain,
//! a page reads a send either way, and with `--allow-send` alone makes one, bumps its fee and
//! sends everything, naming each refusal it can override. Only that session checks a send on
//! chain first, and the check names the amount and fee the send then records, whether the
//! on-chain coins or the channel pay it.

use std::cell::Cell;
use std::collections::{BTreeSet, VecDeque};
use std::error::Error;
use std::io::{BufRead, BufReader, Read};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{fs, thread};

use bitcoin_hashes::{Hash, HashEngine, Hmac, HmacEngine, sha256};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper::client::conn::http1;
use hyper::header::{ACCEPT, ALLOW, AUTHORIZATION, CONTENT_TYPE, HOST, LOCATION, ORIGIN};
use hyper::{Method, Request, StatusCode};
use hyper_util::rt::TokioIo;
use rustix::process::{Pid, Signal, kill_process};
use serde::de::DeserializeOwned;
use tender_core::network::Network;
use tender_core::scan::scan;
use tender_regtest::{Endpoint, Params, Project, until};
use tokio::net::{TcpStream, UnixStream};

const WAIT: Duration = Duration::from_secs(60);

/// The wallet's daemon on one project and the CLI against it.
struct Wallet {
    // Fields drop in order, so the daemon is killed before its dirs go.
    daemon: Running,
    dirs: Dirs,
    log: PathBuf,
    lsp: Lsp,
    rgs_url: String,
    runtime: tokio::runtime::Runtime,
}

/// Where the wallet reaches the LSP, read while the LSP runs: Docker names no port of a stopped one.
struct Lsp {
    address: String,
    node_id: String,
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
    /// Creates a wallet with `tenderd init`, then starts `tenderd` on `project`, taking snapshots
    /// of the network from `rgs_url`, with `limits` set in its environment.
    fn new(
        project: &Project,
        lsp_id: &str,
        rgs_url: &str,
        limits: &[(&str, &str)],
    ) -> Result<Self, Box<dyn Error>> {
        let dirs = Dirs {
            data_dir: [env!("CARGO_TARGET_TMPDIR"), project.name()]
                .iter()
                .collect(),
            // A checkout's target dir can be too deep for a socket's 107 bytes; the temp dir is
            // not.
            socket: std::env::temp_dir()
                .join(project.name())
                .join("tenderd.sock"),
        };
        // Beside the data dir, which the test removes, so the log outlives the run.
        let log = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("{}.tenderd.log", project.name()));
        // Its stdout is not a terminal, so it prints no word.
        let init = Command::new(tenderd())
            .arg("init")
            .env("TENDER_NETWORK", "regtest")
            .env("TENDER_DATA_DIR", &dirs.data_dir)
            .stdout(Stdio::null())
            .stderr(fs::File::create(&log)?)
            .status()?;
        if !init.success() {
            let stderr = String::from_utf8_lossy(&fs::read(&log)?).into_owned();
            return Err(format!("tenderd init exited {init}: {stderr}").into());
        }
        let lsp = Lsp {
            address: project.port("lsp", 9735)?.to_string(),
            node_id: lsp_id.to_owned(),
        };
        let daemon = start(project, &lsp, rgs_url, &dirs, &log, limits)?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        Ok(Self {
            daemon,
            dirs,
            log,
            lsp,
            rgs_url: rgs_url.to_owned(),
            runtime,
        })
    }

    /// Stops the daemon with SIGTERM, as a service manager does, and starts it again on the
    /// same wallet, with `limits` set in its environment.
    fn restart(
        &mut self,
        project: &Project,
        limits: &[(&str, &str)],
    ) -> Result<(), Box<dyn Error>> {
        kill_process(Pid::from_child(&self.daemon.0), Signal::TERM)?;
        let stopped = exited(&mut self.daemon, "tenderd", "tenderd to stop")?;
        if !stopped.success() {
            let stderr = String::from_utf8_lossy(&fs::read(&self.log)?).into_owned();
            return Err(format!("tenderd stopped with {stopped}: {stderr}").into());
        }
        self.daemon = start(
            project,
            &self.lsp,
            &self.rgs_url,
            &self.dirs,
            &self.log,
            limits,
        )?;
        Ok(())
    }

    /// Starts `tenderd` again once the last one has exited, with `limits` in its environment,
    /// its stderr to `stderr`, and returns it without waiting for it to serve.
    fn spawn_again(
        &mut self,
        project: &Project,
        stderr: Stdio,
        limits: &[(&str, &str)],
    ) -> Result<(), Box<dyn Error>> {
        // A daemon that exited without draining left its socket behind.
        let _ = fs::remove_file(&self.dirs.socket);
        self.daemon = spawn_tenderd(
            project,
            &self.lsp,
            &self.rgs_url,
            &self.dirs,
            stderr,
            limits,
        )?;
        Ok(())
    }

    /// Starts `tenderd` again once the last one has exited, with `limits` in its environment,
    /// and waits until it serves.
    fn start_again(
        &mut self,
        project: &Project,
        limits: &[(&str, &str)],
    ) -> Result<(), Box<dyn Error>> {
        let stderr = fs::OpenOptions::new().append(true).open(&self.log)?;
        self.spawn_again(project, stderr.into(), limits)?;
        serving(&mut self.daemon, &self.dirs, &self.log)
    }

    /// As [`Self::start_again`], with `flags` on `tenderd`'s command line.
    fn start_again_with_flags(
        &mut self,
        project: &Project,
        flags: &[&str],
    ) -> Result<(), Box<dyn Error>> {
        // A daemon that was killed left its socket behind.
        let _ = fs::remove_file(&self.dirs.socket);
        let stderr = fs::OpenOptions::new().append(true).open(&self.log)?;
        self.daemon = Running(
            tenderd_command(project, &self.lsp, &self.rgs_url, &self.dirs, &[])?
                .args(flags)
                .stderr(stderr)
                .spawn()?,
        );
        serving(&mut self.daemon, &self.dirs, &self.log)
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(tender());
        command.env("TENDER_SOCKET", &self.dirs.socket).args(args);
        command
    }

    /// Starts `tender receive amount_msat` with its output piped.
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

    /// Starts `tender args` with its stdout and stderr piped.
    fn spawn(&self, args: &[&str]) -> Result<Running, std::io::Error> {
        self.command(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map(Running)
    }

    /// Runs `tender args`, killing it and failing if it has not exited once `within` passes.
    fn run_within(&self, within: Duration, args: &[&str]) -> Result<Ended, Box<dyn Error>> {
        let command = format!("tender {}", args.join(" "));
        let mut running = self.spawn(args)?;
        until(&command, within, || {
            Ok(status(&mut running, &command)?.is_some())
        })?;
        ended(&mut running)
    }

    /// Runs a command that must fail and returns what it wrote to stderr.
    fn refused(&self, args: &[&str]) -> Result<String, Box<dyn Error>> {
        let Output { status, stderr, .. } = self.command(args).output()?;
        if status.success() {
            return Err(format!("wallet {} succeeded", args.join(" ")).into());
        }
        Ok(String::from_utf8_lossy(&stderr).trim().to_string())
    }

    /// Sends `GET path` over the daemon's Unix socket and parses the JSON response.
    fn api_get<T: DeserializeOwned>(&self, path: &str) -> Result<T, Box<dyn Error>> {
        let (status, _, body) = self.api(Method::GET, path, Bytes::new())?;
        if !status.is_success() {
            return Err(format!(
                "GET {path} answered {status}: {}",
                String::from_utf8_lossy(&body)
            )
            .into());
        }
        Ok(serde_json::from_slice(&body)?)
    }

    /// Sends `POST path` with a JSON `body` over the daemon's Unix socket: the status, the
    /// `Location` header and the body parsed as JSON, whatever the status.
    fn api_post(
        &self,
        path: &str,
        body: &serde_json::Value,
    ) -> Result<(StatusCode, Option<String>, serde_json::Value), Box<dyn Error>> {
        let (status, location, body) =
            self.api(Method::POST, path, Bytes::from(serde_json::to_vec(body)?))?;
        let json = serde_json::from_slice(&body).map_err(|error| {
            format!(
                "POST {path} answered {status}: {}: {error}",
                String::from_utf8_lossy(&body)
            )
        })?;
        Ok((status, location, json))
    }

    /// Sends `method path` with `body` over the daemon's Unix socket: the status, the `Location`
    /// header and the body.
    fn api(
        &self,
        method: Method,
        path: &str,
        body: Bytes,
    ) -> Result<(StatusCode, Option<String>, Bytes), Box<dyn Error>> {
        self.runtime.block_on(async {
            let stream = UnixStream::connect(&self.dirs.socket).await?;
            let (mut sender, connection) = http1::handshake(TokioIo::new(stream)).await?;
            tokio::spawn(connection);
            let request = Request::builder()
                .method(method)
                .uri(path)
                .header(HOST, "tenderd")
                .header(ACCEPT, "application/json")
                .header(CONTENT_TYPE, "application/json")
                .body(Full::new(body))?;
            let response = sender.send_request(request).await?;
            let status = response.status();
            let location = response
                .headers()
                .get(LOCATION)
                .map(|value| value.to_str().map(str::to_string))
                .transpose()?;
            let body = response.into_body().collect().await?.to_bytes();
            Ok((status, location, body))
        })
    }

    /// Sends `GET /events` over the daemon's Unix socket and returns the live SSE stream once
    /// the daemon has accepted the subscription.
    fn subscribe(&self) -> Result<EventStream, Box<dyn Error>> {
        self.runtime.block_on(async {
            let stream = UnixStream::connect(&self.dirs.socket).await?;
            let (mut sender, connection) = http1::handshake(TokioIo::new(stream)).await?;
            tokio::spawn(connection);
            let request = Request::builder()
                .method(Method::GET)
                .uri("/events")
                .header(HOST, "tenderd")
                .header(ACCEPT, "text/event-stream")
                .body(Full::new(Bytes::new()))?;
            let response = sender.send_request(request).await?;
            let status = response.status();
            if !status.is_success() {
                let body = response.into_body().collect().await?.to_bytes();
                return Err(format!(
                    "GET /events answered {status}: {}",
                    String::from_utf8_lossy(&body)
                )
                .into());
            }
            Ok(EventStream {
                body: response.into_body(),
                buffered: VecDeque::new(),
                parser: tender_api::sse::Parser::default(),
            })
        })
    }
}

struct EventStream {
    body: hyper::body::Incoming,
    buffered: VecDeque<tender_api::sse::Event>,
    parser: tender_api::sse::Parser,
}

impl EventStream {
    /// Waits up to `WAIT` for an event of `kind` and returns its parsed `Changed` payload.
    fn wait_for(
        &mut self,
        wallet: &Wallet,
        kind: &str,
    ) -> Result<tender_api::Changed, Box<dyn Error>> {
        self.wait_past(wallet, kind).map(|(changed, _)| changed)
    }

    /// Waits for the `splice_in_held` or `splice_in_started` of `kind` that a deposit's
    /// confirmation decides, and past the confirmation's `onchain_received`, which spec 03
    /// (Events) lets come on either side of it across syncs. Nothing else may come between.
    fn wait_past_decision(
        &mut self,
        wallet: &Wallet,
        kind: &str,
    ) -> Result<tender_api::Changed, Box<dyn Error>> {
        let (decided, before) = self.wait_past(wallet, kind)?;
        if before.is_empty() {
            let (_, before_confirmation) =
                self.wait_past(wallet, tender_api::EVENT_ONCHAIN_RECEIVED)?;
            assert_eq!(before_confirmation, Vec::<String>::new());
        } else {
            assert_eq!(before, [tender_api::EVENT_ONCHAIN_RECEIVED]);
        }
        Ok(decided)
    }

    /// Waits up to `WAIT` for an event of `kind` and returns its parsed `Changed` payload with
    /// the kinds of the events before it, in order.
    fn wait_past(
        &mut self,
        wallet: &Wallet,
        kind: &str,
    ) -> Result<(tender_api::Changed, Vec<String>), Box<dyn Error>> {
        self.wait_past_any(wallet, &[kind])
            .map(|(_, changed, seen)| (changed, seen))
    }

    /// As [`Self::wait_past`] for the first event of any of `kinds`, which it names first.
    fn wait_past_any(
        &mut self,
        wallet: &Wallet,
        kinds: &[&str],
    ) -> Result<(String, tender_api::Changed, Vec<String>), Box<dyn Error>> {
        let wanted = kinds.join(" or ");
        let mut seen = Vec::new();
        let outcome = wallet.runtime.block_on(async {
            tokio::time::timeout(WAIT, async {
                loop {
                    while let Some(event) = self.buffered.pop_front() {
                        if kinds.contains(&event.kind.as_str()) {
                            let changed = serde_json::from_str(&event.data)?;
                            let seen = std::mem::take(&mut seen);
                            return Ok::<_, Box<dyn Error>>((event.kind, changed, seen));
                        }
                        if event.kind == tender_api::EVENT_LAGGED {
                            return Err(format!(
                                "event stream lagged before {wanted}: {} (seen {seen:?})",
                                event.data
                            )
                            .into());
                        }
                        seen.push(event.kind);
                    }
                    let Some(frame) = self.body.frame().await else {
                        return Err(
                            format!("event stream ended before {wanted} (seen {seen:?})").into(),
                        );
                    };
                    if let Some(bytes) = frame?.data_ref() {
                        self.buffered.extend(self.parser.push(bytes)?);
                    }
                }
            })
            .await
        });
        match outcome {
            Ok(result) => result,
            Err(_) => Err(format!(
                "timed out after {}s waiting for {wanted} (seen {seen:?})",
                WAIT.as_secs()
            )
            .into()),
        }
    }
}

/// The `tender` [`TENDER_VAR`] names, else the one `just e2e` builds.
fn tender() -> PathBuf {
    std::env::var_os(TENDER_VAR).map_or_else(|| built("tender"), PathBuf::from)
}

/// The `tenderd` [`TENDERD_VAR`] names, else the one `just e2e` builds.
fn tenderd() -> PathBuf {
    std::env::var_os(TENDERD_VAR).map_or_else(|| built("tenderd"), PathBuf::from)
}

/// The binary `name` in the target dir's `debug`, beside the `tmp` cargo names to this test:
/// cargo names no other package's binary to it.
fn built(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .with_file_name("debug")
        .join(name)
}

/// Names the `tender` to run.
const TENDER_VAR: &str = "TENDER_E2E_TENDER";

/// Names the `tenderd` to run: `just e2e-faults` sets it to its `fault-injection` build.
const TENDERD_VAR: &str = "TENDER_E2E_TENDERD";

/// Spawns [`tenderd_command`] with its stderr to `stderr`.
fn spawn_tenderd(
    project: &Project,
    lsp: &Lsp,
    rgs_url: &str,
    dirs: &Dirs,
    stderr: Stdio,
    limits: &[(&str, &str)],
) -> Result<Running, Box<dyn Error>> {
    Ok(Running(
        tenderd_command(project, lsp, rgs_url, dirs, limits)?
            .stderr(stderr)
            .spawn()?,
    ))
}

/// `tenderd` on `project` and the wallet in `dirs`, with snapshots from `rgs_url`, with `limits`
/// in its environment.
fn tenderd_command(
    project: &Project,
    lsp: &Lsp,
    rgs_url: &str,
    dirs: &Dirs,
    limits: &[(&str, &str)],
) -> Result<Command, Box<dyn Error>> {
    let mut command = Command::new(tenderd());
    command
        .env("TENDER_NETWORK", "regtest")
        .env("TENDER_DATA_DIR", &dirs.data_dir)
        .env(
            "TENDER_ESPLORA_URL",
            format!("http://{}", project.port("esplora", 3002)?),
        )
        .env("TENDER_LSP_ADDRESS", &lsp.address)
        .env("TENDER_LSP_NODE_ID", &lsp.node_id)
        .env("TENDER_RGS_URL", rgs_url)
        .env("TENDER_LIGHTNING_SYNC_INTERVAL_SECS", "10")
        .env("TENDER_ONCHAIN_SYNC_INTERVAL_SECS", "10")
        .env("TENDER_SOCKET", &dirs.socket)
        .envs(limits.iter().copied());
    Ok(command)
}

/// Starts `tenderd` on `project` and the wallet in `dirs`, with snapshots from `rgs_url`,
/// logging to `log`, with `limits` in its environment, and waits until it serves its socket.
fn start(
    project: &Project,
    lsp: &Lsp,
    rgs_url: &str,
    dirs: &Dirs,
    log: &Path,
    limits: &[(&str, &str)],
) -> Result<Running, Box<dyn Error>> {
    let stderr = fs::OpenOptions::new().append(true).open(log)?;
    let mut daemon = spawn_tenderd(project, lsp, rgs_url, dirs, stderr.into(), limits)?;
    serving(&mut daemon, dirs, log)?;
    Ok(daemon)
}

/// Waits until `daemon` serves its socket in `dirs`, failing with its stderr in `log` if it
/// exits first.
fn serving(daemon: &mut Running, dirs: &Dirs, log: &Path) -> Result<(), Box<dyn Error>> {
    let mut died = None;
    until("tenderd to serve its socket", WAIT, || {
        died = status(daemon, "tenderd")?;
        Ok(died.is_some() || dirs.socket.exists())
    })?;
    if let Some(status) = died {
        let stderr = String::from_utf8_lossy(&fs::read(log)?).into_owned();
        return Err(format!("tenderd exited {status}: {stderr}").into());
    }
    Ok(())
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
) -> Result<Option<ExitStatus>, tender_regtest::Error> {
    running
        .0
        .try_wait()
        .map_err(|source| tender_regtest::Error::Spawn {
            command: command.to_string(),
            source,
        })
}

#[path = "e2e/faults.rs"]
mod faults;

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

struct Ended {
    status: ExitStatus,
    stdout: String,
    stderr: String,
}

/// `running`'s exit status and the output not already taken from it, once it exits.
fn ended(running: &mut Running) -> Result<Ended, Box<dyn Error>> {
    let status = running.0.wait()?;
    Ok(Ended {
        status,
        stdout: read_all(running.0.stdout.take())?,
        stderr: read_all(running.0.stderr.take())?,
    })
}

/// All `pipe` holds, or nothing if it is gone.
fn read_all(pipe: Option<impl Read>) -> std::io::Result<String> {
    let mut text = String::new();
    if let Some(mut pipe) = pipe {
        pipe.read_to_string(&mut text)?;
    }
    Ok(text)
}

/// `output`'s lines as they come, read errors included, so a read can give up after a deadline.
fn lines(output: impl Read + Send + 'static) -> Receiver<std::io::Result<String>> {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        BufReader::new(output)
            .lines()
            .try_for_each(|line| sender.send(line))
    });
    receiver
}

/// A line of a `tender receive`'s stdout the test could not read.
#[derive(Debug, thiserror::Error)]
enum NotPrinted {
    #[error("tender receive {amount_msat} closed its stdout before its {line}")]
    Closed {
        amount_msat: String,
        line: &'static str,
    },
    #[error("tender receive {amount_msat} printed no {line} within {WAIT:?}")]
    TimedOut {
        amount_msat: String,
        line: &'static str,
    },
    #[error("tender receive {amount_msat}'s stdout could not be read for its {line}")]
    Unreadable {
        amount_msat: String,
        line: &'static str,
        #[source]
        cause: std::io::Error,
    },
}

/// The next line `printed` gives, `line` naming it for the error.
fn next_line(
    printed: &Receiver<std::io::Result<String>>,
    amount_msat: &str,
    line: &'static str,
) -> Result<String, NotPrinted> {
    let amount_msat = amount_msat.to_string();
    match printed.recv_timeout(WAIT) {
        Err(RecvTimeoutError::Disconnected) => Err(NotPrinted::Closed { amount_msat, line }),
        Err(RecvTimeoutError::Timeout) => Err(NotPrinted::TimedOut { amount_msat, line }),
        Ok(Err(cause)) => Err(NotPrinted::Unreadable {
            amount_msat,
            line,
            cause,
        }),
        Ok(Ok(printed)) => Ok(printed),
    }
}

/// A `tender receive` that printed its invoice and the LSP's fee, and waits for the payment.
struct Receiving {
    amount_msat: String,
    invoice: String,
    /// The most `receive` said the LSP may withhold, as `<n> msat`.
    lsp_fee: String,
    printed: Receiver<std::io::Result<String>>,
    receive: Running,
}

impl Receiving {
    /// Runs `tender receive amount_msat` until it prints its invoice and the LSP's fee.
    fn new(wallet: &Wallet, amount_msat: &str) -> Result<Self, Box<dyn Error>> {
        let mut receive = wallet.spawn_receive(amount_msat)?;
        let printed = lines(receive.0.stdout.take().ok_or("no stdout")?);
        let invoice = next_line(&printed, amount_msat, "invoice")?;
        let fee_line = next_line(&printed, amount_msat, "LSP fee")?;
        let lsp_fee = fee_line
            .strip_prefix("the LSP withholds at most ")
            .and_then(|rest| rest.strip_suffix(" from its payment"))
            .ok_or_else(|| format!("receive printed {fee_line:?} for the LSP's fee"))?
            .to_string();
        // Spec 01: only the response that makes an invoice carries lsp_fee_msat.
        let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
        let made = scan(&invoice, Network::Regtest, now)?;
        let read: serde_json::Value =
            wallet.api_get(&format!("/invoices/{}", made.invoice().payment_hash()))?;
        if read.get("lsp_fee_msat").is_some() {
            return Err(format!("a read of the invoice carries lsp_fee_msat: {read}").into());
        }
        Ok(Self {
            amount_msat: amount_msat.to_string(),
            invoice,
            lsp_fee,
            printed,
            receive,
        })
    }

    /// The line the receive printed once paid, which must name the fee it reported as withheld.
    fn paid(mut self, project: &Project) -> Result<String, Box<dyn Error>> {
        project.node("payer", &["bolt11-send", &self.invoice])?;
        let received = next_line(&self.printed, &self.amount_msat, "line once paid")?;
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
        // lightning-liquidity's LSP skims the whole opening fee (`lsps2/service.rs:4011` at the
        // LSP's `8653ce2e1`, `calculate_amount_to_forward_per_htlc`); bLIP-52 allows less.
        let withheld = format!(", the LSP withheld {}", self.lsp_fee);
        if !received.ends_with(&withheld) {
            return Err(
                format!("receive reported {} but printed {received:?}", self.lsp_fee).into(),
            );
        }
        Ok(received)
    }
}

/// Runs `tender receive amount_msat`, has the payer pay the invoice it prints, and returns
/// what it printed once the payment arrived.
fn receive(
    wallet: &Wallet,
    project: &Project,
    amount_msat: &str,
) -> Result<String, Box<dyn Error>> {
    Receiving::new(wallet, amount_msat)?.paid(project)
}

/// The channels the LSP opened, which are the wallet's: the payer opened its own.
fn opened_by_lsp(project: &Project) -> Result<Vec<serde_json::Value>, Box<dyn Error>> {
    let channels = project.node("lsp", &["list-channels"])?;
    let channels = channels
        .get("channels")
        .and_then(serde_json::Value::as_array)
        .ok_or("the LSP listed no channels")?;
    Ok(channels
        .iter()
        .filter(|channel| channel["is_outbound"].as_bool() == Some(true))
        .cloned()
        .collect())
}

/// Nothing listens on port 1, so a wallet given this never has a snapshot.
const NO_RGS: &str = "http://127.0.0.1:1";

/// A network with no channel between its nodes, and the LSP's node ID.
fn bootstrapped(extra: &[(&str, &str)]) -> Result<(Project, String), Box<dyn Error>> {
    let project = Project::up_with(extra)?;
    project.bootstrap()?;
    let lsp_id = project.lsp_id()?;
    Ok((project, lsp_id))
}

/// A network with a wallet on it, for a scenario that never uses the payer.
fn no_payer() -> Result<(Project, Wallet), Box<dyn Error>> {
    let (project, lsp_id) = bootstrapped(&[])?;
    let wallet = Wallet::new(&project, &lsp_id, NO_RGS, &[])?;
    Ok((project, wallet))
}

/// A network with the payer's channel to the LSP unannounced, so no snapshot holds it, and the
/// LSP's node ID.
fn connected_direct() -> Result<(Project, String), Box<dyn Error>> {
    connected_direct_with(&[])
}

/// As [`connected_direct`], with `extra` in the compose environment.
fn connected_direct_with(extra: &[(&str, &str)]) -> Result<(Project, String), Box<dyn Error>> {
    let (project, lsp_id) = bootstrapped(extra)?;
    project.connect_payer_direct(&lsp_id)?;
    Ok((project, lsp_id))
}

/// A network with the payer's channel to the LSP announced, and the LSP's node ID.
fn connected_announced() -> Result<(Project, String), Box<dyn Error>> {
    let (project, lsp_id) = bootstrapped(&[])?;
    project.connect_payer(&lsp_id)?;
    Ok((project, lsp_id))
}

/// A [`connected_direct`] network with a wallet on it that has no channel yet.
fn fresh() -> Result<(Project, Wallet), Box<dyn Error>> {
    let (project, lsp_id) = connected_direct()?;
    let wallet = Wallet::new(&project, &lsp_id, NO_RGS, &[])?;
    Ok((project, wallet))
}

/// As [`fresh`], with a snapshot server from which the wallet can route to the payer.
fn fresh_with_rgs() -> Result<(Project, Wallet), Box<dyn Error>> {
    let (project, lsp_id) = connected_announced()?;
    project.serve_gossip(&lsp_id)?;
    let rgs_url = format!("http://{}", project.port("rgs", 8080)?);
    let wallet = Wallet::new(&project, &lsp_id, &rgs_url, &[])?;
    Ok((project, wallet))
}

/// The first receive, of 50,000 sat.
const FIRST_MSAT: &str = "50000000";
/// What it prints: the LSP's terms charge 1% for the JIT channel.
const FIRST_RECEIVED: &str = "received 49500000 msat, the LSP withheld 500000 msat";

/// The network and wallet given, after a first receive of 50,000 sat opened the wallet's channel.
fn opened((project, wallet): (Project, Wallet)) -> Result<(Project, Wallet), Box<dyn Error>> {
    assert_eq!(receive(&wallet, &project, FIRST_MSAT)?, FIRST_RECEIVED);
    Ok((project, wallet))
}

/// [`fresh`] with the wallet's channel open.
fn with_a_channel() -> Result<(Project, Wallet), Box<dyn Error>> {
    opened(fresh()?)
}

/// [`fresh_with_rgs`] with the wallet's channel open.
fn with_a_channel_and_rgs() -> Result<(Project, Wallet), Box<dyn Error>> {
    opened(fresh_with_rgs()?)
}

/// What bitcoind answers `method`, as the JSON it wrote.
fn rpc(
    project: &Project,
    method: &str,
    params: Vec<serde_json::Value>,
) -> Result<String, tender_regtest::Error> {
    project.rpc_raw(Endpoint::Node, method, &Params::Positional(params))
}

/// The height of bitcoind's tip.
fn tip_height(project: &Project) -> Result<u32, Box<dyn Error>> {
    Ok(rpc(project, "getblockcount", Vec::new())?.parse()?)
}

/// Waits until the LSP has seen bitcoind's tip, so it can spend what the tip confirmed.
fn lsp_at_tip(project: &Project) -> Result<(), Box<dyn Error>> {
    until("the LSP to see the tip", WAIT, || {
        let tip = rpc(project, "getblockcount", Vec::new())?;
        let info = project.node("lsp", &["get-node-info"])?;
        Ok(info
            .pointer("/current_best_block/height")
            .and_then(serde_json::Value::as_u64)
            .map(|height| height.to_string())
            == Some(tip))
    })?;
    Ok(())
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
    Ok(channel
        .pointer("/funding_txo/vout")
        .and_then(serde_json::Value::as_u64)
        .ok_or("the channel has no funding output")?)
}

/// The txid of the transaction that funds `channel`, as the LSP lists it.
fn funding_txid(channel: &serde_json::Value) -> Result<&str, Box<dyn Error>> {
    Ok(channel
        .pointer("/funding_txo/txid")
        .and_then(serde_json::Value::as_str)
        .ok_or("the channel has no funding transaction")?)
}

/// Whether `txid` is in no block yet, once bitcoind knows the transaction.
fn unconfirmed(project: &Project, txid: &str) -> Result<bool, Box<dyn Error>> {
    let mut known = None;
    until("the transaction to reach bitcoind", WAIT, || {
        match rpc(project, "getrawtransaction", vec![txid.into(), true.into()]) {
            Ok(output) => known = Some(output),
            // RPC_INVALID_ADDRESS_OR_KEY: bitcoind has not seen it yet.
            Err(tender_regtest::Error::Rpc { code: -5, .. }) => {}
            Err(error) => return Err(error),
        }
        Ok(known.is_some())
    })?;
    let transaction: serde_json::Value =
        serde_json::from_str(&known.ok_or("bitcoind printed no transaction")?)?;
    Ok(transaction.get("blockhash").is_none())
}

/// The one channel the wallet lists, as `tender channels` prints it.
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
    let (project, wallet) = with_a_channel_and_rgs()?;

    // The LSP over-provisions by 100%, so 2,000 sat fits the channel: no fee, no second one.
    let second = receive(&wallet, &project, "2000000")?;
    assert_eq!(second, "received 2000000 msat, the LSP withheld 0 msat");
    let opened = opened_by_lsp(&project)?;
    assert_eq!(opened.len(), 1);
    assert!(zero_conf_and_zero_fee(&opened[0]), "{:#}", opened[0]);
    // The same from the wallet's side, its funding still unmined.
    let channel = the_wallets_channel(&wallet)?;
    assert!(
        channel.contains(": usable, 99000000 msat capacity,")
            && channel.ends_with(&format!(
                "funding {}:{} unconfirmed, zero-conf, zero-fee commitments",
                funding_txid(&opened[0])?,
                funding_vout(&opened[0])?
            )),
        "{channel}"
    );

    // The invoice has no route hint, so the send routes on the snapshot's channel from the LSP to
    // the payer, which costs 1,000 msat, within the default limit of 1% plus 50 sat. It is sent
    // as a QR code's alphanumeric mode writes a `lightning:` URI, all in uppercase.
    let invoice = hintless_invoice(&project, &["bolt11-receive", "10000sat", "-d", "e2e"])?;
    let scanned = format!("LIGHTNING:{}", invoice.to_uppercase());
    let paid = wallet.run(&["pay", &scanned])?;
    assert_eq!(paid, "paid 10000000 msat, routing fee 1000 msat");

    // 51,500 sat received less 10,001 sat sent: the LSP holds no reserve against the wallet.
    assert_eq!(
        wallet.run(&["balance"])?,
        "41499000 msat spendable, 0 msat pending"
    );

    // Spec 01: text naming an invoice the wallet already paid is answered with that send.
    let other = hintless_invoice(&project, &["bolt11-receive", "1000sat"])?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
    let hash = |bolt11: &str| -> Result<String, Box<dyn Error>> {
        Ok(scan(bolt11, Network::Regtest, now)?
            .invoice()
            .payment_hash()
            .to_string())
    };
    let (paid_hash, other_hash) = (hash(&invoice)?, hash(&other)?);
    let text = format!("bitcoin:?%6Cightning={other}#&lightning={invoice}");
    let (status, location, problem) =
        wallet.api_post("/payments", &serde_json::json!({ "bolt11": text }))?;
    assert_eq!(
        (
            status,
            location.as_deref(),
            problem.get("type").and_then(serde_json::Value::as_str),
            problem
                .get("payment_hash")
                .and_then(serde_json::Value::as_str),
            problem
                .get("sent_payment_hash")
                .and_then(serde_json::Value::as_str),
        ),
        (
            StatusCode::CONFLICT,
            Some(format!("/payments/{paid_hash}").as_str()),
            Some("/problems/other-invoice-sent"),
            Some(other_hash.as_str()),
            Some(paid_hash.as_str()),
        ),
        "{problem}"
    );
    let (status, _, _) = wallet.api(
        Method::GET,
        &format!("/payments/{other_hash}"),
        Bytes::new(),
    )?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    a_send_retried_after_expiry_is_answered_with_it(&project, &wallet)?;
    a_held_send_retried_after_expiry_is_answered_with_it(&project, &wallet)
}

/// Spec 01: a send retried once its invoice expired is answered with the send it repeats, which
/// `pay` reads at once.
fn a_send_retried_after_expiry_is_answered_with_it(
    project: &Project,
    wallet: &Wallet,
) -> Result<(), Box<dyn Error>> {
    let expiring = || {
        hintless_invoice(
            project,
            &["bolt11-receive", "1000sat", "--expiry-secs", "10"],
        )
    };
    let paid_before = expiring()?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
    let paid_hash = scan(&paid_before, Network::Regtest, now)?
        .invoice()
        .payment_hash()
        .to_string();
    assert_eq!(
        wallet.run(&["pay", &paid_before])?,
        "paid 1000000 msat, routing fee 1000 msat"
    );
    let never_paid = expiring()?;
    // Past both 10 s expiries, as invoice timestamps are whole seconds.
    std::thread::sleep(Duration::from_secs(12));
    // Spec 01: pay follows the send it is answered with, which ended before any event it hears.
    let retried = wallet.run_within(WAIT, &["pay", &paid_before])?;
    assert!(retried.status.success(), "{}", retried.stderr);
    assert_eq!(
        retried.stdout.trim(),
        "paid 1000000 msat, routing fee 1000 msat"
    );
    assert!(
        retried
            .stderr
            .contains(&format!("already exists at /payments/{paid_hash}")),
        "{}",
        retried.stderr
    );
    let expired = wallet.refused(&["pay", &never_paid])?;
    assert!(expired.contains("/problems/invoice-expired"), "{expired}");
    assert_eq!(
        wallet.run(&["balance"])?,
        "40498000 msat spendable, 0 msat pending"
    );

    Ok(())
}

/// Spec 01: the wallet pays a hold invoice of the payer's, whose send stays pending past the
/// invoice's expiry until the payer claims it; a retry meanwhile is answered with the send, and
/// `pay` run again follows it until it settles.
fn a_held_send_retried_after_expiry_is_answered_with_it(
    project: &Project,
    wallet: &Wallet,
) -> Result<(), Box<dyn Error>> {
    let held = hintless_invoice(
        project,
        &[
            "bolt11-receive-for-hash",
            HELD_HASH,
            "1000sat",
            "--expiry-secs",
            "10",
        ],
    )?;
    let mut paying = wallet.spawn(&["pay", &held])?;
    std::thread::sleep(Duration::from_secs(12));
    let (status, location, problem) =
        wallet.api_post("/payments", &serde_json::json!({ "bolt11": held }))?;
    assert_eq!(
        (
            status,
            location.as_deref(),
            problem.get("type").and_then(serde_json::Value::as_str)
        ),
        (
            StatusCode::CONFLICT,
            Some(format!("/payments/{HELD_HASH}").as_str()),
            Some("/problems/payment-exists")
        ),
        "{problem}"
    );
    let still = wallet.api_get::<tender_api::Payment>(&format!("/payments/{HELD_HASH}"))?;
    assert_eq!(still.state, tender_api::PaymentState::Pending);

    let mut retrying = wallet.spawn(&["pay", &held])?;
    let notices = lines(retrying.0.stderr.take().ok_or("no stderr")?);
    let waiting = format!("waiting for the send at /payments/{HELD_HASH} to settle");
    let (mut printed, mut waited) = (Vec::new(), false);
    // Claimed only once the rerun read the send pending, so it settles while the rerun follows.
    let followed = until("tender pay run again to follow the held send", WAIT, || {
        printed.extend(notices.try_iter());
        waited = printed
            .iter()
            .any(|line| line.as_ref().is_ok_and(|line| line.starts_with(&waiting)));
        Ok(waited || crate::status(&mut retrying, "tender pay")?.is_some())
    });
    followed.map_err(|error| format!("{error}; it printed {printed:?}"))?;
    if !waited {
        // It exited, so its stderr ends and this drains what the reader had not yet passed on.
        printed.extend(notices.iter());
        return Err(format!("tender pay run again exited before following: {printed:?}").into());
    }

    let held_id = held_by_payer(project)?;
    project.node("payer", &["bolt11-claim-for-id", &held_id, HELD_PREIMAGE])?;
    exited(&mut paying, "tender pay", "the held send to settle")?;
    let first = ended(&mut paying)?;
    assert!(first.status.success(), "{}", first.stderr);
    assert_eq!(
        first.stdout.trim(),
        "paid 1000000 msat, routing fee 1000 msat"
    );
    exited(
        &mut retrying,
        "tender pay",
        "tender pay run again to settle",
    )?;
    let rerun = ended(&mut retrying)?;
    let printed = printed
        .into_iter()
        .chain(notices.iter())
        .collect::<Result<Vec<_>, _>>()?;
    assert!(rerun.status.success(), "{printed:?}");
    assert_eq!(
        rerun.stdout.trim(),
        "paid 1000000 msat, routing fee 1000 msat"
    );
    assert!(
        printed
            .iter()
            .any(|line| line.contains(&format!("already exists at /payments/{HELD_HASH}"))),
        "{printed:?}"
    );
    assert_eq!(
        wallet.run(&["balance"])?,
        "39497000 msat spendable, 0 msat pending"
    );
    Ok(())
}

/// The preimage of the invoice the payer holds.
const HELD_PREIMAGE: &str = "0000000000000000000000000000000000000000000000000000000000000000";
/// SHA-256 of [`HELD_PREIMAGE`], the held invoice's payment hash.
const HELD_HASH: &str = "66687aadf862bd776c8fc18b8e9f8e20089714856ee233b3902a591d0d5f2925";

/// The ID the payer holds the pending payment to [`HELD_HASH`] under: the one LDK gave its
/// `PaymentClaimable`, not the hash, as LDK Node stores no payment for a hold invoice before
/// then (`src/event.rs`, `PaymentClaimable`, at the payer's LDK Node).
fn held_by_payer(project: &Project) -> Result<String, Box<dyn Error>> {
    let listed = project.node("payer", &["list-payments"])?;
    listed
        .get("list")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .find(|payment| {
            payment.to_string().contains(HELD_HASH)
                && payment.get("status").and_then(serde_json::Value::as_str) == Some("PENDING")
        })
        .and_then(|payment| payment.get("payment_id"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .ok_or_else(|| format!("the payer holds no payment to {HELD_HASH}: {listed}").into())
}

/// The invoice the payer makes for `args`, refused if it carries a route hint: only then does
/// paying it show that the wallet routed on a snapshot.
fn hintless_invoice(project: &Project, args: &[&str]) -> Result<String, Box<dyn Error>> {
    let invoice = project.node("payer", args)?;
    let invoice = invoice
        .get("invoice")
        .and_then(serde_json::Value::as_str)
        .ok_or("the payer gave no invoice")?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
    let hints = scan(invoice, Network::Regtest, now)?
        .invoice()
        .route_hints();
    if !hints.is_empty() {
        return Err(format!("the payer's invoice carries route hints: {hints:?}").into());
    }
    Ok(invoice.to_string())
}

/// An invoice of the payer's for `amount`, and its payment hash.
fn payer_invoice(project: &Project, amount: &str) -> Result<(String, String), Box<dyn Error>> {
    let invoice = hintless_invoice(project, &["bolt11-receive", amount])?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
    let hash = scan(&invoice, Network::Regtest, now)?
        .invoice()
        .payment_hash()
        .to_string();
    Ok((invoice, hash))
}

/// All of the wallet's 49,500 sat, which leaves nothing for the LSP's 1 sat routing fee, so LDK
/// finds no route and refuses the send as it takes it; the wallet refuses 1 msat more itself.
const WHOLE_BALANCE: &str = "49500sat";

/// Sends to the payer's hold invoice for [`HELD_HASH`], and waits until the payer holds it:
/// the invoice, and the ID the payer holds the send under.
fn held_send(project: &Project, wallet: &Wallet) -> Result<(String, String), Box<dyn Error>> {
    let held = hintless_invoice(project, &["bolt11-receive-for-hash", HELD_HASH, "1000sat"])?;
    let (status, _, sent) = wallet.api_post("/payments", &serde_json::json!({ "bolt11": held }))?;
    assert_eq!(status, StatusCode::CREATED, "{sent}");
    let mut held_id = None;
    until("the payer to hold the send", WAIT, || {
        held_id = held_by_payer(project).ok();
        Ok(held_id.is_some())
    })?;
    Ok((held, held_id.ok_or("the payer holds no send")?))
}

/// Reads the balance until one reading is `ready`, and returns it. None may count more than
/// `owned_msat`, all the wallet has.
fn balance_once(
    wallet: &Wallet,
    owned_msat: u64,
    what: &str,
    ready: impl Fn(&tender_api::Balance) -> bool,
) -> Result<tender_api::Balance, Box<dyn Error>> {
    let deadline = Instant::now() + 2 * WAIT;
    loop {
        let balance: tender_api::Balance = wallet.api_get("/balance")?;
        let counted = balance.spendable_msat.0.0 + balance.pending_msat.0.0;
        assert!(
            counted <= owned_msat,
            "more than the wallet has: {balance:?}"
        );
        if ready(&balance) {
            return Ok(balance);
        }
        if Instant::now() >= deadline {
            return Err(format!("the balance never showed {what}: {balance:?}").into());
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// LDK's default `our_to_self_delay`, which the LSP asks of the wallet.
const TO_SELF_DELAY: u32 = 144;

/// The wallet's one channel, as its API lists it.
fn the_api_channel(wallet: &Wallet) -> Result<tender_api::Channel, Box<dyn Error>> {
    let listed: tender_api::Channels = wallet.api_get("/channels")?;
    let [channel] = <[tender_api::Channel; 1]>::try_from(listed.channels)
        .map_err(|channels| format!("the wallet lists {channels:?}"))?;
    Ok(channel)
}

/// Has the wallet send the payer 1,000 sat that it holds, and returns the block the payment
/// expires at. The restart shows the send at once.
fn held_send_expiry(project: &Project, wallet: &mut Wallet) -> Result<u32, Box<dyn Error>> {
    held_send(project, wallet)?;
    wallet.restart(project, &[])?;
    let expiry = |balance: &tender_api::Balance| {
        balance.pending.iter().find_map(|part| match part {
            tender_api::PendingPart::Outgoing { timeout_height, .. } => Some(*timeout_height),
            _ => None,
        })
    };
    let held = balance_once(wallet, u64::MAX, "the held send", |balance| {
        expiry(balance).is_some()
    })?;
    expiry(&held).ok_or_else(|| format!("no held send in {held:?}").into())
}

/// Mines past `expiry`, that of the payment the wallet's channel holds, and waits until the wallet
/// closes the channel. The LSP must be stopped, or it fails the payment back.
fn mine_until_the_wallet_closes(
    project: &Project,
    wallet: &Wallet,
    expiry: u32,
) -> Result<(), Box<dyn Error>> {
    // LDK closes 3 blocks (`LATENCY_GRACE_PERIOD_BLOCKS`) past the expiry. Mined at once: a block
    // after the close would confirm it before a test sees it in the mempool.
    let tip = tip_height(project)?;
    project.mine(expiry + 3 - tip)?;
    until("the wallet to close its channel", 2 * WAIT, || {
        Ok(wallet
            .api_get::<tender_api::Channels>("/channels")
            .is_ok_and(|listed| listed.channels.is_empty()))
    })?;
    Ok(())
}

/// Whether the mempool holds a spend of `channel`'s funding, with a child beside it.
fn close_in_mempool(
    project: &Project,
    channel: &tender_api::Channel,
) -> Result<bool, tender_regtest::Error> {
    let funding = serde_json::json!([{
        "txid": channel.funding_txid,
        "vout": channel.funding_vout,
    }]);
    let spend = rpc(project, "gettxspendingprevout", vec![funding])?;
    Ok(spend.contains("spendingtxid") && project.mempool_size()? == 2)
}

/// The wallet's `closing` part once its own close, in the mempool, confirms in the next block:
/// what `open` had to spend, until the LSP's `to_self_delay` has passed.
fn assert_the_close_confirms(
    project: &Project,
    wallet: &Wallet,
    owned_msat: u64,
    channel: tender_api::Channel,
    open: &tender_api::Balance,
) -> Result<(), Box<dyn Error>> {
    project.mine(1)?;
    let confirmed = tip_height(project)?;
    let closing = balance_once(wallet, owned_msat, "a closing part", |balance| {
        balance.pending.iter().any(is_closing)
    })?;
    assert_eq!(closing.spendable_msat.0.0, 0);
    // The held payment's own output.
    assert!(closing.uncounted);
    let parts: Vec<_> = closing.pending.into_iter().filter(is_closing).collect();
    assert_eq!(
        parts,
        [tender_api::PendingPart::Closing {
            amount_msat: tender_api::MsatString(tender_core::amount::Msat(
                open.spendable_msat.0.0 / 1_000 * 1_000
            )),
            channel_id: channel.channel_id,
            unlock_height: Some(confirmed + TO_SELF_DELAY - 1),
            held: None,
        }]
    );
    Ok(())
}

fn is_closing(part: &tender_api::PendingPart) -> bool {
    matches!(part, tender_api::PendingPart::Closing { .. })
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn a_force_closed_channels_funds_are_closing_until_swept_and_never_counted_twice()
-> Result<(), Box<dyn Error>> {
    const DEPOSIT_MSAT: u64 = 50_000_000;
    const OWNED_MSAT: u64 = 49_500_000 + DEPOSIT_MSAT;

    let (project, mut wallet) = with_a_channel_and_rgs()?;
    let expiry = held_send_expiry(&project, &mut wallet)?;
    let open: tender_api::Balance = wallet.api_get("/balance")?;
    let channel = the_api_channel(&wallet)?;

    // With the LSP gone the deposit stays on chain, where it pays for the commitment to confirm.
    project.stop("lsp")?;
    project.send_to_address(&wallet.run(&["address"])?, DEPOSIT_MSAT / 1_000)?;
    project.mine(1)?;
    balance_once(&wallet, OWNED_MSAT, "the deposit confirmed", |balance| {
        balance
            .pending
            .iter()
            .any(|part| matches!(part, tender_api::PendingPart::NoChannel { .. }))
    })?;

    mine_until_the_wallet_closes(&project, &wallet, expiry)?;
    until("the wallet's commitment to be broadcast", WAIT, || {
        close_in_mempool(&project, &channel)
    })?;
    assert_the_close_confirms(&project, &wallet, OWNED_MSAT, channel, &open)?;

    project.mine(TO_SELF_DELAY - 1)?;
    // More than the deposit can only be the sweep's coins, once no part is closing.
    balance_once(&wallet, OWNED_MSAT, "the sweep's coins", |balance| {
        !balance.pending.iter().any(is_closing) && balance.pending_msat.0.0 > DEPOSIT_MSAT
    })?;
    Ok(())
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn a_close_with_no_coins_goes_out_when_a_deposit_after_a_restart_confirms()
-> Result<(), Box<dyn Error>> {
    const DEPOSIT_MSAT: u64 = 50_000_000;
    const OWNED_MSAT: u64 = 49_500_000 + DEPOSIT_MSAT;
    /// Past LDK's 30 s between its tries at a close (`REBROADCAST_TIMER`).
    const RETRIED: Duration = Duration::from_secs(35);

    let (project, mut wallet) = with_a_channel_and_rgs()?;
    let expiry = held_send_expiry(&project, &mut wallet)?;
    let open: tender_api::Balance = wallet.api_get("/balance")?;
    let channel = the_api_channel(&wallet)?;
    project.stop("lsp")?;

    mine_until_the_wallet_closes(&project, &wallet, expiry)?;
    thread::sleep(RETRIED);
    assert!(!close_in_mempool(&project, &channel)?);
    let closed: tender_api::Balance = wallet.api_get("/balance")?;
    assert_eq!(closed.spendable_msat.0.0, 0);
    assert_eq!(closed.pending, []);
    assert!(closed.uncounted, "{closed:?}");

    wallet.restart(&project, &[])?;
    thread::sleep(RETRIED);
    assert!(!close_in_mempool(&project, &channel)?);

    project.send_to_address(&wallet.run(&["address"])?, DEPOSIT_MSAT / 1_000)?;
    project.mine(1)?;
    until("the wallet's commitment to be broadcast", 2 * WAIT, || {
        close_in_mempool(&project, &channel)
    })?;
    assert_the_close_confirms(&project, &wallet, OWNED_MSAT, channel, &open)
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn a_channel_the_lsp_force_closes_is_uncounted_then_its_sweep_is_pending_coins()
-> Result<(), Box<dyn Error>> {
    const OWNED_MSAT: u64 = 49_500_000;
    /// More than the sweep of one output pays at the harness's fee rates.
    const MAX_SWEEP_FEE_MSAT: u64 = 2_000_000;
    let (project, wallet) = with_a_channel()?;
    let open: tender_api::Balance = wallet.api_get("/balance")?;
    assert_eq!(open.spendable_msat.0.0, OWNED_MSAT);
    assert!(!open.uncounted, "{open:?}");

    // The commitment relays only once the open it spends has confirmed (BIP 431).
    project.mine(1)?;
    lsp_at_tip(&project)?;
    let channel = the_channel(&project)?;
    let field = |name: &str| {
        channel[name]
            .as_str()
            .ok_or(format!("no {name}: {channel}"))
    };
    project.node(
        "lsp",
        &[
            "force-close-channel",
            field("user_channel_id")?,
            field("counterparty_node_id")?,
        ],
    )?;
    let closed = balance_once(&wallet, OWNED_MSAT, "the channel closed", |balance| {
        balance.spendable_msat.0.0 == 0
    })?;
    assert_eq!(closed.pending, []);
    assert!(closed.uncounted, "{closed:?}");
    until("the LSP's commitment to be broadcast", WAIT, || {
        // The commitment pays no fee, so it comes with the child that pays for both.
        Ok(project.mempool_size()? == 2)
    })?;

    // Six blocks deep, LDK releases the wallet's output to its sweeper.
    project.mine(6)?;
    balance_once(&wallet, OWNED_MSAT, "the sweep", |balance| {
        for part in &balance.pending {
            if let tender_api::PendingPart::Closing { unlock_height, .. } = part {
                assert_eq!(*unlock_height, None, "{balance:?}");
            }
        }
        balance
            .pending
            .iter()
            .any(|part| matches!(part, tender_api::PendingPart::Unconfirmed { .. }))
    })?;
    project.mine(1)?;
    let coins = balance_once(&wallet, OWNED_MSAT, "the sweep's coins alone", |balance| {
        matches!(
            balance.pending.as_slice(),
            [tender_api::PendingPart::NoChannel { .. }]
        ) && !balance.uncounted
    })?;
    assert_eq!(coins.spendable_msat.0.0, 0);
    assert!(
        coins.pending_msat.0.0 < OWNED_MSAT
            && coins.pending_msat.0.0 >= OWNED_MSAT - MAX_SWEEP_FEE_MSAT,
        "{coins:?}"
    );
    Ok(())
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn a_sweep_over_the_fee_limit_is_held_and_sweeps_after_restart_with_a_higher_limit()
-> Result<(), Box<dyn Error>> {
    const OWNED_MSAT: u64 = 49_500_000;
    const MAX_SWEEP_FEE_MSAT: u64 = 2_000_000;
    let msat = |v| tender_api::MsatString(tender_core::amount::Msat(v));

    let (project, lsp_id) = connected_direct()?;
    // Before the wallet's first start reads the estimate, which the Esplora server then caches.
    project.settle_fee_estimate(5)?;
    let mut wallet = Wallet::new(
        &project,
        &lsp_id,
        NO_RGS,
        &[("TENDER_MAX_SWEEP_FEE_RATE_SAT_PER_VB", "1")],
    )?;
    assert_eq!(receive(&wallet, &project, FIRST_MSAT)?, FIRST_RECEIVED);
    let channel = the_api_channel(&wallet)?;

    lsp_force_close(&project, &wallet, OWNED_MSAT)?;

    // Six blocks deep, LDK releases the wallet's output to its sweeper, which holds it.
    project.mine(6)?;
    let held_part = tender_api::PendingPart::Closing {
        amount_msat: msat(OWNED_MSAT),
        channel_id: channel.channel_id.clone(),
        unlock_height: None,
        held: Some(tender_api::ClosingHold::FeeOverLimit {
            estimate_sat_per_vb: 5,
            limit_sat_per_vb: 1,
        }),
    };
    let held = balance_once(
        &wallet,
        OWNED_MSAT,
        "the sweep held over limit",
        |balance| {
            balance.pending.as_slice() == std::slice::from_ref(&held_part) && !balance.uncounted
        },
    )?;
    assert_eq!(held.spendable_msat.0.0, 0);
    assert_eq!(project.mempool_size()?, 0);
    assert_eq!(
        wallet.run(&["balance"])?,
        format!(
            "0 msat spendable, {OWNED_MSAT} msat pending\n  {OWNED_MSAT} msat closing \
             (channel {}, released, sweep held: estimate 5 sat/vB, limit 1 sat/vB)",
            channel.channel_id
        )
    );

    // Mining further blocks keeps advancing the sweeper's persisted best_block without sweeping.
    let synced_before = held.lightning_synced_at.clone();
    project.mine(3)?;
    let still_held = balance_once(
        &wallet,
        OWNED_MSAT,
        "the wallet to sync past the extra blocks",
        |balance| balance.lightning_synced_at != synced_before,
    )?;
    assert_eq!(still_held.pending, [held_part]);
    assert!(!still_held.uncounted, "{still_held:?}");
    assert_eq!(project.mempool_size()?, 0);

    // Raising the static sweep limit on restart sweeps immediately.
    wallet.restart(&project, &[("TENDER_MAX_SWEEP_FEE_RATE_SAT_PER_VB", "25")])?;
    balance_once(
        &wallet,
        OWNED_MSAT,
        "the sweep broadcast after restart",
        |balance| {
            balance
                .pending
                .iter()
                .any(|part| matches!(part, tender_api::PendingPart::Unconfirmed { .. }))
        },
    )?;
    assert_eq!(project.mempool_size()?, 1);

    project.mine(1)?;
    let coins = balance_once(
        &wallet,
        OWNED_MSAT,
        "the sweep's coins confirmed",
        |balance| {
            matches!(
                balance.pending.as_slice(),
                [tender_api::PendingPart::NoChannel { .. }]
            ) && !balance.uncounted
        },
    )?;
    assert_eq!(coins.spendable_msat.0.0, 0);
    assert!(
        coins.pending_msat.0.0 < OWNED_MSAT
            && coins.pending_msat.0.0 >= OWNED_MSAT - MAX_SWEEP_FEE_MSAT,
        "{coins:?}"
    );
    Ok(())
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn a_stuck_send_is_outgoing_across_a_restart_until_it_fails_back() -> Result<(), Box<dyn Error>> {
    const OPENED_MSAT: u64 = 49_500_000;
    // An hour, on both sides of the restart, so only the restart can show the send.
    const THRESHOLD: &[(&str, &str)] = &[("TENDER_STUCK_SEND_AFTER_SECS", "3600")];
    let is_outgoing =
        |part: &tender_api::PendingPart| matches!(part, tender_api::PendingPart::Outgoing { .. });
    let stuck = |wallet: &Wallet| -> Result<(u64, u32), Box<dyn Error>> {
        let balance = balance_once(wallet, OPENED_MSAT, "the held send", |balance| {
            balance.pending.iter().any(is_outgoing)
        })?;
        let [
            tender_api::PendingPart::Outgoing {
                amount_msat,
                payment_hash,
                timeout_height,
            },
        ] = balance.pending.as_slice()
        else {
            return Err(format!("more than the held send is pending: {balance:?}").into());
        };
        assert_eq!(payment_hash, HELD_HASH);
        assert_eq!(balance.spendable_msat.0.0 + amount_msat.0.0, OPENED_MSAT);
        assert!(!balance.uncounted, "{balance:?}");
        Ok((amount_msat.0.0, *timeout_height))
    };

    let (project, mut wallet) = with_a_channel_and_rgs()?;
    wallet.restart(&project, THRESHOLD)?;
    let (_, held_id) = held_send(&project, &wallet)?;
    let young: tender_api::Balance = wallet.api_get("/balance")?;
    assert_eq!(young.pending, []);
    assert!(young.spendable_msat.0.0 < OPENED_MSAT, "{young:?}");
    assert!(!young.uncounted, "{young:?}");

    wallet.restart(&project, THRESHOLD)?;
    let (amount, timeout_height) = stuck(&wallet)?;
    // The payer's 1,000 sat, and the LSP's fee of 1 sat.
    assert_eq!(amount, 1_001_000);
    let tip = tip_height(&project)?;
    assert!(timeout_height > tip, "{timeout_height} at {tip}");

    project.node("payer", &["bolt11-fail-for-id", &held_id])?;
    let back = balance_once(&wallet, OPENED_MSAT, "the send back", |balance| {
        balance.pending.is_empty() && balance.spendable_msat.0.0 == OPENED_MSAT
    })?;
    assert!(!back.uncounted, "{back:?}");
    Ok(())
}

/// The send to `hash` as `GET` reads it: its state, and why it failed.
fn read_send(
    wallet: &Wallet,
    hash: &str,
) -> Result<(tender_api::PaymentState, Option<String>), Box<dyn Error>> {
    let read = wallet.api_get::<tender_api::Payment>(&format!("/payments/{hash}"))?;
    Ok((read.state, read.failure.map(|failure| failure.reason)))
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn a_follower_woken_by_a_failure_reads_the_retry_begun_before_its_reread()
-> Result<(), Box<dyn Error>> {
    use tender_api::PaymentState::{Failed, Pending, Succeeded};

    let (project, wallet) = with_a_channel_and_rgs()?;
    let mut events = wallet.subscribe()?;
    // Spec 01: a send LDK refuses as it takes it is recorded failed with LDK's reason, and
    // raises `payment_failed`.
    let (refused, refused_hash) = payer_invoice(&project, WHOLE_BALANCE)?;
    let (status, _, problem) =
        wallet.api_post("/payments", &serde_json::json!({ "bolt11": refused }))?;
    assert_eq!(
        (
            status,
            problem.get("type").and_then(serde_json::Value::as_str)
        ),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Some("/problems/send-refused")
        ),
        "{problem}"
    );
    // Spec 03: within the limit alone and over it with the default fee limit, 1% plus 50 sat.
    assert_eq!(
        (
            problem.get("limit_msat"),
            problem.get("max_routing_fee_msat")
        ),
        (Some(&"49500000".into()), Some(&"545000".into())),
        "{problem}"
    );
    let woken = events.wait_for(&wallet, tender_api::EVENT_PAYMENT_FAILED)?;
    assert_eq!(woken.path, format!("/payments/{refused_hash}"));
    assert_eq!(
        read_send(&wallet, &refused_hash)?,
        (Failed, Some("route_not_found".to_string()))
    );

    let (held, failed_id) = held_send(&project, &wallet)?;
    assert_eq!(read_send(&wallet, HELD_HASH)?, (Pending, None));
    // Spec 03: the held 1,000 sat and its 1 sat fee lower the limit, and a refusal over it leaves
    // the failed send's record as it was.
    let (status, _, problem) =
        wallet.api_post("/payments", &serde_json::json!({ "bolt11": refused }))?;
    assert_eq!(
        (
            status,
            problem.get("type").and_then(serde_json::Value::as_str),
            problem.get("limit_msat")
        ),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Some("/problems/amount-over-limit"),
            Some(&"48499000".into())
        ),
        "{problem}"
    );
    assert_eq!(
        read_send(&wallet, &refused_hash)?,
        (Failed, Some("route_not_found".to_string()))
    );
    project.node("payer", &["bolt11-fail-for-id", &failed_id])?;
    let woken = events.wait_for(&wallet, tender_api::EVENT_PAYMENT_FAILED)?;
    assert_eq!(woken.path, format!("/payments/{HELD_HASH}"));
    // Woken, and the next attempt begins before the follower reads again.
    let (status, _, retried) =
        wallet.api_post("/payments", &serde_json::json!({ "bolt11": held }))?;
    assert_eq!(status, StatusCode::OK, "{retried}");
    assert_eq!(read_send(&wallet, HELD_HASH)?, (Pending, None));
    // The payer holds the retry once its HTLC arrives; until then a claim is refused.
    let mut refused = String::new();
    let claimed = until("the payer to hold the retry", WAIT, || {
        let claim = held_by_payer(&project).and_then(|id| {
            project
                .node("payer", &["bolt11-claim-for-id", &id, HELD_PREIMAGE])
                .map_err(Box::<dyn Error>::from)
        });
        Ok(claim.map_err(|error| refused = error.to_string()).is_ok())
    });
    claimed.map_err(|error| format!("{error}; the last claim: {refused}"))?;
    events
        .wait_for(&wallet, tender_api::EVENT_PAYMENT_SUCCEEDED)
        .map_err(|error| {
            let listed = project.node("payer", &["list-payments"]);
            format!("{error}; the payer lists {listed:?}")
        })?;
    assert_eq!(read_send(&wallet, HELD_HASH)?, (Succeeded, None));
    Ok(())
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn a_receive_past_the_channels_room_after_a_restart_is_spliced_into_it()
-> Result<(), Box<dyn Error>> {
    let (project, mut wallet) = with_a_channel()?;
    // 49,500 sat forwarded plus the LSP's 100% over-provisioning.
    let opened = the_channel(&project)?;
    assert_eq!(value(&opened)?, 99_000);
    // The splice's HTLC is skimmed, which the channel takes only if its config outlasts the
    // restart.
    wallet.restart(&project, &[])?;

    // Past the 48,500 sat of room and within the limit: the LSP splices in 59,400 sat forwarded
    // plus 100%, for the same 1%.
    let second = receive(&wallet, &project, "60000000")?;
    assert_eq!(
        second,
        "received 59400000 msat, the LSP withheld 600000 msat"
    );
    // At least: LDK's splice-in adds no less than asked, and its coin selection can add more.
    let spliced = the_channel(&project)?;
    let spliced_value = value(&spliced)?;
    assert!(spliced_value >= 99_000 + 118_800, "{spliced_value}");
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
        "108900000 msat spendable, 0 msat pending"
    );
    Ok(())
}

/// What a receive of 120,000 sat prints: over the 99,000 sat channel, it buys a splice for the
/// LSP's 1%.
const OVER_THE_CHANNEL_MSAT: &str = "120000000";
const OVER_THE_CHANNEL_RECEIVED: &str = "received 118800000 msat, the LSP withheld 1200000 msat";

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn a_receive_over_the_channels_opening_value_is_spliced_into_it() -> Result<(), Box<dyn Error>> {
    let (project, wallet) = with_a_channel()?;

    // The splice raises the channel's in-flight cap with its value.
    assert_eq!(
        receive(&wallet, &project, OVER_THE_CHANNEL_MSAT)?,
        OVER_THE_CHANNEL_RECEIVED
    );
    // 118,800 sat forwarded plus the LSP's 100% over-provisioning, at least.
    let spliced_value = the_channels_value(&project)?;
    assert!(spliced_value >= 99_000 + 237_600, "{spliced_value}");
    assert_eq!(opened_by_lsp(&project)?.len(), 1);
    assert_eq!(
        wallet.run(&["balance"])?,
        "168300000 msat spendable, 0 msat pending"
    );
    Ok(())
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn a_buy_made_before_the_channel_and_over_its_value_is_spliced_into_it()
-> Result<(), Box<dyn Error>> {
    let (project, wallet) = fresh()?;
    // Both are bought while the wallet has no channel.
    let first = Receiving::new(&wallet, FIRST_MSAT)?;
    let second = Receiving::new(&wallet, OVER_THE_CHANNEL_MSAT)?;
    assert_eq!(first.paid(&project)?, FIRST_RECEIVED);

    // The wallet advertises no in-flight cap short of the channel's value, so the LSP splices the
    // buy in rather than failing it back.
    assert_eq!(second.paid(&project)?, OVER_THE_CHANNEL_RECEIVED);
    let spliced_value = the_channels_value(&project)?;
    assert!(spliced_value >= 99_000 + 237_600, "{spliced_value}");
    assert_eq!(opened_by_lsp(&project)?.len(), 1);
    assert_eq!(
        wallet.run(&["balance"])?,
        "168300000 msat spendable, 0 msat pending"
    );
    Ok(())
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn a_large_receive_buys_at_1_percent_on_the_default_limit() -> Result<(), Box<dyn Error>> {
    let (project, wallet) = fresh()?;
    assert_eq!(
        receive(&wallet, &project, "240000000")?,
        "received 237600000 msat, the LSP withheld 2400000 msat"
    );
    Ok(())
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn a_receive_no_quote_fits_names_the_quote() -> Result<(), Box<dyn Error>> {
    let (project, mut wallet) = no_payer()?;
    // The LSP's terms serve payments of 1,010,102 to 250,000,000 msat.
    let sizes = r#"payment_sizes: [{"max_msat":"250000000","min_msat":"1010102"}]"#;
    for outside in ["1010101", "250000001"] {
        let refused = wallet.refused(&["receive", outside])?;
        assert!(
            refused.contains("/problems/amount-outside-sizes") && refused.contains(sizes),
            "{refused}"
        );
    }

    // The LSP quotes 48 hours ahead, less the 605 s LDK Node keeps, in whole minutes.
    let refused = wallet.refused(&["receive", FIRST_MSAT, "--expiry-secs", "604800"])?;
    assert!(
        refused.contains("/problems/expiry-too-long")
            && refused.contains("\n  longest_expiry_secs: 172140\n"),
        "{refused}"
    );

    // 1 msat under the LSP's 1% of 50,000 sat.
    wallet.restart(&project, &[("TENDER_MAX_LIQUIDITY_FEE_MSAT", "499999")])?;
    let refused = wallet.refused(&["receive", FIRST_MSAT])?;
    assert!(
        refused.contains("/problems/liquidity-fee-over-limit")
            && refused.contains("\n  fee_msat: 500000\n")
            && refused.contains("\n  limit_msat: 499999\n")
            && refused.contains(sizes),
        "{refused}"
    );
    Ok(())
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn with_the_rgs_server_down_a_cold_start_receives_and_a_send_no_hint_reaches_names_it()
-> Result<(), Box<dyn Error>> {
    let (project, lsp_id) = connected_announced()?;
    let wallet = Wallet::new(&project, &lsp_id, NO_RGS, &[])?;

    // A receive needs no graph.
    assert_eq!(receive(&wallet, &project, FIRST_MSAT)?, FIRST_RECEIVED);

    // The payer's invoice has no route hint, so only a snapshot would reach it.
    let invoice = hintless_invoice(&project, &["bolt11-receive", "10000sat", "-d", "e2e"])?;
    let refused = wallet.refused(&["pay", &invoice])?;
    assert!(
        refused.contains("/problems/no-snapshot") && refused.contains(NO_RGS),
        "{refused}"
    );
    Ok(())
}

/// The settings of a wallet on `project` run in this process, logging beside `data_dir`, which
/// its test removes, so the log outlives the run.
fn embedded_settings(
    project: &Project,
    lsp_id: &str,
    data_dir: &Path,
) -> Result<tender_node::Settings, Box<dyn Error>> {
    use tender_node::{
        EsploraLimits, LogSink, MaxActivityEntries, MaxCloseFeeRate, MaxLiquidityFee,
        MaxOnchainSendFeeRate, MaxSpliceInFeeRate, MaxSpliceInFeeShare, MaxSweepFeeRate,
        MaxSweepFeeShare, Settings, StuckSendAfter, ToSelfDelay,
    };

    Ok(Settings {
        network: tender_node::Network::Regtest,
        esplora_url: format!("http://{}", project.port("esplora", 3002)?).parse()?,
        esplora_limits: EsploraLimits::default(),
        lightning_sync_interval: None,
        onchain_sync_interval: None,
        log: LogSink::File {
            path: Some(format!("{}.node.log", data_dir.display()).parse()?),
            max_level: None,
        },
        lsp: tender_node::Lsp {
            address: project.port("lsp", 9735)?.to_string().parse()?,
            node_id: lsp_id.parse()?,
        },
        rgs_url: format!("http://{}", project.port("rgs", 8080)?).parse()?,
        rgs_timeout: None,
        rgs_limits: tender_node::RgsLimits::default(),
        network_graph_capacity: None,
        persist_network_graph: true,
        our_to_self_delay: ToSelfDelay::default(),
        max_liquidity_fee: MaxLiquidityFee::default(),
        max_routing_fee: None,
        max_splice_in_fee_rate: MaxSpliceInFeeRate::default(),
        max_onchain_send_fee_rate: MaxOnchainSendFeeRate::default(),
        max_splice_in_fee_share: MaxSpliceInFeeShare::default(),
        max_sweep_fee_rate: MaxSweepFeeRate::default(),
        max_sweep_fee_share: MaxSweepFeeShare::default(),
        max_close_fee_rate: MaxCloseFeeRate::default(),
        allow_close_fee_above_limit: true,
        max_activity_entries: MaxActivityEntries::default(),
        stuck_send_after: StuckSendAfter::default(),
    })
}

/// Spec 01, Invoices and sends: an app embedding the library checks a send and sees its fee
/// before making it. No `tenderd` route serves either yet, so the wallet runs in this process.
#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn an_embedded_wallets_preflight_and_fee_estimate_match_the_send_it_makes()
-> Result<(), Box<dyn Error>> {
    use tender_node::{
        Attempt, DataDir, InvoiceEnd, Mnemonic, Msat, PayError, PreflightDetail, PreflightFit,
        RoutingFeeEstimate, SatPerVb, SendEnd, SendState,
    };

    let (project, lsp_id) = connected_announced()?;
    // Before the wallet's first start reads the estimate, which the Esplora server then caches.
    project.settle_fee_estimate(5)?;
    project.serve_gossip(&lsp_id)?;
    let data_dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(project.name());
    let settings = embedded_settings(&project, &lsp_id, &data_dir)?;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let wallet = runtime.block_on(tender_node::Wallet::start(
        &settings,
        &data_dir
            .to_str()
            .ok_or("a data dir not in UTF-8")?
            .parse::<DataDir>()?,
        Mnemonic::from_entropy(&[0x5e; 16])?,
        runtime.handle().clone(),
        |stop| eprintln!("fail-stopped: {stop}"),
    ))?;
    // Not LDK Node's fallback, which is 4 sat/vB.
    assert_eq!(wallet.onchain_fee_estimate(), SatPerVb::new(5)?);

    let receivable = runtime.block_on(wallet.receive(Msat(50_000_000), "e2e", 3600))?;
    assert_eq!(
        project.pay(&receivable.invoice.to_string())?,
        tender_regtest::Payment::Succeeded
    );
    let received = runtime.block_on(async {
        tokio::time::timeout(
            WAIT,
            wallet.follow_invoice(receivable.invoice.payment_hash(), |_| {}),
        )
        .await
    })??;
    assert!(matches!(received, InvoiceEnd::Paid(_)), "{received:?}");

    // The invoice has no route hint, so the estimate routes on the snapshot, as the send does.
    let (invoice, _) = payer_invoice(&project, "10000sat")?;
    let payable = runtime.block_on(wallet.parse_invoice(invoice))?;
    let payment_hash = payable.invoice().payment_hash();
    let mut estimate = None;
    until(
        "the channel and the snapshot to carry a route",
        WAIT,
        || {
            estimate = Some(runtime.block_on(wallet.estimate_routing_fee(&payable, None, None)));
            Ok(matches!(
                estimate,
                Some(Ok(RoutingFeeEstimate::Estimated { .. }) | Err(_))
            ))
        },
    )
    .map_err(|error| format!("{error}; the last estimate was {estimate:?}"))?;
    let Some(Ok(RoutingFeeEstimate::Estimated { fee, max_fee })) = estimate else {
        return Err(format!("no estimate: {estimate:?}").into());
    };
    let preflight = runtime.block_on(wallet.preflight_send(&payable, None, None))?;
    assert_eq!(preflight.attempt, Attempt::First);
    assert!(
        matches!(
            preflight.detail,
            PreflightDetail::Sized {
                amount: Msat(10_000_000),
                headroom: Some(headroom),
                max_fee: limit,
            } if headroom.fit == PreflightFit::Fits && limit == max_fee
        ),
        "{preflight:?}"
    );
    assert_eq!(runtime.block_on(wallet.payment(payment_hash))?, None);

    let attempt = runtime.block_on(wallet.send(payable.clone(), None, None))?;
    assert_eq!(attempt, Attempt::First);
    let end = runtime
        .block_on(async { tokio::time::timeout(WAIT, wallet.follow_send(payment_hash)).await })??;
    assert_eq!(end, SendEnd::Succeeded { fee: Some(fee) });
    let repeated = runtime.block_on(wallet.preflight_send(&payable, None, None));
    assert!(
        matches!(
            repeated,
            Err(PayError::Duplicate {
                state: SendState::Succeeded { fee: Some(paid) },
                ..
            }) if paid == fee
        ),
        "{repeated:?}"
    );

    runtime.block_on(wallet.stop())?;
    fs::remove_dir_all(&data_dir)?;
    Ok(())
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn a_default_tenderd_serves_no_fault_route() -> Result<(), Box<dyn Error>> {
    let (_project, wallet) = no_payer()?;
    let (status, _, problem) = wallet.api_post("/faults/block", &serde_json::json!({}))?;
    assert_eq!(
        (
            status,
            problem.get("type").and_then(serde_json::Value::as_str)
        ),
        (StatusCode::NOT_FOUND, Some("/problems/not-found")),
        "{problem}"
    );
    Ok(())
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn an_address_is_one_of_the_wallets_network_never_repeats_and_a_deposit_to_it_is_pending_once_both_wallets_sync()
-> Result<(), Box<dyn Error>> {
    let (project, mut wallet) = no_payer()?;

    let first = wallet.run(&["address"])?;
    let second = wallet.run(&["address"])?;
    wallet.restart(&project, &[])?;
    let third = wallet.run(&["address"])?;
    for address in [&first, &second, &third] {
        assert!(address.starts_with("bcrt1"), "{address}");
    }
    assert_ne!(first, second);
    assert_ne!(second, third);
    assert_ne!(first, third);

    project.send_to_address(&first, 50_000)?;
    project.mine(1)?;
    let mut error = None;
    until("the on-chain deposit to sync", WAIT, || match wallet
        .api_get::<tender_api::Balance>("/balance")
    {
        Err(err) => {
            error = Some(err);
            Ok(true)
        }
        Ok(balance) => Ok(!balance.uncounted
            && balance.synced_at.is_some()
            && balance.lightning_synced_at.is_some()
            && balance.onchain_synced_at.is_some()
            && balance.pending_msat.0.0 == 50_000_000
            && balance.pending
                == [tender_api::PendingPart::NoChannel {
                    amount_msat: tender_api::MsatString(tender_core::amount::Msat(50_000_000)),
                }]),
    })?;
    if let Some(err) = error {
        return Err(err);
    }
    Ok(())
}

fn wait_for_mempool_tx(project: &Project, exclude_txid: &str) -> Result<String, Box<dyn Error>> {
    let mut found = None;
    let mut mempool_error = None;
    until(
        "the splice-in transaction to enter the mempool",
        WAIT,
        || {
            let raw = rpc(project, "getrawmempool", Vec::new())?;
            match serde_json::from_str::<Vec<String>>(&raw) {
                Ok(txids) => {
                    found = txids.into_iter().find(|txid| txid != exclude_txid);
                    Ok(found.is_some())
                }
                Err(err) => {
                    mempool_error = Some(err);
                    Ok(true)
                }
            }
        },
    )?;
    if let Some(err) = mempool_error {
        return Err(err.into());
    }
    Ok(found.ok_or("splice-in transaction missing from mempool")?)
}

fn wait_for_spliced_channel(
    project: &Project,
    opened_txid: &str,
) -> Result<serde_json::Value, Box<dyn Error>> {
    // `ChannelReady` fires when the wallet queues `splice_locked`, before the LSP processes it.
    let mut spliced = None;
    let mut channel_error = None;
    until(
        "the LSP to lock the spliced funding",
        WAIT,
        || match the_channel(project) {
            Err(err) => {
                channel_error = Some(err);
                Ok(true)
            }
            Ok(channel) => match funding_txid(&channel) {
                Err(err) => {
                    channel_error = Some(err);
                    Ok(true)
                }
                Ok(txid) if txid != opened_txid => {
                    spliced = Some(channel);
                    Ok(true)
                }
                Ok(_) => Ok(false),
            },
        },
    )?;
    if let Some(err) = channel_error {
        return Err(err);
    }
    Ok(spliced.ok_or("the LSP did not report the spliced channel")?)
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn a_deposit_with_a_channel_is_spliced_in_and_spendable_once_the_lsp_locks_it()
-> Result<(), Box<dyn Error>> {
    let (project, wallet) = with_a_channel()?;
    let opened = the_channel(&project)?;
    let opened_txid = funding_txid(&opened)?;
    assert_eq!(value(&opened)?, 99_000);
    let mut events = wallet.subscribe()?;

    let address = wallet.run(&["address"])?;
    let deposit_txid = project.send_to_address(&address, 50_000)?;

    let seen = events.wait_for(&wallet, tender_api::EVENT_ONCHAIN_RECEIVED)?;
    assert_eq!(seen.path, "/balance");
    assert_eq!(seen.failure, None);

    let unconfirmed: tender_api::Balance = wallet.api_get("/balance")?;
    assert_eq!(unconfirmed.spendable_msat.0.0, 49_500_000);
    assert_eq!(unconfirmed.pending_msat.0.0, 50_000_000);
    assert!(!unconfirmed.uncounted);
    assert_eq!(
        unconfirmed.pending,
        [tender_api::PendingPart::Unconfirmed {
            amount_msat: tender_api::MsatString(tender_core::amount::Msat(50_000_000)),
            txid: deposit_txid.clone(),
        }]
    );
    assert_eq!(
        wallet.run(&["balance"])?,
        format!(
            "49500000 msat spendable, 50000000 msat pending\n  50000000 msat unconfirmed \
             ({deposit_txid})"
        )
    );

    project.mine(1)?;
    lsp_at_tip(&project)?;

    let deposit_confirmed = events.wait_for(&wallet, tender_api::EVENT_ONCHAIN_RECEIVED)?;
    assert_eq!(deposit_confirmed.path, "/balance");
    assert_eq!(deposit_confirmed.failure, None);

    let started = events.wait_for(&wallet, tender_api::EVENT_SPLICE_IN_STARTED)?;
    assert_eq!(started.path, "/balance");
    assert_eq!(started.failure, None);

    // `splice_in_started` fires before the broadcast splice tx is guaranteed in bitcoind's
    // mempool, so mining immediately can miss it.
    let splice_txid = wait_for_mempool_tx(&project, opened_txid)?;

    let before_lock: tender_api::Balance = wallet.api_get("/balance")?;
    assert_eq!(before_lock.spendable_msat.0.0, 49_500_000);
    assert!(!before_lock.uncounted);
    let [
        tender_api::PendingPart::Splicing {
            amount_msat,
            txid: Some(pending_txid),
            confirmations: Some(0),
        },
    ] = before_lock.pending.as_slice()
    else {
        panic!("expected signed splicing pending part, got: {before_lock:?}");
    };
    assert_eq!(pending_txid, &splice_txid);
    assert_eq!(before_lock.pending_msat, *amount_msat);
    let splicing_msat = amount_msat.0.0;
    assert!(
        splicing_msat > 49_000_000 && splicing_msat < 50_000_000,
        "unexpected splicing amount_msat: {before_lock:?}"
    );
    assert_eq!(
        wallet.run(&["balance"])?,
        format!(
            "49500000 msat spendable, {splicing_msat} msat pending\n  {splicing_msat} msat \
             splicing ({splice_txid}, unconfirmed)"
        )
    );

    project.mine(1)?;
    lsp_at_tip(&project)?;

    let confirmed = events.wait_for(&wallet, tender_api::EVENT_SPLICE_IN_CONFIRMED)?;
    assert_eq!(confirmed.path, "/balance");
    assert_eq!(confirmed.failure, None);

    let after: tender_api::Balance = wallet.api_get("/balance")?;
    assert_eq!(after.spendable_msat.0.0, 49_500_000 + splicing_msat);
    assert_eq!(after.pending_msat.0.0, 0);
    assert!(after.pending.is_empty(), "{after:?}");
    assert!(!after.uncounted);

    let spliced = wait_for_spliced_channel(&project, opened_txid)?;
    assert_eq!(funding_txid(&spliced)?, splice_txid);
    let added_sats = value(&spliced)? - 99_000;
    assert_eq!(after.spendable_msat.0.0, 49_500_000 + added_sats * 1_000);
    Ok(())
}

/// Has the payer pay the LSP `sats`, so the LSP can forward that much to the payer.
fn fund_the_way_to_the_payer(project: &Project, sats: u64) -> Result<(), Box<dyn Error>> {
    let amount = format!("{sats}sat");
    let invoice = project.node("lsp", &["bolt11-receive", &amount])?;
    let invoice = invoice
        .get("invoice")
        .and_then(serde_json::Value::as_str)
        .ok_or("the LSP gave no invoice")?;
    project.node("payer", &["bolt11-send", invoice])?;
    until("the LSP to hold what the payer sent", WAIT, || {
        let channels = project.node("lsp", &["list-channels"])?;
        let channels = channels
            .get("channels")
            .and_then(serde_json::Value::as_array);
        // The payer opened its channel; the LSP opened the wallet's.
        Ok(channels.into_iter().flatten().any(|channel| {
            channel["is_outbound"].as_bool() == Some(false)
                && channel["outbound_capacity_msat"].as_u64() >= Some(sats * 1_000)
        }))
    })?;
    Ok(())
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn a_lightning_send_above_the_opening_value_succeeds_after_a_splice_in()
-> Result<(), Box<dyn Error>> {
    let (project, wallet) = with_a_channel_and_rgs()?;
    let opened = the_channel(&project)?;
    assert_eq!(value(&opened)?, 99_000);
    fund_the_way_to_the_payer(&project, 150_000)?;
    let (invoice, hash) = payer_invoice(&project, "120000sat")?;

    // Spec 03: over what one payment can carry, so refused before the node records anything.
    let (status, _, problem) =
        wallet.api_post("/payments", &serde_json::json!({ "bolt11": invoice }))?;
    assert_eq!(
        (
            status,
            problem.get("type").and_then(serde_json::Value::as_str),
            problem.get("limit_msat")
        ),
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Some("/problems/amount-over-limit"),
            Some(&"49500000".into())
        ),
        "{problem}"
    );
    let (status, _, _) = wallet.api(Method::GET, &format!("/payments/{hash}"), Bytes::new())?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let mut events = wallet.subscribe()?;
    project.send_to_address(&wallet.run(&["address"])?, 100_000)?;
    events.wait_for(&wallet, tender_api::EVENT_ONCHAIN_RECEIVED)?;
    project.mine(1)?;
    lsp_at_tip(&project)?;
    events.wait_for(&wallet, tender_api::EVENT_SPLICE_IN_STARTED)?;
    let opened_txid = funding_txid(&opened)?;
    wait_for_mempool_tx(&project, opened_txid)?;
    project.mine(1)?;
    lsp_at_tip(&project)?;
    events.wait_for(&wallet, tender_api::EVENT_SPLICE_IN_CONFIRMED)?;
    wait_for_spliced_channel(&project, opened_txid)?;

    let before: tender_api::Balance = wallet.api_get("/balance")?;
    assert_eq!(
        wallet.run(&["pay", &invoice])?,
        "paid 120000000 msat, routing fee 1000 msat"
    );
    let after: tender_api::Balance = wallet.api_get("/balance")?;
    assert_eq!(
        before.spendable_msat.0.0 - after.spendable_msat.0.0,
        120_001_000
    );
    Ok(())
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn a_splice_in_confirming_across_a_restart_is_counted_once_it_locks() -> Result<(), Box<dyn Error>>
{
    let (project, mut wallet) = with_a_channel()?;
    let opened = the_channel(&project)?;
    let opened_txid = funding_txid(&opened)?;
    let mut events = wallet.subscribe()?;
    let address = wallet.run(&["address"])?;
    project.send_to_address(&address, 50_000)?;
    events.wait_for(&wallet, tender_api::EVENT_ONCHAIN_RECEIVED)?;
    project.mine(1)?;
    lsp_at_tip(&project)?;
    events.wait_past_decision(&wallet, tender_api::EVENT_SPLICE_IN_STARTED)?;
    let splice_txid = wait_for_mempool_tx(&project, opened_txid)?;
    let before: tender_api::Balance = wallet.api_get("/balance")?;
    let [
        tender_api::PendingPart::Splicing {
            amount_msat,
            txid: Some(pending_txid),
            confirmations: Some(0),
        },
    ] = before.pending.as_slice()
    else {
        panic!("expected one signed splicing part, got: {before:?}");
    };
    assert_eq!(pending_txid, &splice_txid);
    let splicing_msat = amount_msat.0.0;

    drop(events);
    wallet.restart(&project, &[])?;

    let mut events = wallet.subscribe()?;
    let restarted: tender_api::Balance = wallet.api_get("/balance")?;
    assert_eq!(restarted.spendable_msat.0.0, 49_500_000);
    assert_eq!(restarted.pending, before.pending);
    assert!(!restarted.uncounted, "{restarted:?}");

    project.mine(1)?;
    lsp_at_tip(&project)?;
    let (confirmed, earlier) = events.wait_past(&wallet, tender_api::EVENT_SPLICE_IN_CONFIRMED)?;
    assert_eq!(confirmed.path, "/balance");
    assert_eq!(confirmed.failure, None);
    assert_eq!(earlier, Vec::<String>::new());

    let after: tender_api::Balance = wallet.api_get("/balance")?;
    assert_eq!(after.spendable_msat.0.0, 49_500_000 + splicing_msat);
    assert!(after.pending.is_empty(), "{after:?}");
    assert!(!after.uncounted, "{after:?}");
    let spliced = wait_for_spliced_channel(&project, opened_txid)?;
    assert_eq!(funding_txid(&spliced)?, splice_txid);
    Ok(())
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn a_receive_needing_inbound_while_a_splice_in_confirms_is_refused() -> Result<(), Box<dyn Error>> {
    const OVER_ROOM_MSAT: &str = "60000000";
    let (project, wallet) = with_a_channel()?;
    let opened_txid = funding_txid(&the_channel(&project)?)?.to_string();
    let mut events = wallet.subscribe()?;
    project.send_to_address(&wallet.run(&["address"])?, 50_000)?;
    events.wait_for(&wallet, tender_api::EVENT_ONCHAIN_RECEIVED)?;
    project.mine(1)?;
    lsp_at_tip(&project)?;
    events.wait_past_decision(&wallet, tender_api::EVENT_SPLICE_IN_STARTED)?;
    let splice_txid = wait_for_mempool_tx(&project, &opened_txid)?;

    let request = serde_json::json!({ "amount_msat": OVER_ROOM_MSAT, "description": "" });
    let (status, location, problem) = wallet.api_post("/invoices", &request)?;
    assert_eq!(status, StatusCode::CONFLICT, "{problem}");
    assert_eq!(location, None);
    assert_eq!(problem["type"], "/problems/splice-unlocked");
    assert_eq!(problem["txid"], splice_txid.as_str());
    assert_eq!(problem["confirmations"], 0);

    assert_eq!(
        receive(&wallet, &project, "1000000")?,
        "received 1000000 msat, the LSP withheld 0 msat"
    );

    project.mine(1)?;
    lsp_at_tip(&project)?;
    events.wait_for(&wallet, tender_api::EVENT_SPLICE_IN_CONFIRMED)?;
    receive(&wallet, &project, OVER_ROOM_MSAT)?;
    Ok(())
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn a_deposit_waits_while_a_bought_invoice_is_open() -> Result<(), Box<dyn Error>> {
    let (project, wallet) = with_a_channel()?;
    let bought = Receiving::new(&wallet, "60000000")?;
    let mut events = wallet.subscribe()?;
    project.send_to_address(&wallet.run(&["address"])?, 50_000)?;
    events.wait_for(&wallet, tender_api::EVENT_ONCHAIN_RECEIVED)?;
    project.mine(1)?;
    lsp_at_tip(&project)?;
    events.wait_for(&wallet, tender_api::EVENT_ONCHAIN_RECEIVED)?;
    let waiting: tender_api::Balance = wallet.api_get("/balance")?;
    assert_eq!(
        waiting.pending,
        [tender_api::PendingPart::Waiting {
            amount_msat: tender_api::MsatString(tender_core::amount::Msat(50_000_000)),
        }]
    );

    let height = tip_height(&project)?;
    bought.paid(&project)?;
    let (_, before) = events.wait_past(&wallet, tender_api::EVENT_SPLICE_IN_STARTED)?;
    assert_eq!(before, [tender_api::EVENT_INVOICE_PAID]);
    assert_eq!(tip_height(&project)?, height);
    Ok(())
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn a_deposit_before_any_channel_is_spliced_in_after_the_first_receive() -> Result<(), Box<dyn Error>>
{
    let msat = |v| tender_api::MsatString(tender_core::amount::Msat(v));
    let (project, wallet) = fresh()?;
    let mut events = wallet.subscribe()?;

    let deposit_txid = project.send_to_address(&wallet.run(&["address"])?, 50_000)?;
    let (_, before_sighting) = events.wait_past(&wallet, tender_api::EVENT_ONCHAIN_RECEIVED)?;
    assert_eq!(before_sighting, Vec::<String>::new());
    project.mine(1)?;
    lsp_at_tip(&project)?;
    let (_, before_confirmation) = events.wait_past(&wallet, tender_api::EVENT_ONCHAIN_RECEIVED)?;
    assert_eq!(before_confirmation, Vec::<String>::new());
    let waiting: tender_api::Balance = wallet.api_get("/balance")?;
    assert_eq!(waiting.spendable_msat, msat(0));
    assert_eq!(
        waiting.pending,
        [tender_api::PendingPart::NoChannel {
            amount_msat: msat(50_000_000),
        }]
    );
    assert!(!waiting.uncounted);
    assert_eq!(
        wallet.run(&["balance"])?,
        "0 msat spendable, 50000000 msat pending\n  50000000 msat no_channel"
    );

    assert_eq!(receive(&wallet, &project, FIRST_MSAT)?, FIRST_RECEIVED);
    let opened_txid = funding_txid(&the_channel(&project)?)?.to_string();

    let (_, before_splice) = events.wait_past(&wallet, tender_api::EVENT_SPLICE_IN_STARTED)?;
    let splice_txid = wait_for_mempool_tx(&project, &opened_txid)?;
    assert!(unconfirmed(&project, &opened_txid)?);
    let splice = raw_transaction(&project, &splice_txid)?;
    let spent: BTreeSet<&str> = splice["vin"]
        .as_array()
        .ok_or("the splice has no inputs")?
        .iter()
        .map(|input| input["txid"].as_str().ok_or("an input has no txid"))
        .collect::<Result<_, _>>()?;
    assert_eq!(
        (splice["vin"].as_array().map(Vec::len), spent),
        (
            Some(2),
            BTreeSet::from([opened_txid.as_str(), deposit_txid.as_str()])
        ),
        "{splice}"
    );
    let splicing: tender_api::Balance = wallet.api_get("/balance")?;
    assert_eq!(splicing.spendable_msat, msat(49_500_000));
    // 50,000 sat less the fee of a one-coin splice, 868 WU at 253 sat/kWu (spec 03, External
    // evidence).
    assert_eq!(splicing.pending_msat, msat(49_780_000));
    assert_eq!(
        splicing.pending,
        [tender_api::PendingPart::Splicing {
            amount_msat: msat(49_780_000),
            txid: Some(splice_txid.clone()),
            confirmations: Some(0),
        }]
    );
    assert!(!splicing.uncounted, "{splicing:?}");

    project.mine(1)?;
    lsp_at_tip(&project)?;
    let (_, before_lock) = events.wait_past(&wallet, tender_api::EVENT_SPLICE_IN_CONFIRMED)?;
    // The first receive's own bought invoice holds the splice-in back until it is paid.
    assert_eq!(before_splice, [tender_api::EVENT_INVOICE_PAID]);
    assert_eq!(before_lock, Vec::<String>::new());
    let after: tender_api::Balance = wallet.api_get("/balance")?;
    assert_eq!(after.spendable_msat, msat(49_500_000 + 49_780_000));
    assert_eq!(after.pending_msat, msat(0));
    assert!(after.pending.is_empty(), "{after:?}");
    assert!(!after.uncounted, "{after:?}");
    let spliced = wait_for_spliced_channel(&project, &opened_txid)?;
    assert_eq!(funding_txid(&spliced)?, splice_txid);
    assert_eq!(value(&spliced)?, 99_000 + 49_780);
    Ok(())
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn a_deposit_too_small_for_its_fee_waits_until_more_arrives() -> Result<(), Box<dyn Error>> {
    let msat = |v| tender_api::MsatString(tender_core::amount::Msat(v));
    let (project, wallet) = with_a_channel()?;
    let opened_txid = funding_txid(&the_channel(&project)?)?.to_string();
    let mut events = wallet.subscribe()?;

    let first_txid = project.send_to_address(&wallet.run(&["address"])?, 600)?;
    events.wait_for(&wallet, tender_api::EVENT_ONCHAIN_RECEIVED)?;
    project.mine(1)?;
    lsp_at_tip(&project)?;

    // Too little fee history for an estimate, so the bid is LDK's floor of 253 sat/kWu
    // (spec 03, External evidence): a 221 sat fee on 600 sat.
    let held = events.wait_past_decision(&wallet, tender_api::EVENT_SPLICE_IN_HELD)?;
    let part = tender_api::HeldPart::FeeOverShare {
        amount_msat: msat(600_000),
        fee_msat: msat(221_000),
        max_share_percent: 30,
    };
    assert_eq!(
        held,
        tender_api::Changed {
            path: "/balance".to_string(),
            failure: None,
            held: Some(part),
            bump_id: None,
            channel_id: None,
            closing_type: None,
        }
    );
    let waiting: tender_api::Balance = wallet.api_get("/balance")?;
    assert_eq!(
        waiting.pending,
        [tender_api::PendingPart::FeeOverShare {
            amount_msat: msat(600_000),
            fee_msat: msat(221_000),
            max_share_percent: 30,
        }]
    );
    assert_eq!(
        wallet.run(&["balance"])?,
        "49500000 msat spendable, 600000 msat pending\n  600000 msat fee_over_share (fee 221000 \
         msat, max 30%)"
    );

    let second_txid = project.send_to_address(&wallet.run(&["address"])?, 600)?;
    let (_, before_arrival) = events.wait_past(&wallet, tender_api::EVENT_ONCHAIN_RECEIVED)?;
    assert_eq!(before_arrival, Vec::<String>::new());
    project.mine(1)?;
    lsp_at_tip(&project)?;

    let started = events.wait_past_decision(&wallet, tender_api::EVENT_SPLICE_IN_STARTED)?;
    assert_eq!(started.path, "/balance");

    let splice_txid = wait_for_mempool_tx(&project, &opened_txid)?;
    let splice = raw_transaction(&project, &splice_txid)?;
    let spent: BTreeSet<&str> = splice["vin"]
        .as_array()
        .ok_or("the splice has no inputs")?
        .iter()
        .map(|input| input["txid"].as_str().ok_or("an input has no txid"))
        .collect::<Result<_, _>>()?;
    assert_eq!(
        (splice["vin"].as_array().map(Vec::len), spent),
        (
            Some(3),
            BTreeSet::from([opened_txid.as_str(), &first_txid, &second_txid])
        ),
        "{splice}"
    );
    let splicing: tender_api::Balance = wallet.api_get("/balance")?;
    let [
        tender_api::PendingPart::Splicing {
            amount_msat,
            txid: Some(pending_txid),
            confirmations: Some(0),
        },
    ] = splicing.pending.as_slice()
    else {
        panic!("expected one signed splicing part, got: {splicing:?}");
    };
    assert_eq!(pending_txid, &splice_txid);
    // 1,200 sat less the fee of a two-coin splice, 1,142 WU at 253 sat/kWu (spec 03, External
    // evidence).
    assert_eq!(amount_msat, &msat(911_000), "{splicing:?}");
    Ok(())
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn a_deposit_over_the_fee_limit_waits_and_is_reported() -> Result<(), Box<dyn Error>> {
    let msat = |v| tender_api::MsatString(tender_core::amount::Msat(v));
    let (project, lsp_id) = connected_direct()?;
    // Before the wallet's first start reads the estimate, which the Esplora server then caches.
    project.settle_fee_estimate(5)?;
    let wallet = Wallet::new(
        &project,
        &lsp_id,
        NO_RGS,
        &[("TENDER_MAX_SPLICE_IN_FEE_RATE_SAT_PER_VB", "4")],
    )?;
    assert_eq!(receive(&wallet, &project, FIRST_MSAT)?, FIRST_RECEIVED);
    let mut events = wallet.subscribe()?;

    project.send_to_address(&wallet.run(&["address"])?, 50_000)?;
    events.wait_for(&wallet, tender_api::EVENT_ONCHAIN_RECEIVED)?;
    project.mine(1)?;
    lsp_at_tip(&project)?;

    let held = events.wait_past_decision(&wallet, tender_api::EVENT_SPLICE_IN_HELD)?;
    assert_eq!(
        held,
        tender_api::Changed {
            path: "/balance".to_string(),
            failure: None,
            held: Some(tender_api::HeldPart::FeeOverLimit {
                amount_msat: msat(50_000_000),
                estimate_sat_per_vb: 5,
                limit_sat_per_vb: 4,
            }),
            bump_id: None,
            channel_id: None,
            closing_type: None,
        }
    );
    let waiting: tender_api::Balance = wallet.api_get("/balance")?;
    assert_eq!(waiting.spendable_msat, msat(49_500_000));
    assert_eq!(
        waiting.pending,
        [tender_api::PendingPart::FeeOverLimit {
            amount_msat: msat(50_000_000),
            estimate_sat_per_vb: 5,
            limit_sat_per_vb: 4,
        }]
    );
    assert_eq!(
        wallet.run(&["balance"])?,
        "49500000 msat spendable, 50000000 msat pending\n  50000000 msat fee_over_limit (estimate \
         5 sat/vB, limit 4 sat/vB)"
    );

    project.send_to_address(&wallet.run(&["address"])?, 50_000)?;
    let (_, before_arrival) = events.wait_past(&wallet, tender_api::EVENT_ONCHAIN_RECEIVED)?;
    assert_eq!(before_arrival, Vec::<String>::new());
    project.mine(1)?;
    lsp_at_tip(&project)?;

    let held = events.wait_past_decision(&wallet, tender_api::EVENT_SPLICE_IN_HELD)?;
    assert_eq!(
        held.held,
        Some(tender_api::HeldPart::FeeOverLimit {
            amount_msat: msat(100_000_000),
            estimate_sat_per_vb: 5,
            limit_sat_per_vb: 4,
        })
    );
    Ok(())
}

/// A `tender web` on a wallet's daemon, with its stdin a pipe and its codes read as they come.
struct Web {
    /// The next request's `Tender-Nonce`; the bridge checks only its form.
    nonce: Cell<u128>,
    port: u16,
    printed: Receiver<std::io::Result<String>>,
    running: Running,
}

/// A code `tender web` printed, as its 32 bytes.
struct Code([u8; 32]);

/// A session the bridge opened: its token, as hex, and its response key.
struct Session {
    can_send: bool,
    key: [u8; 32],
    token: String,
}

/// A request to the bridge, as a page sends it, with `Host` overridden where it is `Some`.
struct Asked<'a> {
    body: Option<serde_json::Value>,
    host: Option<&'a str>,
    method: Method,
    origin: OriginHeader<'a>,
    path: &'a str,
    token: Option<&'a str>,
}

/// The `Origin` a request carries.
enum OriginHeader<'a> {
    /// None at all.
    Absent,
    /// This one in place of the page's.
    Other(&'a str),
    /// The page's, on a `POST` only, as a browser sends it.
    Page,
}

impl<'a> Asked<'a> {
    fn new(method: Method, path: &'a str, token: Option<&'a str>) -> Self {
        Self {
            body: None,
            host: None,
            method,
            origin: OriginHeader::Page,
            path,
            token,
        }
    }
}

/// The bridge's answer to a request, with the nonce the request carried.
struct Answered {
    allow: Option<String>,
    body: Bytes,
    location: Option<String>,
    mac: Option<String>,
    nonce: [u8; 16],
    status: StatusCode,
}

impl Answered {
    /// Whether its `Tender-Mac` is the HMAC-SHA256 under `key` of the nonce, the status as two
    /// bytes big-endian, and the body (spec 01, The web bridge).
    fn signed_by(&self, key: &[u8; 32]) -> bool {
        let mut engine = HmacEngine::<sha256::Hash>::new(key);
        engine.input(&self.nonce);
        engine.input(&self.status.as_u16().to_be_bytes());
        engine.input(&self.body);
        let mac = Hmac::<sha256::Hash>::from_engine(engine).to_byte_array();
        self.mac.as_deref() == Some(hex(&mac).as_str())
    }

    fn json<T: DeserializeOwned>(&self) -> Result<T, Box<dyn Error>> {
        Ok(serde_json::from_slice(&self.body)?)
    }

    /// Its status and problem type, for a refusal.
    fn problem(&self) -> Result<(StatusCode, String), Box<dyn Error>> {
        let problem: serde_json::Value = self.json()?;
        let kind = problem
            .get("type")
            .and_then(serde_json::Value::as_str)
            .ok_or("a problem without a type")?;
        Ok((self.status, kind.to_string()))
    }
}

impl Web {
    /// Starts `tender web --port 0`, with `flags`, on `wallet`'s daemon, logging to `log`, and
    /// reads the code it prints first.
    fn start(wallet: &Wallet, log: &Path, flags: &[&str]) -> Result<(Self, Code), Box<dyn Error>> {
        let mut running = Running(
            wallet
                .command(&["web", "--port", "0"])
                .args(flags)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(fs::File::create(log)?)
                .spawn()?,
        );
        let printed = lines(running.0.stdout.take().ok_or("no stdout")?);
        let mut web = Self {
            nonce: Cell::new(0),
            port: 0,
            printed,
            running,
        };
        let (port, code) = web.link()?;
        web.port = port;
        Ok((web, code))
    }

    /// The next address and code it prints: the port and the code. No error names the code's
    /// line, which holds a credential.
    fn link(&self) -> Result<(u16, Code), Box<dyn Error>> {
        let line = || -> Result<String, Box<dyn Error>> {
            match self.printed.recv_timeout(WAIT) {
                Ok(line) => Ok(line?),
                Err(_) => Err(format!("tender web printed no line within {WAIT:?}").into()),
            }
        };
        let port = line()?
            .strip_prefix("http://127.0.0.1:")
            .and_then(|rest| rest.strip_suffix('/'))
            .and_then(|port| port.parse().ok())
            .ok_or("tender web printed a line that is not its bare address")?;
        let code = line()?
            .strip_prefix("Code: ")
            .and_then(unhex)
            .map(Code)
            .ok_or("tender web printed a line that is not a code")?;
        Ok((port, code))
    }

    /// Presses Enter in its terminal and reads the code it prints.
    fn press_enter(&mut self) -> Result<Code, Box<dyn Error>> {
        use std::io::Write as _;
        let stdin = self.running.0.stdin.as_mut().ok_or("no stdin")?;
        stdin.write_all(b"\n")?;
        stdin.flush()?;
        let (port, code) = self.link()?;
        assert_eq!(port, self.port);
        Ok(code)
    }

    fn origin(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    /// Sends `asked` with the `Origin` it names and a fresh `Tender-Nonce`.
    fn send(&self, wallet: &Wallet, asked: Asked<'_>) -> Result<Answered, Box<dyn Error>> {
        let Asked {
            body,
            host,
            method,
            origin,
            path,
            token,
        } = asked;
        let nonce = self.nonce.get() + 1;
        self.nonce.set(nonce);
        let nonce = nonce.to_be_bytes();
        let host = host.map_or_else(|| format!("127.0.0.1:{}", self.port), str::to_string);
        let mut request = Request::builder()
            .method(method.clone())
            .uri(path)
            .header(HOST, host)
            .header("tender-nonce", hex(&nonce));
        match origin {
            OriginHeader::Absent => {}
            OriginHeader::Other(other) => request = request.header(ORIGIN, other),
            OriginHeader::Page => {
                if method == Method::POST {
                    request = request.header(ORIGIN, self.origin());
                }
            }
        }
        if let Some(token) = token {
            request = request.header(AUTHORIZATION, format!("Bearer {token}"));
        }
        let body = match body {
            Some(body) => {
                request = request.header(CONTENT_TYPE, "application/json");
                Bytes::from(serde_json::to_vec(&body)?)
            }
            None => Bytes::new(),
        };
        let request = request.body(Full::new(body))?;
        let port = self.port;
        wallet.runtime.block_on(async {
            let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
            let (mut sender, connection) = http1::handshake(TokioIo::new(stream)).await?;
            tokio::spawn(connection);
            let response = sender.send_request(request).await?;
            let status = response.status();
            let allow = response
                .headers()
                .get(ALLOW)
                .map(|value| value.to_str().map(str::to_string))
                .transpose()?;
            let location = response
                .headers()
                .get(LOCATION)
                .map(|value| value.to_str().map(str::to_string))
                .transpose()?;
            let mac = response
                .headers()
                .get("tender-mac")
                .map(|value| value.to_str().map(str::to_string))
                .transpose()?;
            let body = response.into_body().collect().await?.to_bytes();
            Ok(Answered {
                allow,
                body,
                location,
                mac,
                nonce,
                status,
            })
        })
    }

    /// Posts to `/session` the id of `code`'s link.
    fn present(&self, wallet: &Wallet, code: &Code) -> Result<Answered, Box<dyn Error>> {
        let mut engine = sha256::Hash::engine();
        engine.input(format!("tender-web/id\0{}\0", self.origin()).as_bytes());
        engine.input(&code.0);
        let id = sha256::Hash::from_engine(engine).to_byte_array();
        let mut asked = Asked::new(Method::POST, "/session", None);
        asked.body = Some(serde_json::json!({ "id": hex(&id) }));
        self.send(wallet, asked)
    }

    /// The session `code`'s link opens, from a `200` signed under the code. No error names
    /// the answer's body, which holds the session's credentials.
    fn open(&self, wallet: &Wallet, code: &Code) -> Result<Session, Box<dyn Error>> {
        let answered = self.present(wallet, code)?;
        if answered.status != StatusCode::OK || !answered.signed_by(&code.0) {
            return Err(format!(
                "a link's first exchange answered {}, signed under its code: {}",
                answered.status,
                answered.signed_by(&code.0)
            )
            .into());
        }
        let opened: serde_json::Value = answered.json()?;
        let field = |name: &str| {
            opened
                .get(name)
                .and_then(serde_json::Value::as_str)
                .map(str::to_string)
        };
        let can_send = opened
            .get("can_send")
            .and_then(serde_json::Value::as_bool)
            .ok_or("a session without can_send")?;
        match (field("token"), field("key").as_deref().and_then(unhex)) {
            (Some(token), Some(key)) if unhex::<32>(&token).is_some() => Ok(Session {
                can_send,
                key,
                token,
            }),
            _ => Err("a session's token or key is not 64 lowercase hex digits".into()),
        }
    }

    /// A signed `200` to `GET path` under `session`, parsed.
    fn read<T: DeserializeOwned>(
        &self,
        wallet: &Wallet,
        session: &Session,
        path: &str,
    ) -> Result<T, Box<dyn Error>> {
        let answered = self.send(wallet, Asked::new(Method::GET, path, Some(&session.token)))?;
        if answered.status != StatusCode::OK || !answered.signed_by(&session.key) {
            return Err(format!(
                "GET {path} answered {}, signed: {}: {}",
                answered.status,
                answered.signed_by(&session.key),
                String::from_utf8_lossy(&answered.body)
            )
            .into());
        }
        answered.json()
    }

    /// The event stream, through a ticket `session` takes, once the bridge has answered it.
    fn subscribe(&self, wallet: &Wallet, session: &Session) -> Result<EventStream, Box<dyn Error>> {
        let answered = self.send(
            wallet,
            Asked::new(Method::POST, "/api/events/ticket", Some(&session.token)),
        )?;
        if answered.status != StatusCode::OK || !answered.signed_by(&session.key) {
            return Err(format!("a ticket was answered {}", answered.status).into());
        }
        let ticket: serde_json::Value = answered.json()?;
        let ticket = ticket
            .get("ticket")
            .and_then(serde_json::Value::as_str)
            .ok_or("an answer without a ticket")?;
        let request = Request::builder()
            .method(Method::GET)
            .uri(format!("/api/events?ticket={ticket}"))
            .header(HOST, format!("127.0.0.1:{}", self.port))
            .header(ACCEPT, "text/event-stream")
            .body(Full::new(Bytes::new()))?;
        let port = self.port;
        wallet.runtime.block_on(async {
            let stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await?;
            let (mut sender, connection) = http1::handshake(TokioIo::new(stream)).await?;
            tokio::spawn(connection);
            let response = sender.send_request(request).await?;
            if response.status() != StatusCode::OK {
                return Err(format!("the event stream answered {}", response.status()).into());
            }
            Ok(EventStream {
                body: response.into_body(),
                buffered: VecDeque::new(),
                parser: tender_api::sse::Parser::default(),
            })
        })
    }
}

/// `bytes` as lowercase hex.
fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    })
}

/// The `N` bytes `text` names, when it is exactly `2 * N` lowercase hex digits.
fn unhex<const N: usize>(text: &str) -> Option<[u8; N]> {
    let digits = text.as_bytes();
    if digits.len() != 2 * N
        || !digits
            .iter()
            .all(|d| matches!(d, b'0'..=b'9' | b'a'..=b'f'))
    {
        return None;
    }
    let mut bytes = [0; N];
    bytes
        .iter_mut()
        .zip(digits.as_chunks::<2>().0)
        .try_for_each(|(byte, pair)| {
            *byte = u8::from_str_radix(std::str::from_utf8(pair).ok()?, 16).ok()?;
            Some(())
        })?;
    Some(bytes)
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn a_session_through_the_web_bridge_receives_and_sends_only_when_allowed()
-> Result<(), Box<dyn Error>> {
    let (project, wallet) = fresh_with_rgs()?;
    let log = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("{}.tender-web.log", project.name()));
    let (mut web, first) = Web::start(&wallet, &log, &[])?;
    a_link_presented_again_closes_its_session(&web, &wallet, &first)?;

    // Spec 01: Enter prints a new code, and stdin closing ends only the bridge's reading of Enter.
    let second = web.press_enter()?;
    let session = web.open(&wallet, &second)?;
    assert!(!session.can_send);
    drop(web.running.0.stdin.take());
    let balance: tender_api::Balance = web.read(&wallet, &session, "/api/balance")?;
    synced_as_on_a_first_start(&balance)?;

    let mut events = web.subscribe(&wallet, &session)?;
    let mut asked = Asked::new(Method::POST, "/api/invoices", Some(&session.token));
    asked.body = Some(serde_json::json!({ "amount_msat": FIRST_MSAT, "description": "web" }));
    let made = web.send(&wallet, asked)?;
    assert_eq!(
        (made.status, made.signed_by(&session.key)),
        (StatusCode::CREATED, true),
        "{}",
        String::from_utf8_lossy(&made.body)
    );
    let made: tender_api::Invoice = made.json()?;
    assert_eq!(made.lsp_fee_msat.map(|fee| fee.0.0), Some(500_000));
    project.node("payer", &["bolt11-send", &made.bolt11])?;
    let path = format!("/invoices/{}", made.payment_hash);
    assert_eq!(
        events
            .wait_for(&wallet, tender_api::EVENT_INVOICE_PAID)?
            .path,
        path
    );
    let paid: tender_api::Invoice = web.read(&wallet, &session, &format!("/api{path}"))?;
    assert_eq!(
        (
            paid.state,
            paid.received_msat.map(|msat| msat.0.0),
            paid.withheld_msat.map(|msat| msat.0.0)
        ),
        (
            tender_api::InvoiceState::Paid,
            Some(49_500_000),
            Some(500_000)
        )
    );

    let (invoice, hash) = payer_invoice(&project, "10000sat")?;
    a_bridge_without_allow_send_forwards_no_send(&web, &wallet, &session, &invoice, &hash)?;

    a_request_of_another_origin_is_refused(&web, &wallet, &session)?;

    // Spec 01: on SIGTERM the bridge exits without waiting on a client, here one that holds the
    // event stream open, and the daemon goes on.
    kill_process(Pid::from_child(&web.running.0), Signal::TERM)?;
    let stopped = exited(&mut web.running, "tender web", "tender web to stop")?;
    assert!(stopped.success(), "tender web stopped with {stopped}");
    drop(events);
    assert_eq!(
        wallet.run(&["balance"])?,
        "49500000 msat spendable, 0 msat pending"
    );

    let log = log.with_extension("allow-send.log");
    let (web, code) = Web::start(&wallet, &log, &["--allow-send"])?;
    let session = web.open(&wallet, &code)?;
    assert!(session.can_send);
    a_session_allowed_to_send_pays_once(&web, &wallet, &session, &invoice, &hash)
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn a_session_through_the_web_bridge_sends_on_chain_only_when_allowed() -> Result<(), Box<dyn Error>>
{
    let (project, lsp_id) = bootstrapped(&[])?;
    // Before the wallet's first start reads the estimate, which the Esplora server then caches.
    project.settle_fee_estimate(5)?;
    let wallet = Wallet::new(&project, &lsp_id, NO_RGS, &[])?;
    // Three coins, so each send before the first block has a confirmed one of its own.
    for _ in 0..3 {
        project.send_to_address(&wallet.run(&["address"])?, 100_000)?;
    }
    project.mine(1)?;
    lsp_at_tip(&project)?;
    wait_for_no_channel_balance(&wallet, 300_000_000, "three confirmed deposits")?;

    let mut events = wallet.subscribe()?;
    let (earlier_id, earlier_txid, _) = start_direct_payment(
        &wallet,
        &mut events,
        &["pay", &new_harness_address(&project)?, "10000000"],
    )?;
    a_bridge_without_allow_send_only_reads_on_chain(&project, &wallet, &earlier_id, &earlier_txid)?;

    let log = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("{}.tender-web.allow-send.log", project.name()));
    let (web, code) = Web::start(&wallet, &log, &["--allow-send"])?;
    let session = web.open(&wallet, &code)?;
    assert!(session.can_send);
    a_session_allowed_to_send_sends_on_chain(&project, &web, &wallet, &session)
}

/// Spec 01: without `--allow-send` a send on chain is read, and neither made nor bumped.
fn a_bridge_without_allow_send_only_reads_on_chain(
    project: &Project,
    wallet: &Wallet,
    id: &str,
    txid: &str,
) -> Result<(), Box<dyn Error>> {
    let log = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join(format!("{}.tender-web.log", project.name()));
    let (web, code) = Web::start(wallet, &log, &[])?;
    let session = web.open(wallet, &code)?;
    assert!(!session.can_send);

    let new_id = "71".repeat(32);
    let refused_posts = [
        (
            "/api/onchain-payments/preflight".to_string(),
            serde_json::json!({
                "address": new_harness_address(project)?,
                "amount_msat": "10000000",
            }),
        ),
        (
            "/api/onchain-payments".to_string(),
            serde_json::json!({
                "id": new_id,
                "address": new_harness_address(project)?,
                "amount_msat": "10000000",
            }),
        ),
        (
            format!("/api/onchain-payments/{id}/bump"),
            serde_json::json!({ "fee_rate_sat_per_kvb": 10_000 }),
        ),
    ];
    for (path, body) in refused_posts {
        let mut asked = Asked::new(Method::POST, &path, Some(&session.token));
        asked.body = Some(body);
        let refused = web.send(wallet, asked)?;
        assert_eq!(
            (refused.problem()?, refused.mac, refused.allow),
            (
                (StatusCode::NOT_FOUND, "/problems/web-not-found".to_string()),
                None,
                None
            ),
            "{path}"
        );
    }

    let present: tender_api::OnchainPayment =
        web.read(wallet, &session, &format!("/api/onchain-payments/{id}"))?;
    assert_eq!(
        (present.state, present.txid.as_deref()),
        (tender_api::OnchainPaymentState::Confirming, Some(txid))
    );
    let path = format!("/api/onchain-payments/{new_id}");
    let absent = web.send(wallet, Asked::new(Method::GET, &path, Some(&session.token)))?;
    assert_eq!(
        (absent.problem()?, absent.signed_by(&session.key)),
        (
            (StatusCode::NOT_FOUND, "/problems/not-found".to_string()),
            true
        )
    );
    Ok(())
}

/// Spec 01: with `--allow-send` a session sends on chain, overriding a refusal only by asking
/// again, bumps the send's fee and sends everything.
fn a_session_allowed_to_send_sends_on_chain(
    project: &Project,
    web: &Web,
    wallet: &Wallet,
    session: &Session,
) -> Result<(), Box<dyn Error>> {
    const AMOUNT_MSAT: u64 = 20_000_000;
    let recipient = new_harness_address(project)?;
    let mut events = web.subscribe(wallet, session)?;

    let id = "72".repeat(32);
    let path = format!("/onchain-payments/{id}");
    let replacement = a_send_bid_below_the_estimate_is_bumped(
        project,
        web,
        wallet,
        session,
        &mut events,
        &id,
        &recipient,
        AMOUNT_MSAT,
    )?;
    let second_txid = a_duplicate_is_sent_only_when_asked(
        web,
        wallet,
        session,
        &mut events,
        &path,
        &recipient,
        AMOUNT_MSAT,
    )?;

    project.mine(1)?;
    lsp_at_tip(project)?;
    wait_for_onchain_event(
        &mut events,
        wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMED,
        &path,
    )?;
    let confirmed: tender_api::OnchainPayment =
        web.read(wallet, session, &format!("/api{path}"))?;
    assert_eq!(
        (confirmed.state, confirmed.txid.as_deref()),
        (
            tender_api::OnchainPaymentState::Confirmed,
            Some(replacement.as_str())
        )
    );
    assert!(!unconfirmed(project, &second_txid)?);
    assert_eq!(
        received_confirmed_btc(project, &recipient)?,
        msat_to_btc(2 * AMOUNT_MSAT)?
    );

    a_session_sends_everything(project, web, wallet, session, &mut events)
}

/// Sends under `id` at 1 sat/vB, refused until it says `below_estimate`, then bumps it to
/// 10 sat/vB and returns the replacement's txid.
#[expect(
    clippy::too_many_arguments,
    reason = "one step of one scenario, over its fixtures"
)]
fn a_send_bid_below_the_estimate_is_bumped(
    project: &Project,
    web: &Web,
    wallet: &Wallet,
    session: &Session,
    events: &mut EventStream,
    id: &str,
    recipient: &str,
    amount_msat: u64,
) -> Result<String, Box<dyn Error>> {
    let path = format!("/onchain-payments/{id}");
    let body = |below_estimate: bool| {
        serde_json::json!({
            "id": id,
            "address": recipient,
            "amount_msat": amount_msat.to_string(),
            "fee_rate_sat_per_kvb": 1_000,
            "below_estimate": below_estimate,
        })
    };
    let below = post_signed(web, wallet, session, "/api/onchain-payments", body(false))?;
    assert_eq!(
        below.problem()?,
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            "/problems/fee-rate-below-estimate".to_string()
        )
    );
    assert_eq!(
        below
            .json::<serde_json::Value>()?
            .get("estimate_sat_per_kvb")
            .and_then(serde_json::Value::as_u64),
        Some(5_000)
    );
    let (status, _, _) = wallet.api(Method::GET, &path, Bytes::new())?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let checked = checked_through_the_bridge(
        web,
        wallet,
        session,
        serde_json::json!({
            "address": recipient,
            "amount_msat": amount_msat.to_string(),
            "fee_rate_sat_per_kvb": 1_000,
            "below_estimate": true,
        }),
    )?;
    let txid = sent_through_the_bridge(web, wallet, session, events, id, body(true))?;
    let sent: tender_api::OnchainPayment = web.read(wallet, session, &format!("/api{path}"))?;
    assert_eq!(
        quoted(&checked),
        (
            tender_api::OnchainPaymentSource::Direct,
            amount_msat,
            known_fee_msat(&sent)?
        )
    );

    let bumped = post_signed(
        web,
        wallet,
        session,
        &format!("/api{path}/bump"),
        serde_json::json!({ "fee_rate_sat_per_kvb": 10_000 }),
    )?;
    assert_eq!(
        bumped.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&bumped.body)
    );
    let replaced: tender_api::OnchainPayment = web.read(wallet, session, &format!("/api{path}"))?;
    assert_eq!(
        (replaced.state, replaced.fee_rate_sat_per_kvb),
        (tender_api::OnchainPaymentState::Confirming, 10_000)
    );
    let replacement = replaced.txid.ok_or("a bumped send without a txid")?;
    assert_ne!(replacement, txid);
    wait_for_tx_in_mempool(project, &replacement)?;
    assert!(!raw_mempool(project)?.contains(&txid));
    Ok(replacement)
}

/// A second send matching the open one at `path` is refused naming it, until a new id says
/// `send_anyway`; returns that send's txid.
fn a_duplicate_is_sent_only_when_asked(
    web: &Web,
    wallet: &Wallet,
    session: &Session,
    events: &mut EventStream,
    path: &str,
    recipient: &str,
    amount_msat: u64,
) -> Result<String, Box<dyn Error>> {
    let body = |id: &str, send_anyway: bool| {
        serde_json::json!({
            "id": id,
            "address": recipient,
            "amount_msat": amount_msat.to_string(),
            "send_anyway": send_anyway,
        })
    };
    let refused = post_signed(
        web,
        wallet,
        session,
        "/api/onchain-payments",
        body(&"73".repeat(32), false),
    )?;
    assert_eq!(
        (refused.problem()?, refused.location.as_deref()),
        (
            (
                StatusCode::CONFLICT,
                tender_api::PROBLEM_ONCHAIN_PAYMENT_DUPLICATE.to_string()
            ),
            Some(format!("/api{path}").as_str())
        )
    );
    let check = |send_anyway: bool| {
        serde_json::json!({
            "address": recipient,
            "amount_msat": amount_msat.to_string(),
            "send_anyway": send_anyway,
        })
    };
    let refused = post_signed(
        web,
        wallet,
        session,
        "/api/onchain-payments/preflight",
        check(false),
    )?;
    assert_eq!(
        (refused.problem()?, refused.location.as_deref()),
        (
            (
                StatusCode::CONFLICT,
                tender_api::PROBLEM_ONCHAIN_PAYMENT_DUPLICATE.to_string()
            ),
            Some(format!("/api{path}").as_str())
        )
    );
    let checked = checked_through_the_bridge(web, wallet, session, check(true))?;
    let id = "74".repeat(32);
    let txid = sent_through_the_bridge(web, wallet, session, events, &id, body(&id, true))?;
    let sent: tender_api::OnchainPayment =
        web.read(wallet, session, &format!("/api/onchain-payments/{id}"))?;
    assert_eq!(
        quoted(&checked),
        (
            tender_api::OnchainPaymentSource::Direct,
            amount_msat,
            known_fee_msat(&sent)?
        )
    );
    Ok(txid)
}

/// `all: true` leaves the wallet empty and the address with what the send says it paid.
fn a_session_sends_everything(
    project: &Project,
    web: &Web,
    wallet: &Wallet,
    session: &Session,
    events: &mut EventStream,
) -> Result<(), Box<dyn Error>> {
    let recipient = new_harness_address(project)?;
    let id = "75".repeat(32);
    let path = format!("/onchain-payments/{id}");
    let checked = checked_through_the_bridge(
        web,
        wallet,
        session,
        serde_json::json!({ "address": recipient, "all": true }),
    )?;
    sent_through_the_bridge(
        web,
        wallet,
        session,
        events,
        &id,
        serde_json::json!({ "id": id, "address": recipient, "all": true }),
    )?;
    project.mine(1)?;
    lsp_at_tip(project)?;
    wait_for_onchain_event(
        events,
        wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMED,
        &path,
    )?;
    let swept: tender_api::OnchainPayment = web.read(wallet, session, &format!("/api{path}"))?;
    assert_eq!(swept.state, tender_api::OnchainPaymentState::Confirmed);
    let amount_msat = swept.amount_msat.ok_or("send all without an amount")?.0.0;
    assert_eq!(
        quoted(&checked),
        (
            tender_api::OnchainPaymentSource::Direct,
            amount_msat,
            known_fee_msat(&swept)?
        )
    );
    assert_eq!(
        received_confirmed_btc(project, &recipient)?,
        msat_to_btc(amount_msat)?
    );
    balance_once(wallet, 0, "everything sent", |b| {
        b.spendable_msat.0.0 == 0 && b.pending.is_empty() && !b.uncounted
    })?;
    Ok(())
}

/// The `200` answer to the check of the send `body` asks for, through the bridge.
fn checked_through_the_bridge(
    web: &Web,
    wallet: &Wallet,
    session: &Session,
    body: serde_json::Value,
) -> Result<tender_api::OnchainPaymentPreflight, Box<dyn Error>> {
    let checked = post_signed(
        web,
        wallet,
        session,
        "/api/onchain-payments/preflight",
        body,
    )?;
    assert_eq!(
        checked.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&checked.body)
    );
    checked.json()
}

/// The `200` answer to the daemon's check of the send `body` asks for.
fn checked_by_the_daemon(
    wallet: &Wallet,
    body: &serde_json::Value,
) -> Result<tender_api::OnchainPaymentPreflight, Box<dyn Error>> {
    let (status, _, checked) = wallet.api_post("/onchain-payments/preflight", body)?;
    assert_eq!(status, StatusCode::OK, "{checked}");
    Ok(serde_json::from_value(checked)?)
}

/// What a check says would pay the send, what would arrive and the fee, in millisatoshis.
fn quoted(
    checked: &tender_api::OnchainPaymentPreflight,
) -> (tender_api::OnchainPaymentSource, u64, u64) {
    (
        checked.source,
        checked.amount_msat.0.0,
        checked.fee_msat.0.0,
    )
}

/// Makes the send `id` that `body` asks for through the bridge, answered `201` naming it, and
/// returns its txid once `events` says it is confirming.
fn sent_through_the_bridge(
    web: &Web,
    wallet: &Wallet,
    session: &Session,
    events: &mut EventStream,
    id: &str,
    body: serde_json::Value,
) -> Result<String, Box<dyn Error>> {
    let path = format!("/onchain-payments/{id}");
    let made = post_signed(web, wallet, session, "/api/onchain-payments", body)?;
    assert_eq!(
        (made.status, made.location.as_deref()),
        (StatusCode::CREATED, Some(format!("/api{path}").as_str())),
        "{}",
        String::from_utf8_lossy(&made.body)
    );
    wait_for_onchain_event(
        events,
        wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMING,
        &path,
    )?;
    let sent: tender_api::OnchainPayment = web.read(wallet, session, &format!("/api{path}"))?;
    Ok(sent.txid.ok_or("a confirming send without a txid")?)
}

/// Spec 01: without `--allow-send` the three routes of a send are unserved, so the daemon never
/// sees one.
fn a_bridge_without_allow_send_forwards_no_send(
    web: &Web,
    wallet: &Wallet,
    session: &Session,
    invoice: &str,
    hash: &str,
) -> Result<(), Box<dyn Error>> {
    for path in [
        "/api/payments",
        "/api/payments/preflight",
        "/api/payments/estimate-fee",
    ] {
        let mut asked = Asked::new(Method::POST, path, Some(&session.token));
        asked.body = Some(serde_json::json!({ "bolt11": invoice }));
        let refused = web.send(wallet, asked)?;
        assert_eq!(
            (refused.problem()?, refused.mac),
            (
                (StatusCode::NOT_FOUND, "/problems/web-not-found".to_string()),
                None
            ),
            "{path}"
        );
    }
    let (status, _, _) = wallet.api(Method::GET, &format!("/payments/{hash}"), Bytes::new())?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    Ok(())
}

/// A `POST` of the send of `invoice` to `path` under `session`, its answer signed.
fn post_send(
    web: &Web,
    wallet: &Wallet,
    session: &Session,
    path: &str,
    invoice: &str,
) -> Result<Answered, Box<dyn Error>> {
    post_signed(
        web,
        wallet,
        session,
        path,
        serde_json::json!({ "bolt11": invoice }),
    )
}

/// A `POST` of `body` to `path` under `session`, its answer signed.
fn post_signed(
    web: &Web,
    wallet: &Wallet,
    session: &Session,
    path: &str,
    body: serde_json::Value,
) -> Result<Answered, Box<dyn Error>> {
    let mut asked = Asked::new(Method::POST, path, Some(&session.token));
    asked.body = Some(body);
    let answered = web.send(wallet, asked)?;
    if !answered.signed_by(&session.key) {
        return Err(format!("POST {path} answered {}, unsigned", answered.status).into());
    }
    Ok(answered)
}

/// Spec 01: the preflight and the estimate of the send of `invoice`, answering the routing fee
/// estimated.
fn a_send_is_checked_and_estimated(
    web: &Web,
    wallet: &Wallet,
    session: &Session,
    invoice: &str,
    hash: &str,
) -> Result<tender_api::MsatString, Box<dyn Error>> {
    let ok = |path: &str| -> Result<Answered, Box<dyn Error>> {
        let answered = post_send(web, wallet, session, path, invoice)?;
        if answered.status != StatusCode::OK {
            return Err(format!(
                "POST {path} answered {}: {}",
                answered.status,
                String::from_utf8_lossy(&answered.body)
            )
            .into());
        }
        Ok(answered)
    };

    let preflight: tender_api::PaymentPreflight = ok("/api/payments/preflight")?.json()?;
    // The default limit: 1% of the amount plus 50 sat.
    assert_eq!(
        (
            preflight.payment_hash.as_str(),
            preflight.attempt,
            preflight.amount_msat.map(|msat| msat.0.0),
            preflight.fit,
            preflight.max_fee_msat.map(|msat| msat.0.0),
        ),
        (
            hash,
            tender_api::PreflightAttempt::First,
            Some(10_000_000),
            Some(tender_api::PreflightFit::Fits),
            Some(150_000),
        ),
        "{preflight:?}"
    );

    // The invoice has no route hint, so there is no route until the snapshot is applied.
    let mut estimate = None;
    until("an estimate of the send's routing fee", WAIT, || {
        estimate = Some(
            ok("/api/payments/estimate-fee")
                .and_then(|answered| answered.json::<tender_api::RoutingFeeEstimate>()),
        );
        Ok(matches!(
            estimate,
            Some(Ok(tender_api::RoutingFeeEstimate::Estimated { .. }) | Err(_))
        ))
    })
    .map_err(|error| format!("{error}; the last estimate was {estimate:?}"))?;
    let Some(Ok(tender_api::RoutingFeeEstimate::Estimated { fee_msat, .. })) = estimate else {
        return Err(format!("no estimate: {estimate:?}").into());
    };

    Ok(fee_msat)
}

/// Spec 01: with `--allow-send` a session checks a send, estimates its fee and makes it, and a
/// repeat is answered with the send already made.
fn a_session_allowed_to_send_pays_once(
    web: &Web,
    wallet: &Wallet,
    session: &Session,
    invoice: &str,
    hash: &str,
) -> Result<(), Box<dyn Error>> {
    let fee_msat = a_send_is_checked_and_estimated(web, wallet, session, invoice, hash)?;
    let post = || post_send(web, wallet, session, "/api/payments", invoice);

    let mut events = web.subscribe(wallet, session)?;
    let made = post()?;
    assert_eq!(
        (made.status, made.location.as_deref()),
        (
            StatusCode::CREATED,
            Some(format!("/api/payments/{hash}").as_str())
        ),
        "{}",
        String::from_utf8_lossy(&made.body)
    );
    let path = format!("/payments/{hash}");
    assert_eq!(
        events
            .wait_for(wallet, tender_api::EVENT_PAYMENT_SUCCEEDED)?
            .path,
        path
    );
    let paid: tender_api::Payment = web.read(wallet, session, &format!("/api{path}"))?;
    assert_eq!(
        (paid.state, paid.fee_msat),
        (
            tender_api::PaymentState::Succeeded,
            tender_api::Fee::Known(fee_msat)
        )
    );

    let repeated = post()?;
    assert_eq!(
        (repeated.problem()?, repeated.location.as_deref()),
        (
            (StatusCode::CONFLICT, "/problems/payment-exists".to_string()),
            Some(format!("/api/payments/{hash}").as_str())
        )
    );

    let activity: tender_api::ActivityPage = web.read(wallet, session, "/api/activity")?;
    assert!(
        activity.entries.iter().any(|item| matches!(
            item,
            tender_api::ActivityPageItem::Entry(entry) if matches!(
                &entry.kind,
                tender_api::ActivityKind::LnSend { payment_hash, .. } if payment_hash == hash
            )
        )),
        "{activity:?}"
    );
    assert_eq!(
        wallet.run(&["balance"])?,
        format!(
            "{} msat spendable, 0 msat pending",
            49_500_000 - 10_000_000 - fee_msat.0.0
        )
    );
    Ok(())
}

/// Spec 01: a code presented again closes the session it opened, answered signed under it.
fn a_link_presented_again_closes_its_session(
    web: &Web,
    wallet: &Wallet,
    first: &Code,
) -> Result<(), Box<dyn Error>> {
    let closed = web.open(wallet, first)?;
    let again = web.present(wallet, first)?;
    assert_eq!(
        (again.problem()?, again.signed_by(&first.0)),
        (
            (
                StatusCode::UNAUTHORIZED,
                "/problems/web-link-used".to_string()
            ),
            true
        )
    );
    let refused = web.send(
        wallet,
        Asked::new(Method::GET, "/api/balance", Some(&closed.token)),
    )?;
    assert_eq!(
        (refused.problem()?, refused.mac),
        (
            (
                StatusCode::UNAUTHORIZED,
                "/problems/web-unauthorized".to_string()
            ),
            None
        )
    );
    Ok(())
}

/// Spec 01, Failure modes: the Lightning wallet syncs as the node starts, so its time is set; until
/// the on-chain wallet's first sync ends, its time and `synced_at` are null, and after it
/// `synced_at` is the older of the two.
fn synced_as_on_a_first_start(balance: &tender_api::Balance) -> Result<(), Box<dyn Error>> {
    let parsed = |time: &Option<String>| {
        time.as_deref()
            .map(tender_api::time::parse_rfc3339)
            .transpose()
    };
    let (lightning, onchain, synced) = (
        parsed(&balance.lightning_synced_at)?,
        parsed(&balance.onchain_synced_at)?,
        parsed(&balance.synced_at)?,
    );
    let lightning = lightning.ok_or_else(|| format!("no Lightning sync time: {balance:?}"))?;
    assert_eq!(
        synced,
        onchain.map(|onchain| lightning.min(onchain)),
        "{balance:?}"
    );
    Ok(())
}

/// Spec 01: a request whose `Host` is a rebound name's, a `POST` whose `Origin` is another's, and
/// a `POST` with no `Origin` are each refused, unsigned, before the credential is looked at.
fn a_request_of_another_origin_is_refused(
    web: &Web,
    wallet: &Wallet,
    session: &Session,
) -> Result<(), Box<dyn Error>> {
    let mut rebound = Asked::new(Method::GET, "/api/balance", Some(&session.token));
    rebound.host = Some("rebind.example");
    let other = format!("http://localhost:{}", web.port);
    let mut crossed = Asked::new(Method::POST, "/api/invoices", Some(&session.token));
    crossed.origin = OriginHeader::Other(&other);
    crossed.body = Some(serde_json::json!({ "amount_msat": "1000" }));
    let mut bare = Asked::new(Method::POST, "/api/invoices", Some(&session.token));
    bare.origin = OriginHeader::Absent;
    bare.body = Some(serde_json::json!({ "amount_msat": "1000" }));
    let refused = [rebound, crossed, bare]
        .into_iter()
        .map(|asked| {
            let answered = web.send(wallet, asked)?;
            Ok((answered.problem()?, answered.mac))
        })
        .collect::<Result<Vec<_>, Box<dyn Error>>>()?;
    let refusal = |kind: &str| ((StatusCode::FORBIDDEN, kind.to_string()), None);
    assert_eq!(
        refused,
        [
            refusal("/problems/web-wrong-host"),
            refusal("/problems/web-wrong-origin"),
            refusal("/problems/web-no-origin"),
        ]
    );
    Ok(())
}

/// Parses `id <64-hex>` and `sent <txid>, ...` from `tender pay <address> <amount>` stdout.
fn parse_onchain_pay_output(output: &str) -> Result<(String, String), Box<dyn Error>> {
    let mut lines = output.lines();
    let id = lines
        .next()
        .and_then(|line| line.strip_prefix("id "))
        .ok_or_else(|| format!("missing `id <hex>` line: {output:?}"))?
        .to_string();
    let sent_line = lines
        .next()
        .ok_or_else(|| format!("missing `sent <txid>` line: {output:?}"))?;
    let txid = parse_onchain_sent_txid(sent_line)?;
    Ok((id, txid))
}

fn new_harness_address(project: &Project) -> Result<String, Box<dyn Error>> {
    Ok(project.rpc_str(
        Endpoint::Wallet,
        "getnewaddress",
        &Params::Positional(Vec::new()),
    )?)
}

fn received_confirmed_btc(project: &Project, address: &str) -> Result<String, Box<dyn Error>> {
    let params = Params::Positional(vec![address.into(), 1.into()]);
    Ok(project.rpc_raw(Endpoint::Wallet, "getreceivedbyaddress", &params)?)
}

fn wait_for_onchain_event(
    events: &mut EventStream,
    wallet: &Wallet,
    kind: &str,
    path: &str,
) -> Result<(), Box<dyn Error>> {
    loop {
        let seen = events.wait_for(wallet, kind)?;
        if seen.path == path {
            return Ok(());
        }
    }
}

fn assert_onchain_conflict(
    wallet: &Wallet,
    id: &str,
    address: &str,
    amount_msat: &str,
    expected_type: &str,
    expected_location: &str,
) -> Result<serde_json::Value, Box<dyn Error>> {
    let (status, location, problem) = wallet.api_post(
        "/onchain-payments",
        &serde_json::json!({
            "id": id,
            "address": address,
            "amount_msat": amount_msat,
        }),
    )?;
    assert_eq!(status, StatusCode::CONFLICT, "{problem}");
    assert_eq!(location.as_deref(), Some(expected_location));
    assert_eq!(
        problem.get("type").and_then(serde_json::Value::as_str),
        Some(expected_type)
    );
    Ok(problem)
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn an_onchain_send_splices_out_and_the_address_receives_it() -> Result<(), Box<dyn Error>> {
    const SEND_MSAT: &str = "20000000";
    let (project, wallet) = with_a_channel()?;
    let opened = the_channel(&project)?;
    let opened_txid = funding_txid(&opened)?.to_string();
    let recipient = new_harness_address(&project)?;
    let mut events = wallet.subscribe()?;

    let checked = checked_by_the_daemon(
        &wallet,
        &serde_json::json!({ "address": recipient, "amount_msat": SEND_MSAT }),
    )?;
    let output = wallet.run(&["pay", &recipient, SEND_MSAT])?;
    let (id, txid) = parse_onchain_pay_output(&output)?;
    let path = format!("/onchain-payments/{id}");
    wait_for_onchain_event(
        &mut events,
        &wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMING,
        &path,
    )?;

    let confirming: tender_api::OnchainPayment = wallet.api_get(&path)?;
    assert_eq!(confirming.id, id);
    assert_eq!(confirming.address, recipient);
    assert_eq!(confirming.amount_msat.map(|a| a.0.0), Some(20_000_000));
    assert_eq!(
        confirming.state,
        tender_api::OnchainPaymentState::Confirming
    );
    assert_eq!(confirming.txid.as_deref(), Some(txid.as_str()));
    assert_eq!(confirming.confirmations, Some(0));
    let tender_api::Fee::Known(fee) = confirming.fee_msat else {
        panic!("expected known fee_msat, got: {confirming:?}");
    };
    assert!(fee.0.0 > 0, "{confirming:?}");
    assert_eq!(
        quoted(&checked),
        (
            tender_api::OnchainPaymentSource::SpliceOut,
            20_000_000,
            fee.0.0
        )
    );

    let dup_problem = assert_onchain_conflict(
        &wallet,
        &"11".repeat(32),
        &recipient,
        SEND_MSAT,
        tender_api::PROBLEM_ONCHAIN_PAYMENT_DUPLICATE,
        &path,
    )?;
    assert_eq!(dup_problem["existing_id"], id);
    assert_onchain_conflict(
        &wallet,
        &id,
        &recipient,
        SEND_MSAT,
        tender_api::PROBLEM_ONCHAIN_PAYMENT_EXISTS,
        &path,
    )?;
    assert_onchain_conflict(
        &wallet,
        &id,
        &recipient,
        "15000000",
        tender_api::PROBLEM_ONCHAIN_PAYMENT_ID_CONFLICT,
        &path,
    )?;

    project.mine(1)?;
    lsp_at_tip(&project)?;
    wait_for_onchain_event(
        &mut events,
        &wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMED,
        &path,
    )?;

    let confirmed: tender_api::OnchainPayment = wallet.api_get(&path)?;
    assert_eq!(confirmed.state, tender_api::OnchainPaymentState::Confirmed);
    assert_eq!(confirmed.txid.as_deref(), Some(txid.as_str()));
    assert!(
        confirmed.confirmations.is_some_and(|c| c >= 1),
        "{confirmed:?}"
    );
    assert_eq!(received_confirmed_btc(&project, &recipient)?, "0.00020000");

    let spliced = wait_for_spliced_channel(&project, &opened_txid)?;
    assert_eq!(funding_txid(&spliced)?, txid);

    let expected_spendable = 49_500_000 - 20_000_000 - fee.0.0;
    let after = balance_once(
        &wallet,
        expected_spendable,
        "spendable balance after splice-out",
        |b| b.spendable_msat.0.0 == expected_spendable && b.pending.is_empty(),
    )?;
    assert_eq!(after.spendable_msat.0.0, expected_spendable);
    assert!(!after.uncounted);
    Ok(())
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn a_deposit_during_a_send_waits_then_is_spliced_in_once_the_send_locks()
-> Result<(), Box<dyn Error>> {
    let (project, wallet) = with_a_channel()?;
    let recipient = new_harness_address(&project)?;
    let mut events = wallet.subscribe()?;

    let output = wallet.run(&["pay", &recipient, "20000000"])?;
    let (id, send_txid) = parse_onchain_pay_output(&output)?;
    let path = format!("/onchain-payments/{id}");
    wait_for_onchain_event(
        &mut events,
        &wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMING,
        &path,
    )?;

    let deposit_addr = wallet.run(&["address"])?;
    let deposit_txid = project.send_to_address(&deposit_addr, 50_000)?;
    events.wait_for(&wallet, tender_api::EVENT_ONCHAIN_RECEIVED)?;

    // Confirm only the deposit so the splice-out stays unlocked in the mempool.
    let miner_addr = new_harness_address(&project)?;
    rpc(
        &project,
        "generateblock",
        vec![miner_addr.into(), serde_json::json!([deposit_txid])],
    )?;
    lsp_at_tip(&project)?;
    events.wait_for(&wallet, tender_api::EVENT_ONCHAIN_RECEIVED)?;

    let waiting: tender_api::Balance = wallet.api_get("/balance")?;
    assert!(
        waiting.pending.iter().any(|part| {
            matches!(
                part,
                tender_api::PendingPart::Waiting { amount_msat } if amount_msat.0.0 == 50_000_000
            )
        }),
        "expected confirmed deposit to wait during unlocked splice-out: {waiting:?}"
    );
    assert!(unconfirmed(&project, &send_txid)?);

    project.mine(1)?;
    lsp_at_tip(&project)?;
    wait_for_onchain_event(
        &mut events,
        &wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMED,
        &path,
    )?;
    events.wait_for(&wallet, tender_api::EVENT_SPLICE_IN_STARTED)?;
    let splice_in_txid = wait_for_mempool_tx(&project, &send_txid)?;

    project.mine(1)?;
    lsp_at_tip(&project)?;
    events.wait_for(&wallet, tender_api::EVENT_SPLICE_IN_CONFIRMED)?;
    let spliced = wait_for_spliced_channel(&project, &send_txid)?;
    assert_eq!(funding_txid(&spliced)?, splice_in_txid);
    Ok(())
}

fn wait_for_splice_locked(
    project: &Project,
    wallet: &Wallet,
    prev_funding_txid: &str,
    expected_txid: &str,
) -> Result<(), Box<dyn Error>> {
    let spliced = wait_for_spliced_channel(project, prev_funding_txid)?;
    assert_eq!(funding_txid(&spliced)?, expected_txid);
    let mut channel_error = None;
    until(
        "the wallet to lock the spliced funding",
        WAIT,
        || match the_api_channel(wallet) {
            Ok(channel) => Ok(channel.funding_txid.as_deref() == Some(expected_txid)),
            Err(err) => {
                channel_error = Some(err);
                Ok(true)
            }
        },
    )?;
    if let Some(err) = channel_error {
        return Err(err);
    }
    Ok(())
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn a_receive_needing_inbound_while_a_send_confirms_is_refused() -> Result<(), Box<dyn Error>> {
    const OVER_ROOM_MSAT: &str = "60000000";
    let (project, wallet) = with_a_channel()?;
    let opened = the_channel(&project)?;
    let opened_txid = funding_txid(&opened)?;
    let recipient = new_harness_address(&project)?;
    let mut events = wallet.subscribe()?;

    let output = wallet.run(&["pay", &recipient, "20000000"])?;
    let (id, send_txid) = parse_onchain_pay_output(&output)?;
    let path = format!("/onchain-payments/{id}");
    wait_for_onchain_event(
        &mut events,
        &wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMING,
        &path,
    )?;

    let request = serde_json::json!({ "amount_msat": OVER_ROOM_MSAT, "description": "" });
    let (status, location, problem) = wallet.api_post("/invoices", &request)?;
    assert_eq!(status, StatusCode::CONFLICT, "{problem}");
    assert_eq!(location, None);
    assert_eq!(problem["type"], "/problems/splice-unlocked");
    assert_eq!(problem["txid"], send_txid.as_str());
    assert_eq!(problem["confirmations"], 0);

    assert_eq!(
        receive(&wallet, &project, "1000000")?,
        "received 1000000 msat, the LSP withheld 0 msat"
    );

    project.mine(1)?;
    lsp_at_tip(&project)?;
    wait_for_onchain_event(
        &mut events,
        &wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMED,
        &path,
    )?;
    wait_for_splice_locked(&project, &wallet, opened_txid, &send_txid)?;
    receive(&wallet, &project, OVER_ROOM_MSAT)?;
    Ok(())
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn a_retry_of_a_send_through_a_new_channel_after_a_close_gets_409() -> Result<(), Box<dyn Error>> {
    const SEND_MSAT: &str = "20000000";
    let (project, wallet) = with_a_channel()?;
    let recipient = new_harness_address(&project)?;
    let send_id = "22".repeat(32);
    let path = format!("/onchain-payments/{send_id}");
    let mut events = wallet.subscribe()?;

    let output = wallet.run(&["pay", &recipient, SEND_MSAT, "--id", &send_id])?;
    let (id, send_txid) = parse_onchain_pay_output(&output)?;
    assert_eq!(id, send_id);
    wait_for_onchain_event(
        &mut events,
        &wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMING,
        &path,
    )?;
    let opened = the_channel(&project)?;
    let opened_txid = funding_txid(&opened)?;
    project.mine(1)?;
    lsp_at_tip(&project)?;
    wait_for_onchain_event(
        &mut events,
        &wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMED,
        &path,
    )?;
    wait_for_splice_locked(&project, &wallet, opened_txid, &send_txid)?;
    let confirmed: tender_api::OnchainPayment = wallet.api_get(&path)?;
    assert_eq!(
        confirmed.state,
        tender_api::OnchainPaymentState::Confirmed,
        "{confirmed:?}"
    );

    let channel = the_channel(&project)?;
    let field = |name: &str| {
        channel[name]
            .as_str()
            .ok_or_else(|| format!("no {name}: {channel}"))
    };
    project.node(
        "lsp",
        &[
            "force-close-channel",
            field("user_channel_id")?,
            field("counterparty_node_id")?,
        ],
    )?;
    project.mine(1)?;
    lsp_at_tip(&project)?;
    balance_once(
        &wallet,
        49_500_000,
        "the closed channel to clear spendable",
        |b| b.spendable_msat.0.0 == 0,
    )?;

    assert_eq!(receive(&wallet, &project, FIRST_MSAT)?, FIRST_RECEIVED);

    assert_onchain_conflict(
        &wallet,
        &send_id,
        &recipient,
        SEND_MSAT,
        tender_api::PROBLEM_ONCHAIN_PAYMENT_EXISTS,
        &path,
    )?;
    Ok(())
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn the_lsp_bumps_a_splice_out_and_its_version_confirms() -> Result<(), Box<dyn Error>> {
    // LDK Server defaults contribute_only_to_own_splices to true, blocking counterparty RBF.
    let (project, lsp_id) =
        connected_direct_with(&[("TENDER_LSP_CONTRIBUTE_ONLY_TO_OWN_SPLICES", "false")])?;
    let wallet = Wallet::new(&project, &lsp_id, NO_RGS, &[])?;
    assert_eq!(receive(&wallet, &project, FIRST_MSAT)?, FIRST_RECEIVED);
    // Clear the zero-conf open from the mempool so wait_for_mempool_tx sees only the replacement.
    project.mine(1)?;
    lsp_at_tip(&project)?;

    let recipient = new_harness_address(&project)?;
    let mut events = wallet.subscribe()?;

    let output = wallet.run(&["pay", &recipient, "20000000"])?;
    let (id, txid_v1) = parse_onchain_pay_output(&output)?;
    let path = format!("/onchain-payments/{id}");
    wait_for_onchain_event(
        &mut events,
        &wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMING,
        &path,
    )?;

    let channel = the_channel(&project)?;
    let field = |name: &str| {
        channel[name]
            .as_str()
            .ok_or_else(|| format!("no {name}: {channel}"))
    };
    project.node(
        "lsp",
        &[
            "splice-in",
            field("user_channel_id")?,
            field("counterparty_node_id")?,
            "5000sat",
        ],
    )?;
    let txid_v2 = wait_for_mempool_tx(&project, &txid_v1)?;
    assert_ne!(txid_v2, txid_v1);
    let mempool: Vec<String> = serde_json::from_str(&rpc(&project, "getrawmempool", Vec::new())?)?;
    assert!(
        !mempool.contains(&txid_v1),
        "v1 still in mempool: {mempool:?}"
    );

    project.mine(1)?;
    lsp_at_tip(&project)?;
    wait_for_onchain_event(
        &mut events,
        &wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMED,
        &path,
    )?;

    let confirmed: tender_api::OnchainPayment = wallet.api_get(&path)?;
    assert_eq!(confirmed.state, tender_api::OnchainPaymentState::Confirmed);
    assert_eq!(confirmed.txid.as_deref(), Some(txid_v2.as_str()));
    assert!(
        confirmed.confirmations.is_some_and(|c| c >= 1),
        "{confirmed:?}"
    );
    assert_eq!(received_confirmed_btc(&project, &recipient)?, "0.00020000");
    Ok(())
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn sending_all_leaves_the_channel_open_with_nothing_on_the_wallets_side()
-> Result<(), Box<dyn Error>> {
    let (project, wallet) = with_a_channel()?;
    let opened = the_channel(&project)?;
    let opened_txid = funding_txid(&opened)?;
    let recipient = new_harness_address(&project)?;
    let mut events = wallet.subscribe()?;

    let checked = checked_by_the_daemon(
        &wallet,
        &serde_json::json!({ "address": recipient, "all": true }),
    )?;
    let output = wallet.run(&["pay", &recipient, "all"])?;
    let (id, send_txid) = parse_onchain_pay_output(&output)?;
    let path = format!("/onchain-payments/{id}");
    wait_for_onchain_event(
        &mut events,
        &wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMING,
        &path,
    )?;

    let confirming: tender_api::OnchainPayment = wallet.api_get(&path)?;
    assert_eq!(
        confirming.state,
        tender_api::OnchainPaymentState::Confirming
    );
    assert_eq!(confirming.txid.as_deref(), Some(send_txid.as_str()));
    let Some(sent_msat) = confirming.amount_msat.map(|a| a.0.0) else {
        panic!("expected built amount_msat, got: {confirming:?}");
    };
    assert!(sent_msat > 0, "{confirming:?}");
    assert!(sent_msat.is_multiple_of(1_000), "{confirming:?}");
    let tender_api::Fee::Known(fee) = confirming.fee_msat else {
        panic!("expected known fee_msat, got: {confirming:?}");
    };
    assert!(fee.0.0 > 0, "{confirming:?}");
    assert_eq!(sent_msat + fee.0.0, 49_500_000, "{confirming:?}");
    assert_eq!(
        quoted(&checked),
        (
            tender_api::OnchainPaymentSource::SpliceOut,
            sent_msat,
            fee.0.0
        )
    );

    project.mine(1)?;
    lsp_at_tip(&project)?;
    wait_for_onchain_event(
        &mut events,
        &wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMED,
        &path,
    )?;
    wait_for_splice_locked(&project, &wallet, opened_txid, &send_txid)?;

    let confirmed: tender_api::OnchainPayment = wallet.api_get(&path)?;
    assert_eq!(confirmed.state, tender_api::OnchainPaymentState::Confirmed);
    assert_eq!(confirmed.txid.as_deref(), Some(send_txid.as_str()));
    assert_eq!(confirmed.amount_msat.map(|a| a.0.0), Some(sent_msat));
    assert!(
        confirmed.confirmations.is_some_and(|c| c >= 1),
        "{confirmed:?}"
    );
    let sent_sats = sent_msat / 1_000;
    let expected_btc = format!("{}.{:08}", sent_sats / 100_000_000, sent_sats % 100_000_000);
    assert_eq!(received_confirmed_btc(&project, &recipient)?, expected_btc);

    let channel = the_api_channel(&wallet)?;
    assert_eq!(channel.state, tender_api::ChannelState::Usable);
    assert_eq!(channel.funding_txid.as_deref(), Some(send_txid.as_str()));
    assert_eq!(channel.spendable_msat.0.0, 0, "{channel:?}");

    balance_once(
        &wallet,
        49_500_000,
        "zero spendable balance after sending all",
        |b| {
            b.spendable_msat.0.0 == 0
                && b.pending_msat.0.0 == 0
                && b.pending.is_empty()
                && !b.uncounted
        },
    )?;

    let (status, location, problem) = wallet.api_post(
        "/onchain-payments",
        &serde_json::json!({
            "id": "33".repeat(32),
            "address": recipient,
            "all": true,
        }),
    )?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{problem}");
    assert_eq!(location, None);
    assert_eq!(problem["type"], "/problems/nothing-to-send");

    assert_eq!(
        receive(&wallet, &project, "1000000")?,
        "received 1000000 msat, the LSP withheld 0 msat"
    );
    Ok(())
}

fn confirm_direct_payment(
    project: &Project,
    wallet: &Wallet,
    events: &mut EventStream,
    path: &str,
    expected_txid: &str,
    recipient: &str,
    expected_msat: u64,
) -> Result<tender_api::OnchainPayment, Box<dyn Error>> {
    project.mine(1)?;
    lsp_at_tip(project)?;
    wait_for_onchain_event(
        events,
        wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMED,
        path,
    )?;
    let confirmed: tender_api::OnchainPayment = wallet.api_get(path)?;
    assert_eq!(confirmed.state, tender_api::OnchainPaymentState::Confirmed);
    assert_eq!(confirmed.txid.as_deref(), Some(expected_txid));
    assert_eq!(confirmed.amount_msat.map(|a| a.0.0), Some(expected_msat));
    assert_eq!(confirmed.confirmations, Some(1), "{confirmed:?}");
    let sent_sats = expected_msat / 1_000;
    let expected_btc = format!("{}.{:08}", sent_sats / 100_000_000, sent_sats % 100_000_000);
    assert_eq!(received_confirmed_btc(project, recipient)?, expected_btc);
    Ok(confirmed)
}

fn known_fee_msat(payment: &tender_api::OnchainPayment) -> Result<u64, Box<dyn Error>> {
    let tender_api::Fee::Known(fee) = payment.fee_msat else {
        return Err(format!("expected known fee_msat, got: {payment:?}").into());
    };
    assert!(fee.0.0 > 0, "{payment:?}");
    Ok(fee.0.0)
}

fn start_direct_payment(
    wallet: &Wallet,
    events: &mut EventStream,
    args: &[&str],
) -> Result<(String, String, tender_api::OnchainPayment), Box<dyn Error>> {
    let out = wallet.run(args)?;
    let (id, txid) = parse_onchain_pay_output(&out)?;
    let path = format!("/onchain-payments/{id}");
    wait_for_onchain_event(
        events,
        wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMING,
        &path,
    )?;
    let confirming: tender_api::OnchainPayment = wallet.api_get(&path)?;
    assert_eq!(
        confirming.state,
        tender_api::OnchainPaymentState::Confirming
    );
    assert_eq!(confirming.txid.as_deref(), Some(txid.as_str()));
    let _ = known_fee_msat(&confirming)?;
    Ok((id, txid, confirming))
}

fn wait_for_no_channel_balance(
    wallet: &Wallet,
    amount_msat: u64,
    label: &str,
) -> Result<(), Box<dyn Error>> {
    let expected = [tender_api::PendingPart::NoChannel {
        amount_msat: tender_api::MsatString(tender_core::amount::Msat(amount_msat)),
    }];
    balance_once(wallet, amount_msat, label, |b| {
        b.spendable_msat.0.0 == 0 && b.pending == expected && !b.uncounted
    })?;
    Ok(())
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn an_onchain_send_with_no_channel_spends_the_coins() -> Result<(), Box<dyn Error>> {
    let msat = |v| tender_api::MsatString(tender_core::amount::Msat(v));
    let (project, wallet) = no_payer()?;
    let mut events = wallet.subscribe()?;
    let recipient1 = new_harness_address(&project)?;
    let recipient2 = new_harness_address(&project)?;

    let (status, location, problem) = wallet.api_post(
        "/onchain-payments",
        &serde_json::json!({
            "id": "41".repeat(32),
            "address": recipient1,
            "all": true,
        }),
    )?;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{problem}");
    assert_eq!(location, None);
    assert_eq!(problem["type"], "/problems/nothing-to-send");

    project.send_to_address(&wallet.run(&["address"])?, 100_000)?;
    events.wait_past(&wallet, tender_api::EVENT_ONCHAIN_RECEIVED)?;
    project.mine(1)?;
    lsp_at_tip(&project)?;
    events.wait_past(&wallet, tender_api::EVENT_ONCHAIN_RECEIVED)?;
    wait_for_no_channel_balance(&wallet, 100_000_000, "confirmed deposit")?;

    let (id1, txid1, confirming1) =
        start_direct_payment(&wallet, &mut events, &["pay", &recipient1, "40000000"])?;
    let fee1 = known_fee_msat(&confirming1)?;
    let path1 = format!("/onchain-payments/{id1}");
    assert_eq!(confirming1.amount_msat.map(|a| a.0.0), Some(40_000_000));
    assert_onchain_conflict(
        &wallet,
        &id1,
        &recipient1,
        "40000000",
        tender_api::PROBLEM_ONCHAIN_PAYMENT_EXISTS,
        &path1,
    )?;
    confirm_direct_payment(
        &project,
        &wallet,
        &mut events,
        &path1,
        &txid1,
        &recipient1,
        40_000_000,
    )?;

    let change_msat = 60_000_000 - fee1;
    let unconf_txid = project.send_to_address(&wallet.run(&["address"])?, 15_000)?;
    balance_once(
        &wallet,
        change_msat + 15_000_000,
        "exact-send change confirmed and 15_000 sat deposit unconfirmed",
        |b| {
            b.spendable_msat.0.0 == 0
                && !b.uncounted
                && b.pending.len() == 2
                && b.pending.contains(&tender_api::PendingPart::NoChannel {
                    amount_msat: msat(change_msat),
                })
                && b.pending.contains(&tender_api::PendingPart::Unconfirmed {
                    amount_msat: msat(15_000_000),
                    txid: unconf_txid.clone(),
                })
        },
    )?;

    let (id2, txid2, confirming2) =
        start_direct_payment(&wallet, &mut events, &["pay", &recipient2, "all"])?;
    let fee2 = known_fee_msat(&confirming2)?;
    let expected_all_msat = change_msat - fee2;
    assert_eq!(
        confirming2.amount_msat.map(|a| a.0.0),
        Some(expected_all_msat),
        "{confirming2:?}"
    );
    confirm_direct_payment(
        &project,
        &wallet,
        &mut events,
        &format!("/onchain-payments/{id2}"),
        &txid2,
        &recipient2,
        expected_all_msat,
    )?;

    wait_for_no_channel_balance(
        &wallet,
        15_000_000,
        "only the previously unconfirmed coin remains",
    )?;
    Ok(())
}

/// Confirms the channel's funding and has the LSP force-close it.
fn force_close_at_the_lsp(project: &Project) -> Result<(), Box<dyn Error>> {
    project.mine(1)?;
    lsp_at_tip(project)?;
    let channel = the_channel(project)?;
    let field = |name: &str| {
        channel
            .get(name)
            .and_then(serde_json::Value::as_str)
            .ok_or_else(|| format!("no {name}: {channel}"))
    };
    project.node(
        "lsp",
        &[
            "force-close-channel",
            field("user_channel_id")?,
            field("counterparty_node_id")?,
        ],
    )?;
    Ok(())
}

fn lsp_force_close(
    project: &Project,
    wallet: &Wallet,
    owned_msat: u64,
) -> Result<(), Box<dyn Error>> {
    force_close_at_the_lsp(project)?;
    balance_once(wallet, owned_msat, "the channel closed", |b| {
        b.spendable_msat.0.0 == 0 && b.uncounted
    })?;
    until("the LSP's commitment to be broadcast", WAIT, || {
        Ok(project.mempool_size()? == 2)
    })?;
    Ok(())
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn a_direct_send_is_refused_while_a_force_close_is_unresolved() -> Result<(), Box<dyn Error>> {
    const OWNED_MSAT: u64 = 49_500_000;
    const DEPOSIT_SAT: u64 = 30_000;
    const DEPOSIT_MSAT: u64 = DEPOSIT_SAT * 1_000;
    const MAX_SWEEP_FEE_MSAT: u64 = 2_000_000;

    let (project, wallet) = with_a_channel()?;
    let mut events = wallet.subscribe()?;
    lsp_force_close(&project, &wallet, OWNED_MSAT)?;

    project.send_to_address(&wallet.run(&["address"])?, DEPOSIT_SAT)?;
    project.mine(1)?;
    balance_once(
        &wallet,
        OWNED_MSAT + DEPOSIT_MSAT,
        "confirmed deposit while close is unresolved",
        |b| {
            b.spendable_msat.0.0 == 0
                && b.uncounted
                && b.pending
                    .iter()
                    .any(|p| matches!(p, tender_api::PendingPart::NoChannel { .. }))
        },
    )?;

    let recipient = new_harness_address(&project)?;
    let send_id = "42".repeat(32);
    let path = format!("/onchain-payments/{send_id}");
    let (status, location, problem) = wallet.api_post(
        "/onchain-payments",
        &serde_json::json!({
            "id": send_id,
            "address": recipient,
            "amount_msat": "40000000",
        }),
    )?;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{problem}");
    assert_eq!(location, None);
    assert_eq!(problem["type"], "/problems/channel-unusable", "{problem}");
    assert_eq!(
        problem["detail"],
        "A closed channel still has unresolved funds; ask again once they settle.",
        "{problem}"
    );
    let (get_status, _, _) = wallet.api(Method::GET, &path, Bytes::new())?;
    assert_eq!(get_status, StatusCode::NOT_FOUND);

    project.mine(5)?;
    balance_once(
        &wallet,
        OWNED_MSAT + DEPOSIT_MSAT,
        "the close released to the sweeper",
        |b| {
            b.pending.iter().any(|p| {
                matches!(
                    p,
                    tender_api::PendingPart::Unconfirmed { amount_msat, .. }
                        if amount_msat.0.0 >= OWNED_MSAT - MAX_SWEEP_FEE_MSAT
                )
            })
        },
    )?;
    project.mine(1)?;
    balance_once(
        &wallet,
        OWNED_MSAT + DEPOSIT_MSAT,
        "the sweep confirmed while still tracked by OutputSweeper",
        |b| {
            b.spendable_msat.0.0 == 0
                && !b.uncounted
                && b.pending_msat.0.0 >= OWNED_MSAT + DEPOSIT_MSAT - MAX_SWEEP_FEE_MSAT
                && matches!(
                    b.pending.as_slice(),
                    [tender_api::PendingPart::NoChannel { .. }]
                )
        },
    )?;

    let (id, txid, _) = start_direct_payment(
        &wallet,
        &mut events,
        &["pay", &recipient, "40000000", "--id", &send_id],
    )?;
    assert_eq!(id, send_id);
    confirm_direct_payment(
        &project,
        &wallet,
        &mut events,
        &path,
        &txid,
        &recipient,
        40_000_000,
    )?;
    Ok(())
}

fn assert_onchain_refusal(
    wallet: &Wallet,
    body: &serde_json::Value,
    expected_status: StatusCode,
    expected_type: &str,
) -> Result<serde_json::Value, Box<dyn Error>> {
    let id = body
        .get("id")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| format!("refusal request has no id: {body}"))?;
    let (status, location, problem) = wallet.api_post("/onchain-payments", body)?;
    assert_eq!(status, expected_status, "{problem}");
    assert_eq!(location, None);
    assert_eq!(
        problem.get("type").and_then(serde_json::Value::as_str),
        Some(expected_type),
        "{problem}"
    );
    let (get_status, _, _) = wallet.api(
        Method::GET,
        &format!("/onchain-payments/{id}"),
        Bytes::new(),
    )?;
    assert_eq!(get_status, StatusCode::NOT_FOUND);
    Ok(problem)
}

fn assert_onchain_rate_refusals(wallet: &Wallet, recipient: &str) -> Result<(), Box<dyn Error>> {
    let over_limit = assert_onchain_refusal(
        wallet,
        &serde_json::json!({
            "id": "61".repeat(32),
            "address": recipient,
            "amount_msat": "15000000",
        }),
        StatusCode::UNPROCESSABLE_ENTITY,
        "/problems/fee-rate-over-limit",
    )?;
    assert_eq!(
        over_limit
            .get("estimate_sat_per_kvb")
            .and_then(serde_json::Value::as_u64),
        Some(5_000),
        "{over_limit}"
    );
    assert_eq!(
        over_limit
            .get("limit_sat_per_kvb")
            .and_then(serde_json::Value::as_u64),
        Some(4_000),
        "{over_limit}"
    );

    let below_est = assert_onchain_refusal(
        wallet,
        &serde_json::json!({
            "id": "62".repeat(32),
            "address": recipient,
            "amount_msat": "15000000",
            "fee_rate_sat_per_kvb": 1_000,
        }),
        StatusCode::UNPROCESSABLE_ENTITY,
        "/problems/fee-rate-below-estimate",
    )?;
    assert_eq!(
        below_est
            .get("fee_rate_sat_per_kvb")
            .and_then(serde_json::Value::as_u64),
        Some(1_000),
        "{below_est}"
    );
    assert_eq!(
        below_est
            .get("estimate_sat_per_kvb")
            .and_then(serde_json::Value::as_u64),
        Some(5_000),
        "{below_est}"
    );
    Ok(())
}

fn assert_onchain_amount_and_network_refusals(
    wallet: &Wallet,
    recipient: &str,
) -> Result<u64, Box<dyn Error>> {
    let over_max = assert_onchain_refusal(
        wallet,
        &serde_json::json!({
            "id": "63".repeat(32),
            "address": recipient,
            "amount_msat": "100000000",
            "fee_rate_sat_per_kvb": 5_000,
        }),
        StatusCode::UNPROCESSABLE_ENTITY,
        "/problems/amount-over-maximum",
    )?;
    let max_msat: u64 = over_max
        .get("max_msat")
        .and_then(serde_json::Value::as_str)
        .ok_or("missing max_msat")?
        .parse()?;
    assert!(
        max_msat.is_multiple_of(1_000) && max_msat < 49_500_000,
        "{over_max}"
    );

    let below_dust = assert_onchain_refusal(
        wallet,
        &serde_json::json!({
            "id": "64".repeat(32),
            "address": recipient,
            "amount_msat": "100000",
            "fee_rate_sat_per_kvb": 5_000,
        }),
        StatusCode::UNPROCESSABLE_ENTITY,
        "/problems/amount-below-dust",
    )?;
    assert_eq!(
        below_dust
            .get("amount_msat")
            .and_then(serde_json::Value::as_str),
        Some("100000")
    );
    assert_eq!(
        below_dust
            .get("limit_msat")
            .and_then(serde_json::Value::as_str),
        Some("294000")
    );

    assert_onchain_refusal(
        wallet,
        &serde_json::json!({
            "id": "65".repeat(32),
            "address": recipient,
            "amount_msat": "1000500",
            "fee_rate_sat_per_kvb": 5_000,
        }),
        StatusCode::UNPROCESSABLE_ENTITY,
        "/problems/amount-not-whole-satoshis",
    )?;

    let wrong_net = assert_onchain_refusal(
        wallet,
        &serde_json::json!({
            "id": "66".repeat(32),
            "address": "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4",
            "amount_msat": "15000000",
            "fee_rate_sat_per_kvb": 5_000,
        }),
        StatusCode::UNPROCESSABLE_ENTITY,
        "/problems/other-network",
    )?;
    assert_eq!(
        wrong_net
            .get("wallet_network")
            .and_then(serde_json::Value::as_str),
        Some("regtest")
    );
    assert_eq!(
        wrong_net.get("address").and_then(serde_json::Value::as_str),
        Some("bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4")
    );
    Ok(max_msat)
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn a_send_while_a_splice_confirms_is_refused() -> Result<(), Box<dyn Error>> {
    let (project, lsp_id) = connected_direct()?;
    project.settle_fee_estimate(5)?;
    let wallet = Wallet::new(
        &project,
        &lsp_id,
        NO_RGS,
        &[("TENDER_MAX_ONCHAIN_SEND_FEE_RATE_SAT_PER_VB", "4")],
    )?;
    assert_eq!(receive(&wallet, &project, FIRST_MSAT)?, FIRST_RECEIVED);
    project.mine(1)?;
    lsp_at_tip(&project)?;
    let opened_txid = funding_txid(&the_channel(&project)?)?.to_string();
    let recipient = new_harness_address(&project)?;
    let mut events = wallet.subscribe()?;

    assert_onchain_rate_refusals(&wallet, &recipient)?;
    let max_msat = assert_onchain_amount_and_network_refusals(&wallet, &recipient)?;

    let out = wallet.run(&[
        "pay",
        &recipient,
        "15000000",
        "--fee-rate",
        "1",
        "--below-estimate",
    ])?;
    let (id1, txid1) = parse_onchain_pay_output(&out)?;
    let path1 = format!("/onchain-payments/{id1}");
    wait_for_onchain_event(
        &mut events,
        &wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMING,
        &path1,
    )?;
    let confirming1: tender_api::OnchainPayment = wallet.api_get(&path1)?;
    assert_eq!(confirming1.fee_rate_sat_per_kvb, 1_000, "{confirming1:?}");
    assert_eq!(confirming1.estimate_sat_per_kvb, 5_000, "{confirming1:?}");

    let recipient2 = new_harness_address(&project)?;
    let id2 = "67".repeat(32);
    let unlocked = assert_onchain_refusal(
        &wallet,
        &serde_json::json!({
            "id": id2,
            "address": recipient2,
            "amount_msat": "10000000",
            "fee_rate_sat_per_kvb": 5_000,
        }),
        StatusCode::CONFLICT,
        "/problems/splice-unlocked",
    )?;
    assert_eq!(unlocked["txid"], txid1.as_str(), "{unlocked}");
    assert_eq!(unlocked["confirmations"], 0, "{unlocked}");

    assert_eq!(wait_for_mempool_tx(&project, &opened_txid)?, txid1);
    project.mine(1)?;
    lsp_at_tip(&project)?;
    wait_for_onchain_event(
        &mut events,
        &wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMED,
        &path1,
    )?;
    wait_for_splice_locked(&project, &wallet, &opened_txid, &txid1)?;

    let out2 = wallet.run(&[
        "pay",
        &recipient2,
        "10000000",
        "--fee-rate",
        "5",
        "--id",
        &id2,
    ])?;
    let (got_id2, txid2) = parse_onchain_pay_output(&out2)?;
    assert_eq!(got_id2, id2);
    let path2 = format!("/onchain-payments/{id2}");
    wait_for_onchain_event(
        &mut events,
        &wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMING,
        &path2,
    )?;
    let confirming2: tender_api::OnchainPayment = wallet.api_get(&path2)?;
    let fee2 = known_fee_msat(&confirming2)?;
    assert_eq!(max_msat, 49_500_000 - fee2, "{confirming2:?}");
    assert_eq!(wait_for_mempool_tx(&project, &txid1)?, txid2);
    project.mine(1)?;
    lsp_at_tip(&project)?;
    wait_for_onchain_event(
        &mut events,
        &wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMED,
        &path2,
    )?;
    wait_for_splice_locked(&project, &wallet, &txid1, &txid2)?;
    assert_eq!(received_confirmed_btc(&project, &recipient)?, "0.00015000");
    assert_eq!(received_confirmed_btc(&project, &recipient2)?, "0.00010000");
    Ok(())
}

fn assert_duplicate_in_flight(
    wallet: &Wallet,
    new_id: &str,
    recipient: &str,
    amount_msat: &str,
    existing_id: &str,
    existing_path: &str,
) -> Result<(), Box<dyn Error>> {
    let dup = assert_onchain_conflict(
        wallet,
        new_id,
        recipient,
        amount_msat,
        tender_api::PROBLEM_ONCHAIN_PAYMENT_DUPLICATE,
        existing_path,
    )?;
    assert_eq!(
        dup.get("existing_id").and_then(serde_json::Value::as_str),
        Some(existing_id),
        "{dup}"
    );
    let (missing_status, _, _) = wallet.api(
        Method::GET,
        &format!("/onchain-payments/{new_id}"),
        Bytes::new(),
    )?;
    assert_eq!(missing_status, StatusCode::NOT_FOUND);
    Ok(())
}

fn confirm_splice_send(
    project: &Project,
    wallet: &Wallet,
    events: &mut EventStream,
    prev_funding_txid: &str,
    send_txid: &str,
    path: &str,
) -> Result<(), Box<dyn Error>> {
    project.mine(1)?;
    lsp_at_tip(project)?;
    wait_for_onchain_event(
        events,
        wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMED,
        path,
    )?;
    wait_for_splice_locked(project, wallet, prev_funding_txid, send_txid)
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn a_retried_send_with_the_same_id_pays_once() -> Result<(), Box<dyn Error>> {
    const SEND_MSAT: &str = "20000000";

    let (project, mut wallet) = with_a_channel()?;
    project.mine(1)?;
    lsp_at_tip(&project)?;
    let opened_txid = funding_txid(&the_channel(&project)?)?.to_string();
    let recipient = new_harness_address(&project)?;
    let mut events = wallet.subscribe()?;

    let id1 = "81".repeat(32);
    let path1 = format!("/onchain-payments/{id1}");
    let out1 = wallet.run(&["pay", &recipient, SEND_MSAT, "--id", &id1])?;
    let (got_id1, txid1) = parse_onchain_pay_output(&out1)?;
    assert_eq!(got_id1, id1);
    wait_for_onchain_event(
        &mut events,
        &wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMING,
        &path1,
    )?;
    assert_eq!(wait_for_mempool_tx(&project, &opened_txid)?, txid1);

    assert_onchain_conflict(
        &wallet,
        &id1,
        &recipient,
        SEND_MSAT,
        tender_api::PROBLEM_ONCHAIN_PAYMENT_EXISTS,
        &path1,
    )?;
    assert_onchain_conflict(
        &wallet,
        &id1,
        &recipient,
        "15000000",
        tender_api::PROBLEM_ONCHAIN_PAYMENT_ID_CONFLICT,
        &path1,
    )?;

    let id2 = "82".repeat(32);
    assert_duplicate_in_flight(&wallet, &id2, &recipient, SEND_MSAT, &id1, &path1)?;

    wallet.restart(&project, &[])?;
    let after_restart: tender_api::OnchainPayment = wallet.api_get(&path1)?;
    assert_eq!(
        after_restart.state,
        tender_api::OnchainPaymentState::Confirming,
        "{after_restart:?}"
    );
    assert_eq!(after_restart.txid.as_deref(), Some(txid1.as_str()));
    assert_onchain_conflict(
        &wallet,
        &id1,
        &recipient,
        SEND_MSAT,
        tender_api::PROBLEM_ONCHAIN_PAYMENT_EXISTS,
        &path1,
    )?;
    assert_duplicate_in_flight(
        &wallet,
        &"83".repeat(32),
        &recipient,
        SEND_MSAT,
        &id1,
        &path1,
    )?;

    let mut events = wallet.subscribe()?;
    confirm_splice_send(&project, &wallet, &mut events, &opened_txid, &txid1, &path1)?;

    wallet.restart(&project, &[])?;
    let confirmed: tender_api::OnchainPayment = wallet.api_get(&path1)?;
    assert_eq!(
        confirmed.state,
        tender_api::OnchainPaymentState::Confirmed,
        "{confirmed:?}"
    );
    assert_eq!(confirmed.txid.as_deref(), Some(txid1.as_str()));
    assert_eq!(confirmed.confirmations, Some(1), "{confirmed:?}");
    assert_onchain_conflict(
        &wallet,
        &id1,
        &recipient,
        SEND_MSAT,
        tender_api::PROBLEM_ONCHAIN_PAYMENT_EXISTS,
        &path1,
    )?;
    assert_eq!(received_confirmed_btc(&project, &recipient)?, "0.00020000");

    let mut events = wallet.subscribe()?;
    let out2 = wallet.run(&["pay", &recipient, SEND_MSAT, "--id", &id2])?;
    let (got_id2, txid2) = parse_onchain_pay_output(&out2)?;
    assert_eq!(got_id2, id2);
    let path2 = format!("/onchain-payments/{id2}");
    wait_for_onchain_event(
        &mut events,
        &wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMING,
        &path2,
    )?;
    assert_eq!(wait_for_mempool_tx(&project, &txid1)?, txid2);
    confirm_splice_send(&project, &wallet, &mut events, &txid1, &txid2, &path2)?;
    assert_eq!(received_confirmed_btc(&project, &recipient)?, "0.00040000");
    Ok(())
}

fn parse_onchain_sent_txid(output: &str) -> Result<String, Box<dyn Error>> {
    let sent_line = output
        .lines()
        .find(|line| line.starts_with("sent "))
        .ok_or_else(|| format!("missing `sent <txid>` line: {output:?}"))?;
    let txid = sent_line
        .strip_prefix("sent ")
        .and_then(|rest| rest.split([',', ' ']).next())
        .filter(|txid| !txid.is_empty())
        .ok_or_else(|| format!("missing txid in sent line: {sent_line:?}"))?
        .to_string();
    Ok(txid)
}

fn raw_mempool(project: &Project) -> Result<BTreeSet<String>, Box<dyn Error>> {
    let raw = rpc(project, "getrawmempool", Vec::new())?;
    let txids: Vec<String> = serde_json::from_str(&raw)?;
    Ok(txids.into_iter().collect())
}

fn msat_to_btc(msat: u64) -> Result<String, Box<dyn Error>> {
    if msat == 0 || !msat.is_multiple_of(1_000) {
        return Err(format!("expected positive whole-sat msat, got {msat}").into());
    }
    let sats = msat / 1_000;
    Ok(format!("{}.{:08}", sats / 100_000_000, sats % 100_000_000))
}

fn assert_refused_all_unchanged_then_confirms(
    project: &Project,
    wallet: &Wallet,
    events: &mut EventStream,
    path: &str,
    expected_txid: &str,
    recipient: &str,
    mempool_before: &BTreeSet<String>,
) -> Result<(), Box<dyn Error>> {
    assert_eq!(raw_mempool(project)?, *mempool_before);
    let still: tender_api::OnchainPayment = wallet.api_get(path)?;
    assert_eq!(still.state, tender_api::OnchainPaymentState::Confirming);
    assert_eq!(still.txid.as_deref(), Some(expected_txid));
    assert_eq!(still.fee_rate_sat_per_kvb, 1_000);
    project.mine(1)?;
    lsp_at_tip(project)?;
    wait_for_onchain_event(
        events,
        wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMED,
        path,
    )?;
    let confirmed: tender_api::OnchainPayment = wallet.api_get(path)?;
    assert_eq!(confirmed.state, tender_api::OnchainPaymentState::Confirmed);
    assert_eq!(confirmed.txid.as_deref(), Some(expected_txid));
    assert_eq!(confirmed.fee_rate_sat_per_kvb, 1_000);
    let msat = confirmed
        .amount_msat
        .map(|a| a.0.0)
        .ok_or_else(|| format!("confirmed all send missing amount_msat: {confirmed:?}"))?;
    assert_eq!(
        received_confirmed_btc(project, recipient)?,
        msat_to_btc(msat)?
    );
    Ok(())
}

fn wait_for_tx_in_mempool(project: &Project, expected_txid: &str) -> Result<(), Box<dyn Error>> {
    let mut mempool_error = None;
    until("the transaction to enter the mempool", WAIT, || {
        let raw = rpc(project, "getrawmempool", Vec::new())?;
        match serde_json::from_str::<Vec<String>>(&raw) {
            Ok(txids) => Ok(txids.iter().any(|txid| txid == expected_txid)),
            Err(err) => {
                mempool_error = Some(err);
                Ok(true)
            }
        }
    })?;
    if let Some(err) = mempool_error {
        return Err(err.into());
    }
    Ok(())
}

fn assert_bump_problem(
    wallet: &Wallet,
    path: &str,
    fee_rate_sat_per_kvb: u64,
    expected_status: StatusCode,
    expected_type: &str,
) -> Result<(Option<String>, serde_json::Value), Box<dyn Error>> {
    let (status, location, problem) = wallet.api_post(
        path,
        &serde_json::json!({ "fee_rate_sat_per_kvb": fee_rate_sat_per_kvb }),
    )?;
    assert_eq!(status, expected_status, "{path}: {problem}");
    assert_eq!(
        problem.get("type").and_then(serde_json::Value::as_str),
        Some(expected_type),
        "{path}: {problem}"
    );
    Ok((location, problem))
}

fn assert_splice_bump_refusals(wallet: &Wallet, bump_path: &str) -> Result<(), Box<dyn Error>> {
    let unknown_path = format!("/onchain-payments/{}/bump", "99".repeat(32));
    assert_bump_problem(
        wallet,
        &unknown_path,
        5_000,
        StatusCode::NOT_FOUND,
        "/problems/not-found",
    )?;
    assert_bump_problem(
        wallet,
        "/onchain-payments/not-hex/bump",
        5_000,
        StatusCode::NOT_FOUND,
        "/problems/not-found",
    )?;
    assert_bump_problem(
        wallet,
        bump_path,
        99,
        StatusCode::BAD_REQUEST,
        "/problems/fee-rate-too-low",
    )?;
    let (_, too_low) = assert_bump_problem(
        wallet,
        bump_path,
        1_000,
        StatusCode::UNPROCESSABLE_ENTITY,
        "/problems/bump-fee-rate-too-low",
    )?;
    assert_eq!(
        too_low
            .get("fee_rate_sat_per_kvb")
            .and_then(serde_json::Value::as_u64),
        Some(1_000)
    );
    assert_eq!(
        too_low
            .get("min_fee_rate_sat_per_kvb")
            .and_then(serde_json::Value::as_u64),
        Some(1_108),
        "{too_low}"
    );
    Ok(())
}

fn run_bump(wallet: &Wallet, id: &str, rate: &str) -> Result<(String, String), Box<dyn Error>> {
    let ended = wallet.run_within(WAIT, &["bump", id, rate])?;
    assert!(
        ended.status.success(),
        "tender bump {id} {rate} exited {}: {}",
        ended.status,
        ended.stderr
    );
    Ok((parse_onchain_sent_txid(&ended.stdout)?, ended.stderr))
}

/// Spec 01, The API: the estimates, and a send priced at each of them without being made.
fn assert_fee_tiers(wallet: &Wallet, recipient: &str) -> Result<(), Box<dyn Error>> {
    let estimates: tender_api::OnchainFeeEstimates = wallet.api_get("/onchain-fee-estimates")?;
    let (low, medium, high) = (
        estimates.low_sat_per_kvb,
        estimates.medium_sat_per_kvb,
        estimates.high_sat_per_kvb,
    );
    assert_eq!(estimates.medium_sat_per_kvb, 5_000, "{estimates:?}");
    assert!(
        100 <= low && low <= medium && medium <= high,
        "{estimates:?}"
    );
    assert_eq!(estimates.all_tiers_equal, low == high);
    assert!(!estimates.at_minimum, "{estimates:?}");

    let (status, _, body) = wallet.api_post(
        "/onchain-payments/preflight-tiers",
        &serde_json::json!({ "address": recipient, "amount_msat": "10000000" }),
    )?;
    assert_eq!(status, StatusCode::OK, "{body}");
    let tiers: tender_api::OnchainPaymentTierPreflight = serde_json::from_value(body)?;
    assert_eq!(tiers.source, tender_api::OnchainTierSource::SpliceOut);
    assert_eq!(tiers.limit_sat_per_kvb, 15_000);
    assert_eq!(
        tiers
            .tiers
            .each_ref()
            .map(|tier| (tier.priority, tier.rate_sat_per_kvb, tier.over_limit)),
        [
            (tender_api::FeePriority::Low, low, low > 15_000),
            (tender_api::FeePriority::Medium, medium, false),
            (tender_api::FeePriority::High, high, high > 15_000),
        ]
    );
    let [_, quoted, _] = &tiers.tiers;
    assert!(
        matches!(
            quoted.outcome,
            tender_api::OnchainTierOutcome::Available { .. }
        ),
        "{tiers:?}"
    );
    Ok(())
}

/// Spec 03, Fee rate: 100 sat/kvB (0.1 sat/vB) is the least a send, its preflight or a bump
/// takes.
fn assert_under_the_minimum_is_malformed(
    wallet: &Wallet,
    recipient: &str,
    id: &str,
) -> Result<(), Box<dyn Error>> {
    let send = serde_json::json!({
        "address": recipient,
        "amount_msat": "10000000",
        "fee_rate_sat_per_kvb": 99,
        "below_estimate": true,
    });
    let new = serde_json::json!({
        "id": id,
        "address": recipient,
        "amount_msat": "10000000",
        "fee_rate_sat_per_kvb": 99,
        "below_estimate": true,
    });
    for (path, body) in [
        ("/onchain-payments/preflight".to_string(), send),
        ("/onchain-payments".to_string(), new),
        (
            format!("/onchain-payments/{id}/bump"),
            serde_json::json!({ "fee_rate_sat_per_kvb": 99 }),
        ),
    ] {
        let (status, _, problem) = wallet.api_post(&path, &body)?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{path}: {problem}");
        let field = |name: &str| problem.get(name).and_then(serde_json::Value::as_str);
        assert_eq!(field("type"), Some("/problems/fee-rate-too-low"), "{path}");
        assert!(
            field("detail").is_some_and(|detail| detail.contains("100 sat/kvB (0.1 sat/vB)")),
            "{path}: {problem}"
        );
    }
    Ok(())
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn a_splice_out_below_one_sat_per_vbyte_is_bumped_and_confirms() -> Result<(), Box<dyn Error>> {
    const SEND_MSAT: &str = "20000000";

    let (project, lsp_id) = connected_direct()?;
    project.settle_fee_estimate(5)?;
    let wallet = Wallet::new(&project, &lsp_id, NO_RGS, &[])?;
    assert_eq!(receive(&wallet, &project, FIRST_MSAT)?, FIRST_RECEIVED);
    project.mine(1)?;
    lsp_at_tip(&project)?;
    let opened_txid = funding_txid(&the_channel(&project)?)?.to_string();
    let recipient = new_harness_address(&project)?;
    let mut events = wallet.subscribe()?;

    assert_fee_tiers(&wallet, &recipient)?;
    let id = "73".repeat(32);
    let path = format!("/onchain-payments/{id}");
    assert_under_the_minimum_is_malformed(&wallet, &recipient, &id)?;

    let (status, _, sent) = wallet.api_post(
        "/onchain-payments",
        &serde_json::json!({
            "id": id,
            "address": recipient,
            "amount_msat": SEND_MSAT,
            "fee_rate_sat_per_kvb": 200,
            "below_estimate": true,
        }),
    )?;
    assert_eq!(status, StatusCode::CREATED, "{sent}");
    wait_for_onchain_event(
        &mut events,
        &wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMING,
        &path,
    )?;
    let low: tender_api::OnchainPayment = wallet.api_get(&path)?;
    assert_eq!(low.fee_rate_sat_per_kvb, 200, "{low:?}");
    let old_txid = low.txid.ok_or("a confirming send without a txid")?;
    wait_for_tx_in_mempool(&project, &old_txid)?;

    let mut bump_events = wallet.subscribe()?;
    let (new_txid, _) = run_bump(&wallet, &id, "0.31")?;
    assert_ne!(new_txid, old_txid);
    wait_for_onchain_event(
        &mut bump_events,
        &wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMING,
        &path,
    )?;
    wait_for_tx_in_mempool(&project, &new_txid)?;
    assert!(!raw_mempool(&project)?.contains(&old_txid));

    project.mine(1)?;
    lsp_at_tip(&project)?;
    wait_for_onchain_event(
        &mut bump_events,
        &wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMED,
        &path,
    )?;
    let confirmed: tender_api::OnchainPayment = wallet.api_get(&path)?;
    // 310 sat/kvB rounds up to 78 sat/kWu.
    assert_eq!(
        (
            confirmed.state,
            confirmed.txid,
            confirmed.fee_rate_sat_per_kvb
        ),
        (
            tender_api::OnchainPaymentState::Confirmed,
            Some(new_txid.clone()),
            312
        )
    );
    assert_eq!(received_confirmed_btc(&project, &recipient)?, "0.00020000");
    wait_for_splice_locked(&project, &wallet, &opened_txid, &new_txid)
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn a_splice_out_bid_low_is_bumped_and_confirms() -> Result<(), Box<dyn Error>> {
    const SEND_MSAT: &str = "20000000";

    let (project, wallet) = with_a_channel()?;
    project.mine(1)?;
    lsp_at_tip(&project)?;
    let opened_txid = funding_txid(&the_channel(&project)?)?.to_string();
    let recipient1 = new_harness_address(&project)?;
    let recipient2 = new_harness_address(&project)?;
    let mut events = wallet.subscribe()?;

    let out = wallet.run(&[
        "pay",
        &recipient1,
        SEND_MSAT,
        "--fee-rate",
        "1",
        "--below-estimate",
    ])?;
    let (id1, old_txid) = parse_onchain_pay_output(&out)?;
    let path1 = format!("/onchain-payments/{id1}");
    let bump_path1 = format!("{path1}/bump");
    wait_for_onchain_event(
        &mut events,
        &wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMING,
        &path1,
    )?;
    wait_for_tx_in_mempool(&project, &old_txid)?;
    assert_splice_bump_refusals(&wallet, &bump_path1)?;

    let mut bump_events = wallet.subscribe()?;
    let (new_txid, bump_stderr) = run_bump(&wallet, &id1, "5")?;
    assert!(
        bump_stderr.contains("waiting for the fee bump"),
        "expected async wait notice on stderr: {bump_stderr:?}"
    );
    assert_ne!(new_txid, old_txid, "expected replacement txid");
    wait_for_onchain_event(
        &mut bump_events,
        &wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMING,
        &path1,
    )?;
    wait_for_tx_in_mempool(&project, &new_txid)?;
    assert!(!raw_mempool(&project)?.contains(&old_txid));

    project.mine(1)?;
    lsp_at_tip(&project)?;
    wait_for_onchain_event(
        &mut bump_events,
        &wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMED,
        &path1,
    )?;
    let confirmed: tender_api::OnchainPayment = wallet.api_get(&path1)?;
    assert_eq!(confirmed.state, tender_api::OnchainPaymentState::Confirmed);
    assert_eq!(confirmed.txid.as_deref(), Some(new_txid.as_str()));
    assert_eq!(confirmed.fee_rate_sat_per_kvb, 5_000);
    assert_eq!(received_confirmed_btc(&project, &recipient1)?, "0.00020000");
    wait_for_splice_locked(&project, &wallet, &opened_txid, &new_txid)?;

    let (location, not_confirming) = assert_bump_problem(
        &wallet,
        &bump_path1,
        10_000,
        StatusCode::CONFLICT,
        "/problems/onchain-payment-not-confirming",
    )?;
    assert_eq!(location.as_deref(), Some(path1.as_str()));
    assert_eq!(
        not_confirming
            .get("state")
            .and_then(serde_json::Value::as_str),
        Some("confirmed")
    );
    verify_splice_all_bump_refused(&project, &wallet, &recipient2)
}

fn verify_splice_all_bump_refused(
    project: &Project,
    wallet: &Wallet,
    recipient: &str,
) -> Result<(), Box<dyn Error>> {
    const DEPOSIT_SAT: u64 = 50_000;
    const DEPOSIT_MSAT: u64 = DEPOSIT_SAT * 1_000;
    let mut all_events = wallet.subscribe()?;
    let all_out = wallet.run(&[
        "pay",
        recipient,
        "all",
        "--fee-rate",
        "1",
        "--below-estimate",
    ])?;
    let (all_id, all_txid) = parse_onchain_pay_output(&all_out)?;
    let all_path = format!("/onchain-payments/{all_id}");
    wait_for_onchain_event(
        &mut all_events,
        wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMING,
        &all_path,
    )?;
    wait_for_tx_in_mempool(project, &all_txid)?;

    let deposit_addr = wallet.run(&["address"])?;
    let deposit_txid = project.send_to_address(&deposit_addr, DEPOSIT_SAT)?;
    all_events.wait_for(wallet, tender_api::EVENT_ONCHAIN_RECEIVED)?;
    // Confirm only the deposit so the all splice-out stays unconfirmed in the mempool.
    let miner_addr = new_harness_address(project)?;
    rpc(
        project,
        "generateblock",
        vec![miner_addr.into(), serde_json::json!([deposit_txid])],
    )?;
    lsp_at_tip(project)?;
    all_events.wait_for(wallet, tender_api::EVENT_ONCHAIN_RECEIVED)?;
    let has_waiting = |w: &Wallet| -> Result<bool, Box<dyn Error>> {
        let balance: tender_api::Balance = w.api_get("/balance")?;
        Ok(balance.pending.iter().any(|part| {
            matches!(
                part,
                tender_api::PendingPart::Waiting { amount_msat } if amount_msat.0.0 == DEPOSIT_MSAT
            )
        }))
    };
    assert!(
        has_waiting(wallet)?,
        "expected confirmed deposit to wait during unlocked all splice-out"
    );

    let mempool_before = raw_mempool(project)?;
    assert!(mempool_before.contains(&all_txid));
    let (_, funds) = assert_bump_problem(
        wallet,
        &format!("{all_path}/bump"),
        50_000,
        StatusCode::UNPROCESSABLE_ENTITY,
        "/problems/bump-insufficient-funds",
    )?;
    assert_eq!(
        funds
            .get("fee_rate_sat_per_kvb")
            .and_then(serde_json::Value::as_u64),
        Some(50_000)
    );
    assert!(
        has_waiting(wallet)?,
        "expected refused splice-out bump to leave waiting on-chain deposit untouched"
    );
    assert_refused_all_unchanged_then_confirms(
        project,
        wallet,
        &mut all_events,
        &all_path,
        &all_txid,
        recipient,
        &mempool_before,
    )
}

fn verify_direct_all_bump_refused(
    project: &Project,
    wallet: &Wallet,
    events: &mut EventStream,
    recipient: &str,
) -> Result<(), Box<dyn Error>> {
    let (all_id, all_txid, _) = start_direct_payment(
        wallet,
        events,
        &[
            "pay",
            recipient,
            "all",
            "--fee-rate",
            "1",
            "--below-estimate",
        ],
    )?;
    let all_path = format!("/onchain-payments/{all_id}");
    wait_for_tx_in_mempool(project, &all_txid)?;
    let mempool_before = raw_mempool(project)?;
    assert!(mempool_before.contains(&all_txid));
    let (_, funds) = assert_bump_problem(
        wallet,
        &format!("{all_path}/bump"),
        5_000,
        StatusCode::UNPROCESSABLE_ENTITY,
        "/problems/bump-insufficient-funds",
    )?;
    assert_eq!(
        funds
            .get("fee_rate_sat_per_kvb")
            .and_then(serde_json::Value::as_u64),
        Some(5_000)
    );
    assert_refused_all_unchanged_then_confirms(
        project,
        wallet,
        events,
        &all_path,
        &all_txid,
        recipient,
        &mempool_before,
    )
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn a_direct_send_bid_low_is_bumped_and_confirms() -> Result<(), Box<dyn Error>> {
    let (project, wallet) = no_payer()?;
    let mut events = wallet.subscribe()?;
    let recipient1 = new_harness_address(&project)?;
    let recipient2 = new_harness_address(&project)?;

    project.send_to_address(&wallet.run(&["address"])?, 100_000)?;
    events.wait_past(&wallet, tender_api::EVENT_ONCHAIN_RECEIVED)?;
    project.mine(1)?;
    lsp_at_tip(&project)?;
    events.wait_past(&wallet, tender_api::EVENT_ONCHAIN_RECEIVED)?;
    wait_for_no_channel_balance(&wallet, 100_000_000, "funded direct wallet for bump")?;

    let (id1, old_txid, _) = start_direct_payment(
        &wallet,
        &mut events,
        &[
            "pay",
            &recipient1,
            "20000000",
            "--fee-rate",
            "1",
            "--below-estimate",
        ],
    )?;
    let path1 = format!("/onchain-payments/{id1}");
    let bump_path1 = format!("{path1}/bump");
    wait_for_tx_in_mempool(&project, &old_txid)?;

    let (_, too_low) = assert_bump_problem(
        &wallet,
        &bump_path1,
        1_000,
        StatusCode::UNPROCESSABLE_ENTITY,
        "/problems/bump-fee-rate-too-low",
    )?;
    assert_eq!(
        too_low
            .get("fee_rate_sat_per_kvb")
            .and_then(serde_json::Value::as_u64),
        Some(1_000)
    );
    assert_eq!(
        too_low
            .get("min_fee_rate_sat_per_kvb")
            .and_then(serde_json::Value::as_u64),
        Some(2_004),
        "{too_low}"
    );

    let mut bump_events = wallet.subscribe()?;
    let (new_txid, bump_stderr) = run_bump(&wallet, &id1, "5")?;
    assert!(
        bump_stderr.is_empty(),
        "expected sync direct bump with empty stderr: {bump_stderr:?}"
    );
    assert_ne!(new_txid, old_txid, "expected replacement txid");
    wait_for_onchain_event(
        &mut bump_events,
        &wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMING,
        &path1,
    )?;
    wait_for_tx_in_mempool(&project, &new_txid)?;
    assert!(!raw_mempool(&project)?.contains(&old_txid));

    let confirmed = confirm_direct_payment(
        &project,
        &wallet,
        &mut bump_events,
        &path1,
        &new_txid,
        &recipient1,
        20_000_000,
    )?;
    assert_eq!(confirmed.fee_rate_sat_per_kvb, 5_000);

    verify_direct_all_bump_refused(&project, &wallet, &mut events, &recipient2)
}

fn expect_invoice(
    entry: &tender_api::InvoiceEntry,
) -> Result<&tender_api::Invoice, Box<dyn Error>> {
    match entry {
        tender_api::InvoiceEntry::Invoice { invoice, .. } => Ok(invoice),
        other @ tender_api::InvoiceEntry::Problem { .. } => {
            Err(format!("expected invoice entry, got {other:?}").into())
        }
    }
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn invoices_page_newest_first_and_survive_a_restart() -> Result<(), Box<dyn Error>> {
    let (project, mut wallet) = with_a_channel()?;
    let initial: tender_api::Invoices = wallet.api_get("/invoices")?;
    assert_eq!(initial.entries.len(), 1);
    assert_eq!(initial.next, None);
    let first = expect_invoice(&initial.entries[0])?;
    assert_eq!(first.state, tender_api::InvoiceState::Paid);
    let mut created = vec![first.payment_hash.clone()];

    let mut mid_bolt11 = None;
    let mut mid_hash = None;
    for i in 2..=52_u32 {
        let (status, _, body) = wallet.api_post(
            "/invoices",
            &serde_json::json!({
                "amount_msat": "1000",
                "description": format!("invoice-{i}"),
            }),
        )?;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let hash = body["payment_hash"]
            .as_str()
            .ok_or("missing payment_hash")?
            .to_string();
        if i == 25 {
            mid_bolt11 = Some(body["bolt11"].as_str().ok_or("missing bolt11")?.to_string());
            mid_hash = Some(hash.clone());
        }
        created.push(hash);
    }

    let mut events = wallet.subscribe()?;
    let mid_bolt11 = mid_bolt11.ok_or("mid bolt11 not set")?;
    let mid_hash = mid_hash.ok_or("mid hash not set")?;
    project.node("payer", &["bolt11-send", &mid_bolt11])?;
    let (changed, _) = events.wait_past(&wallet, tender_api::EVENT_INVOICE_PAID)?;
    assert_eq!(changed.path, format!("/invoices/{mid_hash}"));
    let mid_single: tender_api::Invoice = wallet.api_get(&format!("/invoices/{mid_hash}"))?;
    assert_eq!(mid_single.state, tender_api::InvoiceState::Paid);

    let expected: Vec<String> = created.iter().rev().cloned().collect();
    let page1: tender_api::Invoices = wallet.api_get("/invoices")?;
    assert_eq!(page1.entries.len(), 50);
    let cursor = page1.next.clone().ok_or("expected page 1 next cursor")?;
    assert!(cursor.starts_with("invoices."), "{cursor}");

    let page1_hashes: Vec<String> = page1
        .entries
        .iter()
        .map(|entry| {
            let invoice = expect_invoice(entry)?;
            if let tender_api::InvoiceEntry::Invoice { path, .. } = entry {
                assert_eq!(path, &format!("/invoices/{}", invoice.payment_hash));
            }
            let expected_state = if invoice.payment_hash == mid_hash {
                tender_api::InvoiceState::Paid
            } else {
                tender_api::InvoiceState::Open
            };
            assert_eq!(invoice.state, expected_state);
            Ok(invoice.payment_hash.clone())
        })
        .collect::<Result<_, Box<dyn Error>>>()?;
    assert_eq!(page1_hashes, expected[..50]);

    for sample_hash in [&expected[0], &mid_hash] {
        let single: serde_json::Value = wallet.api_get(&format!("/invoices/{sample_hash}"))?;
        let listed = page1
            .entries
            .iter()
            .filter_map(|entry| expect_invoice(entry).ok())
            .find(|invoice| &invoice.payment_hash == sample_hash)
            .ok_or("sample hash missing from page 1")?;
        assert_eq!(serde_json::to_value(listed)?, single);
    }

    for (query, expected_type) in [
        ("?cursor=payments.31", "/problems/invalid-cursor"),
        ("?cursor=invoices.zz", "/problems/invalid-cursor"),
        ("?limit=10", "/problems/malformed-query"),
    ] {
        let (status, _, body) =
            wallet.api(Method::GET, &format!("/invoices{query}"), Bytes::new())?;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {body:?}");
        let problem: serde_json::Value = serde_json::from_slice(&body)?;
        assert_eq!(problem["type"], expected_type, "{query}: {problem}");
    }

    wallet.restart(&project, &[])?;

    let page2: tender_api::Invoices = wallet.api_get(&format!("/invoices?cursor={cursor}"))?;
    assert_eq!(page2.next, None);
    assert_eq!(page2.entries.len(), 2);
    let page2_items: Vec<(String, tender_api::InvoiceState)> = page2
        .entries
        .iter()
        .map(|entry| {
            let invoice = expect_invoice(entry)?;
            Ok((invoice.payment_hash.clone(), invoice.state))
        })
        .collect::<Result<_, Box<dyn Error>>>()?;
    assert_eq!(
        page2_items,
        vec![
            (expected[50].clone(), tender_api::InvoiceState::Open),
            (expected[51].clone(), tender_api::InvoiceState::Paid),
        ]
    );
    Ok(())
}

/// Every entry of the activity feed, newest first, and the last page's checkpoint.
fn activity_feed(
    wallet: &Wallet,
) -> Result<
    (
        Vec<tender_api::ActivityEntry>,
        Option<tender_api::ActivityCheckpoint>,
    ),
    Box<dyn Error>,
> {
    let mut entries = Vec::new();
    let mut path = "/activity".to_string();
    loop {
        let page: tender_api::ActivityPage = wallet.api_get(&path)?;
        for item in page.entries {
            match item {
                tender_api::ActivityPageItem::Entry(entry) => entries.push(*entry),
                problem @ tender_api::ActivityPageItem::Problem { .. } => {
                    return Err(format!("{path} holds {problem:?}").into());
                }
            }
        }
        let Some(next) = page.next else {
            return Ok((entries, page.checkpoint));
        };
        path = format!("/activity?cursor={next}");
    }
}

/// The feed's opening balance, mining until it is recorded. No entry may precede it.
fn opening_balance(project: &Project, wallet: &Wallet) -> Result<i128, Box<dyn Error>> {
    let deadline = Instant::now() + 4 * WAIT;
    loop {
        let (entries, checkpoint) = activity_feed(wallet)?;
        assert!(entries.is_empty(), "{entries:?}");
        if let Some(opening) = checkpoint.and_then(|c| c.opening_balance_msat) {
            return Ok(opening.0.0);
        }
        if Instant::now() >= deadline {
            return Err("the feed never recorded an opening balance".into());
        }
        project.mine(1)?;
        lsp_at_tip(project)?;
        thread::sleep(Duration::from_secs(11));
    }
}

/// Mines until both wallets have synced three more times. The node reconciles the feed only on
/// an event, and books a difference only once two syncs agree on it (spec 03, The activity feed).
fn mine_past_reconciliation(
    project: &Project,
    wallet: &Wallet,
    after_each_block: impl Fn(&Project) -> Result<(), Box<dyn Error>>,
) -> Result<(), Box<dyn Error>> {
    let synced = || -> Result<_, Box<dyn Error>> {
        let balance: tender_api::Balance = wallet.api_get("/balance")?;
        Ok((balance.lightning_synced_at, balance.onchain_synced_at))
    };
    let mut last = synced()?;
    let (mut lightning, mut onchain) = (0, 0);
    let deadline = Instant::now() + 4 * WAIT;
    while lightning < 3 || onchain < 3 {
        if Instant::now() >= deadline {
            return Err(format!("the wallets stopped syncing at {last:?}").into());
        }
        project.mine(1)?;
        after_each_block(project)?;
        // Past one on-chain sync, so each block is an event of its own.
        thread::sleep(Duration::from_secs(11));
        let now = synced()?;
        lightning += u32::from(now.0 != last.0);
        onchain += u32::from(now.1 != last.1);
        last = now;
    }
    Ok(())
}

/// Spec 03: the opening balance, what was folded and every entry's change add up to the balance.
fn assert_feed_adds_up(
    entries: &[tender_api::ActivityEntry],
    checkpoint: Option<&tender_api::ActivityCheckpoint>,
    balance: &tender_api::Balance,
) -> Result<(), Box<dyn Error>> {
    assert!(balance.pending.is_empty(), "{balance:?}");
    assert_eq!(
        feed_total(entries, checkpoint)?,
        i128::from(balance.spendable_msat.0.0),
        "{checkpoint:?} {entries:#?}"
    );
    Ok(())
}

/// The opening balance, what was folded and every entry's change.
fn feed_total(
    entries: &[tender_api::ActivityEntry],
    checkpoint: Option<&tender_api::ActivityCheckpoint>,
) -> Result<i128, Box<dyn Error>> {
    let checkpoint = checkpoint.ok_or("the feed has no checkpoint")?;
    let opening = checkpoint
        .opening_balance_msat
        .ok_or("the feed has no opening balance")?;
    let mut sum = opening.0.0 + checkpoint.checkpoint_balance_msat.0.0;
    for entry in entries {
        sum += entry
            .delta_msat
            .ok_or_else(|| format!("unpriced entry: {entry:?}"))?
            .0
            .0;
    }
    Ok(sum)
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
#[expect(clippy::too_many_lines, reason = "one wallet's history, flow by flow")]
fn activity_feed_reconciles_to_balance_across_flows_and_restart() -> Result<(), Box<dyn Error>> {
    let (project, mut wallet) = fresh_with_rgs()?;

    // Recorded before any money moves, so it can absorb no error in what follows.
    assert_eq!(opening_balance(&project, &wallet)?, 0);

    assert_eq!(receive(&wallet, &project, FIRST_MSAT)?, FIRST_RECEIVED);
    let invoice = hintless_invoice(&project, &["bolt11-receive", "10000sat", "-d", "e2e"])?;
    assert_eq!(
        wallet.run(&["pay", &invoice])?,
        "paid 10000000 msat, routing fee 1000 msat"
    );

    // With a channel, a confirmed deposit is spliced in.
    let opened = the_channel(&project)?;
    let opened_txid = funding_txid(&opened)?;
    let mut events = wallet.subscribe()?;
    let address = wallet.run(&["address"])?;
    let deposit_txid = project.send_to_address(&address, 50_000)?;
    events.wait_for(&wallet, tender_api::EVENT_ONCHAIN_RECEIVED)?;
    project.mine(1)?;
    lsp_at_tip(&project)?;
    events.wait_for(&wallet, tender_api::EVENT_SPLICE_IN_STARTED)?;
    let splice_in_txid = wait_for_mempool_tx(&project, opened_txid)?;
    project.mine(1)?;
    lsp_at_tip(&project)?;
    events.wait_for(&wallet, tender_api::EVENT_SPLICE_IN_CONFIRMED)?;
    let spliced = wait_for_spliced_channel(&project, opened_txid)?;
    let added_msat = (value(&spliced)? - 99_000) * 1_000;

    let recipient = new_harness_address(&project)?;
    let output = wallet.run(&["pay", &recipient, "20000000"])?;
    let (send_id, send_txid) = parse_onchain_pay_output(&output)?;
    let send_path = format!("/onchain-payments/{send_id}");
    wait_for_onchain_event(
        &mut events,
        &wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMING,
        &send_path,
    )?;
    let send: tender_api::OnchainPayment = wallet.api_get(&send_path)?;
    let send_fee = known_fee_msat(&send)?;
    project.mine(1)?;
    lsp_at_tip(&project)?;
    wait_for_onchain_event(
        &mut events,
        &wallet,
        tender_api::EVENT_ONCHAIN_PAYMENT_CONFIRMED,
        &send_path,
    )?;
    drop(events);

    // Six deep, the on-chain entries finalize.
    project.mine(6)?;
    lsp_at_tip(&project)?;
    mine_past_reconciliation(&project, &wallet, lsp_at_tip)?;

    let expected_msat = 49_500_000 - 10_001_000 + added_msat - 20_000_000 - send_fee;
    let settled = |balance: &tender_api::Balance| {
        balance.spendable_msat.0.0 == expected_msat
            && balance.pending.is_empty()
            && !balance.uncounted
    };
    let balance = balance_once(&wallet, expected_msat, "every flow settled", settled)?;
    let (entries, checkpoint) = activity_feed(&wallet)?;

    let signed = |msat: u64| i128::from(msat);
    let deltas: Vec<_> = entries
        .iter()
        .map(|entry| {
            let kind = match &entry.kind {
                tender_api::ActivityKind::LnReceive { .. } => "ln_receive",
                tender_api::ActivityKind::LnSend { .. } => "ln_send",
                tender_api::ActivityKind::OnchainDeposit { txid, .. } => {
                    assert_eq!(txid, &deposit_txid);
                    "onchain_deposit"
                }
                tender_api::ActivityKind::OnchainSend {
                    onchain_payment_id,
                    txid,
                    ..
                } => {
                    assert_eq!(onchain_payment_id, &send_id);
                    assert_eq!(txid.as_deref(), Some(send_txid.as_str()));
                    "onchain_send"
                }
                tender_api::ActivityKind::SpliceIn { txid, .. } => {
                    assert_eq!(txid.as_deref(), Some(splice_in_txid.as_str()));
                    "splice_in"
                }
                other => panic!("unexpected entry: {other:?}"),
            };
            (kind, entry.delta_msat.map(|delta| delta.0.0))
        })
        .collect();
    // Newest first by creation.
    assert_eq!(
        deltas,
        [
            ("onchain_send", Some(-signed(20_000_000 + send_fee))),
            ("splice_in", Some(-signed(50_000_000 - added_msat))),
            ("onchain_deposit", Some(signed(50_000_000))),
            ("ln_send", Some(-signed(10_001_000))),
            ("ln_receive", Some(signed(49_500_000))),
        ],
        "{entries:#?}"
    );
    for (entry, prefix) in entries.iter().zip(["os_", "si_", "od_", "ls_", "lr_"]) {
        assert!(entry.id.starts_with(prefix), "{entry:?}");
        tender_api::time::parse_rfc3339(&entry.created_at)?;
        assert_eq!(
            entry.status,
            tender_api::ActivityStatus::Settled,
            "{entry:?}"
        );
        assert!(entry.finalized, "{entry:?}");
    }
    assert_feed_adds_up(&entries, checkpoint.as_ref(), &balance)?;

    wallet.restart(&project, &[])?;
    // Again past reconciliation, which must find no difference in what it reloaded.
    mine_past_reconciliation(&project, &wallet, lsp_at_tip)?;
    let balance = balance_once(
        &wallet,
        expected_msat,
        "the balance after a restart",
        settled,
    )?;
    let (restarted, restarted_checkpoint) = activity_feed(&wallet)?;
    assert_eq!(restarted, entries);
    assert_eq!(restarted_checkpoint, checkpoint);
    assert_feed_adds_up(&restarted, restarted_checkpoint.as_ref(), &balance)?;

    for (path, kind) in [
        ("/activity?cursor=not-a-cursor", "/problems/invalid-cursor"),
        ("/activity?bogus=1", "/problems/malformed-query"),
    ] {
        let (status, _, body) = wallet.api(Method::GET, path, Bytes::new())?;
        let problem: tender_api::ProblemDetails = serde_json::from_slice(&body)?;
        assert_eq!(
            (status, problem.status, problem.kind.as_str()),
            (StatusCode::BAD_REQUEST, 400, kind),
            "{path}: {problem:?}"
        );
    }
    Ok(())
}

/// Waits out two Lightning syncs, so that one of them began after the last block.
fn wait_for_lightning_sync(wallet: &Wallet) -> Result<(), Box<dyn Error>> {
    let synced = || -> Result<_, Box<dyn Error>> {
        let balance: tender_api::Balance = wallet.api_get("/balance")?;
        Ok(balance.lightning_synced_at)
    };
    let mut last = synced()?;
    let mut syncs = 0;
    let deadline = Instant::now() + 4 * WAIT;
    while syncs < 2 {
        if Instant::now() >= deadline {
            return Err(format!("the Lightning wallet stopped syncing at {last:?}").into());
        }
        thread::sleep(Duration::from_millis(100));
        let now = synced()?;
        syncs += u32::from(now != last);
        last = now;
    }
    Ok(())
}

fn raw_transaction(project: &Project, txid: &str) -> Result<serde_json::Value, Box<dyn Error>> {
    let printed = rpc(project, "getrawtransaction", vec![txid.into(), true.into()])?;
    Ok(serde_json::from_str(&printed)?)
}

/// The fee in BTC that bitcoind's mempool holds `txid` at.
fn mempool_fee(project: &Project, txid: &str) -> Result<f64, Box<dyn Error>> {
    let printed = rpc(project, "getmempoolentry", vec![txid.into()])?;
    let entry: serde_json::Value = serde_json::from_str(&printed)?;
    Ok(entry
        .pointer("/fees/base")
        .and_then(serde_json::Value::as_f64)
        .ok_or_else(|| format!("no fee: {entry}"))?)
}

fn spends(transaction: &serde_json::Value) -> impl Iterator<Item = (&str, u64)> {
    transaction["vin"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|input| Some((input["txid"].as_str()?, input["vout"].as_u64()?)))
}

/// Asserts that the mempool holds just a zero-fee version 3 commitment spending `funding` and a
/// child that pays a fee from the commitment's anchor, and returns their txids.
fn assert_close_package(
    project: &Project,
    funding: (&str, u64),
) -> Result<[String; 2], Box<dyn Error>> {
    /// `OP_1 <0x4e73>`, the pay-to-anchor script (BIP 433).
    const P2A: &str = "51024e73";
    let mempool = raw_mempool(project)?
        .into_iter()
        .map(|txid| Ok((raw_transaction(project, &txid)?, txid)))
        .collect::<Result<Vec<_>, Box<dyn Error>>>()?;
    let [first, second] = mempool.as_slice() else {
        return Err(format!("the mempool holds {mempool:?}").into());
    };
    let (commitment, child) = if spends(&first.0).any(|spent| spent == funding) {
        (first, second)
    } else {
        (second, first)
    };
    assert_eq!(
        spends(&commitment.0).collect::<Vec<_>>(),
        [funding],
        "{commitment:?}"
    );
    assert_eq!(
        commitment
            .0
            .get("version")
            .and_then(serde_json::Value::as_u64),
        Some(3),
        "{commitment:?}"
    );
    assert_eq!(mempool_fee(project, &commitment.1)?, 0.0, "{commitment:?}");
    let anchor = spends(&child.0)
        .find(|(txid, _)| *txid == commitment.1)
        .ok_or_else(|| format!("{child:?} spends nothing of {commitment:?}"))?;
    let anchor = usize::try_from(anchor.1)?;
    assert_eq!(
        commitment
            .0
            .pointer(&format!("/vout/{anchor}/scriptPubKey/hex"))
            .and_then(serde_json::Value::as_str),
        Some(P2A),
        "{commitment:?}"
    );
    assert!(mempool_fee(project, &child.1)? > 0.0, "{child:?}");
    Ok([commitment.1.clone(), child.1.clone()])
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
#[expect(clippy::too_many_lines, reason = "one channel's close, stage by stage")]
fn an_lsp_force_close_confirms_as_a_v3_package_sweeps_and_reconciles_in_activity()
-> Result<(), Box<dyn Error>> {
    const OWNED_MSAT: u64 = 49_500_000;
    /// More than the sweep of one output pays at the harness's fee rates.
    const MAX_SWEEP_FEE_MSAT: u64 = 2_000_000;
    let (project, wallet) = fresh()?;
    assert_eq!(opening_balance(&project, &wallet)?, 0);
    assert_eq!(receive(&wallet, &project, FIRST_MSAT)?, FIRST_RECEIVED);

    // The commitment relays only once the open it spends has confirmed (BIP 431).
    project.mine(1)?;
    lsp_at_tip(&project)?;
    let channel = the_channel(&project)?;
    let funding = (funding_txid(&channel)?, funding_vout(&channel)?);
    let field = |name: &str| {
        channel[name]
            .as_str()
            .ok_or(format!("no {name}: {channel}"))
    };
    project.node(
        "lsp",
        &[
            "force-close-channel",
            field("user_channel_id")?,
            field("counterparty_node_id")?,
        ],
    )?;
    let assert_unresolved = |balance: &tender_api::Balance| {
        assert_eq!(balance.spendable_msat.0.0, 0, "{balance:?}");
        assert_eq!(balance.pending, [], "{balance:?}");
        assert!(balance.uncounted, "{balance:?}");
    };
    let closed = balance_once(&wallet, OWNED_MSAT, "the channel closed", |balance| {
        balance.spendable_msat.0.0 == 0
    })?;
    assert_unresolved(&closed);

    until("the close package to reach the mempool", WAIT, || {
        Ok(project.mempool_size()? == 2)
    })?;
    let package = assert_close_package(&project, funding)?;
    project.mine(1)?;
    let block = project.rpc_str(
        Endpoint::Node,
        "getbestblockhash",
        &Params::Positional(Vec::new()),
    )?;
    for txid in &package {
        let confirmed = raw_transaction(&project, txid)?;
        assert_eq!(
            confirmed
                .get("blockhash")
                .and_then(serde_json::Value::as_str),
            Some(block.as_str()),
            "{confirmed}"
        );
    }

    wait_for_lightning_sync(&wallet)?;
    assert_unresolved(&wallet.api_get("/balance")?);
    project.mine(4)?;
    wait_for_lightning_sync(&wallet)?;
    assert_unresolved(&wallet.api_get("/balance")?);

    // Six blocks deep, LDK releases the wallet's output to its sweeper.
    project.mine(1)?;
    balance_once(&wallet, OWNED_MSAT, "the sweep", |balance| {
        for part in &balance.pending {
            if let tender_api::PendingPart::Closing { unlock_height, .. } = part {
                assert_eq!(*unlock_height, None, "{balance:?}");
            }
        }
        balance
            .pending
            .iter()
            .any(|part| matches!(part, tender_api::PendingPart::Unconfirmed { .. }))
    })?;
    project.mine(1)?;
    let coins_alone = |balance: &tender_api::Balance| {
        matches!(
            balance.pending.as_slice(),
            [tender_api::PendingPart::NoChannel { .. }]
        ) && !balance.uncounted
    };
    let coins = balance_once(&wallet, OWNED_MSAT, "the sweep's coins alone", coins_alone)?;
    assert_eq!(coins.spendable_msat.0.0, 0);
    let swept_msat = coins.pending_msat.0.0;
    assert!(
        (OWNED_MSAT - MAX_SWEEP_FEE_MSAT..OWNED_MSAT).contains(&swept_msat),
        "{coins:?}"
    );

    // Six deep, the sweep's entry finalizes.
    project.mine(6)?;
    lsp_at_tip(&project)?;
    mine_past_reconciliation(&project, &wallet, lsp_at_tip)?;
    let balance = balance_once(&wallet, OWNED_MSAT, "the sweep settled", coins_alone)?;
    assert_eq!(balance.pending_msat.0.0, swept_msat);
    let (entries, checkpoint) = activity_feed(&wallet)?;
    let [close, received] = entries.as_slice() else {
        return Err(format!("expected a close and a receive: {entries:#?}").into());
    };
    assert!(
        matches!(received.kind, tender_api::ActivityKind::LnReceive { .. }),
        "{received:?}"
    );
    let tender_api::ActivityKind::ChannelClose {
        closing_type,
        claimed_msat,
        close_loss_msat,
        state,
        ..
    } = &close.kind
    else {
        return Err(format!("expected a channel close: {close:?}").into());
    };
    assert_eq!(*closing_type, tender_api::ActivityClosingType::RemoteForce);
    assert_eq!(claimed_msat.0.0, i128::from(swept_msat), "{close:?}");
    assert_eq!(*close_loss_msat, None, "{close:?}");
    assert_eq!(*state, tender_api::ActivityCloseState::Settled, "{close:?}");
    assert_eq!(
        close.delta_msat.map(|delta| delta.0.0),
        Some(i128::from(swept_msat) - i128::from(OWNED_MSAT)),
        "{close:?}"
    );
    assert_eq!(close.status, tender_api::ActivityStatus::Settled);
    assert!(close.finalized, "{close:?}");
    assert_eq!(
        feed_total(&entries, checkpoint.as_ref())?,
        i128::from(balance.spendable_msat.0.0 + balance.pending_msat.0.0),
        "{checkpoint:?} {entries:#?}"
    );
    Ok(())
}

/// The satoshis of a BTC amount as bitcoind prints it.
fn btc_value_sat(value: &serde_json::Value) -> Result<u64, Box<dyn Error>> {
    let btc = value
        .as_f64()
        .ok_or_else(|| format!("not a BTC amount: {value}"))?;
    Ok(format!("{btc:.8}").replace('.', "").parse()?)
}

/// What the wallet keeps of its force-close: the `deposit_sat` its fee coin held, plus every
/// output of `commitment` that a later transaction spends, less the fees of all of them, read
/// from the blocks `from` to the tip. Exactly one output, the LSP's, is left unspent.
fn kept_of_the_close_sat(
    project: &Project,
    commitment: &str,
    from: u32,
    deposit_sat: u64,
) -> Result<u64, Box<dyn Error>> {
    let tip = tip_height(project)?;
    let mut descendants = BTreeSet::from([commitment.to_string()]);
    let mut spent = BTreeSet::new();
    let mut outputs = Vec::new();
    let mut fees_sat = 0;
    for height in from..=tip {
        let params = Params::Positional(vec![height.into()]);
        let hash = project.rpc_str(Endpoint::Node, "getblockhash", &params)?;
        let block: serde_json::Value =
            serde_json::from_str(&rpc(project, "getblock", vec![hash.into(), 2.into()])?)?;
        for transaction in block
            .get("tx")
            .and_then(serde_json::Value::as_array)
            .ok_or("a block with no tx")?
        {
            let txid = transaction
                .get("txid")
                .and_then(serde_json::Value::as_str)
                .ok_or("a tx with no txid")?;
            if txid == commitment {
                outputs = transaction
                    .get("vout")
                    .and_then(serde_json::Value::as_array)
                    .ok_or("a tx with no vout")?
                    .iter()
                    .map(|output| {
                        btc_value_sat(output.get("value").unwrap_or(&serde_json::Value::Null))
                    })
                    .collect::<Result<Vec<_>, _>>()?;
            } else if spends(transaction).any(|(parent, _)| descendants.contains(parent)) {
                descendants.insert(txid.to_string());
                spent.extend(
                    spends(transaction)
                        .filter(|(parent, _)| *parent == commitment)
                        .map(|(_, vout)| vout),
                );
                fees_sat += btc_value_sat(transaction.get("fee").ok_or("a tx with no fee")?)?;
            }
        }
    }
    let (claimed, left): (Vec<_>, Vec<_>) = (0_u64..)
        .zip(outputs)
        .partition(|(vout, _)| spent.contains(vout));
    assert_eq!(left.len(), 1, "unspent commitment outputs: {left:?}");
    let claimed_sat: u64 = claimed.iter().map(|(_, value)| value).sum();
    Ok(deposit_sat + claimed_sat - fees_sat)
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
#[expect(clippy::too_many_lines, reason = "one channel's close, stage by stage")]
fn a_force_close_killed_while_unconfirmed_is_finished_after_the_restart()
-> Result<(), Box<dyn Error>> {
    const DEPOSIT_SAT: u64 = 50_000;
    const OWNED_MSAT: u64 = 49_500_000 + DEPOSIT_SAT * 1_000;
    /// Above what the child, the claim and the sweeps pay at the harness's fee rates.
    const MAX_FEES_MSAT: u64 = 5_000_000;

    let (project, mut wallet) = fresh_with_rgs()?;
    assert_eq!(opening_balance(&project, &wallet)?, 0);
    assert_eq!(receive(&wallet, &project, FIRST_MSAT)?, FIRST_RECEIVED);
    let expiry = held_send_expiry(&project, &mut wallet)?;
    let open: tender_api::Balance = wallet.api_get("/balance")?;
    let channel = the_api_channel(&wallet)?;
    let funding = (
        channel.funding_txid.clone().ok_or("no funding txid")?,
        u64::from(channel.funding_vout.ok_or("no funding vout")?),
    );

    // With the LSP gone the close is the wallet's own, and the deposit pays for its child.
    project.stop("lsp")?;
    project.send_to_address(&wallet.run(&["address"])?, DEPOSIT_SAT)?;
    project.mine(1)?;
    balance_once(&wallet, OWNED_MSAT, "the deposit confirmed", |balance| {
        balance
            .pending
            .iter()
            .any(|part| matches!(part, tender_api::PendingPart::NoChannel { .. }))
    })?;
    mine_until_the_wallet_closes(&project, &wallet, expiry)?;
    until("the wallet's commitment to be broadcast", WAIT, || {
        close_in_mempool(&project, &channel)
    })?;
    let [commitment, _] = assert_close_package(&project, (&funding.0, funding.1))?;
    // Spec 03: no part is `closing` until a commitment confirms.
    let unconfirmed_close = |balance: &tender_api::Balance| {
        balance.spendable_msat.0.0 == 0
            && balance.uncounted
            && !balance.pending.iter().any(is_closing)
    };
    balance_once(
        &wallet,
        OWNED_MSAT,
        "the unconfirmed close",
        unconfirmed_close,
    )?;

    // `Running::stop` is SIGKILL.
    wallet.daemon.stop();
    wallet.start_again_with_flags(&project, &["--max-close-fee-rate-sat-per-vb=10"])?;
    balance_once(
        &wallet,
        OWNED_MSAT,
        "the unconfirmed close",
        unconfirmed_close,
    )?;
    assert_close_package(&project, (&funding.0, funding.1))?;

    let channel_id = channel.channel_id.clone();
    assert_the_close_confirms(&project, &wallet, OWNED_MSAT, channel, &open)?;
    let confirmed = tip_height(&project)?;

    // The held payment is past its expiry, so the wallet claims it back at once.
    until("the wallet's claim of the held payment", 2 * WAIT, || {
        Ok(raw_mempool(&project).is_ok_and(|mempool| !mempool.is_empty()))
    })?;
    project.mine(1)?;
    project.mine(TO_SELF_DELAY)?;
    let coins_alone = |balance: &tender_api::Balance| {
        matches!(
            balance.pending.as_slice(),
            [tender_api::PendingPart::NoChannel { .. }]
        ) && !balance.uncounted
            && balance.pending_msat.0.0 >= OWNED_MSAT - MAX_FEES_MSAT
    };
    let deadline = Instant::now() + 4 * WAIT;
    loop {
        let balance: tender_api::Balance = wallet.api_get("/balance")?;
        if coins_alone(&balance) {
            break;
        }
        if Instant::now() >= deadline {
            return Err(format!("the sweeps never settled: {balance:?}").into());
        }
        project.mine(1)?;
        thread::sleep(Duration::from_secs(2));
    }

    // Six deep, the close's entry finalizes.
    project.mine(6)?;
    mine_past_reconciliation(&project, &wallet, |_| Ok(()))?;
    let balance = balance_once(&wallet, OWNED_MSAT, "the close settled", coins_alone)?;
    assert_eq!(balance.spendable_msat.0.0, 0, "{balance:?}");
    let kept_sat = kept_of_the_close_sat(&project, &commitment, confirmed, DEPOSIT_SAT)?;
    assert_eq!(balance.pending_msat.0.0, kept_sat * 1_000, "{balance:?}");

    let (entries, checkpoint) = activity_feed(&wallet)?;
    assert!(
        !entries
            .iter()
            .any(|entry| matches!(entry.kind, tender_api::ActivityKind::Unattributed {})),
        "{entries:#?}"
    );
    let closes: Vec<_> = entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            tender_api::ActivityKind::ChannelClose {
                channel_id,
                closing_type,
                state,
                ..
            } => Some((channel_id.as_str(), *closing_type, *state, entry.finalized)),
            _ => None,
        })
        .collect();
    assert_eq!(
        closes,
        [(
            channel_id.as_str(),
            tender_api::ActivityClosingType::LocalForce,
            tender_api::ActivityCloseState::Settled,
            true
        )],
        "{entries:#?}"
    );
    assert_eq!(
        feed_total(&entries, checkpoint.as_ref())?,
        i128::from(balance.spendable_msat.0.0 + balance.pending_msat.0.0),
        "{checkpoint:?} {entries:#?}"
    );
    Ok(())
}

/// Mines until a closed channel's funds are the wallet's only coins, and returns that balance.
fn mine_until_the_close_is_coins(
    project: &Project,
    wallet: &Wallet,
    owned_msat: u64,
) -> Result<tender_api::Balance, Box<dyn Error>> {
    let deadline = Instant::now() + 4 * WAIT;
    loop {
        let balance: tender_api::Balance = wallet.api_get("/balance")?;
        assert!(
            balance.spendable_msat.0.0 + balance.pending_msat.0.0 <= owned_msat,
            "more than the wallet has: {balance:?}"
        );
        if matches!(
            balance.pending.as_slice(),
            [tender_api::PendingPart::NoChannel { .. }]
        ) && !balance.uncounted
        {
            return Ok(balance);
        }
        if Instant::now() >= deadline {
            return Err(format!("the close never settled: {balance:?}").into());
        }
        project.mine(1)?;
        thread::sleep(Duration::from_secs(2));
    }
}

/// The feed holds one settled, finalized close of `channel_id` and no `unattributed` entry.
fn assert_the_feed_holds_the_close(
    entries: &[tender_api::ActivityEntry],
    channel_id: &str,
    closing_type: tender_api::ActivityClosingType,
) {
    assert!(
        !entries
            .iter()
            .any(|entry| matches!(entry.kind, tender_api::ActivityKind::Unattributed {})),
        "{entries:#?}"
    );
    let closes: Vec<_> = entries
        .iter()
        .filter_map(|entry| match &entry.kind {
            tender_api::ActivityKind::ChannelClose {
                channel_id,
                closing_type,
                state,
                ..
            } => Some((channel_id.as_str(), *closing_type, *state, entry.finalized)),
            _ => None,
        })
        .collect();
    assert_eq!(
        closes,
        [(
            channel_id,
            closing_type,
            tender_api::ActivityCloseState::Settled,
            true
        )],
        "{entries:#?}"
    );
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn a_cooperative_close_the_user_asks_for_returns_the_balance_on_chain() -> Result<(), Box<dyn Error>>
{
    const OWNED_MSAT: u64 = 49_500_000;
    /// More than a cooperative close pays at the harness's fee rates.
    const MAX_CLOSE_FEE_MSAT: u64 = 2_000_000;

    let (project, wallet) = fresh()?;
    assert_eq!(opening_balance(&project, &wallet)?, 0);
    assert_eq!(receive(&wallet, &project, FIRST_MSAT)?, FIRST_RECEIVED);
    project.mine(1)?;
    lsp_at_tip(&project)?;
    let channel_id = the_api_channel(&wallet)?.channel_id;

    let mut events = wallet.subscribe()?;
    let closed = wallet.run_within(2 * WAIT, &["close"])?;
    assert!(closed.status.success(), "{}", closed.stderr);
    assert!(
        closed
            .stdout
            .starts_with(&format!("channel {channel_id} closed cooperatively\n")),
        "{}",
        closed.stdout
    );
    let event = events.wait_for(&wallet, tender_api::EVENT_CHANNEL_CLOSED)?;
    assert_eq!(event.channel_id.as_deref(), Some(channel_id.as_str()));
    assert_eq!(
        event.closing_type,
        Some(tender_api::ActivityClosingType::Cooperative)
    );

    let coins = mine_until_the_close_is_coins(&project, &wallet, OWNED_MSAT)?;
    assert_eq!(coins.spendable_msat.0.0, 0, "{coins:?}");
    assert!(
        coins.pending_msat.0.0 >= OWNED_MSAT - MAX_CLOSE_FEE_MSAT,
        "{coins:?}"
    );
    // Six deep, the close's entry finalizes.
    project.mine(6)?;

    let recipient = new_harness_address(&project)?;
    let sent = wallet.run(&["pay", &recipient, "all"])?;
    parse_onchain_pay_output(&sent)?;
    project.mine(1)?;
    balance_once(&wallet, OWNED_MSAT, "everything sent", |balance| {
        balance.pending.is_empty() && !balance.uncounted && balance.spendable_msat.0.0 == 0
    })?;
    mine_past_reconciliation(&project, &wallet, |_| Ok(()))?;
    let balance: tender_api::Balance = wallet.api_get("/balance")?;
    let (entries, checkpoint) = activity_feed(&wallet)?;
    assert_the_feed_holds_the_close(
        &entries,
        &channel_id,
        tender_api::ActivityClosingType::Cooperative,
    );
    assert_feed_adds_up(&entries, checkpoint.as_ref(), &balance)
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn a_forced_close_with_no_coins_says_what_to_deposit_and_goes_out_once_it_confirms()
-> Result<(), Box<dyn Error>> {
    const CHANNEL_MSAT: u64 = 49_500_000;
    /// LDK Node's dust limit, the least a waiting close asks for.
    const MIN_DEPOSIT_MSAT: u64 = 546_000;
    /// Above what the child and the sweep pay at the harness's fee rates.
    const MAX_FEES_MSAT: u64 = 5_000_000;

    let (project, wallet) = fresh()?;
    assert_eq!(opening_balance(&project, &wallet)?, 0);
    assert_eq!(receive(&wallet, &project, FIRST_MSAT)?, FIRST_RECEIVED);
    // The commitment relays only once the open it spends has confirmed (BIP 431).
    project.mine(1)?;
    lsp_at_tip(&project)?;
    let channel = the_api_channel(&wallet)?;
    let channel_id = channel.channel_id.clone();

    project.stop("lsp")?;
    until("the wallet to see the LSP gone", 2 * WAIT, || {
        Ok(the_api_channel(&wallet)
            .is_ok_and(|channel| channel.state == tender_api::ChannelState::Offline))
    })?;
    let (status, _, problem) = wallet.api_post(
        &format!("/channels/{channel_id}/close"),
        &serde_json::json!({ "mode": "cooperative" }),
    )?;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{problem}");
    assert_eq!(problem["type"], "/problems/peer-disconnected", "{problem}");

    let closed = wallet.run_within(2 * WAIT, &["close", "--force", "--yes"])?;
    assert!(closed.status.success(), "{}", closed.stderr);
    assert!(
        closed.stdout.starts_with(&format!(
            "channel {channel_id} force-closed (funds are timelocked)\n"
        )),
        "{}",
        closed.stdout
    );
    let needy = balance_once(
        &wallet,
        CHANNEL_MSAT,
        "the close needing coins",
        |balance| balance.close_needs_coins.is_some(),
    )?;
    let need = needy.close_needs_coins.ok_or("no close needs coins")?;
    assert!(need.min_msat.0.0 >= MIN_DEPOSIT_MSAT, "{need:?}");
    assert!(need.recommended_msat.0.0 >= need.min_msat.0.0, "{need:?}");
    assert_eq!(need.unconfirmed_msat.0.0, 0, "{need:?}");
    // `balance` warns on stderr while the close leaves funds uncounted.
    let shown = wallet.run_within(WAIT, &["balance"])?.stdout;
    assert!(shown.contains("deposit at least"), "{shown}");
    assert!(!close_in_mempool(&project, &channel)?);

    let deposit_msat = need.recommended_msat.0.0;
    let owned_msat = CHANNEL_MSAT + deposit_msat;
    project.send_to_address(&wallet.run(&["address"])?, deposit_msat / 1_000)?;
    balance_once(
        &wallet,
        owned_msat,
        "the unconfirmed deposit counted",
        |balance| {
            balance
                .close_needs_coins
                .is_some_and(|need| need.unconfirmed_msat.0.0 == deposit_msat)
        },
    )?;
    let shown = wallet.run_within(WAIT, &["balance"])?.stdout;
    assert!(
        shown.contains("is waiting for your unconfirmed deposit of"),
        "{shown}"
    );

    project.mine(1)?;
    until("the wallet's commitment to be broadcast", 2 * WAIT, || {
        close_in_mempool(&project, &channel)
    })?;
    balance_once(&wallet, owned_msat, "no close needing coins", |balance| {
        balance.close_needs_coins.is_none()
    })?;
    project.mine(1)?;
    project.mine(TO_SELF_DELAY)?;
    let coins = mine_until_the_close_is_coins(&project, &wallet, owned_msat)?;
    assert!(
        coins.pending_msat.0.0 >= owned_msat - MAX_FEES_MSAT,
        "{coins:?}"
    );

    // Six deep, the close's entry finalizes.
    project.mine(6)?;
    mine_past_reconciliation(&project, &wallet, |_| Ok(()))?;
    let balance = mine_until_the_close_is_coins(&project, &wallet, owned_msat)?;
    assert_eq!(balance.close_needs_coins, None, "{balance:?}");
    let (entries, checkpoint) = activity_feed(&wallet)?;
    assert_the_feed_holds_the_close(
        &entries,
        &channel_id,
        tender_api::ActivityClosingType::LocalForce,
    );
    assert_eq!(
        feed_total(&entries, checkpoint.as_ref())?,
        i128::from(balance.spendable_msat.0.0 + balance.pending_msat.0.0),
        "{checkpoint:?} {entries:#?}"
    );
    Ok(())
}

/// `POST /recover` with `body`, which must succeed.
fn recovered(
    wallet: &Wallet,
    body: &serde_json::Value,
) -> Result<tender_api::RecoverResponse, Box<dyn Error>> {
    let (status, _, answer) = wallet.api_post("/recover", body)?;
    if status != StatusCode::OK {
        return Err(format!("POST /recover {body} answered {status}: {answer}").into());
    }
    Ok(serde_json::from_value(answer)?)
}

/// [`recovered`] until the chain source shows what `ready` looks for.
fn recovery_once(
    wallet: &Wallet,
    body: &serde_json::Value,
    what: &str,
    ready: impl Fn(&tender_api::RecoverResponse) -> bool,
) -> Result<tender_api::RecoverResponse, Box<dyn Error>> {
    let deadline = Instant::now() + WAIT;
    loop {
        let found = recovered(wallet, body)?;
        if ready(&found) {
            return Ok(found);
        }
        if Instant::now() >= deadline {
            return Err(format!("the recovery never found {what}: {found:?}").into());
        }
        thread::sleep(Duration::from_millis(500));
    }
}

/// Stops the daemon, replaces its data dir with one `tenderd restore` makes from the seed words
/// alone, and leaves it stopped.
fn restore_from_the_words(wallet: &mut Wallet) -> Result<(), Box<dyn Error>> {
    kill_process(Pid::from_child(&wallet.daemon.0), Signal::TERM)?;
    let stopped = exited(&mut wallet.daemon, "tenderd", "tenderd to stop")?;
    if !stopped.success() {
        return Err(format!("tenderd stopped with {stopped}").into());
    }
    let words = fs::read(wallet.dirs.data_dir.join("regtest").join("mnemonic"))?;
    fs::remove_dir_all(&wallet.dirs.data_dir)?;
    let log = fs::OpenOptions::new().append(true).open(&wallet.log)?;
    let mut restore = Command::new(tenderd())
        .arg("restore")
        .env("TENDER_NETWORK", "regtest")
        .env("TENDER_DATA_DIR", &wallet.dirs.data_dir)
        .stdin(Stdio::piped())
        .stderr(log)
        .spawn()?;
    // Dropped after the write, which ends the input.
    std::io::Write::write_all(&mut restore.stdin.take().ok_or("no stdin")?, &words)?;
    let restored = restore.wait()?;
    if !restored.success() {
        return Err(format!("tenderd restore exited {restored}").into());
    }
    Ok(())
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn a_restored_wallet_sweeps_its_static_to_remote_output_after_an_lsp_force_close()
-> Result<(), Box<dyn Error>> {
    const OWNED_MSAT: u64 = 49_500_000;
    let (project, mut wallet) = with_a_channel()?;
    restore_from_the_words(&mut wallet)?;
    // Closed while the wallet is down: the LSP would close anyway once the restored wallet,
    // which does not know the channel, connected.
    force_close_at_the_lsp(&project)?;
    until("the LSP's commitment to be broadcast", WAIT, || {
        Ok(project.mempool_size()? == 2)
    })?;
    wallet.start_again(&project, &[])?;

    let live = serde_json::json!({});
    let waiting = recovery_once(&wallet, &live, "the unconfirmed output", |found| {
        found.unconfirmed_outputs_count > 0
    })?;
    assert_eq!(waiting.unconfirmed_outputs_count, 1, "{waiting:?}");
    assert_eq!(waiting.unconfirmed_msat.0.0, OWNED_MSAT, "{waiting:?}");
    assert_eq!(waiting.new_sweeps, [], "{waiting:?}");

    project.mine(1)?;
    let preview = recovery_once(
        &wallet,
        &serde_json::json!({"dry_run": true}),
        "the confirmed output",
        |found| !found.previewed_sweeps.is_empty(),
    )?;
    let [previewed] = preview.previewed_sweeps.as_slice() else {
        return Err(format!("not one previewed sweep: {preview:?}").into());
    };
    assert_eq!(preview.new_sweeps, [], "{preview:?}");
    assert!(previewed.swept_msat.0.0 > 0 && previewed.fee_msat.0.0 > 0);
    assert_eq!(
        previewed.swept_msat.0.0 + previewed.fee_msat.0.0,
        OWNED_MSAT
    );

    let swept = recovered(&wallet, &live)?;
    let [sweep] = swept.new_sweeps.as_slice() else {
        return Err(format!("not one new sweep: {swept:?}").into());
    };
    assert!(sweep.swept_msat.0.0 > 0 && sweep.fee_msat.0.0 > 0);
    assert_eq!(sweep.swept_msat.0.0 + sweep.fee_msat.0.0, OWNED_MSAT);
    let again = wallet.run(&["recover"])?;
    assert!(
        again.starts_with("waiting to confirm: ") && again.contains(&sweep.txid),
        "{again}"
    );

    let rbf_preview = recovered(
        &wallet,
        &serde_json::json!({"dry_run": true, "fee_rate_sat_per_vb": 25}),
    )?;
    assert_eq!(rbf_preview.new_sweeps, [], "{rbf_preview:?}");
    assert_eq!(
        rbf_preview.pending_sweeps.as_slice(),
        std::slice::from_ref(sweep),
        "{rbf_preview:?}"
    );
    let [replacement] = rbf_preview.previewed_sweeps.as_slice() else {
        return Err(format!("not one previewed replacement: {rbf_preview:?}").into());
    };
    assert_eq!(replacement.inputs, 1, "{replacement:?}");
    assert_eq!(
        replacement.replaces.as_deref(),
        Some(sweep.txid.as_str()),
        "{replacement:?}"
    );
    assert!(
        replacement.fee_msat.0.0 > sweep.fee_msat.0.0,
        "{replacement:?} vs {sweep:?}"
    );
    assert_eq!(
        replacement.swept_msat.0.0 + replacement.fee_msat.0.0,
        OWNED_MSAT
    );
    let cli_rbf_preview = wallet.run(&["recover", "--dry-run", "--fee-rate", "25"])?;
    assert!(
        cli_rbf_preview.contains("waiting to confirm: ")
            && cli_rbf_preview.contains(&format!(
                "preview, nothing broadcast: would replace {} with ",
                sweep.txid
            )),
        "{cli_rbf_preview}"
    );

    project.mine(1)?;
    wait_for_no_channel_balance(&wallet, sweep.swept_msat.0.0, "the swept coins alone")?;
    Ok(())
}

/// Answers one `GET` of an LNURL-pay service at `port`, whose invoices are the payer's: `shop` is
/// honest, `wrong-amount` and `wrong-hash` answer with another invoice than asked, and
/// `redirect` moves.
fn lnurl_service(
    project: &Project,
    port: u16,
    stream: &mut std::net::TcpStream,
) -> Result<(), Box<dyn Error>> {
    stream.set_nonblocking(false)?;
    let mut head = String::new();
    let mut reader = BufReader::new(stream.try_clone()?);
    while !head.ends_with("\r\n\r\n") {
        if reader.read_line(&mut head)? == 0 {
            return Err(format!("the request ended early: {head}").into());
        }
    }
    let target = head.split(' ').nth(1).ok_or("no request target")?;
    let (status, extra, body) = if let Some(name) = target.strip_prefix("/.well-known/lnurlp/") {
        if name == "redirect" {
            let location = "Location: /.well-known/lnurlp/shop\r\n".to_string();
            ("302 Found", location, String::new())
        } else {
            let body = serde_json::json!({
                "tag": "payRequest",
                "callback": format!("http://127.0.0.1:{port}/invoice/{name}"),
                "minSendable": 1_000,
                "maxSendable": 100_000_000,
                "metadata": r#"[["text/plain","coffee"]]"#,
            });
            ("200 OK", String::new(), body.to_string())
        }
    } else {
        let (name, amount) = target
            .strip_prefix("/invoice/")
            .and_then(|rest| rest.split_once("?amount="))
            .ok_or_else(|| format!("no such path: {target}"))?;
        let amount: u64 = amount.parse()?;
        let invoice = match name {
            "shop" => hintless_invoice(
                project,
                &["bolt11-receive", &format!("{}sat", amount / 1000)],
            )?,
            "wrong-amount" => signed_invoice(amount + 1_000, None)?,
            "wrong-hash" => signed_invoice(amount, Some([7; 32]))?,
            other => return Err(format!("no such name: {other}").into()),
        };
        let body = serde_json::json!({ "pr": invoice, "routes": [] });
        ("200 OK", String::new(), body.to_string())
    };
    std::io::Write::write_all(
        stream,
        format!(
            "HTTP/1.1 {status}\r\n{extra}Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .as_bytes(),
    )?;
    Ok(())
}

/// A regtest invoice of `amount_msat` no node of the network made, committing to
/// `description_hash` if given.
fn signed_invoice(
    amount_msat: u64,
    description_hash: Option<[u8; 32]>,
) -> Result<String, Box<dyn Error>> {
    use tender_ldk_engine::bitcoin::hashes::{Hash as _, sha256};
    use tender_ldk_engine::bitcoin::secp256k1::{Secp256k1, SecretKey};
    use tender_ldk_engine::lightning_invoice::{
        Bolt11InvoiceDescription, Currency, Description, InvoiceBuilder, Sha256,
    };
    use tender_ldk_engine::lightning_types::payment::{PaymentHash, PaymentSecret};

    let description = match description_hash {
        None => Bolt11InvoiceDescription::Direct(Description::new("coffee".to_string())?),
        Some(hash) => Bolt11InvoiceDescription::Hash(Sha256(sha256::Hash::from_byte_array(hash))),
    };
    let key = SecretKey::from_slice(&[0x42; 32])?;
    let invoice = InvoiceBuilder::new(Currency::Regtest)
        .invoice_description(description)
        .payment_hash(PaymentHash([3; 32]))
        .payment_secret(PaymentSecret([4; 32]))
        .current_timestamp()
        .min_final_cltv_expiry_delta(144)
        .amount_milli_satoshis(amount_msat)
        .build_signed(|digest| Secp256k1::new().sign_ecdsa_recoverable(digest, &key))
        .map_err(|error| format!("building an invoice: {error:?}"))?;
    Ok(invoice.to_string())
}

fn field<'a>(value: &'a serde_json::Value, name: &str) -> Option<&'a str> {
    value.get(name).and_then(serde_json::Value::as_str)
}

/// Stops a scoped server's accept loop, also when the scenario fails.
struct StopOnDrop<'a>(&'a AtomicBool);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

#[test]
#[ignore = "needs Docker and just images; run with just e2e"]
fn an_lnurl_service_is_paid_once_and_its_bad_answers_are_refused() -> Result<(), Box<dyn Error>> {
    let (project, wallet) = with_a_channel_and_rgs()?;
    // The LSP's side of the payer's channel holds only what the payer sent the wallet, less its
    // reserve, which is too little for the payer to receive everything back.
    let topup = project.node("lsp", &["bolt11-receive", "200000sat"])?;
    project.pay(field(&topup, "invoice").ok_or("the LSP gave no invoice")?)?;

    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
    listener.set_nonblocking(true)?;
    let port = listener.local_addr()?.port();
    let stop = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| {
            while !stop.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((mut stream, _)) => {
                        if let Err(error) = lnurl_service(&project, port, &mut stream) {
                            eprintln!("the LNURL service failed: {error}");
                        }
                    }
                    Err(_) => thread::sleep(Duration::from_millis(10)),
                }
            }
        });
        let _stop = StopOnDrop(&stop);
        pays_the_lnurl_service(&project, &wallet, port)
    })
}

/// The `invoice` `pay` told on stderr.
fn told_invoice(stderr: &str) -> Result<&str, Box<dyn Error>> {
    stderr
        .lines()
        .find_map(|line| line.strip_prefix("invoice "))
        .ok_or_else(|| format!("pay told no invoice: {stderr}").into())
}

fn spendable(wallet: &Wallet) -> Result<u64, Box<dyn Error>> {
    let balance: tender_api::Balance = wallet.api_get("/balance")?;
    Ok(balance.spendable_msat.0.0)
}

/// `pay` runs to success: what it printed and what it told on stderr.
fn paid(wallet: &Wallet, args: &[&str]) -> Result<(String, String), Box<dyn Error>> {
    let ended = wallet.run_within(WAIT, args)?;
    if !ended.status.success() {
        return Err(format!("{args:?} exited {}: {}", ended.status, ended.stderr).into());
    }
    Ok((ended.stdout.trim().to_string(), ended.stderr))
}

/// `POST /payments` of `invoice` is refused as already sent.
fn already_sent(wallet: &Wallet, invoice: &str) -> Result<(), Box<dyn Error>> {
    let (status, _, problem) =
        wallet.api_post("/payments", &serde_json::json!({ "bolt11": invoice }))?;
    assert_eq!(
        (status, field(&problem, "type")),
        (StatusCode::CONFLICT, Some("/problems/payment-exists")),
        "{problem}"
    );
    Ok(())
}

/// `POST /payments` with `all` sends what the fee limit leaves of `left` once.
fn sends_the_rest_to_an_amountless_invoice(
    project: &Project,
    wallet: &Wallet,
    left: u64,
) -> Result<(), Box<dyn Error>> {
    let invoice = hintless_invoice(project, &["bolt11-receive"])?;
    let body = serde_json::json!({ "bolt11": invoice, "all": true });
    let (status, _, sent) = wallet.api_post("/payments", &body)?;
    assert_eq!(status, StatusCode::CREATED, "{sent}");
    let amount = field(&sent, "amount_msat")
        .ok_or("no amount")?
        .parse::<u64>()?;
    assert!(
        amount > 0 && amount + amount / 100 + 50_000 <= left,
        "{amount} of {left}"
    );
    let (status, _, problem) = wallet.api_post("/payments", &body)?;
    assert_eq!(
        (status, field(&problem, "type")),
        (StatusCode::CONFLICT, Some("/problems/payment-exists")),
        "{problem}"
    );
    Ok(())
}

fn pays_the_lnurl_service(
    project: &Project,
    wallet: &Wallet,
    port: u16,
) -> Result<(), Box<dyn Error>> {
    let asked = |target: &str| {
        wallet.api_post(
            "/lnurl-invoices",
            &serde_json::json!({ "target": target, "amount_msat": "3000000" }),
        )
    };
    let before = spendable(wallet)?;
    for (name, status, kind) in [
        ("wrong-amount", 422, "/problems/lnurl-invoice-refused"),
        ("wrong-hash", 422, "/problems/lnurl-invoice-refused"),
        ("redirect", 422, "/problems/lnurl-redirect-refused"),
    ] {
        let (got, _, problem) = asked(&format!("{name}@127.0.0.1:{port}"))?;
        assert_eq!(
            (got.as_u16(), field(&problem, "type")),
            (status, Some(kind)),
            "{name}: {problem}"
        );
    }
    // Nothing listens on port 1: the connection's own error stays out of the answer.
    let (status, _, problem) = asked("shop@127.0.0.1:1")?;
    assert_eq!(status.as_u16(), 503, "{problem}");
    assert_eq!(
        problem.get("causes"),
        Some(&serde_json::json!([
            "requesting 127.0.0.1:1; the name may be a BIP 353 or BOLT 12 one, such as at \
             phoenixwallet.me, which is not supported yet",
            "the connection or the HTTP exchange failed",
        ]))
    );

    // The same service as an LNURL gives a checked invoice and sends nothing.
    let url = format!("http://127.0.0.1:{port}/.well-known/lnurlp/shop");
    let lnurl =
        tender_ldk_engine::bitcoin::bech32::encode::<tender_ldk_engine::bitcoin::bech32::Bech32>(
            tender_ldk_engine::bitcoin::bech32::Hrp::parse("lnurl")?,
            url.as_bytes(),
        )?;
    let (status, _, fetched) = asked(&lnurl)?;
    assert_eq!(status, StatusCode::OK, "{fetched}");
    assert_eq!(
        (
            field(&fetched, "amount_msat"),
            field(&fetched, "max_routing_fee_msat"),
            field(&fetched, "description"),
        ),
        (Some("3000000"), Some("80000"), Some("coffee"))
    );
    assert_eq!(spendable(wallet)?, before);

    let address = format!("shop@127.0.0.1:{port}");
    let (printed, told) = paid(wallet, &["pay", &address, "10000000"])?;
    assert_eq!(printed, "paid 10000000 msat, routing fee 1000 msat");
    let invoice = told_invoice(&told)?;
    already_sent(wallet, invoice)?;
    let (again, _) = paid(wallet, &["pay", invoice])?;
    assert_eq!(again, printed);
    let balance = before - 10_001_000;
    assert_eq!(spendable(wallet)?, balance);

    let (printed, told) = paid(wallet, &["pay", &address, "--all"])?;
    let invoice = told_invoice(&told)?;
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?;
    let amount = scan(invoice, Network::Regtest, now)?
        .invoice()
        .amount_milli_satoshis()
        .ok_or("the invoice names no amount")?;
    // The most whole satoshis that leave 1% plus 50 sat for the fee.
    let fits = |amount: u64| amount + amount / 100 + 50_000 <= balance;
    assert!(
        amount % 1_000 == 0 && fits(amount) && !fits(amount + 1_000),
        "{amount} of {balance}"
    );
    assert_eq!(
        printed,
        format!("paid {amount} msat, routing fee 1000 msat")
    );
    already_sent(wallet, invoice)?;
    let left = balance - amount - 1_000;
    assert_eq!(spendable(wallet)?, left);
    sends_the_rest_to_an_amountless_invoice(project, wallet, left)
}
