//! Spec 00, Liquidity: a receive over the channel when it has room, and otherwise through
//! LSPS2, refused before any invoice exists when no quote of the LSP's fits it and the user's
//! limit.

use std::time::Duration;

use tender_core::amount::{Msat, Ppm};
use tender_core::error::ErrorKind;
use tender_core::fee_limit::MaxLiquidityFee;
use tender_core::invoice::Paid;
use tender_core::quote::{Chosen, PaymentSizes, Quote, Refusal, ToSelfDelaySupport, choose};
use tender_core::to_self_delay::ToSelfDelay;
use tender_ldk_engine::bitcoin::Txid;
use tender_ldk_engine::lightning_invoice::{
    Bolt11Invoice, Bolt11InvoiceDescription, CreationError, Description,
};
use tender_ldk_engine::lightning_types::payment::PaymentHash;
use tender_ldk_engine::liquidity::LSPS2Offer;
use tender_ldk_engine::payment::{
    InboundPaymentLookup, PaymentDetails, PaymentDirection, PaymentKind, PaymentStatus,
};
use tender_ldk_engine::{ChannelDetails, Node, NodeError};
use tokio::runtime::Handle;
use tokio::task::JoinError;

use tender_core::receive::{self, Inbound, Refused, Route, UnlockedSplice, route};

use crate::channels::closing;
use crate::invoices;
use crate::kv::{Capacity, KvError};
use crate::slot::{Buying, SpliceSlot};
use crate::splice_in::unlocked_splice;
use crate::{Channels, Wallet, joined};

/// How often a buy is tried, each time with fresh quotes, while the LSP does not answer or
/// refuses: LDK Node's count for the quotes it chooses itself.
const BUY_ATTEMPTS: usize = 3;

/// How long a receive waits for a splice of the wallet's to start, or for the buys that one is queued
/// behind; and a send on chain for the splice slot.
pub(crate) const SLOT_WAIT: Duration = Duration::from_secs(10);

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
        source: KvError,
    },
    #[error("making an invoice for {amount}: the runtime shut down")]
    Shutdown {
        amount: Msat,
        #[source]
        source: JoinError,
    },
    #[error(
        "a receive of {amount} needs inbound capacity, and a splice was still starting after {waited:?}"
    )]
    SpliceStarting { amount: Msat, waited: Duration },
    #[error("a receive of {amount} needs inbound capacity, which waits for {splice} to lock")]
    SpliceUnlocked {
        amount: Msat,
        splice: UnlockedSplice<Txid>,
    },
    #[error("the channel to the LSP was not usable within {waited:?} to receive {amount}")]
    Unusable { amount: Msat, waited: Duration },
}

/// An invoice `receive` made, and the most the LSP may withhold from its payment: the bought
/// quote's `opening_fee` through LSPS2 (spec 00, Fee limits), zero over a channel.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Receivable {
    pub invoice: Bolt11Invoice,
    pub lsp_fee: Msat,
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
            | Self::SpliceStarting { .. }
            | Self::Unusable { .. } => ErrorKind::Transient,
            Self::SpliceUnlocked { .. } => ErrorKind::State,
        }
    }
}

/// A payment the node's store records as claimed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Arrival {
    Claimed(Paid),
    /// Claimed, with no amount recorded.
    Unrecorded,
}

/// The arrival for `payment_hash` if `payment` is a claimed inbound BOLT11 payment for it.
fn arrival_of(payment: &PaymentDetails, payment_hash: PaymentHash) -> Option<Arrival> {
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

/// What `Node::inbound_payment_by_hash` found for an invoice, in the wallet's terms.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum LookupArrival {
    ClaimInProgress,
    Claimed(Paid),
    None,
    /// Claimed, with no amount recorded.
    Unrecorded,
}

/// Maps `Node::inbound_payment_by_hash`'s result for `payment_hash`.
pub(crate) fn arrival_from_lookup(
    lookup: InboundPaymentLookup,
    payment_hash: PaymentHash,
) -> LookupArrival {
    match lookup {
        InboundPaymentLookup::ClaimInProgress { .. } => LookupArrival::ClaimInProgress,
        InboundPaymentLookup::Claimed { details } => match arrival_of(&details, payment_hash) {
            None => LookupArrival::None,
            Some(Arrival::Claimed(paid)) => LookupArrival::Claimed(paid),
            Some(Arrival::Unrecorded) => LookupArrival::Unrecorded,
        },
        InboundPaymentLookup::None => LookupArrival::None,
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
fn retried<T>(buy: impl Fn() -> Result<T, ReceiveError>) -> Result<T, ReceiveError> {
    (1..BUY_ATTEMPTS).fold(buy(), |last, _| match last {
        Err(ReceiveError::Liquidity { .. }) => buy(),
        ended => ended,
    })
}

/// An invoice for `amount` on inbound capacity bought with the quote the core chooses, and that
/// quote's opening fee.
fn bought(
    node: &Node,
    amount: Msat,
    description: &Bolt11InvoiceDescription,
    expiry_secs: u32,
    limit: MaxLiquidityFee,
    delay: ToSelfDelay,
) -> Result<(Bolt11Invoice, Msat), ReceiveError> {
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
        let Chosen { offer, opening_fee } = choose(amount, expiry, limit, offers.collect())
            .map_err(|source| ReceiveError::Quote { amount, source })?;
        bolt11
            .receive_via_jit_channel_with_offer(amount.0, description, expiry_secs, offer)
            .map(|invoice| (invoice, opening_fee))
            .map_err(failed)
    })
}

/// The route for a receive of `amount` over the LSP's `channels`.
fn routed(amount: Msat, channels: &[ChannelDetails]) -> Result<Route, ReceiveError> {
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
    let unlocked = channels
        .iter()
        .filter(|channel| !closing(channel))
        .find_map(unlocked_splice);
    route(amount, &inbound, unlocked).map_err(|refused| match refused {
        Refused::AmountZero => ReceiveError::AmountZero,
        Refused::SpliceUnlocked(splice) => ReceiveError::SpliceUnlocked { amount, splice },
    })
}

/// [`routed`] over channels just listed, refused when there are some and none is usable.
fn routed_now(amount: Msat, channels: &[ChannelDetails]) -> Result<Route, ReceiveError> {
    if !channels.is_empty() && !channels.iter().any(|channel| channel.is_usable) {
        return Err(ReceiveError::Unusable {
            amount,
            waited: Duration::ZERO,
        });
    }
    routed(amount, channels)
}

/// The route for a receive of `amount` over `list`'s channels, and the splice slot when it needs
/// a buy, which is decided again once the slot is held; `wait` bounds the wait for it.
async fn route_held(
    runtime: &Handle,
    slot: &SpliceSlot,
    wait: Duration,
    amount: Msat,
    list: impl Fn() -> Vec<ChannelDetails>,
) -> Result<(Route, Option<Buying>), ReceiveError> {
    if routed_now(amount, &list())? == Route::Channel {
        return Ok((Route::Channel, None));
    }
    let waiting = {
        // The caller's task may be on no runtime, and a timer takes the current one's.
        let _entered = runtime.enter();
        tokio::time::timeout(wait, slot.buy())
    };
    let buying = waiting.await.map_err(|_| ReceiveError::SpliceStarting {
        amount,
        waited: wait,
    })?;
    Ok(match routed_now(amount, &list())? {
        Route::Channel => (Route::Channel, None),
        Route::Lsps2 => (Route::Lsps2, Some(buying)),
    })
}

impl Wallet {
    /// An invoice for `amount`, recorded in the wallet's store before it is returned; a JIT
    /// channel is bought only within the liquidity-fee limit, and [`Receivable`] has its fee.
    ///
    /// # Errors
    ///
    /// The amount is zero, the description is too long, the channel does not become usable, the
    /// receive needs inbound capacity while a splice of the wallet's is starting or unlocked, no
    /// quote of the LSP's fits the receive and the limit, buying the liquidity, making the
    /// invoice or recording it fails, or the runtime shuts down.
    pub async fn receive(
        &self,
        amount: Msat,
        description: &str,
        expiry_secs: u32,
    ) -> Result<Receivable, ReceiveError> {
        receive::amount(amount).map_err(|_| ReceiveError::AmountZero)?;
        let description = Description::new(description.to_string())
            .map(Bolt11InvoiceDescription::Direct)
            .map_err(|source| ReceiveError::Description {
                description: description.to_string(),
                source,
            })?;
        // A channel that does not come back is refused, not replaced by a second one.
        let shutdown = move |source| ReceiveError::Shutdown { amount, source };
        if let Channels::Unusable { waited } = self.channels().await.map_err(shutdown)? {
            return Err(ReceiveError::Unusable { amount, waited });
        }
        let limit = self.max_liquidity_fee;
        let delay = self.our_to_self_delay;
        let kv = self.kv.clone();
        let node = std::sync::Arc::clone(&self.node);
        let handle = self.runtime.clone();
        // Reserved before spawning so sending after recording never blocks or fails.
        let deadline_permit = self.events.reserve_deadline().await;
        // Awaited here and not in the task, so a caller gone while it waits buys nothing.
        let (route, buying) =
            route_held(&self.runtime, &self.splice_slot, SLOT_WAIT, amount, || {
                self.lsp_channels()
            })
            .await?;
        let capacity = Capacity::from(route);
        // Detached on the wallet's runtime so dropping the caller's future never leaves an
        // invoice created by LDK Node unrecorded or unwatched.
        let task = self.detached.spawn_tracked(&self.runtime, async move {
            let (invoice, lsp_fee) = joined(handle.spawn_blocking(move || {
                match route {
                    Route::Channel => node
                        .bolt11_payment()
                        .receive(amount.0, &description, expiry_secs)
                        .map(|invoice| (invoice, Msat(0)))
                        .map_err(|source| match source {
                            NodeError::NotRunning => ReceiveError::NotRunning { amount, source },
                            source => ReceiveError::ChannelInvoice { amount, source },
                        }),
                    Route::Lsps2 => bought(&node, amount, &description, expiry_secs, limit, delay),
                }
            }))
            .await
            .map_err(shutdown)??;
            let ends = invoices::record(&kv, &invoice, capacity)
                .await
                .map_err(|source| ReceiveError::Record {
                    payment_hash: invoice.payment_hash(),
                    source,
                })?;
            // A loop that has ended leaves no permit and raises no event, which its end says.
            if let (Some(permit), Some(ends)) = (deadline_permit, ends) {
                permit.send(invoice.payment_hash(), ends);
            }
            drop(buying);
            Ok(Receivable { invoice, lsp_fee })
        });
        joined(task).await.map_err(shutdown)?
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use proptest::prelude::*;
    use tender_ldk_engine::lightning::ln::channel_state::{
        ChannelShutdownState, SpliceCandidateStatus,
    };
    use tender_ldk_engine::lightning::ln::channelmanager::PaymentId;
    use tender_ldk_engine::lightning_liquidity::lsps2::msgs::LSPS2OpeningFeeParams;
    use tender_ldk_engine::lightning_liquidity::lsps2::utils::compute_opening_fee;

    use super::*;
    use crate::slot::Starts;
    use crate::splice_in::tests::{ours, splice, usable_channel};

    /// `usable_channel` with room for 500,000 msat.
    fn with_room() -> ChannelDetails {
        ChannelDetails {
            inbound_htlc_maximum_msat: Some(50_000_000),
            ..usable_channel()
        }
    }

    /// `with_room`, with the wallet's splice queued on it.
    fn splicing() -> ChannelDetails {
        ChannelDetails {
            splice_details: Some(splice(vec![ours(
                SpliceCandidateStatus::WaitingOnQuiescence,
            )])),
            ..with_room()
        }
    }

    /// Lists `first`, then `then`.
    fn in_turn(first: ChannelDetails, then: ChannelDetails) -> impl Fn() -> Vec<ChannelDetails> {
        let first = std::cell::Cell::new(Some(first));
        let then = std::cell::Cell::new(Some(then));
        move || {
            vec![
                first
                    .take()
                    .or_else(|| then.take())
                    .expect("listed at most twice"),
            ]
        }
    }

    fn on_a_runtime<F: Future>(run: impl FnOnce(Handle) -> F) -> F::Output {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(run(runtime.handle().clone()))
    }

    #[test]
    fn a_splice_on_a_closing_channel_refuses_no_receive() {
        let shutting_down = ChannelDetails {
            channel_shutdown_state: Some(ChannelShutdownState::ShutdownInitiated),
            is_usable: false,
            ..splicing()
        };
        let routed = |channel| routed(Msat(500_001), &[channel]);
        assert!(matches!(routed(shutting_down), Ok(Route::Lsps2)));
        assert!(matches!(
            routed(splicing()),
            Err(ReceiveError::SpliceUnlocked { .. })
        ));
    }

    #[test]
    fn a_receive_that_waited_for_the_driver_sees_the_splice_it_started() {
        on_a_runtime(|runtime| async move {
            let slot = SpliceSlot::default();
            let starting = Starts::new(slot.clone()).try_start().unwrap();
            let routed = route_held(
                &runtime,
                &slot,
                Duration::from_secs(60),
                Msat(500_001),
                in_turn(with_room(), splicing()),
            );
            let (routed, ()) = tokio::join!(routed, async {
                tokio::task::yield_now().await;
                drop(starting);
            });
            assert!(matches!(
                routed,
                Err(ReceiveError::SpliceUnlocked {
                    amount: Msat(500_001),
                    splice: UnlockedSplice::Negotiating,
                })
            ));
        });
    }

    #[test]
    fn a_receive_waits_no_longer_than_its_bound_for_a_splice_in_to_start() {
        on_a_runtime(|runtime| async move {
            let slot = SpliceSlot::default();
            let _starting = Starts::new(slot.clone()).try_start().unwrap();
            let wait = Duration::from_millis(1);
            let held =
                |amount| route_held(&runtime, &slot, wait, Msat(amount), || vec![with_room()]);
            let refused = held(500_001).await.unwrap_err();
            assert!(matches!(
                refused,
                ReceiveError::SpliceStarting { amount: Msat(500_001), waited } if waited == wait
            ));
            assert_eq!(refused.kind(), ErrorKind::Transient);
            assert!(matches!(held(500_000).await, Ok((Route::Channel, None))));
        });
    }

    #[test]
    fn a_receive_holds_the_slot_only_to_buy() {
        on_a_runtime(|runtime| async move {
            let slot = SpliceSlot::default();
            let mut starts = Starts::new(slot.clone());
            let wait = Duration::from_secs(60);
            let held = |after| {
                let list = in_turn(with_room(), after);
                route_held(&runtime, &slot, wait, Msat(500_001), list)
            };
            let bought = held(with_room()).await.unwrap();
            assert!(matches!(bought, (Route::Lsps2, Some(_))));
            assert!(starts.try_start().is_none());
            drop(bought);
            drop(starts.queued().await);

            let roomier = ChannelDetails {
                inbound_capacity_msat: 500_001,
                ..with_room()
            };
            let routed = held(roomier).await.unwrap();
            assert!(matches!(routed, (Route::Channel, None)));
            let unusable = ChannelDetails {
                is_usable: false,
                ..with_room()
            };
            assert!(matches!(
                held(unusable).await,
                Err(ReceiveError::Unusable { .. })
            ));
            assert!(starts.try_start().is_some());
        });
    }

    #[test]
    fn a_receive_refuses_a_channel_listed_offline() {
        on_a_runtime(|runtime| async move {
            let slot = SpliceSlot::default();
            // Held, so a receive that went on to buy would answer SpliceStarting.
            let _starting = Starts::new(slot.clone()).try_start().unwrap();
            let offline = ChannelDetails {
                is_usable: false,
                ..with_room()
            };
            let wait = Duration::from_millis(1);
            let routed = route_held(&runtime, &slot, wait, Msat(500_000), || {
                vec![offline.clone()]
            });
            assert!(matches!(
                routed.await,
                Err(ReceiveError::Unusable {
                    amount: Msat(500_000),
                    waited: Duration::ZERO,
                })
            ));
        });
    }

    #[test]
    fn a_receive_the_listed_channel_no_longer_has_room_for_buys() {
        on_a_runtime(|runtime| async move {
            let slot = SpliceSlot::default();
            let mut starts = Starts::new(slot.clone());
            let shrunk = ChannelDetails {
                inbound_capacity_msat: 499_999,
                ..with_room()
            };
            let wait = Duration::from_secs(60);
            let routed = route_held(&runtime, &slot, wait, Msat(500_000), || {
                vec![shrunk.clone()]
            })
            .await
            .unwrap();
            assert!(matches!(routed, (Route::Lsps2, Some(_))));
            assert!(starts.try_start().is_none());
        });
    }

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

    #[test]
    fn a_claimed_payment_is_received_with_the_fee_withheld() {
        let hash = PaymentHash([1; 32]);
        let received = arrival_from_lookup(
            InboundPaymentLookup::Claimed {
                details: inbound(hash.0, PaymentStatus::Succeeded, Some(1_000_000)),
            },
            hash,
        );
        let expected = Paid {
            received: Msat(49_000_000),
            withheld: Msat(1_000_000),
        };
        assert_eq!(received, LookupArrival::Claimed(expected));
    }

    #[test]
    fn no_skimmed_fee_is_none_withheld() {
        let hash = PaymentHash([1; 32]);
        let received = arrival_from_lookup(
            InboundPaymentLookup::Claimed {
                details: inbound(hash.0, PaymentStatus::Succeeded, None),
            },
            hash,
        );
        assert_eq!(
            received,
            LookupArrival::Claimed(Paid {
                received: Msat(49_000_000),
                withheld: Msat(0),
            })
        );
    }

    #[test]
    fn a_payment_in_progress_or_absent_maps_distinctly() {
        let hash = PaymentHash([1; 32]);
        assert_eq!(
            arrival_from_lookup(
                InboundPaymentLookup::ClaimInProgress {
                    payment_id: Some(PaymentId([9; 32])),
                },
                hash,
            ),
            LookupArrival::ClaimInProgress
        );
        assert_eq!(
            arrival_from_lookup(
                InboundPaymentLookup::ClaimInProgress { payment_id: None },
                hash,
            ),
            LookupArrival::ClaimInProgress
        );
        assert_eq!(
            arrival_from_lookup(InboundPaymentLookup::None, hash),
            LookupArrival::None
        );
    }

    #[test]
    fn a_claimed_payment_with_no_amount_is_unrecorded() {
        let hash = PaymentHash([1; 32]);
        let mut details = inbound(hash.0, PaymentStatus::Succeeded, None);
        details.amount_msat = None;
        assert_eq!(
            arrival_from_lookup(InboundPaymentLookup::Claimed { details }, hash),
            LookupArrival::Unrecorded
        );
    }

    #[test]
    fn a_payment_pending_or_failed_is_not_yet_received() {
        let hash = PaymentHash([1; 32]);
        for status in [PaymentStatus::Pending, PaymentStatus::Failed] {
            assert_eq!(
                arrival_from_lookup(
                    InboundPaymentLookup::Claimed {
                        details: inbound(hash.0, status, None),
                    },
                    hash
                ),
                LookupArrival::None
            );
        }
    }

    #[test]
    fn a_payment_for_another_invoice_is_not_the_one() {
        assert_eq!(
            arrival_from_lookup(
                InboundPaymentLookup::Claimed {
                    details: inbound([2; 32], PaymentStatus::Succeeded, None),
                },
                PaymentHash([1; 32])
            ),
            LookupArrival::None
        );
    }

    #[test]
    fn an_outbound_payment_is_not_the_one() {
        let mut details = inbound([1; 32], PaymentStatus::Succeeded, None);
        details.direction = PaymentDirection::Outbound;
        assert_eq!(
            arrival_from_lookup(
                InboundPaymentLookup::Claimed { details },
                PaymentHash([1; 32])
            ),
            LookupArrival::None
        );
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
        let attempts = std::cell::RefCell::new(attempts.into_iter());
        let ended = retried(|| attempts.borrow_mut().next().unwrap());
        (ended, total - attempts.borrow().len())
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
                    source: KvError::Io {
                        operation: Box::new(crate::kv::KvOperation::Write {
                            primary: "tender".to_string(),
                            secondary: "invoices".to_string(),
                            key: "01".repeat(32),
                        }),
                        source: std::io::Error::other("disk full"),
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

    #[test]
    fn a_receive_needing_inbound_is_refused_while_a_splice_out_is_unlocked() {
        use tender_core::balance::SignedSplice;
        use tender_ldk_engine::bitcoin::hashes::Hash as _;

        let txid = Txid::from_byte_array([0x99; 32]);
        let candidate = |status| tender_ldk_engine::SpliceCandidate {
            contribution: Some(tender_ldk_engine::SpliceContribution {
                parameters: tender_ldk_engine::SpliceParameters::Out { outputs: vec![] },
                estimated_fee_sats: 400,
                feerate_sat_per_kwu: 500,
                user_splice_id: Some(tender_ldk_engine::UserSpliceId(7)),
            }),
            status,
        };
        for (status, expected) in [
            (
                SpliceCandidateStatus::WaitingOnQuiescence,
                UnlockedSplice::Negotiating,
            ),
            (
                SpliceCandidateStatus::Negotiated {
                    txid,
                    new_channel_value_satoshis: 60_000,
                },
                UnlockedSplice::Signed(SignedSplice {
                    txid,
                    confirmations: 0,
                }),
            ),
        ] {
            let channel = ChannelDetails {
                inbound_capacity_msat: 50_000,
                inbound_htlc_maximum_msat: Some(50_000),
                splice_details: Some(splice(vec![candidate(status)])),
                ..usable_channel()
            };
            assert_eq!(
                routed(Msat(50_000), std::slice::from_ref(&channel)).unwrap(),
                Route::Channel
            );
            let refused = routed(Msat(50_001), &[channel]).unwrap_err();
            assert!(matches!(
                refused,
                ReceiveError::SpliceUnlocked { amount, splice }
                    if amount == Msat(50_001) && splice == expected
            ));
        }
    }

    fn any_rate() -> impl Strategy<Value = u32> {
        prop_oneof![0..50_000_u32, any::<u32>(), Just(0), Just(u32::MAX)]
    }

    /// An amount, the largest whose product with `rate` fits a `u64` and those past it included.
    fn any_amount(rate: u32) -> impl Strategy<Value = u64> {
        let fits = u64::MAX / u64::from(rate.max(1));
        prop_oneof![
            0..10_000_000_u64,
            0..=fits,
            any::<u64>(),
            Just(0),
            Just(fits),
            Just(u64::MAX),
        ]
    }

    proptest! {
        #[test]
        fn the_fee_a_receive_reports_is_the_fee_ldk_holds_the_lsp_to(
            (proportional, amount) in any_rate().prop_flat_map(|rate| (Just(rate), any_amount(rate))),
            min_fee in prop_oneof![0..1_000_000_u64, any::<u64>(), Just(0), Just(u64::MAX)],
        ) {
            let quote = Quote {
                min_fee: Msat(min_fee),
                proportional: Ppm(proportional),
                sizes: PaymentSizes { min: Msat(0), max: Msat(u64::MAX) },
                longest_expiry: Duration::from_hours(1),
                to_self_delay: ToSelfDelaySupport::allowed(),
            };
            let limit = MaxLiquidityFee { proportional: Ppm(1_000_000), total: None };
            let chosen = choose(Msat(amount), Duration::from_hours(1), limit, vec![(quote, ())]);
            // `compute_opening_fee` multiplies in `u64` (lightning-liquidity `utils.rs:58-65`) and
            // gives no fee where that overflows; LDK Node then buys nothing.
            if let Some(fee) = compute_opening_fee(amount, min_fee, proportional.into()) {
                match chosen {
                    Err(Refusal::FeeOverLimit { fee: refused, .. }) => {
                        prop_assert_eq!(refused, Msat(fee));
                    }
                    Ok(Chosen { opening_fee, .. }) => prop_assert_eq!(opening_fee, Msat(fee)),
                    other => prop_assert!(false, "{other:?}"),
                }
            }
        }
    }
}
