//! Spec 01, Invoices and sends: an invoice is open until it is paid or it expires, and when
//! the wallet's clock says one has expired.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use crate::amount::Msat;

/// How long an invoice stays payable when its maker names no expiry, in seconds.
pub const DEFAULT_EXPIRY_SECS: u32 = 3_600;

/// A claimed payment to an invoice.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Paid {
    pub received: Msat,
    /// What the LSP kept for the channel it opened.
    pub withheld: Msat,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InvoiceState {
    Expired,
    Open,
    Paid(Paid),
}

/// How long past an invoice's expiry LDK may still claim a payment to it: the two hours it
/// adds, and two more for the block-header time it counts from running ahead of the clock.
pub const LATE_CLAIM: Duration = Duration::from_hours(4);

/// The state, at `now`, of an invoice expiring at `expires_at` (never, if `None`), given its
/// claimed payment; both times since the Unix epoch. It is expired only once no payment to it
/// can still be claimed, so that end, like paid, is final.
pub fn state(expires_at: Option<Duration>, now: Duration, paid: Option<Paid>) -> InvoiceState {
    let ended = expires_at
        .and_then(deadline)
        .is_some_and(|deadline| now > deadline);
    match (paid, ended) {
        (None, false) => InvoiceState::Open,
        (None, true) => InvoiceState::Expired,
        (Some(paid), _) => InvoiceState::Paid(paid),
    }
}

/// When an invoice expiring at `expires_at` ends if unpaid, since the Unix epoch: once no
/// payment to it can be claimed.
pub fn deadline(expires_at: Duration) -> Option<Duration> {
    expires_at.checked_add(LATE_CLAIM)
}

/// The longest the wallet sleeps before it reads its clock again, as a monotonic timer does
/// not run while the machine is suspended.
pub const WAKE_CAP: Duration = Duration::from_secs(60);

/// The open invoices' deadlines, by a key naming each, and which have passed.
#[derive(Clone, Debug)]
pub struct Deadlines<K> {
    by_key: BTreeMap<K, Duration>,
    by_time: BTreeSet<(Duration, K)>,
}

impl<K> Default for Deadlines<K> {
    fn default() -> Self {
        Self {
            by_key: BTreeMap::new(),
            by_time: BTreeSet::new(),
        }
    }
}

impl<K: Copy + Ord> Deadlines<K> {
    /// Watches `key` until `deadline`, replacing any deadline it had.
    pub fn add(&mut self, key: K, deadline: Duration) {
        self.remove(key);
        self.by_key.insert(key, deadline);
        self.by_time.insert((deadline, key));
    }

    /// Stops watching `key`, which ended otherwise.
    pub fn remove(&mut self, key: K) {
        if let Some(deadline) = self.by_key.remove(&key) {
            self.by_time.remove(&(deadline, key));
        }
    }

    /// The keys whose deadline has passed at `now`, in deadline order, which it stops watching.
    pub fn due(&mut self, now: Duration) -> Vec<K> {
        let due: Vec<K> = self
            .by_time
            .iter()
            .take_while(|(deadline, _)| now > *deadline)
            .map(|&(_, key)| key)
            .collect();
        for &key in &due {
            self.remove(key);
        }
        due
    }

    /// How long from `now` to sleep before looking again: to the next deadline, at most
    /// [`WAKE_CAP`]; `None` with none to watch.
    pub fn wait(&self, now: Duration) -> Option<Duration> {
        self.by_time.first().map(|&(deadline, _)| {
            // Due once past it, so wake just after.
            (deadline.saturating_sub(now) + Duration::from_millis(1)).min(WAKE_CAP)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_invoice_is_due_only_once_its_deadline_has_passed_and_only_once() {
        let mut deadlines = Deadlines::default();
        deadlines.add('a', secs(100));
        deadlines.add('b', secs(50));
        assert_eq!(deadlines.due(secs(50)), Vec::<char>::new());
        assert_eq!(deadlines.due(secs(101)), ['b', 'a']);
        assert_eq!(deadlines.due(secs(200)), Vec::<char>::new());
    }

    #[test]
    fn an_invoice_that_ended_otherwise_is_never_due() {
        let mut deadlines = Deadlines::default();
        deadlines.add('a', secs(100));
        deadlines.remove('a');
        assert_eq!(deadlines.due(secs(200)), Vec::<char>::new());
        assert_eq!(deadlines.wait(secs(0)), None);
    }

    #[test]
    fn a_new_deadline_for_an_invoice_replaces_its_old_one() {
        let mut deadlines = Deadlines::default();
        deadlines.add('a', secs(100));
        deadlines.add('a', secs(300));
        assert_eq!(deadlines.due(secs(200)), Vec::<char>::new());
        assert_eq!(deadlines.due(secs(301)), ['a']);
    }

    #[test]
    fn the_wallet_sleeps_to_the_next_deadline_but_never_past_the_cap() {
        let mut deadlines = Deadlines::default();
        assert_eq!(deadlines.wait(secs(0)), None);
        deadlines.add('a', secs(30));
        assert_eq!(
            deadlines.wait(secs(0)),
            Some(secs(30) + Duration::from_millis(1))
        );
        deadlines.add('b', secs(3_600));
        assert_eq!(deadlines.wait(secs(40)), Some(Duration::from_millis(1)));
        deadlines.remove('a');
        assert_eq!(deadlines.wait(secs(40)), Some(WAKE_CAP));
    }

    const PAID: Paid = Paid {
        received: Msat(49_000_000),
        withheld: Msat(1_000_000),
    };

    fn secs(secs: u64) -> Duration {
        Duration::from_secs(secs)
    }

    #[test]
    fn an_invoice_stays_open_past_its_expiry_while_ldk_may_still_claim_a_payment() {
        let late = LATE_CLAIM.as_secs();
        assert_eq!(state(Some(secs(100)), secs(101), None), InvoiceState::Open);
        assert_eq!(
            state(Some(secs(100)), secs(100 + late), None),
            InvoiceState::Open
        );
        assert_eq!(
            state(Some(secs(100)), secs(101 + late), None),
            InvoiceState::Expired
        );
    }

    #[test]
    fn a_claimed_payment_ends_it_paid_even_once_its_expiry_has_passed() {
        assert_eq!(
            state(Some(secs(100)), secs(50), Some(PAID)),
            InvoiceState::Paid(PAID)
        );
        assert_eq!(
            state(Some(secs(100)), secs(500), Some(PAID)),
            InvoiceState::Paid(PAID)
        );
    }

    #[test]
    fn an_invoice_whose_expiry_overflows_never_expires() {
        assert_eq!(state(None, secs(u64::MAX), None), InvoiceState::Open);
    }
}
