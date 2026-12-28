//! Spec 01, The data dir: the network the wallet runs on, and its directory in the data dir.
//! Spec 00, Boundaries & constraints: any signet.

use std::fmt;
use std::str::FromStr;

/// A network the wallet runs on. `Signet` is any BIP 325 signet: whichever one its chain
/// source, RGS server and LSP serve (spec 00, Boundaries & constraints).
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Network {
    Regtest,
    Signet,
}

impl Network {
    /// Every network the wallet runs on; a variant missing here never parses.
    pub const ALL: [Self; 2] = [Self::Regtest, Self::Signet];

    /// The name of its directory in the data dir.
    pub const fn dir(self) -> &'static str {
        match self {
            Self::Regtest => "regtest",
            Self::Signet => "signet",
        }
    }
}

impl fmt::Display for Network {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.dir())
    }
}

/// A name that is not a network the wallet runs on.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct NotNetwork(pub String);

impl fmt::Display for NotNetwork {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names: Vec<&str> = Network::ALL.into_iter().map(Network::dir).collect();
        write!(
            f,
            "{:?} is not a network the wallet runs on: {}",
            self.0,
            names.join(" or ")
        )
    }
}

impl std::error::Error for NotNetwork {}

impl FromStr for Network {
    type Err = NotNetwork;

    /// Takes the name exactly as [`Network::dir`] gives it.
    fn from_str(name: &str) -> Result<Self, NotNetwork> {
        Self::ALL
            .into_iter()
            .find(|network| network.dir() == name)
            .ok_or_else(|| NotNetwork(name.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn each_network_parses_from_its_directorys_name() {
        assert_eq!("regtest".parse(), Ok(Network::Regtest));
        assert_eq!("signet".parse(), Ok(Network::Signet));
    }

    #[test]
    fn each_networks_directory_is_named_for_it_and_it_displays_as_that_name() {
        for (network, name) in [(Network::Regtest, "regtest"), (Network::Signet, "signet")] {
            assert_eq!(network.dir(), name);
            assert_eq!(network.to_string(), name);
        }
    }

    #[test]
    fn other_networks_and_other_spellings_are_refused() {
        for name in [
            "",
            "testnet",
            "testnet4",
            "bitcoin",
            "Regtest",
            "SIGNET",
            " signet",
            "mutinynet",
        ] {
            assert_eq!(name.parse::<Network>(), Err(NotNetwork(name.to_string())));
        }
    }

    #[test]
    fn the_refusal_names_what_was_given_and_the_networks_taken() {
        assert_eq!(
            NotNetwork("testnet".to_string()).to_string(),
            "\"testnet\" is not a network the wallet runs on: regtest or signet"
        );
    }

    proptest! {
        #[test]
        fn a_name_parses_only_to_the_network_whose_directory_it_names(
            name in prop_oneof![
                Just("regtest".to_string()),
                Just("signet".to_string()),
                "(regtest|signet)[ \t\n]?",
                "[ \t]?(regtest|signet)",
                "[rRsS][eEiI][a-zA-Z]{0,6}",
                ".{0,12}",
            ]
        ) {
            match name.parse::<Network>() {
                Ok(network) => prop_assert_eq!(network.dir(), name),
                Err(refused) => prop_assert_eq!(refused, NotNetwork(name)),
            }
        }
    }
}
