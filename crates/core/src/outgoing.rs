//! Spec 03, The balance: which sends in flight on an open channel are an `outgoing` part, and
//! which only set `uncounted`.

use std::time::Duration;

use crate::amount::Msat;

/// How long a send is in flight before it is shown as stuck, 60 s by default (spec 03, The
/// balance).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct StuckSendAfter(pub Duration);

impl Default for StuckSendAfter {
    fn default() -> Self {
        Self(Duration::from_secs(60))
    }
}

/// What the node's record says of a send whose HTLCs a channel lists.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SendStatus {
    Pending,
    /// The payee has the preimage, so every HTLC still in flight is the payee's.
    Succeeded,
    /// Failed, missing or unreadable, though a channel still lists an HTLC of the send's.
    Unclear,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HtlcState {
    /// Out of the channel's capacity, and neither fulfilled nor failed back.
    InFlight,
    /// Fulfilled, back in the channel's capacity, or a forward, which is no send of the wallet's.
    Settled,
    /// A state this LDK does not name.
    Unreadable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Htlc {
    pub amount: Msat,
    pub timeout_height: u32,
    pub state: HtlcState,
}

/// A send, by the HTLCs open channels list for it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SendInFlight<Ph> {
    pub payment_hash: Ph,
    pub status: SendStatus,
    /// How long ago the wallet handed it to the node; `None` where it does not remember.
    pub age: Option<Duration>,
    pub htlcs: Vec<Htlc>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Stuck<Ph> {
    pub(crate) payment_hash: Ph,
    pub(crate) amount: Msat,
    /// The last of its HTLCs' expiries.
    pub(crate) timeout_height: u32,
}

/// The stuck sends, and whether any HTLC is left out for not being understood.
pub(crate) struct Outgoing<Ph> {
    pub(crate) stuck: Vec<Stuck<Ph>>,
    pub(crate) uncounted: bool,
}

pub(crate) fn outgoing<Ph>(
    sends: impl IntoIterator<Item = SendInFlight<Ph>>,
    StuckSendAfter(after): StuckSendAfter,
) -> Outgoing<Ph> {
    let none = Outgoing {
        stuck: Vec::new(),
        uncounted: false,
    };
    sends.into_iter().fold(none, |mut outgoing, send| {
        let has = |state| send.htlcs.iter().any(|htlc| htlc.state == state);
        outgoing.uncounted |= match send.status {
            SendStatus::Pending => has(HtlcState::Unreadable),
            SendStatus::Succeeded => false,
            SendStatus::Unclear => has(HtlcState::InFlight) || has(HtlcState::Unreadable),
        };
        let stuck = send.status == SendStatus::Pending && send.age.is_none_or(|age| age >= after);
        let in_flight = send
            .htlcs
            .iter()
            .filter(|htlc| stuck && htlc.state == HtlcState::InFlight)
            .map(|htlc| (htlc.amount.0, htlc.timeout_height))
            .reduce(|(sum, last), (amount, height)| (sum.saturating_add(amount), last.max(height)));
        if let Some((amount, timeout_height)) = in_flight {
            outgoing.stuck.push(Stuck {
                payment_hash: send.payment_hash,
                amount: Msat(amount),
                timeout_height,
            });
        }
        outgoing
    })
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    const AFTER: Duration = Duration::from_secs(60);

    fn htlc(state: HtlcState, msat: u64, timeout_height: u32) -> Htlc {
        Htlc {
            amount: Msat(msat),
            timeout_height,
            state,
        }
    }

    fn send(status: SendStatus, age: Option<Duration>, htlcs: Vec<Htlc>) -> SendInFlight<u8> {
        SendInFlight {
            payment_hash: 7,
            status,
            age,
            htlcs,
        }
    }

    fn found(sends: Vec<SendInFlight<u8>>) -> (Vec<Stuck<u8>>, bool) {
        let outgoing = outgoing(sends, StuckSendAfter(AFTER));
        (outgoing.stuck, outgoing.uncounted)
    }

    fn stuck(msat: u64, timeout_height: u32) -> Stuck<u8> {
        Stuck {
            payment_hash: 7,
            amount: Msat(msat),
            timeout_height,
        }
    }

    #[test]
    fn a_pending_send_is_stuck_from_the_threshold_on_or_where_its_age_is_unknown() {
        let aged = |age| {
            found(vec![send(
                SendStatus::Pending,
                age,
                vec![htlc(HtlcState::InFlight, 5_000, 200)],
            )])
        };
        assert_eq!(aged(Some(Duration::ZERO)), (vec![], false));
        assert_eq!(aged(Some(Duration::from_millis(59_999))), (vec![], false));
        for age in [Some(AFTER), Some(2 * AFTER), None] {
            assert_eq!(aged(age), (vec![stuck(5_000, 200)], false), "{age:?}");
        }
    }

    #[test]
    fn a_stuck_sends_htlcs_in_flight_sum_into_one_part_that_times_out_with_the_last() {
        assert_eq!(
            found(vec![send(
                SendStatus::Pending,
                None,
                vec![
                    htlc(HtlcState::InFlight, 5_000, 210),
                    htlc(HtlcState::Settled, 90_000, 900),
                    htlc(HtlcState::InFlight, 7_000, 200),
                ],
            )]),
            (vec![stuck(12_000, 210)], false)
        );
    }

    #[test]
    fn a_part_in_flight_of_a_send_that_succeeded_is_the_payees() {
        assert_eq!(
            found(vec![send(
                SendStatus::Succeeded,
                None,
                vec![
                    htlc(HtlcState::Settled, 5_000, 200),
                    htlc(HtlcState::InFlight, 7_000, 200),
                ],
            )]),
            (vec![], false)
        );
    }

    #[test]
    fn a_part_in_flight_of_a_send_not_known_pending_is_uncounted_at_any_age() {
        for age in [Some(Duration::ZERO), Some(AFTER), None] {
            let of = |state| {
                found(vec![send(
                    SendStatus::Unclear,
                    age,
                    vec![htlc(state, 5_000, 200)],
                )])
            };
            assert_eq!(of(HtlcState::InFlight), (vec![], true), "{age:?}");
            assert_eq!(of(HtlcState::Settled), (vec![], false), "{age:?}");
        }
    }

    #[test]
    fn a_state_ldk_does_not_name_is_uncounted_beside_the_parts_it_does() {
        assert_eq!(
            found(vec![send(
                SendStatus::Pending,
                None,
                vec![
                    htlc(HtlcState::InFlight, 5_000, 200),
                    htlc(HtlcState::Unreadable, 7_000, 300),
                ],
            )]),
            (vec![stuck(5_000, 200)], true)
        );
    }

    fn any_send() -> impl Strategy<Value = SendInFlight<u8>> {
        (
            any::<u8>(),
            prop_oneof![
                Just(SendStatus::Pending),
                Just(SendStatus::Succeeded),
                Just(SendStatus::Unclear),
            ],
            proptest::option::of((0..=120_u64).prop_map(Duration::from_secs)),
            proptest::collection::vec(
                (
                    prop_oneof![
                        Just(HtlcState::InFlight),
                        Just(HtlcState::Settled),
                        Just(HtlcState::Unreadable),
                    ],
                    1..=1_000_u64,
                    100..=300_u32,
                )
                    .prop_map(|(state, msat, height)| htlc(state, msat, height)),
                0..4,
            ),
        )
            .prop_map(|(payment_hash, status, age, htlcs)| SendInFlight {
                payment_hash,
                status,
                age,
                htlcs,
            })
    }

    proptest! {
        /// Each HTLC is counted, settled, the payee's, too recent, or flagged; none is dropped in
        /// silence.
        #[test]
        fn an_htlc_counts_only_in_flight_on_a_stuck_send_and_an_unclear_one_is_flagged(
            sends in proptest::collection::vec(any_send(), 0..6),
        ) {
            let counts = |send: &SendInFlight<u8>, htlc: &Htlc| {
                send.status == SendStatus::Pending
                    && send.age.is_none_or(|age| age >= AFTER)
                    && htlc.state == HtlcState::InFlight
            };
            let unclear = |send: &SendInFlight<u8>, htlc: &Htlc| match htlc.state {
                HtlcState::InFlight => send.status == SendStatus::Unclear,
                HtlcState::Settled => false,
                HtlcState::Unreadable => send.status != SendStatus::Succeeded,
            };
            let expected: u64 = sends
                .iter()
                .flat_map(|send| send.htlcs.iter().filter(|htlc| counts(send, htlc)))
                .map(|htlc| htlc.amount.0)
                .sum();
            let flagged = sends
                .iter()
                .any(|send| send.htlcs.iter().any(|htlc| unclear(send, htlc)));
            let (stuck, uncounted) = found(sends);
            prop_assert_eq!(stuck.iter().map(|send| send.amount.0).sum::<u64>(), expected);
            prop_assert_eq!(uncounted, flagged);
        }
    }
}
