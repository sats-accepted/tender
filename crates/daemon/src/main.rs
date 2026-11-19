//! Spec 01: the desktop daemon. It hosts the library and keeps its node running until a
//! signal stops it, and decides nothing.

mod config;

use std::io;
use std::pin::pin;
use std::process::ExitCode;

use clap::Parser;
use config::Config;
use tokio::runtime::Handle;
use tokio::signal::unix::{Signal, SignalKind, signal};
use wallet_core::report::causes;
use wallet_node::{DataDir, Settings, StartError, StopError, Wallet};

#[derive(Debug, thiserror::Error)]
enum DaemonError {
    #[error("listening for {signal}")]
    Listen {
        signal: &'static str,
        #[source]
        source: io::Error,
    },
    #[error("quit before the wallet in {data_dir} had started")]
    QuitStarting { data_dir: DataDir },
    #[error("quit before the wallet in {data_dir} had stopped")]
    QuitStopping { data_dir: DataDir },
    #[error("starting the wallet")]
    Start(#[source] StartError),
    #[error("stopping the wallet")]
    Stop(#[source] StopError),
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

/// Runs the wallet from its start until a signal stops it (spec 01, Processes).
async fn run(settings: Settings) -> Result<(), DaemonError> {
    let mut signals = Signals::listen()?;
    let mut starting = pin!(Wallet::start(&settings, Handle::current()));
    let wallet = if let Some(started) = signals.unless(&mut starting).await {
        let wallet = started.map_err(DaemonError::Start)?;
        eprintln!("walletd: node {} running ({settings})", wallet.node_id());
        signals.next().await;
        wallet
    } else {
        eprintln!("walletd: stopping once started");
        signals
            .unless(starting)
            .await
            .ok_or_else(|| DaemonError::QuitStarting {
                data_dir: settings.data_dir.clone(),
            })?
            .map_err(DaemonError::Start)?
    };
    eprintln!("walletd: stopping");
    signals
        .unless(wallet.stop())
        .await
        .ok_or_else(|| DaemonError::QuitStopping {
            data_dir: settings.data_dir.clone(),
        })?
        .map_err(DaemonError::Stop)
}

fn main() -> ExitCode {
    let settings = Settings::from(Config::parse());
    // Multi-threaded: LDK Node and the wallet's event loop run on it.
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("walletd: error: starting a runtime: {error}");
            return ExitCode::FAILURE;
        }
    };
    let result = runtime.block_on(run(settings));
    if let Err(error) = &result {
        eprintln!("walletd: error: {}", causes(error));
    }
    // Without dropping the runtime: what a quit left running ends with the process, as in a kill.
    std::process::exit(i32::from(result.is_err()))
}
