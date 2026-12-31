//! Spec 03, The balance: when this process handed each send to the node, in memory only.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use tender_core::outgoing::StuckSendAfter;
use tender_ldk_engine::lightning_types::payment::PaymentHash;

/// One clock per hand-off, oldest first. A payment hash has several if it was tried again.
type Clocks = Vec<(PaymentHash, Instant)>;

/// Starts a clock at `now`, which no clock may be later than, and drops each at least `after` old.
fn start(clocks: &mut Clocks, payment_hash: PaymentHash, now: Instant, after: Duration) {
    clocks.retain(|(_, at)| now.saturating_duration_since(*at) < after);
    clocks.push((payment_hash, now));
}

/// Drops the clock of the one hand-off started at `at`, if it is still there.
fn refuse(clocks: &mut Clocks, payment_hash: PaymentHash, at: Instant) {
    if let Some(refused) = clocks.iter().position(|clock| *clock == (payment_hash, at)) {
        clocks.remove(refused);
    }
}

/// How long before `now` the latest hand-off of each send was.
fn ages(clocks: &Clocks, now: Instant) -> BTreeMap<PaymentHash, Duration> {
    // Oldest first, so the latest clock of a hash is the one the map keeps.
    clocks
        .iter()
        .map(|(hash, at)| (*hash, now.saturating_duration_since(*at)))
        .collect()
}

#[derive(Clone)]
pub(crate) struct HandOffs {
    after: StuckSendAfter,
    clocks: Arc<Mutex<Clocks>>,
}

impl HandOffs {
    pub(crate) fn new(after: StuckSendAfter) -> Self {
        Self {
            after,
            clocks: Arc::default(),
        }
    }

    pub(crate) const fn stuck_after(&self) -> StuckSendAfter {
        self.after
    }

    /// Gives the node a send with `send`, keeping its clock unless the node refuses it.
    pub(crate) fn hand_over<T, E>(
        &self,
        payment_hash: PaymentHash,
        send: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        // Before the send: one in flight with no clock looks like one from before a restart.
        let at = self.with_clocks(|clocks| {
            let now = Instant::now();
            start(clocks, payment_hash, now, self.after.0);
            now
        });
        send().inspect_err(|_| self.with_clocks(|clocks| refuse(clocks, payment_hash, at)))
    }

    /// How long ago each send still remembered was last handed over.
    pub(crate) fn ages(&self) -> BTreeMap<PaymentHash, Duration> {
        self.with_clocks(|clocks| ages(clocks, Instant::now()))
    }

    fn with_clocks<T>(&self, f: impl FnOnce(&mut Clocks) -> T) -> T {
        f(&mut self.clocks.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AFTER: Duration = Duration::from_secs(60);
    const HASH: PaymentHash = PaymentHash([1; 32]);

    #[test]
    fn a_clock_is_dropped_only_once_it_is_as_old_as_a_stuck_send() {
        let first = Instant::now();
        let hash = |byte| PaymentHash([byte; 32]);
        let mut clocks = Clocks::new();
        start(&mut clocks, hash(1), first, AFTER);
        let second = first + AFTER / 2;
        start(&mut clocks, hash(2), second, AFTER);
        assert_eq!(clocks, [(hash(1), first), (hash(2), second)]);
        let third = first + AFTER;
        start(&mut clocks, hash(3), third, AFTER);
        assert_eq!(clocks, [(hash(2), second), (hash(3), third)]);
    }

    #[test]
    fn a_failed_send_tried_again_has_its_new_attempts_age() {
        let first = Instant::now();
        let again = first + AFTER / 2;
        let mut clocks = Clocks::new();
        start(&mut clocks, HASH, first, AFTER);
        start(&mut clocks, HASH, again, AFTER);
        let now = again + AFTER / 4;
        assert_eq!(ages(&clocks, now), BTreeMap::from([(HASH, AFTER / 4)]));
    }

    #[test]
    fn a_refused_send_tried_again_within_the_threshold_has_its_own_age() {
        let hand_offs = HandOffs::new(StuckSendAfter(AFTER));
        assert_eq!(
            hand_offs.hand_over(HASH, || Err::<(), _>("refused")),
            Err("refused")
        );
        assert_eq!(hand_offs.ages(), BTreeMap::new());
        let again = Instant::now();
        assert_eq!(hand_offs.hand_over(HASH, || Ok::<_, ()>(())), Ok(()));
        let age = hand_offs.ages()[&HASH];
        assert!(age <= again.elapsed(), "{age:?}");
    }

    #[test]
    fn of_two_hand_offs_at_once_the_accepted_one_keeps_its_own_clock() {
        let first = Instant::now();
        let second = first + AFTER / 4;
        for (accepted, refused) in [(first, second), (second, first)] {
            let mut clocks = Clocks::new();
            start(&mut clocks, HASH, first, AFTER);
            start(&mut clocks, HASH, second, AFTER);
            refuse(&mut clocks, HASH, refused);
            assert_eq!(clocks, [(HASH, accepted)]);
        }
    }

    #[test]
    fn a_send_has_its_clock_before_the_node_is_given_it() {
        let hand_offs = HandOffs::new(StuckSendAfter(AFTER));
        let during = hand_offs.hand_over(HASH, || Ok::<_, ()>(hand_offs.ages()));
        assert_eq!(during.unwrap().into_keys().collect::<Vec<_>>(), [HASH]);
    }
}
