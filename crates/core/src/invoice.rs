//! Spec 01, Invoices and sends:
//! - an invoice is open until it is paid or it expires;
//! - when the wallet's clock says one has expired;
//! - the text of an invoice's QR code, and of an on-chain address's.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use bitcoin::{Address, Denomination};

use crate::amount::{Msat, NonZeroSat};

/// The text an invoice's QR code carries: the BIP 321 URI `bitcoin:?lightning=` and `bolt11`,
/// an invoice's BOLT11 text as served, in uppercase (spec 01, Invoices and sends).
#[must_use]
pub fn receive_qr(bolt11: &str) -> String {
    format!("bitcoin:?lightning={}", bolt11.to_ascii_uppercase())
}

/// The text an on-chain address's QR code carries: the BIP 321 URI `bitcoin:` and `address`,
/// uppercase if it is segwit, with `amount`, if any, as `amount=` in decimal BTC (spec 01,
/// Invoices and sends).
#[must_use]
pub fn address_qr(address: &Address, amount: Option<NonZeroSat>) -> String {
    let uri = address.to_qr_uri();
    match amount {
        None => uri,
        Some(NonZeroSat(sat)) => {
            let btc = bitcoin::Amount::from_sat(sat.get()).to_string_in(Denomination::Bitcoin);
            format!("{uri}?amount={btc}")
        }
    }
}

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

/// Whether an invoice that ends at `deadline` is short of its own expiry at `now`, which comes
/// before that end. Both count from the Unix epoch.
pub fn unexpired(deadline: Duration, now: Duration) -> bool {
    now.saturating_add(LATE_CLAIM) <= deadline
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
            deadline
                .saturating_sub(now)
                .saturating_add(Duration::from_millis(1))
                .min(WAKE_CAP)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::future::ready;
    use std::num::NonZeroU64;
    use std::pin::pin;
    use std::str::FromStr;
    use std::task::{Context, Poll, Waker};

    use bitcoin::address::{KnownHrp, NetworkUnchecked};
    use bitcoin::hashes::Hash as _;
    use bitcoin::{Network, PubkeyHash, ScriptHash, WitnessProgram, WitnessVersion};
    use bitcoin_payment_instructions::amount::Amount;
    use bitcoin_payment_instructions::hrn_resolution::{
        HrnResolutionFuture, HrnResolver, HumanReadableName, LNURLResolutionFuture,
    };
    use bitcoin_payment_instructions::{
        PaymentInstructions, PaymentMethod, PossiblyResolvedPaymentMethod,
    };
    use proptest::prelude::*;

    use super::*;

    struct NoNames;

    impl HrnResolver for NoNames {
        fn resolve_hrn<'a>(&'a self, _: &'a HumanReadableName) -> HrnResolutionFuture<'a> {
            Box::pin(ready(Err("no names")))
        }

        fn resolve_lnurl<'a>(&'a self, _: &'a str) -> HrnResolutionFuture<'a> {
            Box::pin(ready(Err("no LNURL")))
        }

        fn resolve_lnurl_to_invoice(
            &self,
            _: String,
            _: Amount,
            _: [u8; 32],
        ) -> LNURLResolutionFuture<'_> {
            Box::pin(ready(Err("no LNURL")))
        }
    }

    /// The on-chain address and amount in millisatoshis that a BIP 321 parser reads in `uri`.
    fn read_back(uri: &str, network: Network) -> (bitcoin::Address, Option<u64>) {
        let parsing = pin!(PaymentInstructions::parse(uri, network, &NoNames, false));
        let Poll::Ready(parsed) = parsing.poll(&mut Context::from_waker(Waker::noop())) else {
            panic!("parsing {uri} did not finish");
        };
        let (methods, amount): (Vec<PaymentMethod>, _) = match parsed.unwrap() {
            PaymentInstructions::ConfigurableAmount(configurable) => (
                configurable
                    .methods()
                    .map(|method| match method {
                        PossiblyResolvedPaymentMethod::LNURLPay { .. } => panic!("LNURL in {uri}"),
                        PossiblyResolvedPaymentMethod::Resolved(method) => method.clone(),
                    })
                    .collect(),
                None,
            ),
            PaymentInstructions::FixedAmount(fixed) => (
                fixed.methods().to_vec(),
                fixed.onchain_payment_amount().map(|a| a.milli_sats()),
            ),
        };
        match methods.as_slice() {
            [PaymentMethod::OnChain(address)] => (address.clone(), amount),
            other => panic!("{uri} holds {other:?}"),
        }
    }

    fn address(text: &str) -> bitcoin::Address {
        bitcoin::Address::<NetworkUnchecked>::from_str(text)
            .unwrap()
            .assume_checked()
    }

    fn sats(amount: u64) -> NonZeroSat {
        NonZeroSat(NonZeroU64::new(amount).unwrap())
    }

    #[test]
    fn a_segwit_address_is_uppercase_in_its_qr_text() {
        for (text, expected) in [
            (
                "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080",
                "bitcoin:BCRT1QW508D6QEJXTDG4Y5R3ZARVARY0C5XW7KYGT080",
            ),
            (
                "tb1p0vztr8q25czuka5u4ta5pqu0h8dxkf72mam89cpg4tg40fm8wgmqp3gv99",
                "bitcoin:TB1P0VZTR8Q25CZUKA5U4TA5PQU0H8DXKF72MAM89CPG4TG40FM8WGMQP3GV99",
            ),
        ] {
            assert_eq!(address_qr(&address(text), None), expected);
        }
    }

    #[test]
    fn a_base58_address_is_unchanged_in_its_qr_text() {
        for text in [
            "mipcBbFg9gMiCh81Kj8tqqdgoZub1ZJRfn",
            "2MzQwSSnBHWHqSAqtTVQ6v47XtaisrJa1Vc",
        ] {
            assert_eq!(address_qr(&address(text), None), format!("bitcoin:{text}"));
        }
    }

    #[test]
    fn an_address_qr_texts_amount_is_in_decimal_btc() {
        let base58 = "mipcBbFg9gMiCh81Kj8tqqdgoZub1ZJRfn";
        for (amount, btc) in [
            (1, "0.00000001"),
            (50_000, "0.0005"),
            (100_000_000, "1"),
            (2_100_000_000_000_000, "21000000"),
        ] {
            assert_eq!(
                address_qr(&address(base58), Some(sats(amount))),
                format!("bitcoin:{base58}?amount={btc}")
            );
        }
    }

    fn any_address() -> impl Strategy<Value = (bitcoin::Address, Network)> {
        let network = prop_oneof![Just(Network::Regtest), Just(Network::Signet)];
        (network, 0..5_u8, any::<[u8; 32]>()).prop_map(|(network, kind, bytes)| {
            let short: [u8; 20] = std::array::from_fn(|i| bytes[i]);
            let witness = |version, program: &[u8]| {
                let program = WitnessProgram::new(version, program).unwrap();
                bitcoin::Address::from_witness_program(program, KnownHrp::from(network))
            };
            let address = match kind {
                0 => bitcoin::Address::p2pkh(PubkeyHash::from_byte_array(short), network),
                1 => bitcoin::Address::p2sh_from_hash(ScriptHash::from_byte_array(short), network),
                2 => witness(WitnessVersion::V0, &short),
                3 => witness(WitnessVersion::V0, &bytes),
                _ => witness(WitnessVersion::V1, &bytes),
            };
            (address, network)
        })
    }

    proptest! {
        #[test]
        fn an_address_qr_text_reads_back_as_its_address_and_amount(
            (address, network) in any_address(),
            amount in proptest::option::of(1..=2_100_000_000_000_000_u64),
        ) {
            let text = address_qr(&address, amount.and_then(NonZeroU64::new).map(NonZeroSat));
            prop_assert_eq!(
                read_back(&text, network),
                (address, amount.map(|sat| sat * 1_000))
            );
        }
    }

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
    fn an_invoice_is_unexpired_through_its_expiry() {
        let ends = deadline(secs(100)).unwrap();
        assert!(unexpired(ends, secs(99)));
        assert!(unexpired(ends, secs(100)));
        assert!(!unexpired(ends, secs(101)));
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

    #[test]
    fn the_wallet_sleeps_the_cap_toward_the_latest_deadline_there_is() {
        let mut deadlines = Deadlines::default();
        deadlines.add('a', Duration::MAX);
        assert_eq!(deadlines.wait(Duration::ZERO), Some(WAKE_CAP));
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

    const NANO: Duration = Duration::from_nanos(1);

    /// Half the time a few nanoseconds or seconds apart; else either end of a `Duration`, or any.
    fn time() -> impl Strategy<Value = Duration> {
        prop_oneof![
            4 => (0..400_u64, 0..2_u32).prop_map(|(secs, nanos)| Duration::new(secs, nanos)),
            1 => Just(Duration::ZERO),
            1 => Just(Duration::MAX),
            2 => any::<Duration>(),
        ]
    }

    fn any_paid() -> impl Strategy<Value = Paid> {
        any::<(u64, u64)>().prop_map(|(received, withheld)| Paid {
            received: Msat(received),
            withheld: Msat(withheld),
        })
    }

    /// An expiry and a clock reading, often at, just before or just after its deadline.
    fn expiry_and_now() -> impl Strategy<Value = (Option<Duration>, Duration)> {
        let near = proptest::option::of(-1_i8..=1);
        (proptest::option::of(time()), time(), near).prop_map(|(expires_at, now, near)| {
            let at = expires_at.and_then(|expires_at| expires_at.checked_add(LATE_CLAIM));
            let nudged = at.zip(near).and_then(|(at, by)| match by {
                ..0 => at.checked_sub(NANO),
                0 => Some(at),
                1.. => at.checked_add(NANO),
            });
            (expires_at, nudged.unwrap_or(now))
        })
    }

    /// An expiry's deadline in nanoseconds, if a `Duration` holds it.
    fn deadline_nanos(expires_at: Duration) -> Option<u128> {
        let at = expires_at.as_nanos() + LATE_CLAIM.as_nanos();
        (at <= Duration::MAX.as_nanos()).then_some(at)
    }

    /// How long the wallet sleeps at `now` toward `deadline`, in nanoseconds.
    fn sleep_nanos(deadline: Duration, now: Duration) -> u128 {
        let wake = deadline.as_nanos().saturating_sub(now.as_nanos()) + 1_000_000;
        wake.min(WAKE_CAP.as_nanos())
    }

    proptest! {
        #[test]
        fn an_invoice_ends_paid_once_claimed_else_expired_once_past_its_deadline(
            (expires_at, now) in expiry_and_now(),
            paid in proptest::option::of(any_paid()),
        ) {
            let past = expires_at
                .and_then(deadline_nanos)
                .is_some_and(|at| now.as_nanos() > at);
            let expected = match (paid, past) {
                (None, false) => InvoiceState::Open,
                (None, true) => InvoiceState::Expired,
                (Some(paid), _) => InvoiceState::Paid(paid),
            };
            prop_assert_eq!(state(expires_at, now, paid), expected);
        }

        #[test]
        fn an_invoice_that_ended_stays_ended_as_the_clock_runs(
            expires_at in proptest::option::of(time()),
            since in time(),
            later in time(),
            paid in proptest::option::of(any_paid()),
        ) {
            let past = expires_at
                .and_then(|expires_at| expires_at.checked_add(LATE_CLAIM))
                .and_then(|deadline| deadline.checked_add(NANO));
            let (now, ended) = match (paid, past) {
                (None, None) => return Ok(()),
                (None, Some(past)) => (past.saturating_add(since), InvoiceState::Expired),
                (Some(paid), _) => (since, InvoiceState::Paid(paid)),
            };
            prop_assert_eq!(state(expires_at, now, paid), ended);
            prop_assert_eq!(state(expires_at, now.saturating_add(later), paid), ended);
        }

        #[test]
        fn a_deadline_is_four_hours_past_the_expiry_or_none_past_a_duration(
            expires_at in time(),
        ) {
            let expected = deadline_nanos(expires_at);
            prop_assert_eq!(deadline(expires_at).map(|at| at.as_nanos()), expected);
        }

        #[test]
        fn deadlines_hand_back_each_key_once_past_its_latest_and_sleep_to_the_next(
            changes in proptest::collection::vec(
                (0..6_u8, proptest::option::of(time())),
                0..12,
            ),
            now in time(),
        ) {
            let mut deadlines = Deadlines::default();
            let mut latest = BTreeMap::new();
            for (key, change) in changes {
                if let Some(at) = change {
                    deadlines.add(key, at);
                    latest.insert(key, at);
                } else {
                    deadlines.remove(key);
                    latest.remove(&key);
                }
            }
            let sleep = |latest: &BTreeMap<u8, Duration>| {
                latest.values().map(|&at| sleep_nanos(at, now)).min()
            };
            prop_assert_eq!(deadlines.wait(now).map(|wait| wait.as_nanos()), sleep(&latest));
            let mut due: Vec<_> = latest
                .iter()
                .filter(|&(_, &at)| now > at)
                .map(|(&key, &at)| (at, key))
                .collect();
            due.sort_unstable();
            let due: Vec<_> = due.into_iter().map(|(_, key)| key).collect();
            latest.retain(|key, _| !due.contains(key));
            prop_assert_eq!(deadlines.due(now), due);
            prop_assert_eq!(deadlines.due(now), Vec::<u8>::new());
            prop_assert_eq!(deadlines.wait(now).map(|wait| wait.as_nanos()), sleep(&latest));
        }
    }
}
