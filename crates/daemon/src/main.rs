//! Spec 01: the desktop daemon. It hosts the library, keeps its node running and serves the API
//! on a Unix socket until a signal stops it, and decides nothing.

mod api;
#[cfg(test)]
mod bench;
mod config;
mod mnemonic;
mod socket;

use std::future::IntoFuture;
use std::io::{self, Write};
use std::pin::pin;
use std::process::ExitCode;
use std::sync::Arc;

use config::{Command, ConfigError, Daemon, Tenderd};
use rustix::fs::Mode;
use socket::{SocketError, SocketPath};
use tender_core::report::causes;
use tender_node::{
    DataDir, FailStop, Mnemonic, NetworkDir, PhraseError, ReadMnemonicError, Settings, StartError,
    StopError, Wallet, WriteMnemonicError,
};
use tokio::runtime::Handle;
use tokio::signal::unix::{Signal, SignalKind, signal};
use tokio::sync::watch;
use tokio::task::JoinError;

#[derive(Debug, thiserror::Error)]
enum DaemonError {
    #[error("configuring the daemon")]
    Config(#[source] ConfigError),
    #[error("creating a wallet")]
    Create(#[source] WriteMnemonicError),
    #[error("describing the API")]
    Document(#[source] serde_json::Error),
    #[error("turning off standard input's echo")]
    Echo(#[source] io::Error),
    #[error("interrupted before the phrase was read; nothing was written")]
    Interrupted,
    #[error("listening for {signal}")]
    Listen {
        signal: &'static str,
        #[source]
        source: io::Error,
    },
    #[error("standard output is not a terminal; the words are shown only on one")]
    NotTerminal,
    #[error("the phrase given is not a mnemonic")]
    Phrase(#[source] PhraseError),
    #[error("quit before the wallet in {data_dir} had started")]
    QuitStarting { data_dir: NetworkDir },
    #[error("quit before the wallet in {data_dir} had stopped")]
    QuitStopping { data_dir: NetworkDir },
    #[error("reading the wallet's words")]
    Read(#[source] ReadMnemonicError),
    #[error("reading the phrase from standard input: the reader did not finish")]
    Reader(#[source] JoinError),
    #[error("reading the phrase from standard input")]
    ReadPhrase(#[source] io::Error),
    #[error("restoring a wallet")]
    Restore(#[source] WriteMnemonicError),
    #[error("starting a runtime to read the phrase")]
    Runtime(#[source] io::Error),
    #[error("serving the API on {socket}")]
    Serve {
        socket: SocketPath,
        #[source]
        source: io::Error,
    },
    #[error("showing the words of the wallet in {data_dir}")]
    Show {
        data_dir: NetworkDir,
        #[source]
        source: io::Error,
    },
    #[error("showing the words of the wallet just created in {data_dir}")]
    ShowCreated {
        data_dir: NetworkDir,
        #[source]
        source: io::Error,
    },
    #[error("serving the API")]
    Socket(#[source] SocketError),
    #[error("starting the wallet in {data_dir}")]
    Start {
        data_dir: NetworkDir,
        #[source]
        source: Box<StartError>,
    },
    #[error("stopping the wallet in {data_dir}: the API still holds it")]
    StillServed { data_dir: NetworkDir },
    #[error("stopping the wallet")]
    Stop(#[source] StopError),
}

enum ServeOutcome {
    Clean,
    /// Serving failed; the wallet still stops before the error is reported.
    Failed(DaemonError),
    /// A second signal arrived before serving released the wallet, which is then not stopped.
    Quit,
}

/// How many SIGINTs and SIGTERMs have arrived since the wallet's start began.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Signalled {
    Never,
    /// The next one quits.
    Once,
}

impl Signalled {
    /// The state after one more signal, or `None` if it quits.
    fn after_signal(self) -> Option<Self> {
        match self {
            Self::Never => Some(Self::Once),
            Self::Once => None,
        }
    }
}

trait Stops {
    /// Resolves at the next stop signal.
    fn arrival(&mut self) -> impl Future<Output = ()>;
}

impl Stops for Signals {
    fn arrival(&mut self) -> impl Future<Output = ()> {
        self.next()
    }
}

/// `work`'s output, or `None` if a signal quits first; `first` runs on a first signal.
async fn until_quit<T>(
    stops: &mut impl Stops,
    signalled: &mut Signalled,
    work: impl Future<Output = T>,
    mut first: impl FnMut(),
) -> Option<T> {
    let mut work = pin!(work);
    loop {
        tokio::select! {
            biased;
            () = stops.arrival() => {
                *signalled = signalled.after_signal()?;
                first();
            }
            done = &mut work => return Some(done),
        }
    }
}

/// SIGINT and SIGTERM, listened for before the wallet starts, so none is missed.
struct Signals {
    interrupt: Signal,
    terminate: Signal,
}

impl Signals {
    fn listen() -> Result<Self, DaemonError> {
        let listen = |name, kind| {
            signal(kind).map_err(|source| DaemonError::Listen {
                signal: name,
                source,
            })
        };
        Ok(Self {
            interrupt: listen("SIGINT", SignalKind::interrupt())?,
            terminate: listen("SIGTERM", SignalKind::terminate())?,
        })
    }

    /// Resolves at the next SIGINT or SIGTERM.
    async fn next(&mut self) {
        tokio::select! {
            _ = self.interrupt.recv() => {}
            _ = self.terminate.recv() => {}
        }
    }
}

/// Starts the wallet; a first signal meanwhile leaves `signalled` at `Once`.
async fn start(
    signals: &mut Signals,
    signalled: &mut Signalled,
    settings: &Settings,
    data_dir: &DataDir,
    mnemonic: Mnemonic,
) -> Result<Wallet, DaemonError> {
    let starting = Wallet::start(
        settings,
        data_dir,
        mnemonic,
        Handle::current(),
        exit_fail_stopped,
    );
    let stopping = || eprintln!("tenderd: stopping once started");
    let data_dir = data_dir.network_dir(settings.network);
    until_quit(signals, signalled, starting, stopping)
        .await
        .ok_or_else(|| DaemonError::QuitStarting {
            data_dir: data_dir.clone(),
        })?
        .map_err(|source| DaemonError::Start {
            data_dir,
            source: Box::new(source),
        })
}

/// sysexits' `EX_IOERR`, which neither an ordinary error (1) nor a panic (101) exits with.
const FAIL_STOP_EXIT: i32 = 74;

/// The node's fail-stop handler (spec 01): the cause in one write to stderr, whose failure is
/// ignored so a closed stderr cannot keep the process up, then the exit. It waits for nothing:
/// the node is crash-safe, and the deployment's restart recovers.
fn exit_fail_stopped(stop: &FailStop) {
    let report = format!("tenderd: error: {}\n", causes(stop));
    let _ = io::stderr().write_all(report.as_bytes());
    std::process::exit(FAIL_STOP_EXIT)
}

/// The handler the daemon's in-process tests start with: none fails a payment-store write.
#[cfg(test)]
fn unexpected_fail_stop(stop: &FailStop) {
    eprintln!("unexpected fail-stop: {}", causes(stop));
    // The node catches a panic in its handler, which would let the test pass.
    std::process::abort();
}

/// Serves the API on `socket` until a signal, then until its connections have closed, and says
/// how many signals came; a socket it bound is removed before it returns.
async fn serve(
    signals: &mut Signals,
    socket: &SocketPath,
    wallet: Arc<Wallet>,
) -> (ServeOutcome, Signalled) {
    let (stop, stopping) = watch::channel(false);
    let (shared, mut released) = api::Served::new(wallet, stopping.clone());
    let router = match api::router(shared) {
        Ok(router) => router,
        Err(error) => {
            return (
                ServeOutcome::Failed(DaemonError::Document(error)),
                Signalled::Never,
            );
        }
    };
    let own = rustix::process::geteuid().as_raw();
    let listener = match socket::bind(socket, own).await {
        Ok(listener) => listener,
        Err(error) => {
            return (
                ServeOutcome::Failed(DaemonError::Socket(error)),
                Signalled::Never,
            );
        }
    };
    eprintln!("tenderd: serving on {socket}");
    let server = axum::serve(listener, router).with_graceful_shutdown(async move {
        let mut stopping = stopping;
        let _ = stopping.wait_for(|stopping| *stopping).await;
    });
    let mut signalled = Signalled::Never;
    // Stops taking connections and ends every event stream, so serving drains.
    let draining = || {
        stop.send_replace(true);
    };
    let finished = until_quit(signals, &mut signalled, server.into_future(), draining).await;
    // Ends every event stream even when serving returned on its own, so its connection ends.
    stop.send_replace(true);
    // Connection tasks can still hold a copy of the router once serving has returned.
    let freed = match finished {
        Some(result) => until_quit(signals, &mut signalled, released.recv(), || {})
            .await
            .map(|_| result),
        None => None,
    };
    if let Err(error) = socket::remove(socket) {
        eprintln!("tenderd: warning: {}", causes(&error));
    }
    let outcome = match freed {
        None => ServeOutcome::Quit,
        Some(Ok(())) => ServeOutcome::Clean,
        Some(Err(source)) => ServeOutcome::Failed(DaemonError::Serve {
            socket: socket.clone(),
            source,
        }),
    };
    (outcome, signalled)
}

/// Runs the wallet from its start until a signal stops it (spec 01, Processes).
async fn run(daemon: Daemon) -> Result<(), DaemonError> {
    let dir = daemon.dir();
    let Daemon {
        data_dir,
        settings,
        socket,
    } = daemon;
    // Spec 02, The mnemonic: read before anything touches the data dir, so a refused start
    // leaves it as it was. Blocking, but nothing else runs on the runtime yet.
    let mnemonic = Mnemonic::read(&dir).map_err(DaemonError::Read)?;
    let mut signals = Signals::listen()?;
    let mut at_start = Signalled::Never;
    let wallet =
        Arc::new(start(&mut signals, &mut at_start, &settings, &data_dir, mnemonic).await?);
    let (outcome, mut signalled) = match at_start {
        Signalled::Never => {
            eprintln!(
                "tenderd: node {} running in {dir} ({settings})",
                wallet.node_id()
            );
            serve(&mut signals, &socket, Arc::clone(&wallet)).await
        }
        Signalled::Once => (ServeOutcome::Clean, Signalled::Once),
    };
    let failed = match outcome {
        ServeOutcome::Clean => None,
        ServeOutcome::Failed(error) => Some(error),
        ServeOutcome::Quit => {
            return Err(DaemonError::QuitStopping { data_dir: dir });
        }
    };
    eprintln!("tenderd: stopping");
    let wallet = Arc::into_inner(wallet).ok_or_else(|| DaemonError::StillServed {
        data_dir: dir.clone(),
    })?;
    until_quit(&mut signals, &mut signalled, wallet.stop(), || {})
        .await
        .ok_or(DaemonError::QuitStopping { data_dir: dir })?
        .map_err(DaemonError::Stop)?;
    failed.map_or(Ok(()), Err)
}

fn main() -> ExitCode {
    // The socket, and every file the node creates, are the daemon's user's alone.
    rustix::process::umask(Mode::RWXG | Mode::RWXO);
    let config = match Tenderd::parse() {
        Tenderd::Command(Command::Init(args)) => {
            return reported(mnemonic::init(&args.dir(), mnemonic::stdout()));
        }
        Tenderd::Command(Command::Restore(args)) => {
            return reported(
                mnemonic::phrase().and_then(|phrase| mnemonic::restore(&args.dir(), &phrase)),
            );
        }
        Tenderd::Command(Command::ShowSeed(args)) => {
            return reported(mnemonic::show_seed(&args.dir(), mnemonic::stdout()));
        }
        Tenderd::Run(config) => config,
    };
    let daemon = match config.daemon(std::env::var_os("XDG_RUNTIME_DIR").map(Into::into)) {
        Ok(daemon) => daemon,
        Err(error) => {
            eprintln!("tenderd: error: {}", causes(&DaemonError::Config(error)));
            return ExitCode::FAILURE;
        }
    };
    // Multi-threaded: LDK Node and the wallet's event loop run on it.
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("tenderd: error: starting a runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    let result = runtime.block_on(run(daemon));
    if let Err(error) = &result {
        report(error);
    }
    // Without dropping the runtime: what a quit left running ends with the process, as in a kill.
    std::process::exit(i32::from(result.is_err()))
}

/// Prints `error` and its causes, and the command that answers it, if one does.
fn report(error: &DaemonError) {
    eprintln!("tenderd: error: {}", causes(error));
    match error {
        DaemonError::Create(
            WriteMnemonicError::Exists { .. } | WriteMnemonicError::SyncDataDir { .. },
        )
        | DaemonError::ShowCreated { .. } => {
            eprintln!("tenderd: the wallet exists; `tenderd show-seed` shows its words");
        }
        DaemonError::Read(ReadMnemonicError::Missing { .. }) => {
            eprintln!(
                "tenderd: create a wallet with `tenderd init`, or restore one with `tenderd restore`"
            );
        }
        DaemonError::Restore(WriteMnemonicError::Exists { .. }) => {
            eprintln!(
                "tenderd: restore into an empty data dir; `tenderd show-seed` shows the wallet already there"
            );
        }
        _ => {}
    }
}

/// `result` as the process's exit code, its error printed.
fn reported(result: Result<(), DaemonError>) -> ExitCode {
    result.map_or_else(
        |error| {
            report(&error);
            ExitCode::FAILURE
        },
        |()| ExitCode::SUCCESS,
    )
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    #[test]
    fn a_start_with_no_mnemonic_makes_none_and_leaves_the_data_dir_to_create_one_in() {
        let dir = std::env::temp_dir().join(format!("tenderd-no-mnemonic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let daemon = Daemon {
            data_dir: dir.display().to_string().parse().unwrap(),
            settings: Settings {
                network: tender_core::network::Network::Regtest,
                esplora_url: "http://127.0.0.1:1".parse().unwrap(),
                esplora_limits: tender_node::EsploraLimits::default(),
                onchain_sync_interval: None,
                log: tender_node::LogSink::default(),
                lsp: tender_node::Lsp {
                    address: "127.0.0.1:9735".parse().unwrap(),
                    node_id: "02eec7245d6b7d2ccb30380bfbe2a3648cd7a942653f5aa340edcea1f283686619"
                        .parse()
                        .unwrap(),
                },
                rgs_url: "http://127.0.0.1:1".parse().unwrap(),
                rgs_timeout: None,
                network_graph_capacity: None,
                our_to_self_delay: tender_node::ToSelfDelay::default(),
                max_liquidity_fee: tender_core::fee_limit::MaxLiquidityFee::default(),
                max_routing_fee: None,
                max_onchain_fee_rate: tender_node::MaxOnchainFeeRate::default(),
                max_splice_in_fee_share: tender_node::MaxSpliceInFeeShare::default(),
            },
            socket: dir.join("tenderd.sock").try_into().unwrap(),
        };
        let network_dir = daemon.dir();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        assert!(matches!(
            runtime.block_on(run(daemon)),
            Err(DaemonError::Read(ReadMnemonicError::Missing { .. }))
        ));
        assert!(!dir.exists());
        assert!(Mnemonic::create(&network_dir).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// As many signals as it holds, already arrived, then none.
    struct Arrived(usize);

    impl Stops for Arrived {
        fn arrival(&mut self) -> impl Future<Output = ()> {
            let arrived = self.0.checked_sub(1);
            self.0 = arrived.unwrap_or(0);
            async move {
                if arrived.is_none() {
                    std::future::pending::<()>().await;
                }
            }
        }
    }

    /// `until_quit`'s output, end state and `first` runs, on done work with `arrived` signals in.
    fn run_until_quit(arrived: usize, mut signalled: Signalled) -> (Option<u8>, Signalled, u32) {
        let firsts = Cell::new(0);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let done = runtime.block_on(until_quit(
            &mut Arrived(arrived),
            &mut signalled,
            std::future::ready(7),
            || firsts.set(firsts.get() + 1),
        ));
        (done, signalled, firsts.get())
    }

    #[test]
    fn a_start_error_names_the_data_dir() {
        let data_dir = "/wallet"
            .parse::<DataDir>()
            .unwrap()
            .network_dir(tender_core::network::Network::Regtest);
        let error = DaemonError::Start {
            data_dir: data_dir.clone(),
            source: Box::new(StartError::DefaultLogSinkWithStore),
        };
        assert_eq!(
            error.to_string(),
            format!("starting the wallet in {data_dir}")
        );
    }

    #[test]
    fn a_second_signal_quits_and_a_first_does_not() {
        assert_eq!(Signalled::Never.after_signal(), Some(Signalled::Once));
        assert_eq!(Signalled::Once.after_signal(), None);
    }

    #[test]
    fn work_done_with_no_signal_is_its_output() {
        assert_eq!(
            run_until_quit(0, Signalled::Never),
            (Some(7), Signalled::Never, 0)
        );
    }

    #[test]
    fn a_first_signal_runs_its_step_and_the_work_goes_on() {
        assert_eq!(
            run_until_quit(1, Signalled::Never),
            (Some(7), Signalled::Once, 1)
        );
    }

    #[test]
    fn a_signal_after_one_earlier_quits() {
        assert_eq!(
            run_until_quit(1, Signalled::Once),
            (None, Signalled::Once, 0)
        );
    }

    #[test]
    fn two_signals_quit_after_one_first_step() {
        assert_eq!(
            run_until_quit(2, Signalled::Never),
            (None, Signalled::Once, 1)
        );
    }
}
