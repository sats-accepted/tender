//! The harness for spec 00's flows runs at most [`CAP`] projects at once, across every session
//! on the machine: each holds a network `tender-regtest-slot-K`, which Docker creates for one
//! caller only.

use std::io::{self, Write};
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};

use crate::{Error, Kind, now};

/// Docker's address pools are finite and shared with other work on the machine.
pub const CAP: usize = 12;
const WAIT: Duration = Duration::from_secs(600);
const POLL: Duration = Duration::from_secs(1);

/// A slot network this process created, and so holds.
#[derive(Debug)]
pub(crate) struct Slot {
    name: String,
    id: String,
}

impl Slot {
    /// Takes the first free slot, waiting while all are held or Docker's pools are spent.
    pub(crate) fn take(kind: Kind) -> Result<Self, Error> {
        let deadline = Instant::now() + WAIT;
        let mut told = false;
        loop {
            let mut refused = String::new();
            for index in 0..CAP {
                let name = format!("tender-regtest-slot-{index}");
                match create(&name, kind) {
                    Ok(id) => return Ok(Self { name, id }),
                    Err(Error::Failed { stderr, .. }) if unavailable(&stderr) => refused = stderr,
                    Err(error) => return Err(error),
                }
            }
            if Instant::now() >= deadline {
                return Err(Error::NoSlot {
                    cap: CAP,
                    waited: WAIT,
                    refused,
                });
            }
            if !told {
                told = true;
                // Past libtest's capture, which holds eprintln! until a test fails: a queued run looks hung.
                let _ = writeln!(
                    io::stderr(),
                    "waiting for one of {CAP} slots, all held or Docker's pools spent; \
                     just e2e-clean frees a killed run's"
                );
            }
            thread::sleep(POLL);
        }
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    /// The network's ID, which tells it from a later one of the same name.
    pub(crate) fn id(&self) -> &str {
        &self.id
    }

    /// Keeps the slot past this process, for a person's project.
    pub(crate) fn keep(self) {
        std::mem::forget(self);
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        let removed = Command::new("docker")
            .args(["network", "rm", &self.id])
            .output();
        if !removed.is_ok_and(|output| output.status.success()) {
            let _ = writeln!(
                io::stderr(),
                "removing slot {} failed; just e2e-clean removes it once nothing holds it",
                self.name
            );
        }
    }
}

/// Creates the slot, stamped as it is taken so e2e-clean's grace starts now, and gives its ID.
fn create(name: &str, kind: Kind) -> Result<String, Error> {
    let args = [
        "network".to_string(),
        "create".to_string(),
        "--label".to_string(),
        format!("tender.regtest={}", kind.label()),
        "--label".to_string(),
        format!("tender.regtest.started={}", now()),
        name.to_string(),
    ];
    crate::run(
        Command::new("docker").args(&args),
        &format!("docker {}", args.join(" ")),
    )
    .map(|id| id.trim().to_string())
}

/// Whether docker refused because the slot is held or every address pool is in use.
fn unavailable(stderr: &str) -> bool {
    stderr.contains("already exists") || stderr.contains("fully subnetted")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_held_slot_or_spent_pools_mean_wait() {
        let held =
            "Error response from daemon: network with name tender-regtest-slot-0 already exists";
        let spent =
            "Error response from daemon: all predefined address pools have been fully subnetted";
        assert!(unavailable(held));
        assert!(unavailable(spent));
        assert!(!unavailable("permission denied"));
    }
}
