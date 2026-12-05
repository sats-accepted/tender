//! Spec 00, Boundaries: what the wallet connects to, parsed before the node is built.

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use ldk_node::bitcoin::secp256k1::PublicKey;
use ldk_node::lightning::ln::msgs::SocketAddress;
use tender_core::fee_limit::{MaxLiquidityFee, MaxRoutingFee};

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum SettingsError {
    #[error("the data directory {dir:?} is blank")]
    BlankDataDir { dir: String },
    #[error("the Electrum URL {url} is not tcp://host:port or ssl://host:port")]
    ElectrumUrl { url: String },
}

/// The directory holding the mnemonic and the node's state; never blank.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DataDir(String);

impl FromStr for DataDir {
    type Err = SettingsError;

    fn from_str(dir: &str) -> Result<Self, Self::Err> {
        if dir.trim().is_empty() {
            Err(SettingsError::BlankDataDir {
                dir: dir.to_string(),
            })
        } else {
            Ok(Self(dir.to_string()))
        }
    }
}

impl fmt::Display for DataDir {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for DataDir {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl DataDir {
    /// The path of the file `name` in the data dir.
    pub(crate) fn file(&self, name: &str) -> PathBuf {
        Path::new(&self.0).join(name)
    }
}

/// An Electrum server: `tcp://host:port` or `ssl://host:port`, the host a name or IPv4 address.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ElectrumUrl(String);

impl FromStr for ElectrumUrl {
    type Err = SettingsError;

    fn from_str(url: &str) -> Result<Self, Self::Err> {
        let valid = url
            .strip_prefix("tcp://")
            .or_else(|| url.strip_prefix("ssl://"))
            .and_then(|authority| authority.rsplit_once(':'))
            .is_some_and(|(host, port)| {
                !host.is_empty()
                    && !host.contains(|c: char| c == ':' || c.is_whitespace())
                    && port.parse::<u16>().is_ok_and(|port| port != 0)
            });
        if valid {
            Ok(Self(url.to_string()))
        } else {
            Err(SettingsError::ElectrumUrl {
                url: url.to_string(),
            })
        }
    }
}

impl fmt::Display for ElectrumUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The LSP: the wallet's only peer, trusted at zero confirmations.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Lsp {
    pub address: SocketAddress,
    pub node_id: PublicKey,
}

impl fmt::Display for Lsp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}@{}", self.node_id, self.address)
    }
}

/// Where the wallet keeps its state, what it connects to, the most a receive pays the LSP, and
/// any routing-fee limit overriding the default for a send that names none.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Settings {
    pub data_dir: DataDir,
    pub electrum_url: ElectrumUrl,
    pub lsp: Lsp,
    pub max_liquidity_fee: MaxLiquidityFee,
    pub max_routing_fee: Option<MaxRoutingFee>,
}

impl fmt::Display for Settings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "data dir {}, Electrum {}, LSP {}, at most {}",
            self.data_dir, self.electrum_url, self.lsp, self.max_liquidity_fee
        )?;
        self.max_routing_fee
            .map_or(Ok(()), |fee| write!(f, " and {fee} by default"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_blank_data_dir_is_refused() {
        for dir in ["", " "] {
            let refused = Err(SettingsError::BlankDataDir {
                dir: dir.to_string(),
            });
            assert_eq!(dir.parse::<DataDir>(), refused);
        }
    }

    #[test]
    fn electrum_urls_are_tcp_or_ssl_with_a_host_and_port() {
        for url in ["tcp://127.0.0.1:50001", "ssl://electrum.example:50002"] {
            assert!(url.parse::<ElectrumUrl>().is_ok(), "{url}");
        }
        let refused = [
            "127.0.0.1:50001",
            "http://host:1",
            "tcp://:1",
            "tcp://host",
            "tcp://host:x",
            "tcp://host:0",
            "tcp://::1:50001",
            "tcp://ho st:1",
        ];
        for url in refused {
            let error = Err(SettingsError::ElectrumUrl {
                url: url.to_string(),
            });
            assert_eq!(url.parse::<ElectrumUrl>(), error);
        }
    }
}
