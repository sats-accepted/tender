//! Spec 00: the node shell. Builds and runs LDK Node as the LSP's client; the
//! configuration is pure and tested, the rest only calls LDK Node.

mod balance;
mod pay;
mod receive;
mod settings;
mod wait;

use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

pub use balance::{BalanceError, BalanceReport};
use ldk_node::bitcoin::Network;
pub use ldk_node::bitcoin::secp256k1::PublicKey;
use ldk_node::config::{AnchorChannelsConfig, Config};
use ldk_node::entropy::{EntropyError, NodeEntropy};
pub use ldk_node::lightning::ln::msgs::SocketAddress;
pub use ldk_node::lightning_invoice::Bolt11Invoice;
use ldk_node::{BuildError, Builder, ChannelDetails, Node, NodeError};
pub use pay::{PayError, Sent};
pub use receive::{ArrivalError, ReceiveError, Received};
pub use settings::{DataDir, ElectrumUrl, Lsp, Settings, SettingsError};
use tokio::runtime::Runtime;
use wait::Events;
pub use wait::WaitError;

#[derive(Debug, thiserror::Error)]
pub enum StartError {
    #[error("building the node ({settings})")]
    Build {
        settings: Box<Settings>,
        #[source]
        source: BuildError,
    },
    #[error("starting a runtime for the node in {data_dir}")]
    Runtime {
        data_dir: DataDir,
        #[source]
        source: std::io::Error,
    },
    /// LDK Node reports every seed failure as one variant, with no cause.
    #[error("reading or creating the seed file {path}")]
    Seed {
        path: String,
        #[source]
        source: EntropyError,
    },
    #[error("starting the node ({settings})")]
    Start {
        settings: Box<Settings>,
        #[source]
        source: NodeError,
    },
}

#[derive(Debug, thiserror::Error)]
#[error("stopping the node in {data_dir}")]
pub struct StopError {
    data_dir: DataDir,
    #[source]
    source: NodeError,
}

/// LDK Node's configuration for the wallet.
pub fn config(settings: &Settings) -> Config {
    let lsp = vec![settings.lsp.node_id];
    Config {
        storage_dir_path: settings.data_dir.to_string(),
        network: Network::Regtest,
        listening_addresses: None,
        trusted_peers_0conf: lsp.clone(),
        anchor_channels_config: AnchorChannelsConfig {
            trusted_peers_no_reserve: lsp,
            enable_zero_fee_commitments: true,
            ..AnchorChannelsConfig::default()
        },
        ..Config::default()
    }
}

/// A running node.
pub struct Wallet {
    data_dir: DataDir,
    lsp: PublicKey,
    node: Arc<Node>,
    events: Events,
    runtime: Runtime,
    stopped: bool,
}

/// How long a started node may take to reestablish its channel with the LSP.
const RECONNECT: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_millis(100);

/// The wallet's channels with the LSP, once one is usable.
pub(crate) enum Channels {
    None,
    Unusable { waited: Duration },
    Usable(Vec<ChannelDetails>),
}

impl Wallet {
    /// Builds the node from `settings`, creating its seed on first start, and starts it.
    ///
    /// # Errors
    ///
    /// The seed cannot be read or created, or LDK Node fails to build or start.
    pub fn start(settings: &Settings) -> Result<Self, StartError> {
        let seed_path = Path::new(settings.data_dir.as_ref())
            .join("seed")
            .to_string_lossy()
            .into_owned();
        let entropy =
            NodeEntropy::from_seed_path(seed_path.clone()).map_err(|source| StartError::Seed {
                path: seed_path,
                source,
            })?;
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|source| StartError::Runtime {
                data_dir: settings.data_dir.clone(),
                source,
            })?;
        let mut builder = Builder::from_config(config(settings));
        builder
            .set_runtime(runtime.handle().clone())
            .map_err(|source| StartError::Build {
                settings: Box::new(settings.clone()),
                source,
            })?;
        builder
            .set_chain_source_electrum(settings.electrum_url.to_string(), None)
            // Zero-conf trust comes from `Config::trusted_peers_0conf`.
            .add_liquidity_source(
                settings.lsp.node_id,
                settings.lsp.address.clone(),
                None,
                false,
            );
        let node = builder
            .build_with_fs_store(entropy)
            .map_err(|source| StartError::Build {
                settings: Box::new(settings.clone()),
                source,
            })?;
        node.start().map_err(|source| StartError::Start {
            settings: Box::new(settings.clone()),
            source,
        })?;
        let node = Arc::new(node);
        let events = Events::start(&runtime, Arc::clone(&node));
        Ok(Self {
            data_dir: settings.data_dir.clone(),
            lsp: settings.lsp.node_id,
            node,
            events,
            runtime,
            stopped: false,
        })
    }

    /// The wallet's channels with the LSP, once one is usable or after `RECONNECT`.
    pub(crate) fn channels(&self) -> Channels {
        let deadline = Instant::now() + RECONNECT;
        loop {
            let channels: Vec<ChannelDetails> = self
                .node
                .list_channels()
                .into_iter()
                .filter(|channel| channel.counterparty.node_id == self.lsp)
                .collect();
            if channels.is_empty() {
                return Channels::None;
            }
            if channels.iter().any(|channel| channel.is_usable) {
                return Channels::Usable(channels);
            }
            if Instant::now() >= deadline {
                return Channels::Unusable { waited: RECONNECT };
            }
            thread::sleep(POLL);
        }
    }

    pub fn node_id(&self) -> PublicKey {
        self.node.node_id()
    }

    /// # Errors
    ///
    /// LDK Node fails to stop.
    pub fn stop(mut self) -> Result<(), StopError> {
        self.shutdown().map_err(|source| StopError {
            data_dir: self.data_dir.clone(),
            source,
        })
    }

    /// Ends the event loop, and waits until it has, before stopping the node on the runtime
    /// both run on.
    fn shutdown(&mut self) -> Result<(), NodeError> {
        self.stopped = true;
        self.events.stop(&self.runtime);
        self.node.stop()
    }
}

impl Drop for Wallet {
    fn drop(&mut self) {
        if !self.stopped {
            let _ = self.shutdown();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn settings() -> Settings {
        Settings {
            data_dir: "/wallet".parse().unwrap(),
            electrum_url: "tcp://127.0.0.1:60401".parse().unwrap(),
            lsp: Lsp {
                address: "127.0.0.1:9735".parse().unwrap(),
                node_id: "02eec7245d6b7d2ccb30380bfbe2a3648cd7a942653f5aa340edcea1f283686619"
                    .parse()
                    .unwrap(),
            },
        }
    }

    #[test]
    fn zero_conf_is_trusted_to_the_lsp_alone() {
        assert_eq!(
            config(&settings()).trusted_peers_0conf,
            vec![settings().lsp.node_id]
        );
    }

    #[test]
    fn no_on_chain_reserve_is_held_for_the_lsp() {
        let anchors = config(&settings()).anchor_channels_config;
        assert_eq!(
            anchors.trusted_peers_no_reserve,
            vec![settings().lsp.node_id]
        );
    }

    #[test]
    fn zero_fee_commitments_are_accepted() {
        assert!(
            config(&settings())
                .anchor_channels_config
                .enable_zero_fee_commitments
        );
    }

    #[test]
    fn the_wallet_does_not_listen() {
        assert_eq!(config(&settings()).listening_addresses, None);
    }

    #[test]
    fn the_network_is_regtest() {
        assert_eq!(config(&settings()).network, Network::Regtest);
    }

    #[test]
    fn state_lives_in_the_data_dir() {
        assert_eq!(config(&settings()).storage_dir_path, "/wallet");
    }
}
