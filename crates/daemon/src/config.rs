//! Spec 01, Boundaries: the daemon's configuration, from flags or their environment variables.

use std::path::PathBuf;

use clap::Parser;
use wallet_core::amount::Msat;
use wallet_core::fee_limit::{MaxLiquidityFee, MaxRoutingFee};
use wallet_node::{DataDir, ElectrumUrl, Lsp, PublicKey, Settings, SocketAddress};

use crate::api::Defaults;
use crate::socket::{SocketPath, SocketPathError};

/// The socket's path under `XDG_RUNTIME_DIR` when no `--socket` names one.
const DEFAULT_SOCKET: &str = "wallet/walletd.sock";

#[derive(Parser)]
#[command(about = "The wallet's daemon: runs its node and serves its API until a signal")]
pub struct Config {
    /// Directory holding the seed and the node's state
    #[arg(long, env = "WALLET_DATA_DIR")]
    data_dir: DataDir,
    /// Electrum server the node syncs from, as `tcp://host:port`
    #[arg(long, env = "WALLET_ELECTRUM_URL")]
    electrum_url: ElectrumUrl,
    /// The LSP's Lightning address, host:port
    #[arg(long, env = "WALLET_LSP_ADDRESS")]
    lsp_address: SocketAddress,
    /// The LSP's node ID
    #[arg(long, env = "WALLET_LSP_NODE_ID")]
    lsp_node_id: PublicKey,
    /// The most the LSP may charge for inbound liquidity on one receive, in millisatoshis
    #[arg(long, env = "WALLET_MAX_LIQUIDITY_FEE_MSAT")]
    max_liquidity_fee_msat: u64,
    /// The most a send pays in routing fees, in millisatoshis, for a request that names no
    /// limit
    #[arg(long, env = "WALLET_MAX_ROUTING_FEE_MSAT")]
    max_routing_fee_msat: Option<u64>,
    /// Unix socket the API is served on [default: `$XDG_RUNTIME_DIR/wallet/walletd.sock`]
    #[arg(long, env = "WALLET_SOCKET")]
    socket: Option<SocketPath>,
}

/// What the daemon runs: the wallet, and the socket it serves the API on.
#[derive(Debug, Eq, PartialEq)]
pub struct Daemon {
    pub settings: Settings,
    pub socket: SocketPath,
    pub defaults: Defaults,
}

#[derive(Debug, Eq, PartialEq, thiserror::Error)]
pub enum ConfigError {
    #[error("the default socket path is refused; name one with --socket")]
    DefaultSocket(#[source] SocketPathError),
    #[error("no --socket is given and XDG_RUNTIME_DIR, under which it defaults, is unset")]
    NoSocket,
}

impl Config {
    /// The daemon `config` describes, its socket defaulting under `runtime_dir`, the value of
    /// `XDG_RUNTIME_DIR`.
    pub fn daemon(self, runtime_dir: Option<PathBuf>) -> Result<Daemon, ConfigError> {
        let socket = match (self.socket, runtime_dir) {
            (Some(socket), _) => socket,
            (None, Some(dir)) => dir
                .join(DEFAULT_SOCKET)
                .try_into()
                .map_err(ConfigError::DefaultSocket)?,
            (None, None) => return Err(ConfigError::NoSocket),
        };
        Ok(Daemon {
            settings: Settings {
                data_dir: self.data_dir,
                electrum_url: self.electrum_url,
                lsp: Lsp {
                    address: self.lsp_address,
                    node_id: self.lsp_node_id,
                },
                max_liquidity_fee: MaxLiquidityFee(Msat(self.max_liquidity_fee_msat)),
            },
            socket,
            defaults: Defaults {
                routing: self
                    .max_routing_fee_msat
                    .map(|msat| MaxRoutingFee(Msat(msat))),
            },
        })
    }
}

#[cfg(test)]
mod tests {
    use clap::error::ErrorKind;

    use super::*;

    const NODE_ID: &str = "02eec7245d6b7d2ccb30380bfbe2a3648cd7a942653f5aa340edcea1f283686619";

    fn parsed(args: &[&str]) -> Result<Config, clap::Error> {
        Config::try_parse_from(std::iter::once("walletd").chain(args.iter().copied()))
    }

    fn required() -> Vec<String> {
        vec![
            "--data-dir=/wallet".to_string(),
            "--electrum-url=tcp://127.0.0.1:60401".to_string(),
            "--lsp-address=127.0.0.1:9735".to_string(),
            format!("--lsp-node-id={NODE_ID}"),
            "--max-liquidity-fee-msat=2000000".to_string(),
        ]
    }

    fn with(extra: &[&str]) -> Config {
        let args: Vec<String> = required();
        let args: Vec<&str> = args
            .iter()
            .map(String::as_str)
            .chain(extra.iter().copied())
            .collect();
        parsed(&args).unwrap()
    }

    #[test]
    fn flags_name_the_data_dir_the_chain_source_the_lsp_and_its_fee_limit() {
        let daemon = with(&["--socket=/run/walletd.sock"]).daemon(None).unwrap();
        assert_eq!(
            daemon.settings,
            Settings {
                data_dir: "/wallet".parse().unwrap(),
                electrum_url: "tcp://127.0.0.1:60401".parse().unwrap(),
                lsp: Lsp {
                    address: "127.0.0.1:9735".parse().unwrap(),
                    node_id: NODE_ID.parse().unwrap(),
                },
                max_liquidity_fee: MaxLiquidityFee(Msat(2_000_000)),
            }
        );
    }

    #[test]
    fn the_socket_defaults_under_the_runtime_dir() {
        let daemon = with(&[]).daemon(Some("/run/user/1000".into())).unwrap();
        assert_eq!(
            daemon.socket,
            "/run/user/1000/wallet/walletd.sock".parse().unwrap()
        );
    }

    #[test]
    fn a_named_socket_overrides_the_default() {
        let daemon = with(&["--socket=/tmp/w.sock"])
            .daemon(Some("/run/user/1000".into()))
            .unwrap();
        assert_eq!(daemon.socket, "/tmp/w.sock".parse().unwrap());
    }

    #[test]
    fn no_socket_and_no_runtime_dir_is_refused() {
        assert_eq!(with(&[]).daemon(None), Err(ConfigError::NoSocket));
    }

    #[test]
    fn a_default_socket_too_long_for_its_address_is_refused() {
        let dir = format!("/{}", "r".repeat(100));
        assert!(matches!(
            with(&[]).daemon(Some(dir.into())),
            Err(ConfigError::DefaultSocket(SocketPathError::TooLong { .. }))
        ));
    }

    #[test]
    fn a_blank_data_dir_is_refused() {
        let refused = parsed(&[
            "--data-dir= ",
            "--electrum-url=tcp://127.0.0.1:60401",
            "--lsp-address=127.0.0.1:9735",
            &format!("--lsp-node-id={NODE_ID}"),
            "--max-liquidity-fee-msat=2000000",
        ]);
        assert_eq!(refused.err().unwrap().kind(), ErrorKind::ValueValidation);
    }

    #[test]
    fn no_liquidity_fee_limit_is_refused() {
        let args: Vec<String> = required()
            .into_iter()
            .filter(|arg| !arg.starts_with("--max-liquidity-fee-msat"))
            .collect();
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let refused = parsed(&args);
        assert_eq!(
            refused.err().unwrap().kind(),
            ErrorKind::MissingRequiredArgument
        );
    }
}
