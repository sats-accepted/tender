//! Whether the network a person's state file names (spec 00's flows) may be used, or cleared
//! away. Nothing is deleted unless the Docker that made it is the one asked.

/// The services that hold a network's state; the RGS server and the miner hold none.
const SERVICES: [&str; 4] = ["bitcoind", "esplora", "lsp", "payer"];

/// What the state file records about who made the network, and how far that got.
#[derive(Debug)]
pub(crate) struct Recorded<'a> {
    pub daemon: Option<&'a str>,
    /// The slot network's ID: its name is reused.
    pub network: Option<&'a str>,
    pub ready: bool,
}

/// What Docker says now.
#[derive(Debug)]
pub(crate) struct Seen {
    pub daemon: String,
    /// The ID of the network that has the recorded slot's name.
    pub network: Option<String>,
    /// The project's services with a running container.
    pub running: Vec<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Status {
    /// Made with another Docker, or records none: it may be running where this one cannot see.
    Elsewhere,
    Running,
    /// Set up once and no longer whole.
    Stopped,
    /// A net-up is running, or failed.
    Unfinished,
}

pub(crate) fn status(recorded: &Recorded, seen: &Seen) -> Status {
    if recorded.daemon != Some(seen.daemon.as_str()) {
        Status::Elsewhere
    } else if !recorded.ready {
        Status::Unfinished
    } else if recorded.network.is_some()
        && recorded.network == seen.network.as_deref()
        && SERVICES
            .iter()
            .all(|service| seen.running.iter().any(|running| running == service))
    {
        Status::Running
    } else {
        Status::Stopped
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RECORDED: Recorded = Recorded {
        daemon: Some("ours"),
        network: Some("slot"),
        ready: true,
    };

    fn seen(network: Option<&str>, running: &[&str]) -> Seen {
        Seen {
            daemon: "ours".to_string(),
            network: network.map(str::to_string),
            running: running.iter().map(ToString::to_string).collect(),
        }
    }

    #[test]
    fn a_network_runs_while_every_stateful_service_does() {
        assert_eq!(
            status(&RECORDED, &seen(Some("slot"), &SERVICES)),
            Status::Running
        );
        for running in [&[][..], &SERVICES[1..], &["rgs", "miner"]] {
            assert_eq!(
                status(&RECORDED, &seen(Some("slot"), running)),
                Status::Stopped,
                "{running:?}"
            );
        }
    }

    #[test]
    fn a_slot_that_is_not_its_own_stops_it() {
        for network in [None, Some("another's")] {
            assert_eq!(
                status(&RECORDED, &seen(network, &SERVICES)),
                Status::Stopped,
                "{network:?}"
            );
        }
        let unrecorded = Recorded {
            network: None,
            ..RECORDED
        };
        assert_eq!(status(&unrecorded, &seen(None, &SERVICES)), Status::Stopped);
    }

    #[test]
    fn an_unfinished_net_up_is_not_stopped() {
        let unfinished = Recorded {
            ready: false,
            ..RECORDED
        };
        assert_eq!(
            status(&unfinished, &seen(Some("slot"), &[])),
            Status::Unfinished
        );
    }

    #[test]
    fn another_docker_or_none_recorded_is_elsewhere() {
        for daemon in [Some("another"), None] {
            for ready in [false, true] {
                let recorded = Recorded {
                    daemon,
                    ready,
                    ..RECORDED
                };
                assert_eq!(
                    status(&recorded, &seen(None, &[])),
                    Status::Elsewhere,
                    "{recorded:?}"
                );
            }
        }
    }
}
