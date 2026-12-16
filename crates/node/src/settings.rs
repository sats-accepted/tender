//! Spec 00, Boundaries: what the wallet connects to, parsed before the node is built.

use std::fmt;
use std::num::NonZeroU64;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use ldk_node::bitcoin::secp256k1::PublicKey;
use ldk_node::lightning::ln::msgs::SocketAddress;
use tender_core::fee_limit::{MaxLiquidityFee, MaxRoutingFee};
use tender_core::network::Network;

#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
pub enum SettingsError {
    #[error("the data directory {dir:?} is blank")]
    BlankDataDir { dir: String },
    #[error("the Esplora URL {url} is not http:// or https://, a host, an optional port and path")]
    EsploraUrl { url: String },
    #[error("the RGS URL {url} is not http:// or https://, a host, an optional port and path")]
    RgsUrl { url: String },
}

/// The directory holding a directory per network; never blank.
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
    /// The directory of `network`'s wallet in the data dir (spec 01, The data dir).
    pub fn network_dir(&self, network: Network) -> NetworkDir {
        let path = Path::new(&self.0).join(network.dir());
        NetworkDir {
            network,
            // Both parts are UTF-8, so the display loses nothing.
            path: path.display().to_string(),
        }
    }
}

/// One network's directory in the data dir, holding its wallet's mnemonic, records and node.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NetworkDir {
    network: Network,
    path: String,
}

impl fmt::Display for NetworkDir {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.path)
    }
}

impl AsRef<Path> for NetworkDir {
    fn as_ref(&self) -> &Path {
        Path::new(&self.path)
    }
}

impl NetworkDir {
    pub fn network(&self) -> Network {
        self.network
    }

    /// The path of the file `name` in the network's directory.
    pub(crate) fn file(&self, name: &str) -> PathBuf {
        Path::new(&self.path).join(name)
    }
}

/// Whether `url` is `http://` or `https://`, a host, an optional port and an optional path, with
/// no credentials, query, fragment or trailing `/`: a base URL a client appends paths to.
fn is_base_url(url: &str) -> bool {
    url.strip_prefix("http://")
        .or_else(|| url.strip_prefix("https://"))
        .is_some_and(|rest| {
            let authority = rest.split('/').next().unwrap_or_default();
            let (host, port) = authority
                .split_once(':')
                .map_or((authority, None), |(host, port)| (host, Some(port)));
            !host.is_empty()
                && port.is_none_or(|port| port.parse::<u16>().is_ok_and(|port| port != 0))
                && !rest.ends_with('/')
                && !rest.contains(|c: char| "?#@".contains(c) || c.is_whitespace())
        })
}

/// An Esplora server's API: a base URL (see [`is_base_url`]) to which LDK Node's Esplora client
/// appends each endpoint's path.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EsploraUrl(String);

impl FromStr for EsploraUrl {
    type Err = SettingsError;

    fn from_str(url: &str) -> Result<Self, Self::Err> {
        if is_base_url(url) {
            Ok(Self(url.to_string()))
        } else {
            Err(SettingsError::EsploraUrl {
                url: url.to_string(),
            })
        }
    }
}

impl fmt::Display for EsploraUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A Rapid Gossip Sync server: a base URL (see [`is_base_url`]) to which LDK Node appends
/// `/<timestamp>`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RgsUrl(String);

impl FromStr for RgsUrl {
    type Err = SettingsError;

    fn from_str(url: &str) -> Result<Self, Self::Err> {
        if is_base_url(url) {
            Ok(Self(url.to_string()))
        } else {
            Err(SettingsError::RgsUrl {
                url: url.to_string(),
            })
        }
    }
}

impl fmt::Display for RgsUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// How long one snapshot download may take, in seconds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RgsTimeout(pub NonZeroU64);

impl fmt::Display for RgsTimeout {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} s", self.0)
    }
}

/// The room a new network graph reserves, in nodes and channels; a graph read back from LDK
/// Node's store is sized from its contents (spec 00, Evidence).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NetworkGraphCapacity {
    pub nodes: usize,
    pub channels: usize,
}

impl fmt::Display for NetworkGraphCapacity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} nodes and {} channels", self.nodes, self.channels)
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

/// The network the wallet runs on, where it keeps its state, what it connects to, the most a
/// receive pays the LSP, and any routing-fee limit overriding the default for a send that names
/// none.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Settings {
    pub network: Network,
    pub data_dir: DataDir,
    pub esplora_url: EsploraUrl,
    pub lsp: Lsp,
    pub rgs_url: RgsUrl,
    /// LDK Node's 5 s when `None`.
    pub rgs_timeout: Option<RgsTimeout>,
    /// LDK's default when `None`: room for mainnet's public network there, none elsewhere (spec
    /// 00, Evidence).
    pub network_graph_capacity: Option<NetworkGraphCapacity>,
    pub max_liquidity_fee: MaxLiquidityFee,
    pub max_routing_fee: Option<MaxRoutingFee>,
}

impl Settings {
    /// The directory of the configured network's wallet.
    pub fn dir(&self) -> NetworkDir {
        self.data_dir.network_dir(self.network)
    }
}

impl fmt::Display for Settings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} in {}, Esplora {}, LSP {}, RGS {}",
            self.network,
            self.dir(),
            self.esplora_url,
            self.lsp,
            self.rgs_url
        )?;
        self.rgs_timeout
            .map_or(Ok(()), |timeout| write!(f, " within {timeout}"))?;
        self.network_graph_capacity
            .map_or(Ok(()), |room| write!(f, ", graph room for {room}"))?;
        write!(f, ", at most {}", self.max_liquidity_fee)?;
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
    fn each_networks_directory_is_named_for_it_in_the_data_dir() {
        let data_dir: DataDir = "/wallet".parse().unwrap();
        for (network, dir) in [
            (Network::Regtest, "/wallet/regtest"),
            (Network::Signet, "/wallet/signet"),
        ] {
            let network_dir = data_dir.network_dir(network);
            assert_eq!(network_dir.as_ref(), Path::new(dir));
            assert_eq!(network_dir.to_string(), dir);
            assert_eq!(network_dir.network(), network);
        }
    }

    #[test]
    fn esplora_urls_are_http_or_https_with_a_host_and_no_credentials_query_or_trailing_slash() {
        for url in [
            "http://127.0.0.1:3002",
            "https://mempool.space/signet/api",
            "https://esplora.example:8443",
        ] {
            assert!(url.parse::<EsploraUrl>().is_ok(), "{url}");
        }
        let refused = [
            "127.0.0.1:3002",
            "tcp://host:1",
            "https://host/api/",
            "https://user@host",
            "https://host?x=1",
            "https://host:0",
        ];
        for url in refused {
            let error = Err(SettingsError::EsploraUrl {
                url: url.to_string(),
            });
            assert_eq!(url.parse::<EsploraUrl>(), error);
        }
    }

    #[test]
    fn rgs_urls_are_http_or_https_with_a_host_and_no_credentials_query_or_trailing_slash() {
        for url in [
            "http://127.0.0.1:8080",
            "https://rapidsync.lightningdevkit.org/snapshot/v2",
            "https://rgs.example:8443/v2",
        ] {
            assert!(url.parse::<RgsUrl>().is_ok(), "{url}");
        }
        let refused = [
            "127.0.0.1:8080",
            "tcp://host:1",
            "http://",
            "http:///snapshot",
            "https://host/",
            "https://host/snapshot/",
            "https://host?since=0",
            "https://host#v2",
            "https://ho st",
            "http://:8080",
            "http://host:port",
            "http://host:0",
            "https://user:key@host",
        ];
        for url in refused {
            let error = Err(SettingsError::RgsUrl {
                url: url.to_string(),
            });
            assert_eq!(url.parse::<RgsUrl>(), error);
        }
    }
}
