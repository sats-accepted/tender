//! Spec 01, Boundaries: the daemon's configuration, from flags or their environment variables.

use clap::Parser;
use wallet_node::{DataDir, ElectrumUrl, Lsp, PublicKey, Settings, SocketAddress};

#[derive(Parser)]
#[command(about = "The wallet's daemon: runs its node until a signal stops it")]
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
}

impl From<Config> for Settings {
    fn from(config: Config) -> Self {
        Self {
            data_dir: config.data_dir,
            electrum_url: config.electrum_url,
            lsp: Lsp {
                address: config.lsp_address,
                node_id: config.lsp_node_id,
            },
        }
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

    #[test]
    fn flags_name_the_data_dir_the_chain_source_and_the_lsp() {
        let config = parsed(&[
            "--data-dir=/wallet",
            "--electrum-url=tcp://127.0.0.1:60401",
            "--lsp-address=127.0.0.1:9735",
            &format!("--lsp-node-id={NODE_ID}"),
        ])
        .unwrap();
        assert_eq!(
            Settings::from(config),
            Settings {
                data_dir: "/wallet".parse().unwrap(),
                electrum_url: "tcp://127.0.0.1:60401".parse().unwrap(),
                lsp: Lsp {
                    address: "127.0.0.1:9735".parse().unwrap(),
                    node_id: NODE_ID.parse().unwrap(),
                },
            }
        );
    }

    #[test]
    fn a_blank_data_dir_is_refused() {
        let refused = parsed(&[
            "--data-dir= ",
            "--electrum-url=tcp://127.0.0.1:60401",
            "--lsp-address=127.0.0.1:9735",
            &format!("--lsp-node-id={NODE_ID}"),
        ]);
        assert_eq!(refused.err().unwrap().kind(), ErrorKind::ValueValidation);
    }
}
