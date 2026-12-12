//! Spec 01: the desktop daemon. It hosts the library, keeps its node running and serves the API
//! on a Unix socket until a signal stops it, and decides nothing.

mod api;
mod config;
mod mnemonic;
mod socket;

use std::future::IntoFuture;
use std::io;
use std::pin::pin;
use std::process::ExitCode;
use std::sync::Arc;

use config::{Command, ConfigError, Daemon, Tenderd};
use rustix::fs::Mode;
use socket::{SocketError, SocketPath};
use tender_core::report::causes;
use tender_node::{
    DataDir, PhraseError, ReadMnemonicError, Settings, StartError, StopError, Wallet,
    WriteMnemonicError,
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
    QuitStarting { data_dir: DataDir },
    #[error("quit before the wallet in {data_dir} had stopped")]
    QuitStopping { data_dir: DataDir },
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
        data_dir: DataDir,
        #[source]
        source: io::Error,
    },
    #[error("showing the words of the wallet just created in {data_dir}")]
    ShowCreated {
        data_dir: DataDir,
        #[source]
        source: io::Error,
    },
    #[error("serving the API")]
    Socket(#[source] SocketError),
    #[error("starting the wallet")]
    Start(#[source] StartError),
    #[error("stopping the wallet in {data_dir}: the API still holds it")]
    StillServed { data_dir: DataDir },
    #[error("stopping the wallet")]
    Stop(#[source] StopError),
}

/// What the daemon does once the wallet has started.
enum Then {
    Serve,
    /// A signal asked for a stop while it started.
    Stop,
}

enum ServeOutcome {
    Clean,
    /// Serving failed; the wallet still stops before the error is reported.
    Failed(DaemonError),
    /// A second signal arrived before serving released the wallet, which is then not stopped.
    Quit,
}

/// How many SIGINTs and SIGTERMs have arrived since serving began.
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

    /// `work`'s output, or `None` if a signal arrives first.
    async fn unless<T>(&mut self, work: impl Future<Output = T>) -> Option<T> {
        tokio::select! {
            biased;
            () = self.next() => None,
            done = work => Some(done),
        }
    }
}

/// Starts the wallet, and says what follows.
async fn start(signals: &mut Signals, settings: &Settings) -> Result<(Wallet, Then), DaemonError> {
    let mut starting = pin!(Wallet::start(settings, Handle::current()));
    if let Some(started) = signals.unless(&mut starting).await {
        return Ok((started.map_err(DaemonError::Start)?, Then::Serve));
    }
    eprintln!("tenderd: stopping once started");
    let wallet = signals
        .unless(starting)
        .await
        .ok_or_else(|| DaemonError::QuitStarting {
            data_dir: settings.data_dir.clone(),
        })?
        .map_err(DaemonError::Start)?;
    Ok((wallet, Then::Stop))
}

/// Serves the API on `socket` until a signal, then until its connections have closed; a socket
/// it bound is removed before it returns.
async fn serve(signals: &mut Signals, socket: &SocketPath, wallet: Arc<Wallet>) -> ServeOutcome {
    let (stop, stopping) = watch::channel(false);
    let (shared, mut released) = api::Served::new(wallet, stopping.clone());
    let router = match api::router(shared) {
        Ok(router) => router,
        Err(error) => return ServeOutcome::Failed(DaemonError::Document(error)),
    };
    let own = rustix::process::geteuid().as_raw();
    let listener = match socket::bind(socket, own).await {
        Ok(listener) => listener,
        Err(error) => return ServeOutcome::Failed(DaemonError::Socket(error)),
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
    match freed {
        None => ServeOutcome::Quit,
        Some(Ok(())) => ServeOutcome::Clean,
        Some(Err(source)) => ServeOutcome::Failed(DaemonError::Serve {
            socket: socket.clone(),
            source,
        }),
    }
}

/// Runs the wallet from its start until a signal stops it (spec 01, Processes).
async fn run(daemon: Daemon) -> Result<(), DaemonError> {
    let Daemon { settings, socket } = daemon;
    let mut signals = Signals::listen()?;
    let (wallet, then) = start(&mut signals, &settings).await?;
    let wallet = Arc::new(wallet);
    let outcome = match then {
        Then::Serve => {
            eprintln!("tenderd: node {} running ({settings})", wallet.node_id());
            serve(&mut signals, &socket, Arc::clone(&wallet)).await
        }
        Then::Stop => ServeOutcome::Clean,
    };
    let failed = match outcome {
        ServeOutcome::Clean => None,
        ServeOutcome::Failed(error) => Some(error),
        ServeOutcome::Quit => {
            return Err(DaemonError::QuitStopping {
                data_dir: settings.data_dir.clone(),
            });
        }
    };
    eprintln!("tenderd: stopping");
    let wallet = Arc::into_inner(wallet).ok_or_else(|| DaemonError::StillServed {
        data_dir: settings.data_dir.clone(),
    })?;
    signals
        .unless(wallet.stop())
        .await
        .ok_or_else(|| DaemonError::QuitStopping {
            data_dir: settings.data_dir.clone(),
        })?
        .map_err(DaemonError::Stop)?;
    failed.map_or(Ok(()), Err)
}

fn main() -> ExitCode {
    // The socket, and every file the node creates, are the daemon's user's alone.
    rustix::process::umask(Mode::RWXG | Mode::RWXO);
    let config = match Tenderd::parse() {
        Tenderd::Command(Command::Init(args)) => {
            return reported(mnemonic::init(&args.data_dir, mnemonic::stdout()));
        }
        Tenderd::Command(Command::Restore(args)) => {
            return reported(
                mnemonic::phrase().and_then(|phrase| mnemonic::restore(&args.data_dir, &phrase)),
            );
        }
        Tenderd::Command(Command::ShowSeed(args)) => {
            return reported(mnemonic::show_seed(&args.data_dir, mnemonic::stdout()));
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
        DaemonError::Read(ReadMnemonicError::Missing { .. })
        | DaemonError::Start(StartError::Mnemonic(ReadMnemonicError::Missing { .. })) => {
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
