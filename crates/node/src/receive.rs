//! Spec 00, Liquidity: a receive over the channel when it has room, and otherwise through
//! LSPS2, refused before any invoice exists when no quote of the LSP's fits it and the user's
//! limit.

use std::collections::HashMap;
use std::time::Duration;

use ldk_node::lightning::ln::channelmanager::PaymentId;
use ldk_node::lightning_invoice::{
    Bolt11Invoice, Bolt11InvoiceDescription, CreationError, Description,
};
use ldk_node::lightning_types::payment::PaymentHash;
use ldk_node::liquidity::LSPS2Offer;
use ldk_node::payment::{PaymentDetails, PaymentDirection, PaymentKind, PaymentStatus};
use ldk_node::{Node, NodeError};
use tender_core::amount::{Msat, Ppm};
use tender_core::error::ErrorKind;
use tender_core::fee_limit::MaxLiquidityFee;
use tender_core::invoice::{Paid, deadline};
use tender_core::quote::{PaymentSizes, Quote, Refusal, ToSelfDelaySupport, choose};
use tender_core::to_self_delay::ToSelfDelay;
use tokio::task::JoinError;

use tender_core::receive::{self, Inbound, Route, route};

use crate::invoices::{self, PaymentIds};
use crate::store::StoreError;
use crate::{Channels, Wallet};

/// How often a buy is tried, each time with fresh quotes, while the LSP does not answer or
/// refuses: LDK Node's count for the quotes it chooses itself.
const BUY_ATTEMPTS: usize = 3;

#[derive(Debug, thiserror::Error)]
pub enum ReceiveError {
    #[error("the receive amount is zero")]
    AmountZero,
    #[error("making an invoice for {amount} over the channel")]
    ChannelInvoice {
        amount: Msat,
        #[source]
        source: NodeError,
    },
    #[error("the description {description:?} does not fit in an invoice")]
    Description {
        description: String,
        #[source]
        source: CreationError,
    },
    #[error("making an invoice for {amount}")]
    Invoice {
        amount: Msat,
        #[source]
        source: NodeError,
    },
    #[error("buying inbound liquidity for {amount} from the LSP")]
    Liquidity {
        amount: Msat,
        #[source]
        source: NodeError,
    },
    #[error("buying inbound liquidity for {amount} from the LSP: the LSP is unreachable")]
    LspUnavailable {
        amount: Msat,
        #[source]
        source: NodeError,
    },
    #[error("making an invoice for {amount}: the node is not running")]
    NotRunning {
        amount: Msat,
        #[source]
        source: NodeError,
    },
    #[error("no quote of the LSP's fits a receive of {amount}")]
    Quote {
        amount: Msat,
        #[source]
        source: Refusal,
    },
    #[error("invoice {payment_hash} was made but not recorded")]
    Record {
        payment_hash: PaymentHash,
        #[source]
        source: StoreError,
    },
    #[error("making an invoice for {amount}: the runtime shut down")]
    Shutdown {
        amount: Msat,
        #[source]
        source: JoinError,
    },
    #[error("the channel to the LSP was not usable within {waited:?} to receive {amount}")]
    Unusable { amount: Msat, waited: Duration },
}

impl ReceiveError {
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::AmountZero
            | Self::Description { .. }
            | Self::Quote {
                source:
                    Refusal::AmountOutsideSizes { .. }
                    | Refusal::ExpiryTooLong { .. }
                    | Refusal::FeeOverLimit { .. }
                    | Refusal::ToSelfDelayTooHigh { .. },
                ..
            } => ErrorKind::Rule,
            Self::ChannelInvoice { .. } | Self::Invoice { .. } | Self::Record { .. } => {
                ErrorKind::Internal
            }
            Self::Liquidity { .. }
            | Self::LspUnavailable { .. }
            | Self::NotRunning { .. }
            | Self::Quote {
                source: Refusal::NoQuotes,
                ..
            }
            | Self::Shutdown { .. }
            | Self::Unusable { .. } => ErrorKind::Transient,
        }
    }
}

/// A payment the node's store records as claimed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Arrival {
    Claimed(Paid),
    /// Claimed, with no amount recorded.
    Unrecorded,
}

/// The arrival for `payment_hash` if `payment` is a claimed inbound BOLT11 payment for it.
pub(crate) fn arrival_of(payment: &PaymentDetails, payment_hash: PaymentHash) -> Option<Arrival> {
    match (&payment.kind, payment.direction, payment.status) {
        (
            PaymentKind::Bolt11 {
                hash,
                counterparty_skimmed_fee_msat,
                ..
            },
            PaymentDirection::Inbound,
            PaymentStatus::Succeeded,
        ) if *hash == payment_hash => Some(payment.amount_msat.map_or(
            Arrival::Unrecorded,
            // LDK Node records a fee of zero as none.
            |amount| {
                Arrival::Claimed(Paid {
                    received: Msat(amount),
                    withheld: Msat(counterparty_skimmed_fee_msat.unwrap_or(0)),
                })
            },
        )),
        _ => None,
    }
}

/// The payment hashes the node's store records a claim for, mapped to their `PaymentId`.
pub(crate) fn claimed_ids(payments: &[PaymentDetails]) -> HashMap<PaymentHash, PaymentId> {
    payments
        .iter()
        .filter_map(
            |payment| match (&payment.kind, payment.direction, payment.status) {
                (
                    PaymentKind::Bolt11 { hash, .. },
                    PaymentDirection::Inbound,
                    PaymentStatus::Succeeded,
                ) => Some((*hash, payment.id)),
                _ => None,
            },
        )
        .collect()
}

/// Probes `cached` and the legacy fallback ID via `get_payment`, returning a claimed arrival.
pub(crate) fn probe_arrival(
    payment_hash: PaymentHash,
    cached: Option<PaymentId>,
    mut get_payment: impl FnMut(&PaymentId) -> Result<Option<PaymentDetails>, NodeError>,
) -> Result<Option<(Arrival, PaymentId)>, NodeError> {
    // Legacy inbound BOLT11 fallback ID in LDK Node (src/event.rs:1159-1184 at c3eb0b6).
    let legacy_id = PaymentId(payment_hash.0);
    let probes = [cached, (cached != Some(legacy_id)).then_some(legacy_id)];
    for id in probes.into_iter().flatten() {
        if let Some(payment) = get_payment(&id)?
            && let Some(arrived) = arrival_of(&payment, payment_hash)
        {
            return Ok(Some((arrived, payment.id)));
        }
    }
    Ok(None)
}

/// Finds a claimed arrival by probing `cached` and the legacy ID, then scanning pages.
fn find_arrival_with<T>(
    payment_hash: PaymentHash,
    cached: Option<PaymentId>,
    get_payment: impl FnMut(&PaymentId) -> Result<Option<PaymentDetails>, NodeError>,
    mut list_page: impl FnMut(Option<T>) -> Result<(Vec<PaymentDetails>, Option<T>), NodeError>,
) -> Result<Option<(Arrival, PaymentId)>, NodeError> {
    if let Some(found) = probe_arrival(payment_hash, cached, get_payment)? {
        return Ok(Some(found));
    }
    let mut token = None;
    loop {
        let (page, next) = list_page(token)?;
        if let Some((arrived, id)) = page
            .iter()
            .find_map(|payment| arrival_of(payment, payment_hash).map(|found| (found, payment.id)))
        {
            return Ok(Some((arrived, id)));
        }
        match next {
            Some(next_token) => token = Some(next_token),
            None => return Ok(None),
        }
    }
}

/// Finds a claimed arrival for `payment_hash`, caching any newly discovered ID; blocking.
pub(crate) fn find_arrival(
    node: &Node,
    payment_hash: PaymentHash,
    payment_ids: &PaymentIds,
) -> Result<Option<Arrival>, NodeError> {
    let cached = payment_ids.get(payment_hash);
    let found = find_arrival_with(
        payment_hash,
        cached,
        |id| node.payment(id),
        |token| {
            node.list_payments(token)
                .map(|page| (page.payments, page.next_page_token))
        },
    )?;
    Ok(found.map(|(arrived, id)| {
        if cached != Some(id) {
            payment_ids.insert(payment_hash, id);
        }
        arrived
    }))
}

/// Every payment in the store, across its pages.
pub(crate) fn payments(node: &Node) -> Result<Vec<PaymentDetails>, NodeError> {
    let mut payments = Vec::new();
    let mut token = None;
    loop {
        let page = node.list_payments(token)?;
        payments.extend(page.payments);
        match page.next_page_token {
            Some(next) => token = Some(next),
            None => return Ok(payments),
        }
    }
}

/// What `offer` asks, in the core's terms, or `None` when it expires too soon to back an invoice.
/// Its longest expiry is in whole minutes, so one a refusal names outlives the seconds a retry
/// takes when the LSP dates each quote from its request.
fn quote(offer: &LSPS2Offer, delay: ToSelfDelay) -> Option<Quote> {
    let params = &offer.opening_fee_params;
    let minutes = offer.max_invoice_expiry_secs()? / 60;
    let to_self_delay = if offer.allows_to_self_delay(delay.blocks()) {
        ToSelfDelaySupport::allowed()
    } else {
        ToSelfDelaySupport::too_high(delay, params.max_client_to_self_delay)?
    };
    (minutes > 0).then(|| Quote {
        min_fee: Msat(params.min_fee_msat),
        proportional: Ppm(params.proportional),
        sizes: PaymentSizes {
            min: Msat(params.min_payment_size_msat),
            max: Msat(params.max_payment_size_msat),
        },
        longest_expiry: Duration::from_mins(minutes),
        to_self_delay,
    })
}

/// Runs `buy` until it ends other than in a failed liquidity request, `BUY_ATTEMPTS` times at
/// most.
fn retried<T>(mut buy: impl FnMut() -> Result<T, ReceiveError>) -> Result<T, ReceiveError> {
    (1..BUY_ATTEMPTS).fold(buy(), |last, _| match last {
        Err(ReceiveError::Liquidity { .. }) => buy(),
        ended => ended,
    })
}

/// An invoice for `amount` on inbound capacity bought with the quote the core chooses.
fn bought(
    node: &Node,
    amount: Msat,
    description: &Bolt11InvoiceDescription,
    expiry_secs: u32,
    limit: MaxLiquidityFee,
    delay: ToSelfDelay,
) -> Result<Bolt11Invoice, ReceiveError> {
    let failed = |source| match source {
        NodeError::LiquidityRequestFailed => ReceiveError::Liquidity { amount, source },
        NodeError::LiquiditySourceUnavailable => ReceiveError::LspUnavailable { amount, source },
        NodeError::NotRunning => ReceiveError::NotRunning { amount, source },
        source => ReceiveError::Invoice { amount, source },
    };
    let expiry = Duration::from_secs(expiry_secs.into());
    let bolt11 = node.bolt11_payment();
    retried(|| {
        let offers = bolt11.lsps2_offers().map_err(failed)?;
        let offers = offers
            .into_iter()
            .filter_map(|offer| Some((quote(&offer, delay)?, offer)));
        let offer = choose(amount, expiry, limit, offers.collect())
            .map_err(|source| ReceiveError::Quote { amount, source })?;
        bolt11
            .receive_via_jit_channel_with_offer(amount.0, description, expiry_secs, offer)
            .map_err(failed)
    })
}

impl Wallet {
    /// An invoice for `amount`: over a channel with room for it, or else through a JIT
    /// channel bought only within the wallet's liquidity-fee limit. It is recorded in the data
    /// dir before it is returned.
    ///
    /// # Errors
    ///
    /// The amount is zero, the description is too long, the channel does not become usable, no
    /// quote of the LSP's fits the receive and the limit, buying the liquidity, making the
    /// invoice or recording it fails, or the runtime shuts down.
    pub async fn receive(
        &self,
        amount: Msat,
        description: &str,
        expiry_secs: u32,
    ) -> Result<Bolt11Invoice, ReceiveError> {
        receive::amount(amount).map_err(|_| ReceiveError::AmountZero)?;
        let description = Description::new(description.to_string())
            .map(Bolt11InvoiceDescription::Direct)
            .map_err(|source| ReceiveError::Description {
                description: description.to_string(),
                source,
            })?;
        // A channel that does not come back is refused, not replaced by a second one.
        let shutdown = |source| ReceiveError::Shutdown { amount, source };
        let channels = match self.channels().await.map_err(shutdown)? {
            Channels::None => Vec::new(),
            Channels::Unusable { waited } => return Err(ReceiveError::Unusable { amount, waited }),
            Channels::Usable { channels, .. } => channels,
        };
        let inbound: Vec<_> = channels
            .iter()
            .filter(|channel| channel.is_usable)
            // LDK knows the maximum once the peer has accepted the channel, before it is usable.
            .filter_map(|channel| {
                channel.inbound_htlc_maximum_msat.map(|maximum| Inbound {
                    room: Msat(channel.inbound_capacity_msat),
                    htlc_maximum: Msat(maximum),
                })
            })
            .collect();
        let route = route(amount, &inbound).map_err(|_| ReceiveError::AmountZero)?;
        let limit = self.max_liquidity_fee;
        let delay = self.our_to_self_delay;
        let store = self.store.clone();
        // Reserved before the blocking call so sending after recording never blocks or fails.
        let deadline_permit = self.events.reserve_deadline().await;
        self.blocking(move |node| {
            let invoice = match route {
                Route::Channel => node
                    .bolt11_payment()
                    .receive(amount.0, &description, expiry_secs)
                    .map_err(|source| match source {
                        NodeError::NotRunning => ReceiveError::NotRunning { amount, source },
                        source => ReceiveError::ChannelInvoice { amount, source },
                    }),
                Route::Lsps2 => bought(node, amount, &description, expiry_secs, limit, delay),
            }?;
            // In the same blocking call, so no dropped future leaves an invoice unrecorded or
            // unwatched.
            invoices::record(&store, &invoice).map_err(|source| ReceiveError::Record {
                payment_hash: invoice.payment_hash(),
                source,
            })?;
            // A loop that has ended leaves no permit and raises no event, which its end says.
            if let (Some(permit), Some(ends)) =
                (deadline_permit, invoice.expires_at().and_then(deadline))
            {
                permit.send(invoice.payment_hash(), ends);
            }
            Ok(invoice)
        })
        .await
        .map_err(shutdown)?
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use ldk_node::lightning::ln::channelmanager::PaymentId;
    use ldk_node::lightning_liquidity::lsps2::msgs::LSPS2OpeningFeeParams;

    use super::*;

    fn inbound(hash: [u8; 32], status: PaymentStatus, skimmed: Option<u64>) -> PaymentDetails {
        PaymentDetails {
            id: PaymentId([7; 32]),
            kind: PaymentKind::Bolt11 {
                hash: PaymentHash(hash),
                preimage: None,
                secret: None,
                counterparty_skimmed_fee_msat: skimmed,
            },
            amount_msat: Some(49_000_000),
            fee_paid_msat: None,
            direction: PaymentDirection::Inbound,
            status,
            latest_update_timestamp: 0,
        }
    }

    fn found_arrival(payments: &[PaymentDetails], payment_hash: PaymentHash) -> Option<Arrival> {
        find_arrival_with(
            payment_hash,
            None,
            |id| Ok(payments.iter().find(|p| p.id == *id).cloned()),
            |_: Option<()>| Ok((payments.to_vec(), None)),
        )
        .unwrap()
        .map(|(arrived, _)| arrived)
    }

    #[test]
    fn a_claimed_payment_is_received_with_the_fee_withheld() {
        let payments = [inbound([1; 32], PaymentStatus::Succeeded, Some(1_000_000))];
        let received = found_arrival(&payments, PaymentHash([1; 32]));
        let expected = Paid {
            received: Msat(49_000_000),
            withheld: Msat(1_000_000),
        };
        assert_eq!(received, Some(Arrival::Claimed(expected)));
    }

    #[test]
    fn no_skimmed_fee_is_none_withheld() {
        let payments = [inbound([1; 32], PaymentStatus::Succeeded, None)];
        let withheld = match found_arrival(&payments, PaymentHash([1; 32])) {
            Some(Arrival::Claimed(paid)) => Some(paid.withheld),
            _ => None,
        };
        assert_eq!(withheld, Some(Msat(0)));
    }

    #[test]
    fn a_payment_pending_or_failed_is_not_yet_received() {
        for status in [PaymentStatus::Pending, PaymentStatus::Failed] {
            assert!(
                found_arrival(&[inbound([1; 32], status, None)], PaymentHash([1; 32])).is_none()
            );
        }
    }

    #[test]
    fn a_retry_that_succeeded_is_received_past_a_failed_attempt() {
        let failed = inbound([1; 32], PaymentStatus::Failed, None);
        let paid = PaymentDetails {
            id: PaymentId([8; 32]),
            ..inbound([1; 32], PaymentStatus::Succeeded, None)
        };
        assert!(matches!(
            found_arrival(&[failed, paid], PaymentHash([1; 32])),
            Some(Arrival::Claimed(_))
        ));
    }

    #[test]
    fn a_hash_is_claimed_exactly_when_its_arrival_is_found() {
        let mut outbound = inbound([4; 32], PaymentStatus::Succeeded, None);
        outbound.direction = PaymentDirection::Outbound;
        let payments = [
            inbound([1; 32], PaymentStatus::Succeeded, Some(1)),
            inbound([2; 32], PaymentStatus::Pending, None),
            inbound([3; 32], PaymentStatus::Failed, None),
            outbound,
        ];
        let claimed = claimed_ids(&payments);
        for hash in [[1; 32], [2; 32], [3; 32], [4; 32], [5; 32]] {
            let hash = PaymentHash(hash);
            assert_eq!(
                claimed.contains_key(&hash),
                found_arrival(&payments, hash).is_some(),
                "{hash}"
            );
        }
    }

    #[test]
    fn find_arrival_cache_hit_skips_page_scan() {
        let hash = PaymentHash([1; 32]);
        let cached_id = PaymentId([9; 32]);
        let paid = PaymentDetails {
            id: cached_id,
            ..inbound(hash.0, PaymentStatus::Succeeded, Some(1_000_000))
        };
        let mut get_calls = Vec::new();
        let mut page_calls = 0_usize;
        let found = find_arrival_with(
            hash,
            Some(cached_id),
            |id| {
                get_calls.push(*id);
                Ok((*id == cached_id).then(|| paid.clone()))
            },
            |_: Option<usize>| {
                page_calls += 1;
                Ok((Vec::new(), None))
            },
        )
        .unwrap();
        assert_eq!(
            found,
            Some((
                Arrival::Claimed(Paid {
                    received: Msat(49_000_000),
                    withheld: Msat(1_000_000),
                }),
                cached_id,
            ))
        );
        assert_eq!(get_calls, [cached_id]);
        assert_eq!(page_calls, 0);
    }

    #[test]
    fn find_arrival_pre_event_race_probes_default_id_then_short_circuits_pages() {
        let hash = PaymentHash([1; 32]);
        let default_id = PaymentId(hash.0);
        let paid_default = PaymentDetails {
            id: default_id,
            ..inbound(hash.0, PaymentStatus::Succeeded, None)
        };
        let mut get_calls = Vec::new();
        let mut page_calls = 0_usize;
        let found = find_arrival_with(
            hash,
            None,
            |id| {
                get_calls.push(*id);
                Ok((*id == default_id).then(|| paid_default.clone()))
            },
            |_: Option<usize>| {
                page_calls += 1;
                Ok((Vec::new(), None))
            },
        )
        .unwrap();
        assert_eq!(found.map(|(_, id)| id), Some(default_id));
        assert_eq!(get_calls, [default_id]);
        assert_eq!(page_calls, 0);

        let other_id = PaymentId([9; 32]);
        let pages = [
            vec![inbound([2; 32], PaymentStatus::Succeeded, None)],
            vec![PaymentDetails {
                id: other_id,
                ..inbound(hash.0, PaymentStatus::Succeeded, None)
            }],
            vec![inbound([3; 32], PaymentStatus::Succeeded, None)],
        ];
        let mut get_calls = Vec::new();
        let mut page_calls = 0_usize;
        let found = find_arrival_with(
            hash,
            None,
            |id| {
                get_calls.push(*id);
                Ok(None)
            },
            |token: Option<usize>| {
                let idx = token.unwrap_or(0);
                page_calls += 1;
                let next = (idx + 1 < pages.len()).then_some(idx + 1);
                Ok((pages[idx].clone(), next))
            },
        )
        .unwrap();
        assert_eq!(found.map(|(_, id)| id), Some(other_id));
        assert_eq!(get_calls, [default_id]);
        assert_eq!(page_calls, 2);
    }

    #[test]
    fn a_payment_for_another_invoice_is_not_the_one() {
        let payments = [inbound([2; 32], PaymentStatus::Succeeded, None)];
        assert!(found_arrival(&payments, PaymentHash([1; 32])).is_none());
    }

    #[test]
    fn an_outbound_payment_is_not_the_one() {
        let mut payment = inbound([1; 32], PaymentStatus::Succeeded, None);
        payment.direction = PaymentDirection::Outbound;
        assert!(found_arrival(&[payment], PaymentHash([1; 32])).is_none());
    }

    fn offer(valid_until: &str) -> LSPS2Offer {
        LSPS2Offer {
            lsp_node_id: "02eec7245d6b7d2ccb30380bfbe2a3648cd7a942653f5aa340edcea1f283686619"
                .parse()
                .unwrap(),
            opening_fee_params: LSPS2OpeningFeeParams {
                min_fee_msat: 1,
                proportional: 2,
                valid_until: valid_until.parse().unwrap(),
                min_lifetime: 3,
                max_client_to_self_delay: 4,
                min_payment_size_msat: 5,
                max_payment_size_msat: 6,
                promise: String::new(),
            },
        }
    }

    #[test]
    fn an_offer_is_a_quote_whose_longest_expiry_is_whole_minutes() {
        let delay = ToSelfDelay::default();
        let quote = quote(&offer("2999-01-01T00:00:30Z"), delay).unwrap();
        assert_eq!(quote.longest_expiry.as_secs() % 60, 0);
        let expected = Quote {
            min_fee: Msat(1),
            proportional: Ppm(2),
            sizes: PaymentSizes {
                min: Msat(5),
                max: Msat(6),
            },
            longest_expiry: quote.longest_expiry,
            to_self_delay: ToSelfDelaySupport::too_high(delay, 4).unwrap(),
        };
        assert_eq!(quote, expected);
    }

    #[test]
    fn an_offers_to_self_delay_support_follows_ldk_nodes_check() {
        let delay = ToSelfDelay::default();
        let with_max = |max| {
            let mut offer = offer("2999-01-01T00:00:30Z");
            offer.opening_fee_params.max_client_to_self_delay = max;
            quote(&offer, delay).unwrap().to_self_delay
        };
        let blocks = u32::from(delay.blocks());
        assert_eq!(
            with_max(blocks - 1),
            ToSelfDelaySupport::too_high(delay, blocks - 1).unwrap()
        );
        assert_eq!(with_max(blocks), ToSelfDelaySupport::allowed());
        assert_eq!(with_max(blocks + 1), ToSelfDelaySupport::allowed());
    }

    #[test]
    fn an_offer_that_has_expired_is_no_quote() {
        assert_eq!(
            quote(&offer("2020-01-01T00:00:00Z"), ToSelfDelay::default()),
            None
        );
    }

    /// How a buy whose attempts end as `attempts` say ends, and how many it took.
    fn buy(attempts: Vec<Result<(), ReceiveError>>) -> (Result<(), ReceiveError>, usize) {
        let total = attempts.len();
        let mut attempts = attempts.into_iter();
        let ended = retried(|| attempts.next().unwrap());
        (ended, total - attempts.len())
    }

    fn unanswered() -> Result<(), ReceiveError> {
        Err(ReceiveError::Liquidity {
            amount: Msat(1_000),
            source: NodeError::LiquidityRequestFailed,
        })
    }

    #[test]
    fn a_buy_the_lsp_does_not_answer_is_tried_three_times() {
        let (ended, tries) = buy(vec![unanswered(), unanswered(), Ok(())]);
        assert!(ended.is_ok());
        assert_eq!(tries, 3);
        let (ended, tries) = buy(vec![unanswered(), unanswered(), unanswered(), Ok(())]);
        assert!(matches!(ended, Err(ReceiveError::Liquidity { .. })));
        assert_eq!(tries, 3);
    }

    #[test]
    fn a_refused_quote_is_not_retried() {
        let refused = Err(ReceiveError::Quote {
            amount: Msat(1_000),
            source: Refusal::NoQuotes,
        });
        let (ended, tries) = buy(vec![refused, Ok(())]);
        assert!(matches!(ended, Err(ReceiveError::Quote { .. })));
        assert_eq!(tries, 1);
    }

    #[test]
    fn each_receive_error_reports_its_kind() {
        let amount = Msat(1_000);
        let cases = [
            (ReceiveError::AmountZero, ErrorKind::Rule),
            (
                ReceiveError::ChannelInvoice {
                    amount,
                    source: NodeError::InvoiceCreationFailed,
                },
                ErrorKind::Internal,
            ),
            (
                ReceiveError::Description {
                    description: "x".repeat(700),
                    source: CreationError::DescriptionTooLong,
                },
                ErrorKind::Rule,
            ),
            (
                ReceiveError::Invoice {
                    amount,
                    source: NodeError::InvoiceCreationFailed,
                },
                ErrorKind::Internal,
            ),
            (
                ReceiveError::Liquidity {
                    amount,
                    source: NodeError::LiquidityRequestFailed,
                },
                ErrorKind::Transient,
            ),
            (
                ReceiveError::LspUnavailable {
                    amount,
                    source: NodeError::LiquiditySourceUnavailable,
                },
                ErrorKind::Transient,
            ),
            (
                ReceiveError::NotRunning {
                    amount,
                    source: NodeError::NotRunning,
                },
                ErrorKind::Transient,
            ),
            (
                ReceiveError::Record {
                    payment_hash: PaymentHash([1; 32]),
                    source: StoreError::Newer {
                        path: "/wallet/wallet.sqlite".to_string(),
                        found: 2,
                        known: 1,
                    },
                },
                ErrorKind::Internal,
            ),
            (
                ReceiveError::Shutdown {
                    amount,
                    source: crate::cancelled(),
                },
                ErrorKind::Transient,
            ),
            (
                ReceiveError::Unusable {
                    amount,
                    waited: Duration::from_secs(30),
                },
                ErrorKind::Transient,
            ),
        ];
        for (error, expected) in cases {
            assert_eq!(error.kind(), expected, "{error}");
        }
    }

    #[test]
    fn each_quote_refusal_reports_its_kind() {
        let refused = |source| ReceiveError::Quote {
            amount: Msat(1_000),
            source,
        };
        let cases = [
            (
                refused(Refusal::AmountOutsideSizes {
                    sizes: BTreeSet::new(),
                }),
                ErrorKind::Rule,
            ),
            (
                refused(Refusal::ExpiryTooLong {
                    expiry: Duration::from_secs(1),
                    longest: Duration::ZERO,
                }),
                ErrorKind::Rule,
            ),
            (
                refused(Refusal::FeeOverLimit {
                    fee: Msat(501),
                    limit: Msat(500),
                    sizes: BTreeSet::new(),
                }),
                ErrorKind::Rule,
            ),
            (refused(Refusal::NoQuotes), ErrorKind::Transient),
            (
                refused(Refusal::ToSelfDelayTooHigh {
                    delay: ToSelfDelay::default(),
                    max: 720,
                }),
                ErrorKind::Rule,
            ),
        ];
        for (error, expected) in cases {
            assert_eq!(error.kind(), expected, "{error}");
        }
    }
}
