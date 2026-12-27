//! Whether the network a person's state file names (spec 00's flows) may be used, or cleared
//! away. Nothing is deleted unless the Docker that made it is the one asked.

/// A service that holds a network's state; the RGS server and the miner hold none.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Service {
    Bitcoind,
    Esplora,
    Lsp,
    Payer,
}

impl Service {
    /// Its name in compose.yaml.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Bitcoind => "bitcoind",
            Self::Esplora => "esplora",
            Self::Lsp => "lsp",
            Self::Payer => "payer",
        }
    }
}

const SERVICES: [Service; 4] = [
    Service::Bitcoind,
    Service::Esplora,
    Service::Lsp,
    Service::Payer,
];

/// What a caller needs running.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Needs<'a> {
    /// Every service not stopped on purpose.
    Intact,
    Services(&'a [Service]),
}

/// What the state file records about who made the network, and how far that got.
#[derive(Debug)]
pub(crate) struct Recorded<'a> {
    pub daemon: Option<&'a str>,
    /// Stopped on purpose, and not started since.
    pub lsp_stopped: bool,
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
    /// A needed LSP is down because it was stopped on purpose.
    LspStopped,
    Running,
    /// Set up once, and something needed is down that nobody stopped.
    Stopped,
    /// A net-up is running, or failed.
    Unfinished,
}

pub(crate) fn status(recorded: &Recorded, seen: &Seen, needs: Needs) -> Status {
    if recorded.daemon != Some(seen.daemon.as_str()) {
        return Status::Elsewhere;
    }
    if !recorded.ready {
        return Status::Unfinished;
    }
    if recorded.network.is_none() || recorded.network != seen.network.as_deref() {
        return Status::Stopped;
    }
    let down = |service: &Service| !seen.running.iter().any(|name| name == service.name());
    let on_purpose = |service: &Service| *service == Service::Lsp && recorded.lsp_stopped;
    let needed = match needs {
        Needs::Intact => &SERVICES[..],
        Needs::Services(services) => services,
    };
    if needed.iter().any(|s| down(s) && !on_purpose(s)) {
        Status::Stopped
    } else if matches!(needs, Needs::Services(_)) && needed.iter().any(down) {
        Status::LspStopped
    } else {
        Status::Running
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const RECORDED: Recorded = Recorded {
        daemon: Some("ours"),
        lsp_stopped: false,
        network: Some("slot"),
        ready: true,
    };
    const LSP_STOPPED: Recorded = Recorded {
        lsp_stopped: true,
        ..RECORDED
    };
    const ALL: [&str; 4] = ["bitcoind", "esplora", "lsp", "payer"];
    const NO_LSP: [&str; 3] = ["bitcoind", "esplora", "payer"];
    const BITCOIND: Needs = Needs::Services(&[Service::Bitcoind]);
    const WHOLE: Needs = Needs::Services(&SERVICES);

    fn seen(network: Option<&str>, running: &[&str]) -> Seen {
        Seen {
            daemon: "ours".to_string(),
            network: network.map(str::to_string),
            running: running.iter().map(ToString::to_string).collect(),
        }
    }

    fn on_slot(recorded: &Recorded, running: &[&str], needs: Needs) -> Status {
        status(recorded, &seen(Some("slot"), running), needs)
    }

    #[test]
    fn a_network_runs_while_every_stateful_service_does() {
        for needs in [Needs::Intact, WHOLE] {
            assert_eq!(on_slot(&RECORDED, &ALL, needs), Status::Running);
            for running in [&[][..], &ALL[1..], &["rgs", "miner"]] {
                assert_eq!(
                    on_slot(&RECORDED, running, needs),
                    Status::Stopped,
                    "{running:?} {needs:?}"
                );
            }
        }
    }

    #[test]
    fn an_lsp_stopped_on_purpose_leaves_the_network_intact() {
        assert_eq!(
            on_slot(&LSP_STOPPED, &NO_LSP, Needs::Intact),
            Status::Running
        );
        assert_eq!(on_slot(&LSP_STOPPED, &NO_LSP, BITCOIND), Status::Running);
        for needs in [&[Service::Lsp][..], &SERVICES] {
            assert_eq!(
                on_slot(&LSP_STOPPED, &NO_LSP, Needs::Services(needs)),
                Status::LspStopped,
                "{needs:?}"
            );
        }
    }

    #[test]
    fn an_lsp_that_stopped_by_itself_stops_the_network() {
        for needs in [Needs::Intact, WHOLE] {
            assert_eq!(on_slot(&RECORDED, &NO_LSP, needs), Status::Stopped);
        }
    }

    #[test]
    fn a_command_needs_only_its_own_services() {
        assert_eq!(on_slot(&RECORDED, &["bitcoind"], BITCOIND), Status::Running);
    }

    #[test]
    fn a_stopped_bitcoind_stops_it_even_with_the_lsp_stopped_on_purpose() {
        for needs in [Needs::Intact, BITCOIND] {
            assert_eq!(
                on_slot(&LSP_STOPPED, &["esplora", "payer"], needs),
                Status::Stopped,
                "{needs:?}"
            );
        }
    }

    #[test]
    fn a_crash_outranks_a_stop_on_purpose() {
        assert_eq!(
            on_slot(&LSP_STOPPED, &["bitcoind", "esplora"], WHOLE),
            Status::Stopped
        );
    }

    #[test]
    fn an_lsp_recorded_as_stopped_but_running_is_used() {
        assert_eq!(on_slot(&LSP_STOPPED, &ALL, WHOLE), Status::Running);
    }

    #[test]
    fn a_slot_that_is_not_its_own_stops_it() {
        for network in [None, Some("another's")] {
            assert_eq!(
                status(&RECORDED, &seen(network, &ALL), BITCOIND),
                Status::Stopped,
                "{network:?}"
            );
        }
        let unrecorded = Recorded {
            network: None,
            ..RECORDED
        };
        assert_eq!(
            status(&unrecorded, &seen(None, &ALL), Needs::Intact),
            Status::Stopped
        );
    }

    #[test]
    fn an_unfinished_net_up_is_not_stopped() {
        let unfinished = Recorded {
            ready: false,
            ..RECORDED
        };
        assert_eq!(on_slot(&unfinished, &[], BITCOIND), Status::Unfinished);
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
                    status(&recorded, &seen(None, &[]), Needs::Intact),
                    Status::Elsewhere,
                    "{recorded:?}"
                );
            }
        }
    }
}
