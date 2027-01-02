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
    DataDir, FailStop, LockReport, NetworkDir, PhraseError, ReadMnemonicError, Settings,
    StartError, StopError, Wallet, WriteMnemonicError,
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
    #[error(transparent)]
    Serve(ServeError),
    #[error(
        "serving failed, and the wallet did not stop cleanly ({})",
        causes(shutdown)
    )]
    ServeThenShutdown {
        /// Why the daemon shut down.
        #[source]
        source: ServeError,
        shutdown: ShutdownError,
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
    #[error(transparent)]
    Shutdown(ShutdownError),
    #[error("starting the wallet in {data_dir}")]
    Start {
        data_dir: NetworkDir,
        #[source]
        source: Box<StartError>,
    },
}

#[derive(Debug, thiserror::Error)]
enum ServeError {
    #[error("describing the API")]
    Document(#[source] serde_json::Error),
    #[error("serving the API on {socket}")]
    Serve {
        socket: SocketPath,
        #[source]
        source: io::Error,
    },
    #[error("serving the API")]
    Socket(#[source] SocketError),
}

#[derive(Debug, thiserror::Error)]
enum ShutdownError {
    #[error("a second signal quit before the wallet in {data_dir} had stopped")]
    Quit { data_dir: NetworkDir },
    #[error("stopping the wallet in {data_dir}: the API still holds it")]
    StillServed { data_dir: NetworkDir },
    #[error("stopping the wallet")]
    Stop(#[source] StopError),
}

/// Whether serving let go of the wallet.
enum Release {
    /// A second signal arrived first; the wallet is then not stopped.
    Quit,
    Released(Signalled),
}

struct Serving {
    result: Result<(), ServeError>,
    release: Release,
}

fn ended(
    served: Result<(), ServeError>,
    shutdown: Result<(), ShutdownError>,
) -> Result<(), DaemonError> {
    match (served, shutdown) {
        (Err(source), Err(shutdown)) => Err(DaemonError::ServeThenShutdown { source, shutdown }),
        (Err(error), Ok(())) => Err(DaemonError::Serve(error)),
        (Ok(()), Err(error)) => Err(DaemonError::Shutdown(error)),
        (Ok(()), Ok(())) => Ok(()),
    }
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
) -> Result<Wallet, DaemonError> {
    let starting =
        Wallet::start_from_data_dir(settings, data_dir, Handle::current(), exit_fail_stopped);
    let stopping = || eprintln!("tenderd: stopping once started");
    let data_dir = data_dir.network_dir(settings.network);
    until_quit(signals, signalled, starting, stopping)
        .await
        .ok_or_else(|| DaemonError::QuitStarting {
            data_dir: data_dir.clone(),
        })?
        .map_err(|source| match source {
            StartError::Mnemonic(source) => DaemonError::Read(source),
            source => DaemonError::Start {
                data_dir,
                source: Box::new(source),
            },
        })
}

/// The warning each start prints while `report` applies (spec 03, Failure modes).
fn lock_warning(report: &LockReport) -> Option<String> {
    let held = (!report.held.is_empty()).then(|| {
        format!(
            "{} are still yours but are kept out of payments and splices, and may stay so",
            report.held_total()
        )
    });
    let Some(lost) = &report.rebuilt else {
        return held;
    };
    let effect = held.unwrap_or_else(|| "no coins are affected".to_string());
    Some(format!(
        "the wallet lost its record of which coins are in use ({lost}) and has rebuilt it; \
         {effect}"
    ))
}

async fn warn_of_locks(wallet: &Wallet) {
    let warning = match wallet.lock_report().await {
        Ok(report) => lock_warning(&report),
        Err(error) => Some(causes(&error)),
    };
    if let Some(warning) = warning {
        eprintln!("tenderd: warning: {warning}");
    }
}

/// sysexits' `EX_IOERR`, which neither an ordinary error (1) nor a panic (101) exits with.
const FAIL_STOP_EXIT: i32 = 74;

/// The node's fail-stop handler: the cause in one write to stderr, then the exit (spec 01).
fn exit_fail_stopped(stop: &FailStop) {
    let report = format!("tenderd: error: {}\n", causes(stop));
    let _ = io::stderr().write_all(report.as_bytes());
    std::process::exit(FAIL_STOP_EXIT)
}

/// The handler the daemon's in-process tests start with: none fails a payment-store write.
#[cfg(test)]
fn unexpected_fail_stop(stop: &FailStop) {
    // `io::stderr` escapes libtest's capture, which `abort` would never print.
    let report = format!("unexpected fail-stop: {}\n", causes(stop));
    let _ = io::stderr().write_all(report.as_bytes());
    // The node catches a panic in its handler, which would let the test pass.
    std::process::abort();
}

/// Serves the API on `socket` until a signal, then until its connections have closed; a socket it
/// bound is removed before it returns.
async fn serve(signals: &mut Signals, socket: &SocketPath, wallet: Arc<Wallet>) -> Serving {
    let refused = |error| Serving {
        result: Err(error),
        release: Release::Released(Signalled::Never),
    };
    let (stop, stopping) = watch::channel(false);
    let (shared, mut released) = api::Served::new(wallet, stopping.clone());
    let router = match api::router(shared) {
        Ok(router) => router,
        Err(error) => return refused(ServeError::Document(error)),
    };
    let own = rustix::process::geteuid().as_raw();
    let listener = match socket::bind(socket, own).await {
        Ok(listener) => listener,
        Err(error) => return refused(ServeError::Socket(error)),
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
    let freed = finished.is_some()
        && until_quit(signals, &mut signalled, released.recv(), || {})
            .await
            .is_some();
    let release = if freed {
        Release::Released(signalled)
    } else {
        Release::Quit
    };
    if let Err(error) = socket::remove(socket) {
        eprintln!("tenderd: warning: {}", causes(&error));
    }
    Serving {
        result: finished
            .unwrap_or(Ok(()))
            .map_err(|source| ServeError::Serve {
                socket: socket.clone(),
                source,
            }),
        release,
    }
}

/// Stops the wallet, unless a second signal quits first.
async fn stop(
    signals: &mut Signals,
    mut signalled: Signalled,
    wallet: Arc<Wallet>,
    data_dir: NetworkDir,
) -> Result<(), ShutdownError> {
    eprintln!("tenderd: stopping");
    let Some(wallet) = Arc::into_inner(wallet) else {
        return Err(ShutdownError::StillServed { data_dir });
    };
    until_quit(signals, &mut signalled, wallet.stop(), || {})
        .await
        .ok_or(ShutdownError::Quit { data_dir })?
        .map_err(ShutdownError::Stop)
}

/// Runs the wallet from its start until a signal stops it (spec 01, Processes).
async fn run(daemon: Daemon) -> Result<(), DaemonError> {
    let dir = daemon.dir();
    let Daemon {
        data_dir,
        settings,
        socket,
    } = daemon;
    let mut signals = Signals::listen()?;
    let mut at_start = Signalled::Never;
    let wallet = Arc::new(start(&mut signals, &mut at_start, &settings, &data_dir).await?);
    warn_of_locks(&wallet).await;
    let served = match at_start {
        Signalled::Never => {
            eprintln!(
                "tenderd: node {} running in {dir} ({settings})",
                wallet.node_id()
            );
            serve(&mut signals, &socket, Arc::clone(&wallet)).await
        }
        Signalled::Once => Serving {
            result: Ok(()),
            release: Release::Released(Signalled::Once),
        },
    };
    let shutdown = match served.release {
        Release::Quit => Err(ShutdownError::Quit { data_dir: dir }),
        Release::Released(signalled) => stop(&mut signals, signalled, wallet, dir).await,
    };
    ended(served.result, shutdown)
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

    use tender_node::{HeldCoin, LostLockRecord, Mnemonic, Sat, bitcoin::OutPoint};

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
                lightning_sync_interval: None,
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
                rgs_limits: tender_node::RgsLimits::default(),
                network_graph_capacity: None,
                persist_network_graph: true,
                our_to_self_delay: tender_node::ToSelfDelay::default(),
                max_liquidity_fee: tender_core::fee_limit::MaxLiquidityFee::default(),
                max_routing_fee: None,
                max_splice_in_fee_rate: tender_node::MaxSpliceInFeeRate::default(),
                max_onchain_send_fee_rate: tender_node::MaxOnchainSendFeeRate::default(),
                max_splice_in_fee_share: tender_node::MaxSpliceInFeeShare::default(),
                max_sweep_fee_rate: tender_node::MaxSweepFeeRate::default(),
                max_sweep_fee_share: tender_node::MaxSweepFeeShare::default(),
                max_close_fee_rate: tender_node::MaxCloseFeeRate::default(),
                allow_close_fee_above_limit: true,
                max_activity_entries: tender_node::MaxActivityEntries::default(),
                stuck_send_after: tender_node::StuckSendAfter::default(),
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

    /// What tenderd prints for `served` with each way its shutdown can end.
    fn printed(served: impl Fn() -> Result<(), ServeError>) -> [Option<String>; 4] {
        let data_dir = || {
            "/wallet"
                .parse::<DataDir>()
                .unwrap()
                .network_dir(tender_core::network::Network::Regtest)
        };
        [
            Ok(()),
            Err(ShutdownError::Quit {
                data_dir: data_dir(),
            }),
            Err(ShutdownError::StillServed {
                data_dir: data_dir(),
            }),
            Err(ShutdownError::Stop(StopError::Node {
                quiescent: false,
                source: tender_node::NodeError::NotRunning,
                unhandled: None,
            })),
        ]
        .map(|shutdown| ended(served(), shutdown).err().map(|error| causes(&error)))
    }

    #[test]
    fn a_shutdown_after_serving_ended_cleanly_is_the_runs_result() {
        assert_eq!(
            printed(|| Ok(())),
            [
                None,
                Some(
                    "a second signal quit before the wallet in /wallet/regtest had stopped"
                        .to_string()
                ),
                Some("stopping the wallet in /wallet/regtest: the API still holds it".to_string()),
                Some(format!(
                    "stopping the wallet: stopping the node: {}",
                    tender_node::NodeError::NotRunning
                )),
            ]
        );
    }

    #[test]
    fn a_serve_error_is_reported_together_with_the_shutdown_error_that_followed() {
        let failed = || {
            Err(ServeError::Socket(SocketError::Answering {
                path: std::path::PathBuf::from("/run/tenderd.sock")
                    .try_into()
                    .unwrap(),
            }))
        };
        let serving = "serving the API: a daemon already answers on /run/tenderd.sock";
        let both = |shutdown: &str| {
            Some(format!(
                "serving failed, and the wallet did not stop cleanly ({shutdown}): {serving}"
            ))
        };
        assert_eq!(
            printed(failed),
            [
                Some(serving.to_string()),
                both("a second signal quit before the wallet in /wallet/regtest had stopped"),
                both("stopping the wallet in /wallet/regtest: the API still holds it"),
                both(&format!(
                    "stopping the wallet: stopping the node: {}",
                    tender_node::NodeError::NotRunning
                )),
            ]
        );
    }

    /// The warning for a report rebuilt or not, holding one coin of each of `sats`.
    fn warned(rebuilt: bool, sats: &[u64]) -> Option<String> {
        lock_warning(&LockReport {
            rebuilt: rebuilt.then_some(LostLockRecord::Deleted),
            held: sats
                .iter()
                .map(|sat| HeldCoin {
                    outpoint: OutPoint::null(),
                    value: Sat(*sat),
                })
                .collect(),
        })
    }

    #[test]
    fn a_rebuild_with_held_coins_warns_of_both() {
        assert_eq!(
            warned(true, &[30_000, 20_000]).as_deref(),
            Some(
                "the wallet lost its record of which coins are in use (it was deleted) and has \
                 rebuilt it; 50000 sat are still yours but are kept out of payments and splices, \
                 and may stay so"
            )
        );
    }

    #[test]
    fn a_rebuild_with_no_held_coin_warns_of_the_rebuild() {
        assert_eq!(
            warned(true, &[]).as_deref(),
            Some(
                "the wallet lost its record of which coins are in use (it was deleted) and has \
                 rebuilt it; no coins are affected"
            )
        );
    }

    #[test]
    fn coins_still_held_after_an_earlier_rebuild_are_warned_of() {
        assert_eq!(
            warned(false, &[50_000]).as_deref(),
            Some(
                "50000 sat are still yours but are kept out of payments and splices, and may stay \
                 so"
            )
        );
    }

    #[test]
    fn nothing_rebuilt_and_nothing_held_warns_of_nothing() {
        assert_eq!(warned(false, &[]), None);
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
