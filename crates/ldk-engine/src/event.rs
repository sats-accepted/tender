// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

use core::future::Future;
use core::pin::Pin;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt;
use std::ops::Deref;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use bitcoin::blockdata::locktime::absolute::LockTime;
use bitcoin::secp256k1::PublicKey;
use bitcoin::{Amount, FeeRate, OutPoint, ScriptBuf, Transaction, Txid};
use lightning::chain::chaininterface::FundingCandidate;
use lightning::chain::transaction::OutPoint as LdkOutPoint;
use lightning::events::bump_transaction::BumpTransactionEvent;
use lightning::events::PaidBolt12Invoice;
use lightning::events::{
    ClosureReason, Event as LdkEvent, FundingInfo, HTLCHandlingFailureType,
    InboundHTLCLocator as LdkInboundHtlcLocator,
    NegotiationFailureReason as LdkNegotiationFailureReason,
    OutboundHTLCLocator as LdkOutboundHtlcLocator, PaymentFailureReason, PaymentPurpose,
    ReplayEvent,
};
use lightning::ln::channel_state::{SpliceCandidateDetails, SpliceCandidateStatus};
use lightning::ln::channelmanager::{FailureCode, PaymentId, TrustedChannelFeatures};
use lightning::ln::funding::FundingContribution;
use lightning::ln::types::ChannelId;
use lightning::routing::gossip::NodeId;
use lightning::sign::{EntropySource, SpendableOutputDescriptor};
use lightning::util::config::{ChannelConfigOverrides, ChannelConfigUpdate};
use lightning::util::errors::APIError;
#[cfg(test)]
use lightning::util::ser::Writer;
use lightning::util::ser::{CollectionLength, Readable, Writeable};
use lightning::{
    impl_writeable_tlv_based, impl_writeable_tlv_based_enum,
    impl_writeable_tlv_based_enum_upgradable,
};
use lightning_liquidity::lsps2::utils::compute_opening_fee;
use lightning_types::payment::{PaymentHash, PaymentPreimage};
use lightning_types::string::UntrustedString;

use crate::config::{may_announce_channel, Config, PEER_RECONNECTION_INTERVAL};
use crate::connection::ConnectionManager;
use crate::data_store::{
    DataStoreReadError, DataStoreWriteGuard, KeepLeastRecentlyUsed, UpdatableObject,
};
use crate::fail_stop::{FailStopCell, FailStopOperation};
use crate::fee_estimator::ConfirmationTarget;
use crate::inbound_channel_policy::check_inbound_channel;
use crate::io::BatchKVStore;
use crate::liquidity::LiquiditySource;
use crate::logger::{log_debug, log_error, log_info, log_warn, LdkLogger, Logger};
use crate::payment::attempt::{
    bind_failure, bind_success, current_attempt, locate, FailureBinding, Located, SuccessBinding,
};
use crate::payment::hash_index::PaymentHashIndex;
use crate::payment::reservation::Reservations;
use crate::payment::store::{
    Channel, PaymentDetails, PaymentDetailsUpdate, PaymentDirection, PaymentKind, PaymentStatus,
    StoredPaymentDetails, TransactionType,
};
use crate::payment::PaymentMetadata;
use crate::runtime::Runtime;
use crate::splice_watch::{round_to_follow, SpliceWatch, Unsignable};
use crate::types::{
    ChainMonitor, CustomTlvRecord, KeysManager, OnionMessenger, PaymentStore, Sweeper,
    TombstoneStore, UserSpliceId, Wallet,
};
use crate::wallet::provenance::{ChannelOutputRole, ChannelTxFacts, FactsRecordOutcome};
use crate::wallet::{
    closed_channel_tracked_rounds, funding_candidates, tracked_splice_rounds, DiscardedFunding,
    HandOverGuard, OwnerError, SignedFundingRecord, SignedRoundError,
};
use crate::{
    apply_zero_conf_splice_min_depths, hex_utils, trusts_peer_0conf, ChannelManager, Error, Graph,
    PeerInfo, PeerStore, UserChannelId,
};

/// Identifies the channel and counterparty that a HTLC was processed with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HTLCLocator {
    /// The channel that the HTLC was sent or received on.
    pub channel_id: ChannelId,
    /// The amount, in milli-satoshis, of the HTLC that was sent or received, if known.
    ///
    /// This will be `None` for events serialized by LDK Node v0.7.0 and prior.
    pub amount_msat: Option<u64>,
    /// The `user_channel_id` for the channel.
    ///
    /// Will only be `None` for events serialized with LDK Node v0.3.0 or prior, or if the
    /// payment was settled via an on-chain transaction.
    pub user_channel_id: Option<UserChannelId>,
    /// The node id of the counterparty for this HTLC.
    ///
    /// This is only `None` for HTLCs received prior to LDK Node v0.5 or for events serialized by
    /// versions prior to v0.5.
    pub node_id: Option<PublicKey>,
}

impl_writeable_tlv_based!(HTLCLocator, {
    (1, channel_id, required),
    (3, user_channel_id, option),
    (5, node_id, option),
    (7, amount_msat, option),
});

impl From<LdkInboundHtlcLocator> for HTLCLocator {
    fn from(value: LdkInboundHtlcLocator) -> Self {
        HTLCLocator {
            channel_id: value.channel_id,
            amount_msat: value.amount_msat,
            user_channel_id: value.user_channel_id.map(|u| UserChannelId(u)),
            node_id: value.node_id,
        }
    }
}

impl From<LdkOutboundHtlcLocator> for HTLCLocator {
    fn from(value: LdkOutboundHtlcLocator) -> Self {
        HTLCLocator {
            channel_id: value.channel_id,
            amount_msat: value.amount_msat,
            user_channel_id: value.user_channel_id.map(|u| UserChannelId(u)),
            node_id: value.node_id,
        }
    }
}

/// The reason a channel splice failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpliceFailureReason {
    /// The reason was not available.
    Unknown,
    /// The peer disconnected during negotiation. The splice may be re-initiated once the peer
    /// reconnects.
    PeerDisconnected,
    /// The counterparty explicitly aborted the negotiation. Re-initiating with the same
    /// parameters is unlikely to succeed — consider adjusting them or waiting for the
    /// counterparty to initiate.
    CounterpartyAborted {
        /// The counterparty's abort message.
        ///
        /// This is counterparty-provided data. Use `Display` on [`UntrustedString`] for safe
        /// logging.
        msg: UntrustedString,
    },
    /// An error occurred during interactive transaction negotiation (e.g., the counterparty sent
    /// an invalid message). The negotiation was aborted.
    NegotiationError {
        /// A developer-readable error message.
        msg: String,
    },
    /// The funding contribution was invalid (e.g., insufficient balance for the splice amount).
    /// The splice may be re-initiated with adjusted parameters.
    ContributionInvalid,
    /// The negotiation was canceled by this node, which it does when it cannot sign the splice's
    /// funding transaction or LDK refuses the signed transaction.
    LocallyCanceled,
    /// The channel is closing, so the negotiation cannot continue. See [`Event::ChannelClosed`]
    /// for the closure reason.
    ChannelClosing,
    /// The contribution's feerate was too low to replace the splice's in-flight funding
    /// transaction. The fee bump may be re-initiated once feerates allow it.
    FeeRateTooLow,
    /// A fee bump could not be initiated (e.g., a prior splice funding transaction already
    /// confirmed). The channel remains operational.
    CannotInitiateRbf,
}

impl From<LdkNegotiationFailureReason> for SpliceFailureReason {
    fn from(reason: LdkNegotiationFailureReason) -> Self {
        match reason {
            LdkNegotiationFailureReason::Unknown => Self::Unknown,
            LdkNegotiationFailureReason::PeerDisconnected => Self::PeerDisconnected,
            LdkNegotiationFailureReason::CounterpartyAborted { msg } => {
                Self::CounterpartyAborted { msg }
            }
            LdkNegotiationFailureReason::NegotiationError { msg } => Self::NegotiationError { msg },
            LdkNegotiationFailureReason::ContributionInvalid => Self::ContributionInvalid,
            LdkNegotiationFailureReason::LocallyCanceled => Self::LocallyCanceled,
            LdkNegotiationFailureReason::ChannelClosing => Self::ChannelClosing,
            LdkNegotiationFailureReason::FeeRateTooLow => Self::FeeRateTooLow,
            LdkNegotiationFailureReason::CannotInitiateRbf => Self::CannotInitiateRbf,
        }
    }
}

impl_writeable_tlv_based_enum_upgradable!(SpliceFailureReason,
    (1, Unknown) => {},
    (3, PeerDisconnected) => {},
    (5, CounterpartyAborted) => {
        (1, msg, required),
    },
    (7, NegotiationError) => {
        (1, msg, required),
    },
    (9, ContributionInvalid) => {},
    (11, LocallyCanceled) => {},
    (13, ChannelClosing) => {},
    (15, FeeRateTooLow) => {},
    (17, CannotInitiateRbf) => {},
);

/// An output paid from a channel by a splice-out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpliceOutput {
    /// The amount paid to the output, in satoshis.
    pub amount_sats: u64,
    /// The script the output pays to.
    pub script_pubkey: ScriptBuf,
}

impl_writeable_tlv_based!(SpliceOutput, {
    (0, amount_sats, required),
    (2, script_pubkey, required),
});

/// What a splice does with this node's on-chain funds, as asked of the [`Node`] API call that
/// initiated it. A fee bump of a splice's funding transaction rebuilds the splice's contribution
/// at a higher feerate, so a bump describes the splice it bumps: the same outputs, or the same
/// amount, less what the higher fee takes from a splice-in of all available funds.
///
/// [`Node`]: crate::Node
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpliceParameters {
    /// Funds are added to the channel, via [`Node::splice_in`] or [`Node::splice_in_with_all`].
    ///
    /// [`Node::splice_in`]: crate::Node::splice_in
    /// [`Node::splice_in_with_all`]: crate::Node::splice_in_with_all
    In {
        /// The amount added to the channel, in satoshis, net of fees and change. This is what the
        /// splice's contribution adds, which can exceed the amount asked of [`Node::splice_in`] by
        /// what the wallet reserved for fees beyond the fee the splice pays. For
        /// [`Node::splice_in_with_all`], it is the amount the available funds resolved to.
        ///
        /// [`Node::splice_in`]: crate::Node::splice_in
        ///
        /// [`Node::splice_in_with_all`]: crate::Node::splice_in_with_all
        amount_sats: u64,
    },
    /// Funds are removed from the channel, via [`Node::splice_out`] or [`Node::splice_out_max`].
    ///
    /// [`Node::splice_out`]: crate::Node::splice_out
    /// [`Node::splice_out_max`]: crate::Node::splice_out_max
    Out {
        /// The outputs paid from the channel.
        outputs: Vec<SpliceOutput>,
    },
}

impl From<&FundingContribution> for SpliceParameters {
    /// A contribution adding to the channel is a splice-in, and one adding nothing is a splice-out:
    /// this node's splice-outs pay outputs from the channel balance, so they add nothing to it,
    /// whereas its splice-ins add to it and pay outputs only to this node's own wallet (the anchor
    /// reserve a splice-in of all available funds keeps back), which are not what the splice is
    /// for. One exception: a splice-out that [`Node::bump_channel_funding_fee`] funds from the
    /// on-chain wallet keeps in the channel any surplus left by dropping change, and is then
    /// reported as a splice-in of that surplus.
    ///
    /// [`Node::bump_channel_funding_fee`]: crate::Node::bump_channel_funding_fee
    fn from(contribution: &FundingContribution) -> Self {
        let value_added = contribution.value_added();
        if value_added > Amount::ZERO {
            Self::In {
                amount_sats: value_added.to_sat(),
            }
        } else {
            Self::Out {
                outputs: contribution
                    .outputs()
                    .iter()
                    .map(|o| SpliceOutput {
                        amount_sats: o.value.to_sat(),
                        script_pubkey: o.script_pubkey.clone(),
                    })
                    .collect(),
            }
        }
    }
}

impl_writeable_tlv_based_enum_upgradable!(SpliceParameters,
    (1, In) => {
        (1, amount_sats, required),
    },
    (3, Out) => {
        (1, outputs, required_vec),
    },
);

/// An event emitted by [`Node`], which should be handled by the user.
///
/// [`Node`]: [`crate::Node`]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A sent payment was successful.
    PaymentSuccessful {
        /// A local identifier used to track the payment.
        payment_id: PaymentId,
        /// The hash of the payment.
        payment_hash: PaymentHash,
        /// The preimage to the `payment_hash`.
        ///
        /// Note that this serves as a payment receipt.
        ///
        /// Will only be `None` for events serialized with LDK Node v0.4.2 or prior.
        payment_preimage: Option<PaymentPreimage>,
        /// The total fee which was spent at intermediate hops in this payment.
        fee_paid_msat: Option<u64>,
        /// The BOLT12 invoice that was paid.
        ///
        /// This is useful for proof of payment. A third party can verify that the payment was made
        /// by checking that the `payment_hash` in the invoice matches `sha256(payment_preimage)`.
        ///
        /// Will be `None` for non-BOLT12 payments.
        ///
        /// Note that static invoices (indicated by [`PaidBolt12Invoice::StaticInvoice`], used for
        /// async payments) do not support proof of payment as the payment hash is not derived
        /// from a preimage known only to the recipient.
        bolt12_invoice: Option<PaidBolt12Invoice>,
    },
    /// A sent payment has failed.
    PaymentFailed {
        /// A local identifier used to track the payment.
        payment_id: PaymentId,
        /// The hash of the payment.
        ///
        /// This will be `None` if the payment failed before receiving an invoice when paying a
        /// BOLT12 [`Offer`].
        ///
        /// [`Offer`]: lightning::offers::offer::Offer
        payment_hash: Option<PaymentHash>,
        /// The reason why the payment failed.
        ///
        /// This will be `None` for events serialized by LDK Node v0.2.1 and prior.
        reason: Option<PaymentFailureReason>,
    },
    /// A payment has been received.
    PaymentReceived {
        /// A local identifier used to track the payment.
        payment_id: PaymentId,
        /// The hash of the payment.
        payment_hash: PaymentHash,
        /// The value, in thousandths of a satoshi, that has been received.
        amount_msat: u64,
        /// Custom TLV records received on the payment
        custom_records: Vec<CustomTlvRecord>,
        /// The id of the claim behind this event, which tells apart repeat payments sharing a
        /// `payment_id`.
        ///
        /// This will be `None` for events queued before it was recorded.
        claim_id: Option<PaymentId>,
        /// The fee, in milli-satoshis, withheld by the counterparty when opening a channel for
        /// this payment.
        ///
        /// `Some(0)` when no fee was withheld on a live event; `None` only for legacy events
        /// decoded without this field.
        counterparty_skimmed_fee_msat: Option<u64>,
    },
    /// An inbound payment was failed back to the payer instead of being claimed.
    ///
    /// Emitted for each HTLC failed back. When LDK Node refuses a multi-part payment, the first
    /// part carries the reason and later parts report [`PaymentReceiveFailureReason::Other`].
    PaymentReceiveFailed {
        /// The hash of the payment.
        payment_hash: PaymentHash,
        /// Why the payment was failed back.
        reason: PaymentReceiveFailureReason,
    },
    /// A payment has been forwarded.
    PaymentForwarded {
        /// The set of incoming HTLCs that were forwarded to our node. Contains a single HTLC for
        /// source-routed payments, and may contain multiple HTLCs when we acted as a trampoline
        /// router.
        prev_htlcs: Vec<HTLCLocator>,
        /// The set of outgoing HTLCs forwarded by our node. Contains a single HTLC for regular
        /// source-routed payments, and may contain multiple HTLCs when we acted as a trampoline
        /// router.
        next_htlcs: Vec<HTLCLocator>,
        /// The total fee, in milli-satoshis, which was earned as a result of the payment.
        ///
        /// Note that if we force-closed the channel over which we forwarded an HTLC while the HTLC
        /// was pending, the amount the next hop claimed will have been rounded down to the nearest
        /// whole satoshi. Thus, the fee calculated here may be higher than expected as we still
        /// claimed the full value in millisatoshis from the source. In this case,
        /// `claim_from_onchain_tx` will be set.
        ///
        /// If the channel which sent us the payment has been force-closed, we will claim the funds
        /// via an on-chain transaction. In that case we do not yet know the on-chain transaction
        /// fees which we will spend and will instead set this to `None`.
        total_fee_earned_msat: Option<u64>,
        /// The share of the total fee, in milli-satoshis, which was withheld in addition to the
        /// forwarding fee.
        ///
        /// This will only be `Some` if we forwarded an intercepted HTLC with less than the
        /// expected amount. This means our counterparty accepted to receive less than the invoice
        /// amount.
        ///
        /// The caveat described above the `total_fee_earned_msat` field applies here as well.
        skimmed_fee_msat: Option<u64>,
        /// If this is `true`, the forwarded HTLC was claimed by our counterparty via an on-chain
        /// transaction.
        claim_from_onchain_tx: bool,
        /// The final amount forwarded, in milli-satoshis, after the fee is deducted.
        outbound_amount_forwarded_msat: u64,
    },
    /// A payment for a BOLT 11 invoice with a user-provided payment hash has been received.
    ///
    /// This needs to be manually claimed by supplying the correct preimage to [`claim_for_id`].
    ///
    /// If the provided parameters don't match the expectations or the preimage can't be
    /// retrieved in time, should be failed-back via [`fail_for_id`].
    ///
    /// For every payment, the caller must verify that `claimable_amount_msat` meets their
    /// expectations before claiming, including payments for invoices created before upgrading.
    ///
    /// Note claiming will necessarily fail after the `claim_deadline` has been reached.
    ///
    /// This event is only emitted for unknown BOLT 11 payments if
    /// [`Config::manually_handle_unknown_bolt11_payments`] is enabled. Enabling this may let any
    /// holder of a valid invoice generated by this node tie up inbound HTLC slots and grow the
    /// persisted event queue until the payment is claimed, failed, or times out.
    ///
    /// If the same payment hash is paid more than once, claiming each event accepts each
    /// payment. Unexpected duplicate or late payments should be failed back.
    ///
    /// Any `_for_hash` invoices created with LDK Node v0.7 or prior can still emit this event
    /// after upgrade and must be claimed or failed back regardless of the config setting.
    ///
    /// [`claim_for_id`]: crate::payment::Bolt11Payment::claim_for_id
    /// [`fail_for_id`]: crate::payment::Bolt11Payment::fail_for_id
    /// [`Config::manually_handle_unknown_bolt11_payments`]: crate::config::Config::manually_handle_unknown_bolt11_payments
    PaymentClaimable {
        /// A local identifier used to track the payment.
        payment_id: PaymentId,
        /// The hash of the payment.
        payment_hash: PaymentHash,
        /// The value, in thousandths of a satoshi, that is claimable.
        claimable_amount_msat: u64,
        /// The block height at which this payment will be failed back and will no longer be
        /// eligible for claiming.
        claim_deadline: Option<u32>,
        /// Custom TLV records attached to the payment
        custom_records: Vec<CustomTlvRecord>,
    },
    /// A channel has been created and is pending confirmation on-chain.
    ChannelPending {
        /// The `channel_id` of the channel.
        channel_id: ChannelId,
        /// The `user_channel_id` of the channel.
        user_channel_id: UserChannelId,
        /// The `temporary_channel_id` this channel used to be known by during channel establishment.
        former_temporary_channel_id: ChannelId,
        /// The `node_id` of the channel counterparty.
        counterparty_node_id: PublicKey,
        /// The outpoint of the channel's funding transaction.
        funding_txo: OutPoint,
    },
    /// A channel is ready to be used.
    ///
    /// This event is emitted when:
    /// - A new channel has been established and is ready for use
    /// - An existing channel has been spliced and is ready with the new funding output
    ChannelReady {
        /// The `channel_id` of the channel.
        channel_id: ChannelId,
        /// The `user_channel_id` of the channel.
        user_channel_id: UserChannelId,
        /// The `node_id` of the channel counterparty.
        ///
        /// This will be `None` for events serialized by LDK Node v0.1.0 and prior.
        counterparty_node_id: Option<PublicKey>,
        /// The outpoint of the channel's funding transaction.
        ///
        /// This represents the channel's current funding output, which may change when the
        /// channel is spliced. For spliced channels, this will contain the new funding output
        /// from the confirmed splice transaction.
        ///
        /// This will be `None` for events serialized by LDK Node v0.6.0 and prior.
        funding_txo: Option<OutPoint>,
    },
    /// A channel has been closed.
    ChannelClosed {
        /// The `channel_id` of the channel.
        channel_id: ChannelId,
        /// The `user_channel_id` of the channel.
        user_channel_id: UserChannelId,
        /// The `node_id` of the channel counterparty.
        counterparty_node_id: PublicKey,
        /// This will be `None` for events serialized by LDK Node v0.2.1 and prior.
        reason: Option<ClosureReason>,
        /// Upper bound on local balance in msats before close; `None` on legacy events.
        last_local_balance_msat: Option<u64>,
        /// Channel funding outpoint; `None` if closed before funding or on legacy events.
        channel_funding_txo: Option<OutPoint>,
    },
    /// A channel splice with local inputs or outputs has been negotiated and the funding
    /// transaction is pending confirmation on-chain.
    ///
    /// This event is not emitted when only the counterparty contributes to a splice.
    SpliceNegotiated {
        /// The `channel_id` of the channel.
        channel_id: ChannelId,
        /// The `user_channel_id` of the channel.
        user_channel_id: UserChannelId,
        /// The `node_id` of the channel counterparty.
        counterparty_node_id: PublicKey,
        /// The outpoint of the channel's splice funding transaction.
        new_funding_txo: OutPoint,
        /// The id given to the call that made our contribution to the splice, or that the LSPS2
        /// service gave its own splice.
        ///
        /// Will be `None` for a contribution that carries no id, for a channel written by a version
        /// that did not record our contribution, and for events serialized by versions that did
        /// not record it.
        user_splice_id: Option<UserSpliceId>,
    },
    /// A channel splice negotiation round with local inputs or outputs, or a fee bump of a
    /// splice's funding transaction, has failed.
    ///
    /// A failed fee bump leaves the splice it meant to bump unaffected; in particular, the
    /// splice's in-flight funding transaction may still confirm.
    ///
    /// LDK has persisted the failure by the time this is emitted, so that a crash cannot bring the
    /// round back. That does not tell whether it can confirm: LDK also reports a round as failed
    /// whose signatures may have left, which [`Node::splice_out_rounds`] tells for a splice-out.
    ///
    /// This event is not emitted when only the counterparty contributes to a splice.
    ///
    /// [`Node::splice_out_rounds`]: crate::Node::splice_out_rounds
    SpliceNegotiationFailed {
        /// The `channel_id` of the channel.
        channel_id: ChannelId,
        /// The `user_channel_id` of the channel.
        user_channel_id: UserChannelId,
        /// The `node_id` of the channel counterparty.
        counterparty_node_id: PublicKey,
        /// The reason the splice failed.
        ///
        /// Will be `None` for events serialized by LDK Node v0.7.
        reason: Option<SpliceFailureReason>,
        /// What the failed splice would have done with this node's funds. A failed fee bump
        /// describes the splice it meant to bump.
        ///
        /// Will be `None` for events serialized by LDK Node v0.7, and for a failure LDK persisted
        /// before an upgrade to this version and reports after it.
        parameters: Option<SpliceParameters>,
        /// The id given to the call that made the failed contribution, or that the LSPS2 service
        /// gave its own splice.
        ///
        /// Will be `None` for a contribution that carries no id, whenever `parameters` is `None`,
        /// and for events serialized by versions that did not record it.
        user_splice_id: Option<UserSpliceId>,
    },
    /// An on-chain wallet sync changed the wallet's transactions or its chain tip.
    ///
    /// Raised once per sync that changed either: an Esplora sync, or on a Bitcoin Core source each
    /// connected block and each mempool poll. It is raised after the payment store reflects the
    /// change and before the wallet persists it, so a crash in between raises it again on the next
    /// sync. It is not raised for a sync that changed nothing, nor unless
    /// [`Config::emit_onchain_wallet_synced_events`] is enabled.
    ///
    /// Transactions this node broadcasts enter the wallet when broadcast, not by a sync, so their
    /// appearance and their replacement by a fee bump are not reported; their confirmation,
    /// unconfirmation or drop is. Static-remote sweeps and their replacements recorded by
    /// [`Node::sweep_v2_static_remote_outputs`] are an exception and are reported when recorded.
    ///
    /// [`Config::emit_onchain_wallet_synced_events`]: crate::config::Config::emit_onchain_wallet_synced_events
    /// [`Node::sweep_v2_static_remote_outputs`]: crate::Node::sweep_v2_static_remote_outputs
    OnchainWalletSynced {
        /// The wallet transactions the sync saw appear, confirm, unconfirm, be replaced or be
        /// dropped, each once. Empty if only the chain tip moved.
        txids: Vec<Txid>,
        /// The height of the wallet's chain tip after the sync.
        tip_height: u32,
        /// Each synced transaction's direction and channel classification as recorded during
        /// the sync, in the same order as `txids`.
        txs: Vec<OnchainSyncedTx>,
    },
    /// The on-chain status of a transaction of one of this node's splice-outs changed, as
    /// [`Node::splice_tx_status`] reports it: it started being followed, confirmed, its
    /// confirmation count changed (up to LDK's `ANTI_REORG_DELAY`, past which it is treated as
    /// final), it was reorged out, or another transaction spending the same funding confirmed
    /// instead, was reorged out, or reached `ANTI_REORG_DELAY`, although the status then reads as
    /// before. A restart may raise it again for a status already reported.
    ///
    /// Only raised if [`Config::emit_splice_tx_status_changed_events`] is enabled.
    ///
    /// [`Node::splice_tx_status`]: crate::Node::splice_tx_status
    /// [`Config::emit_splice_tx_status_changed_events`]: crate::config::Config::emit_splice_tx_status_changed_events
    SpliceTxStatusChanged {
        /// The transaction whose status changed.
        txid: Txid,
    },
    /// A negotiated or signed channel splice round with local inputs or outputs was discarded
    /// without confirming: the channel closed, a sibling round locked, a conflicting transaction
    /// confirmed beyond the reorg depth, or an unbroadcast round was abandoned.
    ///
    /// This event is not emitted when only the counterparty contributed to a splice.
    SpliceDiscarded {
        /// The `channel_id` of the channel.
        channel_id: ChannelId,
        /// The transaction id of the discarded splice round, if one was recorded.
        txid: Option<Txid>,
        /// Why the splice round was discarded.
        reason: SpliceDiscardReason,
        /// The id given to the call that made our contribution to the round, or that the LSPS2
        /// service gave its own splice.
        ///
        /// Will be `None` for a contribution that carries no id, or for a round recorded by a
        /// version that did not persist it.
        user_splice_id: Option<UserSpliceId>,
    },
}

macro_rules! impl_readable_event_tlv_enum {
    ($st: ident,
        $(($variant_id: expr, $variant_name: ident) =>
            {$(($type: expr, $field: ident, $fieldty: tt)),* $(,)*}
        ),* $(,)?
    ) => {
        #[cfg(test)]
        lightning::_impl_writeable_tlv_based_enum_common!($st,
            $(($variant_id, $variant_name) => {$(($type, $field, $fieldty)),*}),*
            ;;);

        impl lightning::util::ser::Readable for $st {
            #[allow(unused_mut)]
            fn read<R: lightning::io::Read>(
                mut reader: &mut R,
            ) -> Result<Self, lightning::ln::msgs::DecodeError> {
                let id: u8 = lightning::util::ser::Readable::read(reader)?;
                match id {
                    $($variant_id => {
                        let mut f = || {
                            Ok(lightning::_decode_and_build!(
                                reader,
                                $st::$variant_name,
                                {$(($type, $field, $fieldty)),*}
                            ))
                        };
                        f()
                    }),*
                    _ => Err(lightning::ln::msgs::DecodeError::UnknownRequiredFeature),
                }
            }
        }
    };
}

impl_readable_event_tlv_enum!(Event,
    (0, PaymentSuccessful) => {
        (0, payment_hash, required),
        (1, fee_paid_msat, option),
        (3, payment_id, required),
        (5, payment_preimage, option),
        (7, bolt12_invoice, option),
    },
    (1, PaymentFailed) => {
        (0, payment_hash, option),
        (1, reason, upgradable_option),
        (3, payment_id, required),
    },
    (2, PaymentReceived) => {
        (0, payment_hash, required),
        (1, payment_id, required),
        (2, amount_msat, required),
        (3, custom_records, optional_vec),
        // Fork-private: odd so older readers skip it, high so upstream will not take it.
        (1_000_001, claim_id, option),
        // Fork-private: odd so older readers skip it, high so upstream will not take it.
        (1_000_003, counterparty_skimmed_fee_msat, option),
    },
    (3, ChannelReady) => {
        (0, channel_id, required),
        (1, counterparty_node_id, option),
        (2, user_channel_id, required),
        (3, funding_txo, option),
    },
    (4, ChannelPending) => {
        (0, channel_id, required),
        (2, user_channel_id, required),
        (4, former_temporary_channel_id, required),
        (6, counterparty_node_id, required),
        (8, funding_txo, required),
    },
    (5, ChannelClosed) => {
        (0, channel_id, required),
        (1, counterparty_node_id, required),
        (2, user_channel_id, required),
        (3, reason, upgradable_option),
        (1_000_001, last_local_balance_msat, option), // Fork type; renumber when upstreamed
        (1_000_003, channel_funding_txo, option), // Fork type; renumber when upstreamed
    },
    (6, PaymentClaimable) => {
        (0, payment_hash, required),
        (2, payment_id, required),
        (4, claimable_amount_msat, required),
        (6, claim_deadline, option),
        (7, custom_records, optional_vec),
    },
    (7, PaymentForwarded) => {
        // Legacy fields: read from old data, never written.
        (0, legacy_prev_channel_id, (legacy, ChannelId, |_| Ok(()), |_: &Event| None::<Option<ChannelId>>)),
        (1, legacy_prev_node_id, (legacy, PublicKey, |_| Ok(()), |_: &Event| None::<Option<PublicKey>>)),
        (2, legacy_next_channel_id, (legacy, ChannelId, |_| Ok(()), |_: &Event| None::<Option<ChannelId>>)),
        (3, legacy_next_node_id, (legacy, PublicKey, |_| Ok(()), |_: &Event| None::<Option<PublicKey>>)),
        (4, legacy_prev_user_channel_id, (legacy, u128, |_| Ok(()), |_: &Event| None::<Option<u128>>)),
        (6, legacy_next_user_channel_id, (legacy, u128, |_| Ok(()), |_: &Event| None::<Option<u128>>)),
        (8, total_fee_earned_msat, option),
        (10, skimmed_fee_msat, option),
        (12, claim_from_onchain_tx, required),
        (14, outbound_amount_forwarded_msat, (default_value, 0)),
        (15, prev_htlcs, (default_value_vec, vec![HTLCLocator {
            channel_id: legacy_prev_channel_id.ok_or(lightning::ln::msgs::DecodeError::InvalidValue)?,
            amount_msat: None,
            user_channel_id: legacy_prev_user_channel_id.map(UserChannelId),
            node_id: legacy_prev_node_id,
        }])),
        (17, next_htlcs, (default_value_vec, vec![HTLCLocator {
            channel_id: legacy_next_channel_id.ok_or(lightning::ln::msgs::DecodeError::InvalidValue)?,
            amount_msat: None,
            user_channel_id: legacy_next_user_channel_id.map(UserChannelId),
            node_id: legacy_next_node_id,
        }])),
    },
    (8, SpliceNegotiated) => {
        (1, channel_id, required),
        (3, counterparty_node_id, required),
        (5, user_channel_id, required),
        (7, new_funding_txo, required),
        (1_000_001, user_splice_id, option), // Fork type; renumber when upstreamed
    },
    (9, SpliceNegotiationFailed) => {
        (1, channel_id, required),
        (3, counterparty_node_id, required),
        (5, user_channel_id, required),
        // TLV 7 (abandoned_funding_txo) may be set for LDK Node v0.7.
        (9, reason, upgradable_option),
        (11, parameters, upgradable_option),
        (1_000_001, user_splice_id, option), // Fork type; renumber when upstreamed
    },
    // The fork's own variant, kept clear of upstream's next numbers until it is renumbered upstream.
    (255, PaymentReceiveFailed) => {
        (0, payment_hash, required),
        (2, reason, required),
    },
    // The fork's own variant, kept clear of upstream's next numbers until it is renumbered upstream.
    (253, OnchainWalletSynced) => {
        (0, txids, required_vec),
        (2, tip_height, required),
        (5, txs, optional_vec),
    },
    // The fork's own variant, kept clear of upstream's next numbers until it is renumbered upstream.
    (251, SpliceTxStatusChanged) => {
        (0, txid, required),
    },
    // The fork's own variant, kept clear of upstream's next numbers until it is renumbered upstream.
    (249, SpliceDiscarded) => {
        (0, channel_id, required),
        (2, txid, option),
        (4, reason, required),
        (1_000_001, user_splice_id, option), // Fork type; renumber when upstreamed
    },
);

/// Direction and channel classification of a wallet transaction reported by
/// [`Event::OnchainWalletSynced`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnchainSyncedTx {
    /// The transaction id.
    pub txid: Txid,
    /// Whether the transaction moved funds into or out of the wallet.
    pub direction: PaymentDirection,
    /// What this node's channels make the transaction out to be, or `None` for an ordinary
    /// on-chain payment.
    pub tx_type: Option<TransactionType>,
    /// Matched payment record id; `None` only when decoded from legacy bytes.
    pub payment_id: Option<PaymentId>,
}

impl_writeable_tlv_based!(OnchainSyncedTx, {
    (0, txid, required),
    (2, direction, required),
    (4, tx_type, option),
    (1_000_001, payment_id, option), // Fork type; renumber when upstreamed
});

/// Why a negotiated or signed channel splice round with local inputs or outputs was discarded
/// without confirming, in [`Event::SpliceDiscarded`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SpliceDiscardReason {
    /// The round was signed while awaiting broadcast and abandoned before confirming.
    Abandoned,
    /// The channel closed with no remaining splice round of ours that can still confirm.
    ChannelClosed,
    /// A conflicting transaction confirmed beyond the reorg depth, invalidating the round.
    Conflicted,
    /// A sibling splice round was promoted to the channel's funding, superseding this round.
    Superseded,
}

impl_writeable_tlv_based_enum!(SpliceDiscardReason,
    (0, Abandoned) => {},
    (2, ChannelClosed) => {},
    (4, Conflicted) => {},
    (6, Superseded) => {},
);

/// Why an inbound payment was failed back, in [`Event::PaymentReceiveFailed`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaymentReceiveFailureReason {
    /// The payment was for a payment this node itself sent; circular payments are unsupported.
    CircularPayment,
    /// A payment with the same hash was already received.
    DuplicatePayment,
    /// The counterparty withheld more than the LSPS2 opening fee the payment's invoice allows.
    ExcessiveSkimmedFee {
        /// The fee the counterparty withheld, in millisatoshis.
        counterparty_skimmed_fee_msat: u64,
        /// The most the invoice allows it to withhold, in millisatoshis.
        max_total_opening_fee_msat: u64,
    },
    /// The counterparty withheld a fee the payment's LSPS2 metadata gives no limit for: the
    /// invoice carries none, or one that does not decode or does not fit the payment.
    UnexpectedSkimmedFee {
        /// The fee the counterparty withheld, in millisatoshis.
        counterparty_skimmed_fee_msat: u64,
    },
    /// The payment was to a BOLT11 payment hash this node does not know.
    UnknownPaymentHash,
    /// The payment could not be claimed because its preimage is unknown.
    UnknownPreimage,
    /// The sender included an even, so required, custom TLV this node does not understand.
    UnknownRequiredTlv {
        /// The first such TLV's type.
        tlv_type: u64,
    },
    /// LDK failed the payment back itself, for instance on a multi-part payment timeout, or the
    /// application did; LDK's reason is logged.
    Other,
}

impl_writeable_tlv_based_enum!(PaymentReceiveFailureReason,
    (0, CircularPayment) => {},
    (2, DuplicatePayment) => {},
    (4, ExcessiveSkimmedFee) => {
        (0, counterparty_skimmed_fee_msat, required),
        (2, max_total_opening_fee_msat, required),
    },
    (6, UnexpectedSkimmedFee) => {
        (0, counterparty_skimmed_fee_msat, required),
    },
    (8, UnknownPaymentHash) => {},
    (10, UnknownPreimage) => {},
    (12, Other) => {},
    (14, UnknownRequiredTlv) => {
        (0, tlv_type, required),
    },
);

/// Whether an [`Event`] is delivered during pre-start reconciliation or live execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventDelivery {
    /// Normal live delivery from `EventHandler`, `Wallet`, or `Reservations::roll_back`.
    Live,
    /// Pre-start repair or reconciliation inside [`crate::Node::start`].
    PreStart,
}

/// Error returned by [`EventSink::on_event`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventSinkError {
    /// Permanent unrecoverable failure; the caller discards the failed event and continues.
    Permanent(String),
    /// Transient failure; the caller retains the event and retries later.
    Transient(String),
}

impl fmt::Display for EventSinkError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Permanent(msg) => write!(f, "permanent event sink error: {msg}"),
            Self::Transient(msg) => write!(f, "transient event sink error: {msg}"),
        }
    }
}

impl std::error::Error for EventSinkError {}

/// Type-erased post-commit handoff returned by [`EventSink::on_event`] and released synchronously
/// once the engine commits its own durable state.
#[must_use = "retain until engine commit succeeds, then call release()"]
pub struct EventCommit(Mutex<Option<Box<dyn FnOnce() + Send>>>);

impl fmt::Debug for EventCommit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let has_action = self.0.lock().unwrap_or_else(|e| e.into_inner()).is_some();
        f.debug_struct("EventCommit")
            .field("has_action", &has_action)
            .finish()
    }
}

impl EventCommit {
    /// Creates a no-op commit.
    pub fn empty() -> Self {
        Self(Mutex::new(None))
    }

    /// Creates a commit carrying a synchronous post-commit handoff closure.
    pub fn new(action: impl FnOnce() + Send + 'static) -> Self {
        Self(Mutex::new(Some(Box::new(action))))
    }

    /// Returns `true` when this commit carries no action.
    pub fn is_empty(&self) -> bool {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).is_none()
    }

    /// Synchronously runs the post-commit handoff after the engine has committed and released its
    /// locks.
    pub fn release(self) {
        if let Some(action) = self.0.into_inner().unwrap_or_else(|e| e.into_inner()) {
            action();
        }
    }
}

/// Direct consumer of [`Event`]s produced by [`crate::Node`].
pub trait EventSink: Send + Sync + 'static {
    /// Durably and idempotently records `event` before the engine commits its own state.
    fn on_event<'a>(
        &'a self,
        event: &'a Event,
        delivery: EventDelivery,
    ) -> Pin<Box<dyn Future<Output = Result<EventCommit, EventSinkError>> + Send + 'a>>;

    /// Coalesced synchronous wakeup from `SpliceWatch` after its writer lock is dropped.
    fn on_splice_watch_changed(&self);
}

/// Decodes a legacy serialized event queue blob into its FIFO events.
pub fn decode_legacy_event_queue(
    bytes: &[u8],
) -> Result<Vec<Event>, lightning::ln::msgs::DecodeError> {
    let mut cursor = bytes;
    let wrapper: EventQueueDeserWrapper = Readable::read(&mut cursor)?;
    if !cursor.is_empty() {
        return Err(lightning::ln::msgs::DecodeError::InvalidValue);
    }
    Ok(wrapper.0.into_iter().collect())
}

pub(crate) fn is_already_claimed(stored: &StoredPaymentDetails, claim_id: PaymentId) -> bool {
    stored.details.direction == PaymentDirection::Inbound
        && stored.emitted_claim_ids.contains(&claim_id)
}

fn is_outbound(stored: &StoredPaymentDetails) -> bool {
    stored.details.direction == PaymentDirection::Outbound
}

struct EventQueueDeserWrapper(VecDeque<Event>);

impl Readable for EventQueueDeserWrapper {
    fn read<R: lightning::io::Read>(
        reader: &mut R,
    ) -> Result<Self, lightning::ln::msgs::DecodeError> {
        let len: CollectionLength = Readable::read(reader)?;
        let mut queue = VecDeque::with_capacity(len.0 as usize);
        for _ in 0..len.0 {
            queue.push_back(Readable::read(reader)?);
        }
        Ok(Self(queue))
    }
}

#[cfg(test)]
struct EventQueueSerWrapper<'a>(&'a VecDeque<Event>);

#[cfg(test)]
impl Writeable for EventQueueSerWrapper<'_> {
    fn write<W: Writer>(&self, writer: &mut W) -> Result<(), lightning::io::Error> {
        CollectionLength(self.0.len() as u64).write(writer)?;
        for e in self.0.iter() {
            e.write(writer)?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
enum ArmRetryKey {
    ChannelClosed {
        channel_id: ChannelId,
    },
    ChannelReady {
        channel_id: ChannelId,
        funding_txo: Option<OutPoint>,
    },
    DiscardFunding {
        channel_id: ChannelId,
        funding_info_bytes: Vec<u8>,
    },
}

fn funding_info_key_bytes(info: &FundingInfo) -> Vec<u8> {
    let mut bytes = Vec::new();
    match info {
        FundingInfo::Tx { transaction } => {
            bytes.push(0);
            let _ = transaction.compute_txid().write(&mut bytes);
        }
        FundingInfo::Contribution { inputs, outputs } => {
            bytes.push(1);
            let _ = (inputs.len() as u64).write(&mut bytes);
            for input in inputs {
                let _ = input.txid.write(&mut bytes);
                let _ = input.vout.write(&mut bytes);
            }
            let _ = (outputs.len() as u64).write(&mut bytes);
            for script in outputs {
                let _ = script.write(&mut bytes);
            }
        }
        FundingInfo::OutPoint { outpoint } => {
            bytes.push(2);
            let _ = outpoint.txid.write(&mut bytes);
            let _ = outpoint.index.write(&mut bytes);
        }
    }
    bytes
}

struct ArmRetryState {
    pending_events: VecDeque<Event>,
    discards: crate::wallet::PendingSpliceDiscards,
    commits: Vec<EventCommit>,
}

fn is_tracked_replay_event(event: &LdkEvent) -> bool {
    !matches!(
        event,
        LdkEvent::BumpTransaction(_) | LdkEvent::SpendableOutputs { .. }
    )
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ChannelCloseState {
    Handled { epoch: u64 },
    Unhandled,
}

struct ChannelCloseCommitInner {
    current_epoch: u64,
    initial_pass_drained: bool,
    outstanding_replays: Vec<LdkEvent>,
    unpersisted_closes: HashMap<ChannelId, ChannelCloseState>,
}

/// Tracks whether `ChannelManager`'s startup event batch has drained with no outstanding replayed
/// events and whether a channel's `ChannelClosed` removal from `ChannelManager::pending_events`
/// has been persisted.
pub(crate) struct ChannelCloseCommitState {
    inner: Mutex<ChannelCloseCommitInner>,
}

impl ChannelCloseCommitState {
    pub(crate) fn new() -> Self {
        Self {
            inner: Mutex::new(ChannelCloseCommitInner {
                current_epoch: 0,
                initial_pass_drained: false,
                outstanding_replays: Vec::new(),
                unpersisted_closes: HashMap::new(),
            }),
        }
    }

    pub(crate) fn reset_for_start(&self) {
        let mut inner = self.inner.lock().expect("lock");
        inner.initial_pass_drained = false;
        inner.outstanding_replays.clear();
        inner.unpersisted_closes.clear();
    }

    pub(crate) fn is_initial_pass_drained(&self) -> bool {
        self.inner.lock().expect("lock").initial_pass_drained
    }

    pub(crate) fn record_replayed_event(&self, event: LdkEvent) {
        if !is_tracked_replay_event(&event) {
            return;
        }
        let mut inner = self.inner.lock().expect("lock");
        if !inner.initial_pass_drained && !inner.outstanding_replays.contains(&event) {
            inner.outstanding_replays.push(event);
        }
    }

    pub(crate) fn clear_replayed_event(&self, event: &LdkEvent) {
        let mut inner = self.inner.lock().expect("lock");
        if !inner.outstanding_replays.is_empty() {
            inner.outstanding_replays.retain(|e| e != event);
        }
    }

    pub(crate) fn mark_event_batch_drained(&self) {
        let mut inner = self.inner.lock().expect("lock");
        if inner.outstanding_replays.is_empty() {
            inner.initial_pass_drained = true;
        }
    }

    pub(crate) fn mark_channel_closed_unhandled(&self, channel_id: ChannelId) {
        self.inner
            .lock()
            .expect("lock")
            .unpersisted_closes
            .insert(channel_id, ChannelCloseState::Unhandled);
    }

    pub(crate) fn record_channel_closed(&self, channel_id: ChannelId) {
        let mut inner = self.inner.lock().expect("lock");
        let epoch = inner.current_epoch;
        inner
            .unpersisted_closes
            .insert(channel_id, ChannelCloseState::Handled { epoch });
    }

    pub(crate) fn begin_cm_persist(&self) -> u64 {
        let mut inner = self.inner.lock().expect("lock");
        let write_epoch = inner.current_epoch;
        inner.current_epoch = inner.current_epoch.wrapping_add(1);
        write_epoch
    }

    pub(crate) fn finish_cm_persist(&self, write_epoch: u64) {
        let mut inner = self.inner.lock().expect("lock");
        inner.unpersisted_closes.retain(|_, state| match state {
            ChannelCloseState::Handled { epoch } => {
                epoch.wrapping_sub(write_epoch).wrapping_sub(1) < (u64::MAX / 2)
            }
            ChannelCloseState::Unhandled => true,
        });
    }

    pub(crate) fn is_committed(&self, channel_id: ChannelId) -> bool {
        let inner = self.inner.lock().expect("lock");
        inner.initial_pass_drained && !inner.unpersisted_closes.contains_key(&channel_id)
    }
}

pub(crate) struct EventHandler<L: Deref + Clone + Sync + Send + 'static>
where
    L::Target: LdkLogger,
{
    event_sink: Arc<OnceLock<Arc<dyn EventSink>>>,
    close_commit_state: Arc<ChannelCloseCommitState>,
    pending_batch_commits: Arc<Mutex<Vec<EventCommit>>>,
    arm_retries: Mutex<HashMap<ArmRetryKey, ArmRetryState>>,
    pending_claim_commits: Mutex<HashMap<PaymentId, EventCommit>>,
    transient_backoff_step: Mutex<u32>,
    wallet: Arc<Wallet>,
    close_bump: Arc<crate::wallet::close_bump::CloseBumpExecutor>,
    channel_manager: Arc<ChannelManager>,
    chain_monitor: Arc<ChainMonitor>,
    connection_manager: Arc<ConnectionManager<L>>,
    output_sweeper: Arc<Sweeper>,
    splice_watch: Arc<SpliceWatch>,
    network_graph: Arc<Graph>,
    liquidity_source: Arc<LiquiditySource<Arc<Logger>>>,
    payment_store: Arc<PaymentStore>,
    tombstones: Arc<TombstoneStore>,
    reservations: Arc<Reservations>,
    payment_hash_index: Arc<PaymentHashIndex>,
    peer_store: Arc<PeerStore<L>>,
    keys_manager: Arc<KeysManager>,
    #[allow(dead_code)]
    onion_messenger: Arc<OnionMessenger>,
    runtime: Arc<Runtime>,
    logger: L,
    config: Arc<Config>,
    pending_funding_fee_rates: Arc<Mutex<HashMap<u128, FeeRate>>>,
    /// Why LDK Node refused an inbound payment, until LDK's `HTLCHandlingFailed` for it.
    receive_failures: Mutex<HashMap<PaymentHash, PaymentReceiveFailureReason>>,
    /// The splice failure sent back to LDK by [`EventHandler::replay_until_saved`], until it is
    /// handled, so that an equal one behind it waits for a write of its own.
    replayed_failure: Mutex<Option<LdkEvent>>,
    fail_stop: Arc<FailStopCell>,
    /// Changes once the stop sequence tells the background processor to stop.
    processor_stop: tokio::sync::watch::Receiver<()>,
}

/// Runs both lookups at once. Returns what `first` finds as soon as it does, dropping `second`, and
/// what `second` finds otherwise.
async fn first_found<T, E>(
    first: impl Future<Output = Result<Option<T>, E>>,
    second: impl Future<Output = Result<Option<T>, E>>,
) -> Result<Option<T>, E> {
    tokio::pin!(first, second);
    let mut second_result = None;
    let first_result = loop {
        tokio::select! {
            biased;
            result = &mut first => break result,
            result = &mut second, if second_result.is_none() => second_result = Some(result),
        }
    };
    match (first_result?, second_result) {
        (Some(found), _) => Ok(Some(found)),
        (None, Some(result)) => result,
        (None, None) => second.await,
    }
}

/// A splice round LDK asked this node to sign.
#[derive(Clone, Copy)]
struct RoundToSign {
    counterparty_node_id: PublicKey,
    channel_id: ChannelId,
    txid: Txid,
}

/// Why a splice round may not be handed to LDK signed.
enum WatchSpliceOutError {
    /// The watch could not be written.
    Persist(lightning::io::Error),
    Unsignable(Unsignable),
}

impl<L: Deref + Clone + Sync + Send + 'static> EventHandler<L>
where
    L::Target: LdkLogger,
{
    /// Starts following the splice round `tx` on chain if it is a round of a splice-out of ours on
    /// the channel, or a later round of a splice already followed, by the channel funding it
    /// spends. After an error the round must not be handed to LDK, as nothing would tell whether it
    /// confirmed.
    ///
    /// That LDK still has the round, its funding and the id it is recorded under come from one
    /// listing of the channel. The counterparty can drop the round between two, and get it signed
    /// all the same by building it again: a second listing would then show no id for it.
    async fn watch_splice_out(
        &self,
        _hand_over: &HandOverGuard<'_>,
        round: RoundToSign,
        tx: &Transaction,
    ) -> Result<(), WatchSpliceOutError> {
        let channel = self
            .channel_manager
            .list_channels_with_counterparty(&round.counterparty_node_id)
            .into_iter()
            .find(|channel| channel.channel_id == round.channel_id)
            .ok_or(WatchSpliceOutError::Unsignable(Unsignable::Dropped))?;
        let funding = channel
            .funding_txo
            .map(|txo| txo.into_bitcoin_outpoint())
            .zip(
                channel
                    .funding_redeem_script
                    .as_ref()
                    .map(|script| script.to_p2wsh()),
            );
        let followed = round_to_follow(
            tx,
            funding,
            channel.splice_details.as_ref(),
            |script| self.wallet.is_mine(script.clone()),
            |txids| self.splice_watch.follows_any(txids),
        )
        .map_err(WatchSpliceOutError::Unsignable)?;
        let Some(round) = followed else {
            return Ok(());
        };
        self.splice_watch
            .watch_async(round, self.channel_manager.current_best_block())
            .await
            .map_err(WatchSpliceOutError::Persist)
    }

    pub fn new(
        event_sink: Arc<OnceLock<Arc<dyn EventSink>>>,
        close_commit_state: Arc<ChannelCloseCommitState>,
        wallet: Arc<Wallet>,
        close_bump: Arc<crate::wallet::close_bump::CloseBumpExecutor>,
        channel_manager: Arc<ChannelManager>,
        chain_monitor: Arc<ChainMonitor>,
        connection_manager: Arc<ConnectionManager<L>>,
        output_sweeper: Arc<Sweeper>,
        splice_watch: Arc<SpliceWatch>,
        network_graph: Arc<Graph>,
        liquidity_source: Arc<LiquiditySource<Arc<Logger>>>,
        payment_store: Arc<PaymentStore>,
        tombstones: Arc<TombstoneStore>,
        reservations: Arc<Reservations>,
        payment_hash_index: Arc<PaymentHashIndex>,
        peer_store: Arc<PeerStore<L>>,
        keys_manager: Arc<KeysManager>,
        onion_messenger: Arc<OnionMessenger>,
        runtime: Arc<Runtime>,
        logger: L,
        config: Arc<Config>,
        pending_funding_fee_rates: Arc<Mutex<HashMap<u128, FeeRate>>>,
        fail_stop: Arc<FailStopCell>,
        processor_stop: tokio::sync::watch::Receiver<()>,
    ) -> Self {
        Self {
            event_sink,
            close_commit_state,
            pending_batch_commits: Arc::new(Mutex::new(Vec::new())),
            arm_retries: Mutex::new(HashMap::new()),
            pending_claim_commits: Mutex::new(HashMap::new()),
            transient_backoff_step: Mutex::new(0),
            wallet,
            close_bump,
            channel_manager,
            chain_monitor,
            connection_manager,
            output_sweeper,
            splice_watch,
            network_graph,
            liquidity_source,
            payment_store,
            tombstones,
            reservations,
            payment_hash_index,
            peer_store,
            keys_manager,
            onion_messenger,
            runtime,
            logger,
            config,
            pending_funding_fee_rates,
            receive_failures: Mutex::new(HashMap::new()),
            replayed_failure: Mutex::new(None),
            fail_stop,
            processor_stop,
        }
    }

    /// J11: once the node is fail-stopped, nothing more is handed to LDK in this session.
    fn refuse_if_fail_stopped(&self) -> Result<(), ReplayEvent> {
        if self.fail_stop.is_set() {
            return Err(ReplayEvent());
        }
        Ok(())
    }

    pub(crate) fn drain_pending_batch_commits(&self) {
        let commits = std::mem::take(&mut *self.pending_batch_commits.lock().expect("lock"));
        for commit in commits {
            commit.release();
        }
    }

    fn push_commit(&self, commit: EventCommit) {
        if !commit.is_empty() {
            self.pending_batch_commits
                .lock()
                .expect("lock")
                .push(commit);
        }
    }

    fn push_commits(&self, commits: Vec<EventCommit>) {
        if !commits.is_empty() {
            let mut batch = self.pending_batch_commits.lock().expect("lock");
            for commit in commits {
                if !commit.is_empty() {
                    batch.push(commit);
                }
            }
        }
    }

    fn reset_backoff(&self) {
        *self.transient_backoff_step.lock().expect("lock") = 0;
    }

    async fn backoff_transient(&self) -> ReplayEvent {
        if self.fail_stop.is_set() {
            let _ = self.replay_once_processor_stops().await;
            return ReplayEvent();
        }
        let step = {
            let mut s = self.transient_backoff_step.lock().expect("lock");
            let cur = *s;
            *s = cur.saturating_add(1).min(3);
            cur
        };
        let delay = Duration::from_millis(250u64 << step);
        let mut stop = self.processor_stop.clone();
        tokio::select! {
            _ = stop.changed() => {}
            _ = tokio::time::sleep(delay) => {}
        }
        ReplayEvent()
    }

    async fn emit_single_event(&self, event: &Event) -> Result<EventCommit, ReplayEvent> {
        let Some(sink) = self.event_sink.get() else {
            return Ok(EventCommit::empty());
        };
        match sink.on_event(event, EventDelivery::Live).await {
            Ok(commit) => {
                self.reset_backoff();
                Ok(commit)
            }
            Err(EventSinkError::Transient(msg)) => {
                log_error!(self.logger, "Transient event sink failure: {}", msg);
                Err(self.backoff_transient().await)
            }
            Err(EventSinkError::Permanent(msg)) => {
                log_error!(self.logger, "Permanent event sink failure: {}", msg);
                self.reset_backoff();
                Ok(EventCommit::empty())
            }
        }
    }

    /// J11 for an event LDK hands over: once the node is fail-stopped, the event is replayed after
    /// the background processor is told to stop.
    async fn replay_once_processor_stops(&self) -> Result<(), ReplayEvent> {
        if !self.fail_stop.is_set() {
            return Ok(());
        }
        // LDK hands a replayed event straight back, so replaying at once spins the processor on
        // its worker and starves the stop sequence, which signals only after its other waits.
        let _ = self.processor_stop.clone().changed().await;
        Err(ReplayEvent())
    }

    /// Has LDK offer `failure` a second time before it is handled, as it is then on disk. LDK keeps
    /// a replayed event at the head of its queue, with every later one behind it, and its background
    /// processor offers them again only after it has written the channel manager, both the event and
    /// what it reports included (`process_events_async`).
    fn replay_until_saved(&self, failure: &LdkEvent) -> Result<(), ReplayEvent> {
        let mut replayed = self.replayed_failure.lock().expect("lock");
        if replayed.as_ref() == Some(failure) {
            return Ok(());
        }
        log_debug!(
            self.logger,
            "Holding back a splice's failure until LDK has written it"
        );
        *replayed = Some(failure.clone());
        Err(ReplayEvent())
    }

    fn remove_peer_after_reconnect(&self, peer_info: PeerInfo, closed_channel_id: ChannelId) {
        if self.config.disable_lightning_connections {
            // Retain the peer for recovery when Lightning connections are enabled again.
            return;
        }

        let channel_manager = Arc::clone(&self.channel_manager);
        let connection_manager = Arc::clone(&self.connection_manager);
        let peer_store = Arc::clone(&self.peer_store);
        let logger = self.logger.clone();
        self.runtime.spawn_cancellable_background_task(async move {
            let has_other_channels = || {
                channel_manager
                    .list_channels_with_counterparty(&peer_info.node_id)
                    .iter()
                    .any(|c| c.channel_id != closed_channel_id)
            };

            if peer_store.get_peer(&peer_info.node_id).is_none() || has_other_channels() {
                return;
            }

            // Ensure a connected peer cannot be mistaken for a completed recovery reconnect.
            // With no other channels left, reconnecting once gives `channel_reestablish` a chance
            // to retransmit the force-close error before we stop persisting the peer.
            connection_manager.disconnect_peer(peer_info.node_id);

            loop {
                if peer_store.get_peer(&peer_info.node_id).is_none() || has_other_channels() {
                    return;
                }

                match connection_manager
                    .connect_peer_if_necessary(peer_info.node_id, peer_info.address.clone())
                    .await
                {
                    Ok(()) => {
                        if peer_store.get_peer(&peer_info.node_id).is_none() || has_other_channels()
                        {
                            return;
                        }
                        if let Err(e) = peer_store.remove_peer(&peer_info.node_id).await {
                            log_error!(
                                logger,
                                "Failed to remove peer {} from peer store: {}",
                                peer_info.node_id,
                                e
                            );
                        } else {
                            return;
                        }
                    }
                    Err(e) => {
                        log_debug!(
                            logger,
                            "Failed to reconnect peer {} before removing from peer store: {}",
                            peer_info.node_id,
                            e
                        );
                    }
                }

                tokio::time::sleep(PEER_RECONNECTION_INTERVAL).await;
            }
        });
    }

    /// Records why LDK Node is about to fail an inbound payment back, for the
    /// [`Event::PaymentReceiveFailed`] queued once LDK reports the failure.
    fn record_receive_failure(
        &self,
        payment_hash: PaymentHash,
        reason: PaymentReceiveFailureReason,
    ) {
        self.receive_failures
            .lock()
            .expect("lock")
            .insert(payment_hash, reason);
    }

    async fn fail_claimable_payment(
        &self,
        payment_id: PaymentId,
        payment_hash: &PaymentHash,
    ) -> Result<(), ReplayEvent> {
        self.refuse_if_fail_stopped()?;
        self.channel_manager.fail_htlc_backwards(payment_hash);

        let update = PaymentDetailsUpdate {
            hash: Some(Some(*payment_hash)),
            status: Some(PaymentStatus::Failed),
            ..PaymentDetailsUpdate::new(payment_id)
        };
        match self.payment_store.update(update).await {
            Ok(_) => Ok(()),
            Err(e) => {
                log_error!(self.logger, "Failed to access payment store: {}", e);
                Err(ReplayEvent())
            }
        }
    }

    fn lsps2_max_total_opening_fee_msat(
        payment_metadata: &[u8],
        amount_msat: u64,
        counterparty_skimmed_fee_msat: u64,
    ) -> Option<u64> {
        let metadata = PaymentMetadata::read(&mut &payment_metadata[..]).ok()?;
        Self::lsps2_max_total_opening_fee_msat_from_metadata(
            metadata,
            amount_msat,
            counterparty_skimmed_fee_msat,
        )
    }

    fn lsps2_bolt12_max_total_opening_fee_msat(
        payment_metadata: &BTreeMap<u64, Vec<u8>>,
        amount_msat: u64,
        counterparty_skimmed_fee_msat: u64,
    ) -> Option<u64> {
        let metadata = PaymentMetadata::decode_from_bolt12_payment_metadata(payment_metadata)?;
        Self::lsps2_max_total_opening_fee_msat_from_metadata(
            metadata,
            amount_msat,
            counterparty_skimmed_fee_msat,
        )
    }

    fn lsps2_max_total_opening_fee_msat_from_metadata(
        metadata: PaymentMetadata,
        amount_msat: u64,
        counterparty_skimmed_fee_msat: u64,
    ) -> Option<u64> {
        let lsps2_parameters = metadata.lsps2_parameters?;
        // `PaymentClaimable::amount_msat` excludes the fee withheld by the LSP. LSPS2
        // proportional fees are calculated from the amount sent by the payer, so add the
        // withheld fee back before computing the permitted fee.
        let payment_size_msat = amount_msat.checked_add(counterparty_skimmed_fee_msat)?;
        let proportional_limit = lsps2_parameters
            .max_proportional_opening_fee_ppm_msat
            .and_then(|max_prop_fee| {
                compute_opening_fee(
                    payment_size_msat,
                    lsps2_parameters.min_opening_fee_msat,
                    max_prop_fee,
                )
            });
        match (
            lsps2_parameters.max_total_opening_fee_msat,
            proportional_limit,
        ) {
            (Some(total_limit), Some(proportional_limit)) => {
                Some(total_limit.min(proportional_limit))
            }
            (Some(total_limit), None) => Some(total_limit),
            (None, proportional_limit) => proportional_limit,
        }
        .filter(|fee| *fee <= payment_size_msat)
    }

    async fn resolve_inbound_payment_id(
        &self,
        event_payment_id: Option<PaymentId>,
        payment_hash: &PaymentHash,
    ) -> Result<(PaymentId, Option<PaymentDetails>), ReplayEvent> {
        let (payment_id, stored) = self
            .resolve_inbound_payment_id_stored(event_payment_id, payment_hash)
            .await?;
        Ok((payment_id, stored.map(|s| s.details)))
    }

    /// Finds the key of the outbound Lightning record an outbound payment event is about: the
    /// event's own ID, else `PaymentId(hash)`, since a BOLT11 or spontaneous attempt from 1 on
    /// hands off an ID of its own.
    async fn locate_outbound(
        &self,
        event_id: PaymentId,
        hash: Option<PaymentHash>,
    ) -> Result<Located, Error> {
        let by_id = self
            .payment_store
            .get_stored_admitted(&event_id, &self.fail_stop)
            .await?;
        if let found @ Located::Record(_) = locate(by_id.as_ref(), None, event_id, hash.as_ref()) {
            return Ok(found);
        }
        let by_hash = match hash
            .map(|hash| PaymentId(hash.0))
            .filter(|key| *key != event_id)
        {
            Some(key) => {
                self.payment_store
                    .get_stored_admitted(&key, &self.fail_stop)
                    .await?
            }
            None => None,
        };
        match locate(by_id.as_ref(), by_hash.as_ref(), event_id, hash.as_ref()) {
            Located::Absent => self.locate_removed(event_id, hash).await,
            found => Ok(found),
        }
    }

    /// Ends the reservation of a send whose event left its record at `attempt`, after the event
    /// was published: a failure is logged and the event stays handled, as the node fail-stops
    /// (J11) with the entry left open.
    async fn end_released(&self, record_id: PaymentId, attempt: u32) {
        if let Err(e) = self.reservations.end_released(record_id, attempt).await {
            log_error!(
                self.logger,
                "Failed to end the reservation of payment {} at attempt {}: {}",
                record_id,
                attempt,
                e
            );
        }
    }

    /// Whether the event's send was removed (I3): a tombstone under the event's ID, or under
    /// `PaymentId(hash)` for one whose attempts handed the event's ID off.
    async fn locate_removed(
        &self,
        event_id: PaymentId,
        hash: Option<PaymentHash>,
    ) -> Result<Located, Error> {
        if self.tombstones.get(&event_id).await?.is_some() {
            return Ok(Located::Removed);
        }
        let Some(hash) = hash.filter(|hash| PaymentId(hash.0) != event_id) else {
            return Ok(Located::Absent);
        };
        match self.tombstones.get(&PaymentId(hash.0)).await? {
            Some(tombstone) if tombstone.names(event_id, &hash) => Ok(Located::Removed),
            _ => Ok(Located::Absent),
        }
    }

    /// Whether a record the event's binding found absent was removed after the lookup. A removal
    /// writes its tombstone before the delete, under the payment lock, and never removes one.
    async fn removed_since_lookup(
        &self,
        event_id: PaymentId,
        hash: Option<PaymentHash>,
    ) -> Result<bool, ReplayEvent> {
        match self.locate_removed(event_id, hash).await {
            Ok(located) => Ok(located == Located::Removed),
            Err(e) => {
                log_error!(self.logger, "Failed to access the tombstone store: {}", e);
                Err(ReplayEvent())
            }
        }
    }

    async fn resolve_inbound_payment_id_stored(
        &self,
        event_payment_id: Option<PaymentId>,
        payment_hash: &PaymentHash,
    ) -> Result<(PaymentId, Option<StoredPaymentDetails>), ReplayEvent> {
        let legacy_id = PaymentId(payment_hash.0);
        let Some(event_id) = event_payment_id else {
            // Without an event payment_id, legacy `PaymentId(hash.0)` is the sole key, including
            // any outbound record (even `Failed`) so circular collision refuses before overwriting.
            let found = self
                .payment_store
                .get_stored(&legacy_id)
                .await
                .map_err(|e| {
                    log_error!(self.logger, "Failed to access payment store: {}", e);
                    ReplayEvent()
                })?;
            return Ok((legacy_id, found));
        };

        let lookup_event = async {
            Ok(self
                .payment_store
                .get_stored(&event_id)
                .await?
                .map(|info| (event_id, info)))
        };
        let found = if legacy_id == event_id {
            lookup_event.await
        } else {
            let lookup_legacy_inbound = async {
                Ok(self
                    .payment_store
                    .get_stored(&legacy_id)
                    .await?
                    .filter(|info| info.details.direction == PaymentDirection::Inbound)
                    .map(|info| (legacy_id, info)))
            };
            first_found(lookup_event, lookup_legacy_inbound).await
        }
        .map_err(|e: Error| {
            log_error!(self.logger, "Failed to access payment store: {}", e);
            ReplayEvent()
        })?;

        Ok(match found {
            Some((id, info)) => (id, Some(info)),
            None => (event_id, None),
        })
    }

    async fn has_active_circular_outbound_locked(
        &self,
        claim_guard: &tokio::sync::MutexGuard<'_, ()>,
        payment_guard: &DataStoreWriteGuard<
            '_,
            StoredPaymentDetails,
            Arc<Logger>,
            KeepLeastRecentlyUsed,
        >,
        payment_hash: &PaymentHash,
    ) -> Result<bool, ReplayEvent> {
        let entry = self
            .payment_hash_index
            .get_locked(claim_guard, payment_hash)
            .await
            .map_err(|e| {
                log_error!(
                    self.logger,
                    "Failed to read payment hash index for circular check on {}: {}",
                    hex_utils::to_string(&payment_hash.0),
                    e
                );
                ReplayEvent()
            })?;
        let Some(outbound_id) = entry.and_then(|e| e.outbound) else {
            return Ok(false);
        };
        let outbound = payment_guard.lookup(&outbound_id).await.map_err(|e| {
            log_error!(
                self.logger,
                "Failed to read outbound payment {} for circular check: {}",
                outbound_id,
                e
            );
            ReplayEvent()
        })?;
        let Some(outbound) = outbound else {
            return Ok(false);
        };
        // `names_send` logs the entry it refuses.
        let is_send = self
            .payment_hash_index
            .names_send(payment_hash, &outbound.details)
            .map_err(|_| ReplayEvent())?;
        Ok(is_send
            && matches!(
                outbound.details.status,
                PaymentStatus::Pending | PaymentStatus::Succeeded
            ))
    }

    /// Inserts the record of an inbound payment that [`Self::resolve_inbound_payment_id`], given
    /// `event_payment_id`, has just found none for.
    async fn insert_unrecorded_payment(
        &self,
        event_payment_id: Option<PaymentId>,
        payment: PaymentDetails,
    ) -> Result<(), Error> {
        if event_payment_id == Some(payment.id) {
            // LDK derives this id from the payment's HTLCs with a secret key, so only this handler,
            // which handles one event at a time, creates a record under it.
            self.payment_store
                .insert_stored(StoredPaymentDetails::new_unemitted(payment))
                .await
        } else {
            // `PaymentId(hash)` is also the key of a send, which may have been recorded since.
            self.payment_store.insert(payment).await
        }
    }

    /// Ends a claimed event whose record id a send holds, which must not be written over, and
    /// releases the commit of the event if it was delivered.
    fn end_claim_over_send(
        &self,
        payment_id: PaymentId,
        payment_hash: &PaymentHash,
        claim_id: PaymentId,
    ) {
        log_error!(
            self.logger,
            "Claimed payment hash {} is left unrecorded: ID {} is an outbound payment's.",
            hex_utils::to_string(&payment_hash.0),
            payment_id,
        );
        let delivered = self
            .pending_claim_commits
            .lock()
            .expect("lock")
            .remove(&claim_id);
        if let Some(commit) = delivered {
            self.push_commit(commit);
        }
        self.reset_backoff();
    }

    async fn claim_inbound_funds(
        &self,
        is_bolt11: bool,
        payment_hash: PaymentHash,
        payment_id: PaymentId,
        preimage: PaymentPreimage,
    ) -> Result<(), ReplayEvent> {
        if is_bolt11 {
            let claim_guard = self.payment_hash_index.lock_claim().await;
            if let Err(e) = self
                .payment_hash_index
                .record_if_not_claimed_locked(
                    &claim_guard,
                    &self.payment_store,
                    &payment_hash,
                    payment_id,
                )
                .await
            {
                log_error!(
                    self.logger,
                    "Failed to persist payment hash barrier for hash {} / ID {}: {}",
                    hex_utils::to_string(&payment_hash.0),
                    payment_id,
                    e
                );
                return Err(ReplayEvent());
            }
            self.refuse_if_fail_stopped()?;
            self.channel_manager.claim_funds(preimage);
        } else {
            self.refuse_if_fail_stopped()?;
            self.channel_manager.claim_funds(preimage);
        }
        Ok(())
    }

    /// [`Wallet::begin_hand_over`], with the event replayed once the node fail-stopped.
    async fn begin_hand_over(&self) -> Result<HandOverGuard<'_>, ReplayEvent> {
        self.wallet
            .begin_hand_over()
            .await
            .map_err(|_| ReplayEvent())
    }

    /// What LDK lists of `round` while the channel has it waiting for our signatures. If it does not
    /// list it, it has dropped the round since it asked for them: its reports of that are on their
    /// way, and another splice may be under negotiation.
    fn awaiting_signatures(
        &self,
        _hand_over: &HandOverGuard<'_>,
        round: RoundToSign,
    ) -> Option<SpliceCandidateDetails> {
        self.channel_manager
            .list_channels_with_counterparty(&round.counterparty_node_id)
            .into_iter()
            .filter(|channel| channel.channel_id == round.channel_id)
            .filter_map(|channel| channel.splice_details)
            .flat_map(|details| details.candidates)
            .find(|candidate| {
                matches!(
                    candidate.status,
                    SpliceCandidateStatus::AwaitingSignatures { txid, .. } if txid == round.txid
                )
            })
    }

    /// Cancels the splice round `round`, whose funding transaction this node will not sign, so that
    /// LDK releases what it reserved for this node's contribution through `DiscardFunding` and
    /// surfaces the failure through `SpliceNegotiationFailed`, which also takes back the round's
    /// record once the round is gone from the channel's history.
    ///
    /// Does nothing if LDK no longer lists the round, as the channel can then have a contribution of
    /// another splice. LDK can still drop it before the cancel, which therefore names the listed
    /// contribution's id. LDK then drops all it has under that id, in the round and queued: also a
    /// fee bump of the same splice that waits behind a round the counterparty started. Each is
    /// reported as failed, and the bump can be asked for again.
    fn cancel_splice(&self, hand_over: &HandOverGuard<'_>, round: RoundToSign) {
        let Some(listed) = self.awaiting_signatures(hand_over, round) else {
            return;
        };
        let RoundToSign {
            counterparty_node_id,
            channel_id,
            ..
        } = round;
        let manager = &self.channel_manager;
        let cancelled = match listed.contribution.and_then(|c| c.user_splice_id()) {
            Some(id) => {
                manager.cancel_funding_contributed_for(&channel_id, &counterparty_node_id, id)
            }
            None => manager.cancel_funding_contributed(&channel_id, &counterparty_node_id),
        };
        if let Err(e) = cancelled {
            log_error!(
                self.logger,
                "Failed to cancel the splice on channel {}: {:?}",
                channel_id,
                e,
            );
        }
    }

    /// The channel's pending splice rounds that have a transaction, as LDK currently tracks them.
    fn pending_splice_rounds(
        &self,
        counterparty_node_id: PublicKey,
        channel_id: ChannelId,
    ) -> Vec<FundingCandidate> {
        let splice_details = self
            .channel_manager
            .list_channels_with_counterparty(&counterparty_node_id)
            .into_iter()
            .find(|channel| channel.channel_id == channel_id)
            .and_then(|channel| channel.splice_details);
        funding_candidates(splice_details.as_ref(), counterparty_node_id, channel_id)
    }

    /// The splice rounds LDK tracks for the channel, as [`tracked_splice_rounds`] lists them, or
    /// `None` once the channel is gone.
    fn tracked_splice_rounds(
        &self,
        counterparty_node_id: PublicKey,
        channel_id: ChannelId,
    ) -> Option<Vec<Txid>> {
        self.channel_manager
            .list_channels_with_counterparty(&counterparty_node_id)
            .into_iter()
            .find(|channel| channel.channel_id == channel_id)
            .map(|channel| {
                tracked_splice_rounds(channel.splice_details.as_ref(), channel.funding_txo)
            })
    }

    /// Records what one of this node's channels reported about a transaction it produced, and
    /// classifies the transaction's payment record from it if wallet sync wrote that record first.
    ///
    /// A failure is logged rather than reported: these facts accompany a transaction this node has
    /// already released or a claim it has already made, so there is nothing left to withhold, and
    /// the producing event is re-offered until the claim resolves. A refusal for want of room costs
    /// a transaction reported without a classification, which this node likewise cannot take back.
    async fn record_channel_tx_facts(&self, facts: ChannelTxFacts) {
        let txid = facts.txid;
        match self.wallet.record_channel_tx_facts(facts).await {
            Ok(FactsRecordOutcome::Recorded) => {
                self.wallet.classify_recorded_transaction(txid).await
            }
            Ok(FactsRecordOutcome::Incomplete) => {
                log_error!(
					self.logger,
					"Reporting transaction {} without a classification: this node has no room to describe it",
					txid,
				);
            }
            Err(e) => {
                log_error!(
                    self.logger,
                    "Failed to record what channel transaction {} is: {}",
                    txid,
                    e
                );
            }
        }
    }

    /// Delivers each remaining event of an event-handler retry arm in order, preserving undelivered
    /// events and accumulated [`EventCommit`] callbacks when a transient sink error forces replay.
    async fn deliver_arm_events(
        &self,
        arm_key: &ArmRetryKey,
        arm: &mut ArmRetryState,
    ) -> Result<(), ReplayEvent> {
        while let Some(ev) = arm.pending_events.front() {
            match self.emit_single_event(ev).await {
                Ok(commit) => {
                    arm.pending_events.pop_front();
                    if !commit.is_empty() {
                        arm.commits.push(commit);
                    }
                }
                Err(replay) => {
                    log_debug!(
                        self.logger,
                        "Retaining pending arm {:?} with {} undelivered event(s) for replay.",
                        arm_key,
                        arm.pending_events.len()
                    );
                    return Err(replay);
                }
            }
        }
        Ok(())
    }

    /// Resolves abandoned or closed splice rounds and reclaims unused wallet state when handling
    /// `LdkEvent::DiscardFunding`. `open_tracked_rounds` is `Some(rounds)` for a channel still
    /// listed by `ChannelManager` and `None` once the channel is closed.
    ///
    /// For a listed channel, `FundingInfo::Contribution` is always paired with
    /// `Event::SpliceNegotiationFailed` (which LDK queues after `DiscardFunding`), an immediate
    /// `funding_contributed` error, or a sibling promotion already reported by
    /// `Event::ChannelReady`; emitting `Event::SpliceDiscarded` (`Abandoned`) here would precede
    /// and shadow that failure reason.
    async fn resolve_discard_funding(
        &self,
        channel_id: ChannelId,
        open_tracked_rounds: Option<&[Txid]>,
        funding_info: FundingInfo,
    ) -> Result<(), ReplayEvent> {
        let arm_key = ArmRetryKey::DiscardFunding {
            channel_id,
            funding_info_bytes: funding_info_key_bytes(&funding_info),
        };
        let existing_arm = self.arm_retries.lock().expect("lock").remove(&arm_key);
        let mut arm = match existing_arm {
            Some(arm) => arm,
            None => {
                let prepared = match open_tracked_rounds {
                    Some(tracked_rounds) => {
                        let emit_discarded =
                            !matches!(funding_info, FundingInfo::Contribution { .. });
                        self.wallet
                            .prepare_abandoned_splice_round_discards(
                                channel_id,
                                tracked_rounds,
                                emit_discarded,
                            )
                            .await
                    }
                    None => {
                        let tracked_rounds = match self.chain_monitor.get_monitor(channel_id) {
                            Ok(monitor) => closed_channel_tracked_rounds(
                                Some(monitor.get_funding_txo()),
                                monitor
                                    .get_outputs_to_watch()
                                    .into_iter()
                                    .map(|(txid, _)| txid),
                            ),
                            Err(()) => Vec::new(),
                        };
                        self.wallet
                            .prepare_closed_channel_splice_round_discards(
                                channel_id,
                                &tracked_rounds,
                                true,
                            )
                            .await
                    }
                };
                let discards = match prepared {
                    Ok(discards) => discards,
                    Err(e) => {
                        log_error!(
                            self.logger,
                            "Failed to resolve the funding payments of channel {} for a discarded \
							splice round: {}",
                            channel_id,
                            e,
                        );
                        return Err(self.backoff_transient().await);
                    }
                };
                let pending_events: VecDeque<Event> = discards.events.iter().cloned().collect();
                ArmRetryState {
                    pending_events,
                    discards,
                    commits: Vec::new(),
                }
            }
        };

        if let Err(replay) = self.deliver_arm_events(&arm_key, &mut arm).await {
            self.arm_retries.lock().expect("lock").insert(arm_key, arm);
            return Err(replay);
        }
        if let Err(e) = self.wallet.finish_discarded_entries(&arm.discards).await {
            log_error!(
                self.logger,
                "Failed to finish discarded splice entries of channel {}: {}",
                channel_id,
                e,
            );
            self.arm_retries.lock().expect("lock").insert(arm_key, arm);
            return Err(self.backoff_transient().await);
        }

        // A signed round or a sent open keeps the inputs a discard names.
        let discarded = match funding_info {
            FundingInfo::Tx { transaction } => DiscardedFunding::Open {
                txid: transaction.compute_txid(),
                inputs: Some(
                    transaction
                        .input
                        .iter()
                        .map(|txin| txin.previous_output)
                        .collect(),
                ),
                outputs: transaction.output,
            },
            FundingInfo::Contribution { inputs, outputs } => DiscardedFunding::Contribution {
                inputs,
                outputs: outputs
                    .into_iter()
                    .map(|script_pubkey| bitcoin::TxOut {
                        value: bitcoin::Amount::ZERO,
                        script_pubkey,
                    })
                    .collect(),
            },
            FundingInfo::OutPoint { outpoint } => DiscardedFunding::Open {
                txid: outpoint.txid,
                inputs: None,
                outputs: Vec::new(),
            },
        };
        match self.wallet.discard_funding(channel_id, discarded).await {
            Ok(()) => {}
            Err(e) => {
                log_error!(self.logger, "Failed reclaiming unused wallet state: {}", e);
                self.arm_retries.lock().expect("lock").insert(arm_key, arm);
                return Err(self.backoff_transient().await);
            }
        }
        self.reset_backoff();
        self.push_commits(arm.commits);
        Ok(())
    }

    pub async fn handle_event(&self, event: LdkEvent) -> Result<(), ReplayEvent> {
        let tracked = (!self.close_commit_state.is_initial_pass_drained()
            && is_tracked_replay_event(&event))
        .then(|| event.clone());
        let res = self.handle_event_inner(event).await;
        if let Some(tracked) = tracked {
            match &res {
                Ok(()) => self.close_commit_state.clear_replayed_event(&tracked),
                Err(_) => self.close_commit_state.record_replayed_event(tracked),
            }
        }
        res
    }

    async fn handle_event_inner(&self, event: LdkEvent) -> Result<(), ReplayEvent> {
        self.replay_once_processor_stops().await?;
        if matches!(event, LdkEvent::SpliceNegotiationFailed { .. }) {
            self.replay_until_saved(&event)?;
        }
        match event {
            LdkEvent::FundingGenerationReady {
                temporary_channel_id,
                counterparty_node_id,
                channel_value_satoshis,
                output_script,
                user_channel_id,
            } => {
                // Construct the raw transaction with the output that is paid the amount of the
                // channel.
                let confirmation_target = ConfirmationTarget::ChannelFunding;

                // We set nLockTime to the current height to discourage fee sniping.
                let cur_height = self.channel_manager.current_best_block().height;
                let locktime = LockTime::from_height(cur_height).unwrap_or(LockTime::ZERO);

                // Look up and remove any pending fee-rate override for this channel.
                let fee_rate_override = self
                    .pending_funding_fee_rates
                    .lock()
                    .expect("lock")
                    .remove(&user_channel_id);

                // Sign the final funding transaction and broadcast it.
                let channel_amount = Amount::from_sat(channel_value_satoshis);
                let selection = match self.wallet.begin_selection().await {
                    Ok(selection) => selection,
                    Err(e) => {
                        log_error!(
                            self.logger,
                            "Not funding channel {}: {}",
                            temporary_channel_id,
                            e
                        );
                        return Err(ReplayEvent());
                    }
                };
                let funding_transaction = self
                    .wallet
                    .create_funding_transaction(
                        &selection,
                        user_channel_id,
                        output_script.clone(),
                        channel_amount,
                        confirmation_target,
                        locktime,
                        fee_rate_override,
                    )
                    .await;
                match funding_transaction {
                    Ok(final_tx) => {
                        // LDK reports a transaction it took and then lets go, but not one it
                        // never took. For the latter the wallet state held for the transaction
                        // is returned here.
                        let release_unused_funding = |tx: bitcoin::Transaction| async {
                            let released = self
                                .wallet
                                .release_unused_open(selection.owners(), tx)
                                .await;
                            if let Err(e) = &released {
                                log_error!(
									self.logger,
									"Failed to release the inputs of an unused funding transaction: {}",
									e
								);
                            }
                            released
                        };

                        // Record what the transaction is before handing it to LDK, which is what
                        // authorizes either party to broadcast it. LDK identifies the funding
                        // output by the same script and value, and derives the channel's id from
                        // that outpoint, so the fact matches the channel LDK will report from here
                        // on rather than the temporary one this event carries.
                        let txid = final_tx.compute_txid();
                        let funding_vout = final_tx
                            .output
                            .iter()
                            .position(|output| {
                                output.script_pubkey == output_script
                                    && output.value == channel_amount
                            })
                            .and_then(|index| u16::try_from(index).ok());
                        if let Some(vout) = funding_vout {
                            let funding_txo = LdkOutPoint { txid, index: vout };
                            let channel = Channel {
                                counterparty_node_id,
                                channel_id: ChannelId::v1_from_funding_outpoint(funding_txo),
                            };
                            let facts = ChannelTxFacts::new(txid)
                                .with_outputs(
                                    &channel,
                                    Some(UserChannelId(user_channel_id)),
                                    ChannelOutputRole::Funding,
                                    [vout as u32],
                                )
                                .with_locked_inputs(
                                    final_tx.input.iter().map(|txin| txin.previous_output),
                                );
                            match self.wallet.record_own_funding_tx_facts(facts).await {
                                Ok(FactsRecordOutcome::Recorded) => {}
                                // Admitted however full the store is, the report can only be
                                // refused as too large a record, which one funding output and
                                // the inputs of a transaction do not make. Replaying would meet
                                // the same refusal, so the
                                // channel is funded with a transaction this node will report
                                // without a classification.
                                Ok(FactsRecordOutcome::Incomplete) => {
                                    log_error!(
										self.logger,
										"Funding channel {} with a transaction this node could not describe",
										temporary_channel_id,
									);
                                }
                                Err(e) => {
                                    log_error!(
										self.logger,
										"Failed to record the funding transaction of channel {}: {}",
										temporary_channel_id,
										e,
									);
                                    // The replayed event builds another transaction.
                                    let _ = release_unused_funding(final_tx).await;
                                    return Err(ReplayEvent());
                                }
                            }
                        } else {
                            log_error!(
								self.logger,
								"Failed to locate the funding output of channel {} in the transaction funding it",
								temporary_channel_id,
							);
                        }

                        let unused_tx = final_tx.clone();
                        let result = self.channel_manager.funding_transaction_generated(
                            temporary_channel_id,
                            counterparty_node_id,
                            final_tx,
                        );

                        // A failed release stopped the node or left only the addresses marked used.
                        if result.is_err() && release_unused_funding(unused_tx).await.is_err() {
                            return Err(ReplayEvent());
                        }
                        match result {
                            Ok(()) => {}
                            Err(APIError::APIMisuseError { err }) => {
                                log_error!(
                                    self.logger,
                                    "Encountered APIMisuseError, this should never happen: {}",
                                    err
                                );
                                debug_assert!(false, "APIMisuseError: {}", err);
                            }
                            Err(APIError::ChannelUnavailable { err }) => {
                                log_error!(
									self.logger,
									"Failed to process funding transaction as channel went away before we could fund it: {}",
									err
								);
                            }
                            Err(err) => {
                                log_error!(
                                    self.logger,
                                    "Failed to process funding transaction: {:?}",
                                    err
                                );
                            }
                        }
                    }
                    Err(Error::FailStopped) => {
                        log_error!(
                            self.logger,
                            "Not funding channel {}: the node fail-stopped",
                            temporary_channel_id
                        );
                        return Err(ReplayEvent());
                    }
                    Err(err) => {
                        log_error!(self.logger, "Failed to create funding transaction: {}", err);
                        self.channel_manager
							.force_close_broadcasting_latest_txn(
								&temporary_channel_id,
								&counterparty_node_id,
								"Failed to create funding transaction".to_string(),
							)
							.unwrap_or_else(|e| {
								log_error!(self.logger, "Failed to force close channel after funding generation failed: {:?}", e);
								debug_assert!(false,
									"Failed to force close channel after funding generation failed"
								);
							});
                    }
                }
            }
            LdkEvent::FundingTxBroadcastSafe {
                channel_id,
                user_channel_id,
                counterparty_node_id,
                funding_txo,
                ..
            } => {
                let channel = Channel {
                    counterparty_node_id,
                    channel_id,
                };
                let facts = ChannelTxFacts::new(funding_txo.txid).with_outputs(
                    &channel,
                    Some(UserChannelId(user_channel_id)),
                    ChannelOutputRole::Funding,
                    [funding_txo.vout],
                );
                self.record_channel_tx_facts(facts).await;
            }
            LdkEvent::PaymentClaimable {
                payment_id,
                payment_hash,
                purpose,
                amount_msat,
                claim_deadline,
                onion_fields,
                counterparty_skimmed_fee_msat,
                ..
            } => {
                let event_payment_id = payment_id;
                let (payment_id, mut payment_info) = self
                    .resolve_inbound_payment_id(event_payment_id, &payment_hash)
                    .await?;

                if let Some((tlv_type, _)) = onion_fields
                    .as_ref()
                    .and_then(|fields| fields.custom_tlvs().iter().find(|(id, _)| id % 2 == 0))
                {
                    log_info!(
						self.logger,
						"Refusing inbound payment with hash {} as the sender included unknown required TLVs (incl {})",
						hex_utils::to_string(&payment_hash.0),
						tlv_type,
					);
                    self.record_receive_failure(
                        payment_hash,
                        PaymentReceiveFailureReason::UnknownRequiredTlv {
                            tlv_type: *tlv_type,
                        },
                    );
                    let error_code = FailureCode::InvalidOnionPayload(Some((*tlv_type, 0)));
                    self.refuse_if_fail_stopped()?;
                    self.channel_manager
                        .fail_htlc_backwards_with_reason(&payment_hash, error_code);
                    return Ok(());
                }

                if let Some(info) = payment_info.as_ref() {
                    if info.direction == PaymentDirection::Outbound {
                        log_info!(
							self.logger,
							"Refused inbound payment with ID {}: circular payments are unsupported.",
							payment_id
						);
                        self.record_receive_failure(
                            payment_hash,
                            PaymentReceiveFailureReason::CircularPayment,
                        );
                        self.refuse_if_fail_stopped()?;
                        self.channel_manager.fail_htlc_backwards(&payment_hash);
                        return Ok(());
                    }

                    if info.status == PaymentStatus::Succeeded
                        || matches!(&info.kind, PaymentKind::Spontaneous { .. })
                    {
                        let stored_preimage = match &info.kind {
                            PaymentKind::Bolt11 { preimage, .. }
                            | PaymentKind::Bolt12Offer { preimage, .. }
                            | PaymentKind::Bolt12Refund { preimage, .. }
                            | PaymentKind::Spontaneous { preimage, .. } => *preimage,
                            _ => None,
                        };

                        if let Some(preimage) = stored_preimage {
                            log_info!(
                                self.logger,
                                "Re-claiming previously succeeded payment with hash {} of {}msat",
                                hex_utils::to_string(&payment_hash.0),
                                amount_msat,
                            );
                            let is_bolt11 =
                                matches!(purpose, PaymentPurpose::Bolt11InvoicePayment { .. });
                            self.claim_inbound_funds(is_bolt11, payment_hash, payment_id, preimage)
                                .await?;
                            return Ok(());
                        }

                        log_info!(
                            self.logger,
                            "Refused duplicate inbound payment from payment hash {} of {}msat",
                            hex_utils::to_string(&payment_hash.0),
                            amount_msat,
                        );
                        self.record_receive_failure(
                            payment_hash,
                            PaymentReceiveFailureReason::DuplicatePayment,
                        );
                        self.refuse_if_fail_stopped()?;
                        self.channel_manager.fail_htlc_backwards(&payment_hash);
                        return Ok(());
                    }
                }

                if counterparty_skimmed_fee_msat > 0 {
                    let max_total_opening_fee_msat = match &purpose {
                        PaymentPurpose::Bolt11InvoicePayment { .. } => onion_fields
                            .as_ref()
                            .and_then(|fields| fields.payment_metadata.as_ref())
                            .and_then(|metadata| {
                                Self::lsps2_max_total_opening_fee_msat(
                                    metadata,
                                    amount_msat,
                                    counterparty_skimmed_fee_msat,
                                )
                            }),
                        PaymentPurpose::Bolt12OfferPayment {
                            payment_context, ..
                        } => payment_context
                            .payment_metadata
                            .as_ref()
                            .and_then(|metadata| {
                                Self::lsps2_bolt12_max_total_opening_fee_msat(
                                    metadata,
                                    amount_msat,
                                    counterparty_skimmed_fee_msat,
                                )
                            }),
                        _ => None,
                    };

                    let Some(max_total_opening_fee_msat) = max_total_opening_fee_msat else {
                        log_info!(
							self.logger,
							"Refusing inbound payment with hash {} as the counterparty withheld {}msat without valid LSPS2 payment metadata",
							hex_utils::to_string(&payment_hash.0),
							counterparty_skimmed_fee_msat,
						);
                        self.record_receive_failure(
                            payment_hash,
                            PaymentReceiveFailureReason::UnexpectedSkimmedFee {
                                counterparty_skimmed_fee_msat,
                            },
                        );
                        self.fail_claimable_payment(payment_id, &payment_hash)
                            .await?;
                        return Ok(());
                    };

                    if counterparty_skimmed_fee_msat > max_total_opening_fee_msat {
                        log_info!(
							self.logger,
							"Refusing inbound payment with hash {} as the counterparty-withheld fee of {}msat exceeds our limit of {}msat",
							hex_utils::to_string(&payment_hash.0),
							counterparty_skimmed_fee_msat,
							max_total_opening_fee_msat,
						);
                        self.record_receive_failure(
                            payment_hash,
                            PaymentReceiveFailureReason::ExcessiveSkimmedFee {
                                counterparty_skimmed_fee_msat,
                                max_total_opening_fee_msat,
                            },
                        );
                        self.fail_claimable_payment(payment_id, &payment_hash)
                            .await?;
                        return Ok(());
                    }
                }

                let pending_update = payment_info.as_ref().and_then(|info| match &info.kind {
                    PaymentKind::Bolt11 { .. } | PaymentKind::Bolt12Offer { .. } => {
                        Some(PaymentDetailsUpdate {
                            amount_msat: Some(Some(amount_msat)),
                            counterparty_skimmed_fee_msat: Some(
                                (counterparty_skimmed_fee_msat > 0)
                                    .then_some(counterparty_skimmed_fee_msat),
                            ),
                            ..PaymentDetailsUpdate::new(payment_id)
                        })
                    }
                    _ => {
                        debug_assert_eq!(
                            counterparty_skimmed_fee_msat, 0,
                            "We only expect the counterparty to withhold fees for LSPS2 invoice payments."
                        );
                        None
                    }
                });

                if purpose.preimage().is_none() {
                    if let PaymentPurpose::Bolt11InvoicePayment {
                        payment_preimage: None,
                        payment_secret,
                        ..
                    } = &purpose
                    {
                        if payment_info.is_none()
                            && !self.config.manually_handle_unknown_bolt11_payments
                        {
                            log_info!(
                                self.logger,
                                "Refusing unknown BOLT11 payment with hash {} of {}msat",
                                hex_utils::to_string(&payment_hash.0),
                                amount_msat,
                            );
                            self.record_receive_failure(
                                payment_hash,
                                PaymentReceiveFailureReason::UnknownPaymentHash,
                            );
                            self.refuse_if_fail_stopped()?;
                            self.channel_manager.fail_htlc_backwards(&payment_hash);
                            return Ok(());
                        }

                        // Check circular outbound before accepting a manual-claim payment.
                        {
                            let claim_guard = self.payment_hash_index.lock_claim().await;
                            let payment_guard = self.payment_store.write_lock().await;
                            if self
                                .has_active_circular_outbound_locked(
                                    &claim_guard,
                                    &payment_guard,
                                    &payment_hash,
                                )
                                .await?
                            {
                                drop(payment_guard);
                                drop(claim_guard);
                                log_info!(
                                    self.logger,
                                    "Refused inbound payment with ID {}: circular payments are unsupported.",
                                    payment_id
                                );
                                self.record_receive_failure(
                                    payment_hash,
                                    PaymentReceiveFailureReason::CircularPayment,
                                );
                                self.refuse_if_fail_stopped()?;
                                self.channel_manager.fail_htlc_backwards(&payment_hash);
                                return Ok(());
                            }
                        }

                        if let Some(update) = pending_update {
                            if let Err(e) = self.payment_store.update(update).await {
                                log_error!(self.logger, "Failed to access payment store: {}", e);
                                return Err(ReplayEvent());
                            }
                        } else if payment_info.is_none() {
                            let kind = PaymentKind::Bolt11 {
                                hash: payment_hash,
                                preimage: None,
                                secret: Some(*payment_secret),
                                counterparty_skimmed_fee_msat: (counterparty_skimmed_fee_msat > 0)
                                    .then_some(counterparty_skimmed_fee_msat),
                            };
                            let payment = PaymentDetails::new(
                                payment_id,
                                kind,
                                Some(amount_msat),
                                None,
                                PaymentDirection::Inbound,
                                PaymentStatus::Pending,
                            );

                            if let Err(e) = self
                                .insert_unrecorded_payment(event_payment_id, payment.clone())
                                .await
                            {
                                log_error!(
                                    self.logger,
                                    "Failed to insert payment with ID {}: {}",
                                    payment_id,
                                    e
                                );
                                return Err(ReplayEvent());
                            }
                            payment_info = Some(payment);
                        }

                        if let Some(info) = payment_info {
                            if let PaymentKind::Bolt11 { preimage, .. } = info.kind {
                                debug_assert!(
                                    preimage.is_none(),
                                    "We would have registered the preimage if we knew"
                                );

                                let custom_records = onion_fields
                                    .map(|cf| {
                                        cf.custom_tlvs().into_iter().map(|tlv| tlv.into()).collect()
                                    })
                                    .unwrap_or_default();
                                let event = Event::PaymentClaimable {
                                    payment_id,
                                    payment_hash,
                                    claimable_amount_msat: amount_msat,
                                    claim_deadline,
                                    custom_records,
                                };
                                let commit = self.emit_single_event(&event).await?;
                                self.push_commit(commit);
                                return Ok(());
                            }
                        }
                    } else if let Some(update) = pending_update {
                        if let Err(e) = self.payment_store.update(update).await {
                            log_error!(self.logger, "Failed to access payment store: {}", e);
                            return Err(ReplayEvent());
                        }
                    }

                    log_error!(
                        self.logger,
                        "Failed to claim payment with ID {}: preimage unknown.",
                        payment_id,
                    );
                    self.record_receive_failure(
                        payment_hash,
                        PaymentReceiveFailureReason::UnknownPreimage,
                    );
                    self.refuse_if_fail_stopped()?;
                    self.channel_manager.fail_htlc_backwards(&payment_hash);

                    let update = PaymentDetailsUpdate {
                        hash: Some(Some(payment_hash)),
                        status: Some(PaymentStatus::Failed),
                        ..PaymentDetailsUpdate::new(payment_id)
                    };
                    match self.payment_store.update(update).await {
                        Ok(_) => return Ok(()),
                        Err(e) => {
                            log_error!(self.logger, "Failed to access payment store: {}", e);
                            return Err(ReplayEvent());
                        }
                    };
                }

                log_info!(
                    self.logger,
                    "Received payment from payment hash {} of {}msat",
                    hex_utils::to_string(&payment_hash.0),
                    amount_msat,
                );
                let is_bolt11 = matches!(purpose, PaymentPurpose::Bolt11InvoicePayment { .. });
                let should_insert_payment = payment_info.is_none();
                let (preimage, new_payment) = match purpose {
                    PaymentPurpose::Bolt11InvoicePayment {
                        payment_preimage: Some(preimage),
                        payment_secret,
                        ..
                    } => {
                        let new_payment = should_insert_payment.then(|| {
                            PaymentDetails::new(
                                payment_id,
                                PaymentKind::Bolt11 {
                                    hash: payment_hash,
                                    preimage: Some(preimage),
                                    secret: Some(payment_secret),
                                    counterparty_skimmed_fee_msat: (counterparty_skimmed_fee_msat
                                        > 0)
                                    .then_some(counterparty_skimmed_fee_msat),
                                },
                                Some(amount_msat),
                                None,
                                PaymentDirection::Inbound,
                                PaymentStatus::Pending,
                            )
                        });
                        (preimage, new_payment)
                    }
                    PaymentPurpose::Bolt12OfferPayment {
                        payment_preimage: Some(preimage),
                        payment_secret,
                        payment_context,
                        ..
                    } => {
                        let new_payment = should_insert_payment.then(|| {
                            PaymentDetails::new(
                                payment_id,
                                PaymentKind::Bolt12Offer {
                                    hash: Some(payment_hash),
                                    preimage: Some(preimage),
                                    secret: Some(payment_secret),
                                    counterparty_skimmed_fee_msat: (counterparty_skimmed_fee_msat
                                        > 0)
                                    .then_some(counterparty_skimmed_fee_msat),
                                    offer_id: payment_context.offer_id,
                                    payer_note: payment_context
                                        .invoice_request
                                        .payer_note_truncated,
                                    quantity: payment_context.invoice_request.quantity,
                                },
                                Some(amount_msat),
                                None,
                                PaymentDirection::Inbound,
                                PaymentStatus::Pending,
                            )
                        });
                        (preimage, new_payment)
                    }
                    PaymentPurpose::Bolt12RefundPayment {
                        payment_preimage: Some(preimage),
                        payment_secret,
                        ..
                    } => {
                        let new_payment = should_insert_payment.then(|| {
                            PaymentDetails::new(
                                payment_id,
                                PaymentKind::Bolt12Refund {
                                    hash: Some(payment_hash),
                                    preimage: Some(preimage),
                                    secret: Some(payment_secret),
                                    payer_note: None,
                                    quantity: None,
                                },
                                Some(amount_msat),
                                None,
                                PaymentDirection::Inbound,
                                PaymentStatus::Pending,
                            )
                        });
                        (preimage, new_payment)
                    }
                    PaymentPurpose::SpontaneousPayment(preimage) => {
                        let new_payment = should_insert_payment.then(|| {
                            PaymentDetails::new(
                                payment_id,
                                PaymentKind::Spontaneous {
                                    hash: payment_hash,
                                    preimage: Some(preimage),
                                },
                                Some(amount_msat),
                                None,
                                PaymentDirection::Inbound,
                                PaymentStatus::Pending,
                            )
                        });
                        (preimage, new_payment)
                    }
                    _ => unreachable!("purpose.preimage().is_none() returned above"),
                };

                // Lock order: `claim_lock` (held through `claim_funds`) -> `lightning_store`.
                let claim_guard = self.payment_hash_index.lock_claim().await;
                let payment_guard = self.payment_store.write_lock().await;
                let legacy_existing = if event_payment_id.is_none() {
                    payment_guard.lookup(&payment_id).await.map_err(|e| {
                        log_error!(self.logger, "Failed to access payment store: {}", e);
                        ReplayEvent()
                    })?
                } else {
                    None
                };
                let raced_legacy_outbound = legacy_existing
                    .as_ref()
                    .is_some_and(|rec| rec.details.direction == PaymentDirection::Outbound);
                // This claim's own record means its preimage may be out: never fail its HTLCs back.
                let replays_own_claim = event_payment_id.is_some() && !should_insert_payment;
                if raced_legacy_outbound
                    || (!replays_own_claim
                        && self
                            .has_active_circular_outbound_locked(
                                &claim_guard,
                                &payment_guard,
                                &payment_hash,
                            )
                            .await?)
                {
                    drop(payment_guard);
                    drop(claim_guard);
                    log_info!(
                        self.logger,
                        "Refused inbound payment with ID {}: circular payments are unsupported.",
                        payment_id
                    );
                    self.record_receive_failure(
                        payment_hash,
                        PaymentReceiveFailureReason::CircularPayment,
                    );
                    self.refuse_if_fail_stopped()?;
                    self.channel_manager.fail_htlc_backwards(&payment_hash);
                    return Ok(());
                }

                let stored_to_write = if let Some(details) = new_payment {
                    debug_assert!(details.kind.is_lightning_payment());
                    if event_payment_id == Some(payment_id) {
                        Some(StoredPaymentDetails::new_unemitted(details))
                    } else {
                        Some(StoredPaymentDetails {
                            details,
                            emitted_claim_ids: legacy_existing
                                .as_ref()
                                .map(|s| s.emitted_claim_ids.clone())
                                .unwrap_or_default(),
                            attempt: legacy_existing.as_ref().and_then(|s| s.attempt),
                            failure_reason: legacy_existing.as_ref().and_then(|s| s.failure_reason),
                        })
                    }
                } else if let Some(update) = pending_update {
                    let existing = if event_payment_id.is_none() {
                        legacy_existing
                    } else {
                        payment_guard.lookup(&payment_id).await.map_err(|e| {
                            log_error!(self.logger, "Failed to access payment store: {}", e);
                            ReplayEvent()
                        })?
                    };
                    existing.and_then(|mut s| s.update(update).then_some(s))
                } else {
                    None
                };

                let hash_to_write = if is_bolt11 {
                    self.payment_hash_index
                        .plan_inbound_update_with_guard(
                            &claim_guard,
                            &payment_guard,
                            &payment_hash,
                            payment_id,
                        )
                        .await
                        .map_err(|e| {
                            log_error!(
                                self.logger,
                                "Failed to plan payment hash barrier for hash {} / ID {}: {}",
                                hex_utils::to_string(&payment_hash.0),
                                payment_id,
                                e
                            );
                            ReplayEvent()
                        })?
                } else {
                    None
                };

                let mut ops = Vec::with_capacity(
                    usize::from(stored_to_write.is_some()) + usize::from(hash_to_write.is_some()),
                );
                if let Some(ref stored) = stored_to_write {
                    payment_guard.invalidate(&payment_id);
                    ops.push(payment_guard.put_op(stored));
                }
                if let Some(ref entry) = hash_to_write {
                    self.payment_hash_index.pre_evict(&payment_hash);
                    ops.push(PaymentHashIndex::entry_op(&payment_hash, Some(entry)));
                }
                if !ops.is_empty() {
                    if let Err(e) = BatchKVStore::write_batch(payment_guard.kv_store(), ops).await {
                        log_error!(
                            self.logger,
                            "Failed to persist claimable payment batch for hash {} / ID {}: {}",
                            hex_utils::to_string(&payment_hash.0),
                            payment_id,
                            e
                        );
                        return Err(ReplayEvent());
                    }
                    if let Some(stored) = stored_to_write {
                        payment_guard.commit_insert(stored);
                    }
                    if let Some(entry) = hash_to_write {
                        self.payment_hash_index
                            .commit_entry(payment_hash, Some(entry));
                    }
                }
                drop(payment_guard);
                self.refuse_if_fail_stopped()?;
                self.channel_manager.claim_funds(preimage);
                drop(claim_guard);
            }
            LdkEvent::PaymentClaimed {
                payment_id: event_payment_id,
                payment_hash,
                purpose,
                amount_msat,
                receiver_node_id: _,
                htlcs: _,
                sender_intended_total_msat: _,
                onion_fields,
            } => {
                let claim_guard = self.payment_hash_index.lock_claim().await;
                let (payment_id, existing) = match self
                    .resolve_inbound_payment_id_stored(event_payment_id, &payment_hash)
                    .await
                {
                    Ok(resolved) => resolved,
                    Err(_) => {
                        drop(claim_guard);
                        return Err(self.backoff_transient().await);
                    }
                };
                let claim_id = event_payment_id.unwrap_or(payment_id);
                log_info!(
                    self.logger,
                    "Claimed payment with ID {} from payment hash {} of {}msat.",
                    payment_id,
                    hex_utils::to_string(&payment_hash.0),
                    amount_msat,
                );

                if existing.as_ref().is_some_and(is_outbound) {
                    drop(claim_guard);
                    self.end_claim_over_send(payment_id, &payment_hash, claim_id);
                    return Ok(());
                }

                let is_bolt11 = matches!(purpose, PaymentPurpose::Bolt11InvoicePayment { .. });

                if existing
                    .as_ref()
                    .is_some_and(|stored| is_already_claimed(stored, claim_id))
                {
                    if is_bolt11 {
                        if let Err(e) = self
                            .payment_hash_index
                            .record_if_not_claimed_locked(
                                &claim_guard,
                                &self.payment_store,
                                &payment_hash,
                                payment_id,
                            )
                            .await
                        {
                            log_error!(
                                self.logger,
                                "Failed to persist payment hash index for hash {} / ID {}: {}",
                                hex_utils::to_string(&payment_hash.0),
                                payment_id,
                                e
                            );
                            drop(claim_guard);
                            return Err(self.backoff_transient().await);
                        }
                    }
                    if let Some(commit) = self
                        .pending_claim_commits
                        .lock()
                        .expect("lock")
                        .remove(&claim_id)
                    {
                        self.push_commit(commit);
                    }
                    drop(claim_guard);
                    self.reset_backoff();
                    log_debug!(
                        self.logger,
                        "Skipping duplicate PaymentReceived for already-claimed payment ID {} (hash {}).",
                        payment_id,
                        hex_utils::to_string(&payment_hash.0),
                    );
                    return Ok(());
                }

                let (update, kind_for_insert) = match purpose {
                    PaymentPurpose::Bolt11InvoicePayment {
                        payment_preimage,
                        payment_secret,
                        ..
                    } => {
                        let kind = PaymentKind::Bolt11 {
                            hash: payment_hash,
                            preimage: payment_preimage,
                            secret: Some(payment_secret),
                            counterparty_skimmed_fee_msat: None,
                        };
                        let update = PaymentDetailsUpdate {
                            preimage: Some(payment_preimage),
                            secret: Some(Some(payment_secret)),
                            amount_msat: Some(Some(amount_msat)),
                            status: Some(PaymentStatus::Succeeded),
                            emitted_claim_id: Some(claim_id),
                            ..PaymentDetailsUpdate::new(payment_id)
                        };
                        (update, kind)
                    }
                    PaymentPurpose::Bolt12OfferPayment {
                        payment_preimage,
                        payment_secret,
                        payment_context,
                        ..
                    } => {
                        let kind = PaymentKind::Bolt12Offer {
                            hash: Some(payment_hash),
                            preimage: payment_preimage,
                            secret: Some(payment_secret),
                            counterparty_skimmed_fee_msat: None,
                            offer_id: payment_context.offer_id,
                            payer_note: payment_context.invoice_request.payer_note_truncated,
                            quantity: payment_context.invoice_request.quantity,
                        };
                        let update = PaymentDetailsUpdate {
                            preimage: Some(payment_preimage),
                            secret: Some(Some(payment_secret)),
                            amount_msat: Some(Some(amount_msat)),
                            status: Some(PaymentStatus::Succeeded),
                            emitted_claim_id: Some(claim_id),
                            ..PaymentDetailsUpdate::new(payment_id)
                        };
                        (update, kind)
                    }
                    PaymentPurpose::Bolt12RefundPayment {
                        payment_preimage,
                        payment_secret,
                        ..
                    } => {
                        let kind = PaymentKind::Bolt12Refund {
                            hash: Some(payment_hash),
                            preimage: payment_preimage,
                            secret: Some(payment_secret),
                            payer_note: None,
                            quantity: None,
                        };
                        let update = PaymentDetailsUpdate {
                            preimage: Some(payment_preimage),
                            secret: Some(Some(payment_secret)),
                            amount_msat: Some(Some(amount_msat)),
                            status: Some(PaymentStatus::Succeeded),
                            emitted_claim_id: Some(claim_id),
                            ..PaymentDetailsUpdate::new(payment_id)
                        };
                        (update, kind)
                    }
                    PaymentPurpose::SpontaneousPayment(preimage) => {
                        let kind = PaymentKind::Spontaneous {
                            hash: payment_hash,
                            preimage: Some(preimage),
                        };
                        let update = PaymentDetailsUpdate {
                            preimage: Some(Some(preimage)),
                            amount_msat: Some(Some(amount_msat)),
                            status: Some(PaymentStatus::Succeeded),
                            emitted_claim_id: Some(claim_id),
                            ..PaymentDetailsUpdate::new(payment_id)
                        };
                        (update, kind)
                    }
                };

                let already_delivered = self
                    .pending_claim_commits
                    .lock()
                    .expect("lock")
                    .contains_key(&claim_id);
                if !already_delivered {
                    if is_bolt11 {
                        if let Err(e) = self
                            .payment_hash_index
                            .record_if_not_claimed_locked(
                                &claim_guard,
                                &self.payment_store,
                                &payment_hash,
                                payment_id,
                            )
                            .await
                        {
                            log_error!(
                                self.logger,
                                "Failed to persist payment hash index for hash {} / ID {}: {}",
                                hex_utils::to_string(&payment_hash.0),
                                payment_id,
                                e
                            );
                            drop(claim_guard);
                            return Err(self.backoff_transient().await);
                        }
                    }

                    let counterparty_skimmed_fee_msat = existing
                        .as_ref()
                        .and_then(|stored| match &stored.details.kind {
                            PaymentKind::Bolt11 {
                                counterparty_skimmed_fee_msat,
                                ..
                            }
                            | PaymentKind::Bolt12Offer {
                                counterparty_skimmed_fee_msat,
                                ..
                            } => *counterparty_skimmed_fee_msat,
                            PaymentKind::Bolt12Refund { .. }
                            | PaymentKind::Onchain { .. }
                            | PaymentKind::Spontaneous { .. } => None,
                        })
                        .unwrap_or(0);

                    let event = Event::PaymentReceived {
                        payment_id,
                        payment_hash,
                        amount_msat,
                        custom_records: onion_fields
                            .map(|cf| cf.custom_tlvs().into_iter().map(|tlv| tlv.into()).collect())
                            .unwrap_or_default(),
                        claim_id: Some(claim_id),
                        counterparty_skimmed_fee_msat: Some(counterparty_skimmed_fee_msat),
                    };

                    drop(claim_guard);
                    let commit = self.emit_single_event(&event).await?;
                    self.pending_claim_commits
                        .lock()
                        .expect("lock")
                        .insert(claim_id, commit);
                } else {
                    drop(claim_guard);
                }

                // The locks were free during delivery: a send may hold `payment_id` by now.
                let claim_guard = self.payment_hash_index.lock_claim().await;
                let payment_guard = self.payment_store.write_lock().await;
                let re_read = match payment_guard
                    .lookup(&payment_id)
                    .await
                    .map_err(DataStoreReadError::into_persistence_error)
                {
                    Ok(re_read) => re_read,
                    Err(e) => {
                        log_error!(self.logger, "Failed to access payment store: {}", e);
                        drop(payment_guard);
                        drop(claim_guard);
                        return Err(self.backoff_transient().await);
                    }
                };
                if re_read.as_ref().is_some_and(is_outbound) {
                    drop(payment_guard);
                    drop(claim_guard);
                    self.end_claim_over_send(payment_id, &payment_hash, claim_id);
                    return Ok(());
                }
                let hash_to_write = if is_bolt11 {
                    match self
                        .payment_hash_index
                        .plan_inbound_update_with_guard(
                            &claim_guard,
                            &payment_guard,
                            &payment_hash,
                            payment_id,
                        )
                        .await
                    {
                        Ok(planned) => planned,
                        Err(e) => {
                            log_error!(
                                self.logger,
                                "Failed to plan payment hash index for hash {} / ID {}: {}",
                                hex_utils::to_string(&payment_hash.0),
                                payment_id,
                                e
                            );
                            drop(payment_guard);
                            drop(claim_guard);
                            return Err(self.backoff_transient().await);
                        }
                    }
                } else {
                    None
                };

                let stored_to_write = if re_read
                    .as_ref()
                    .is_some_and(|stored| is_already_claimed(stored, claim_id))
                {
                    None
                } else {
                    match re_read {
                        Some(mut existing_rec) => {
                            existing_rec.update(update).then_some(existing_rec)
                        }
                        None => {
                            let payment = PaymentDetails::new(
                                payment_id,
                                kind_for_insert,
                                Some(amount_msat),
                                None,
                                PaymentDirection::Inbound,
                                PaymentStatus::Succeeded,
                            );
                            Some(StoredPaymentDetails::new_with_emitted_claim(
                                payment, claim_id,
                            ))
                        }
                    }
                };

                let mut ops = Vec::with_capacity(
                    usize::from(stored_to_write.is_some()) + usize::from(hash_to_write.is_some()),
                );
                if let Some(ref stored) = stored_to_write {
                    debug_assert!(stored.details.kind.is_lightning_payment());
                    payment_guard.invalidate(&payment_id);
                    ops.push(payment_guard.put_op(stored));
                }
                if let Some(ref entry) = hash_to_write {
                    self.payment_hash_index.pre_evict(&payment_hash);
                    ops.push(PaymentHashIndex::entry_op(&payment_hash, Some(entry)));
                }
                let write_res = if ops.is_empty() {
                    Ok(())
                } else {
                    BatchKVStore::write_batch(payment_guard.kv_store(), ops)
                        .await
                        .map_err(|e| {
                            log_error!(
                                self.logger,
                                "Failed to commit claimed payment batch for ID {}: {}",
                                payment_id,
                                e
                            );
                            Error::PersistenceFailed
                        })
                };
                if write_res.is_ok() {
                    if let Some(stored) = stored_to_write {
                        payment_guard.commit_insert(stored);
                    }
                    if let Some(entry) = hash_to_write {
                        self.payment_hash_index
                            .commit_entry(payment_hash, Some(entry));
                    }
                }
                drop(payment_guard);
                drop(claim_guard);

                match write_res {
                    Ok(()) => {
                        if let Some(commit) = self
                            .pending_claim_commits
                            .lock()
                            .expect("lock")
                            .remove(&claim_id)
                        {
                            self.push_commit(commit);
                        }
                        self.reset_backoff();
                        return Ok(());
                    }
                    Err(_) => {
                        return Err(self.backoff_transient().await);
                    }
                }
            }
            LdkEvent::PaymentSent {
                payment_id,
                payment_preimage,
                payment_hash,
                fee_paid_msat,
                bolt12_invoice,
                ..
            } => {
                let payment_id = if let Some(id) = payment_id {
                    id
                } else {
                    debug_assert!(false, "payment_id should always be set.");
                    return Ok(());
                };

                let mut record_id = match self.locate_outbound(payment_id, Some(payment_hash)).await
                {
                    Ok(Located::Record(record_id)) => record_id,
                    Ok(Located::Absent) => payment_id,
                    Ok(Located::NotOutbound) => {
                        log_info!(
							self.logger,
							"Ignoring payment success with ID {}: it names no outbound Lightning payment.",
							payment_id
						);
                        return Ok(());
                    }
                    Ok(Located::Removed) => {
                        log_info!(
                            self.logger,
                            "Ignoring payment success with ID {}: its payment was removed.",
                            payment_id
                        );
                        return Ok(());
                    }
                    Err(e) => {
                        log_error!(self.logger, "Failed to access payment store: {}", e);
                        return Err(ReplayEvent());
                    }
                };

                #[cfg(test)]
                crate::fail_stop::TestHooks::pass(&self.fail_stop.hooks.after_locate).await;
                let mut binding = SuccessBinding::Absent;
                let mut amount_msat = None;
                let mut ended_attempt = None;
                loop {
                    self.payment_store
                        .mutate_outbound_with_hash_index_guarded(
                            &record_id,
                            Some(payment_hash),
                            &self.payment_hash_index,
                            &self.fail_stop,
                            FailStopOperation::PaymentSentWrite,
                            |current| {
                                binding = bind_success(current, payment_id, &payment_hash);
                                let current =
                                    current.filter(|_| binding == SuccessBinding::Completes)?;
                                amount_msat = current.details.amount_msat;
                                ended_attempt = current.attempt;
                                let mut updated = current.clone();
                                updated.failure_reason = None;
                                let update = PaymentDetailsUpdate {
                                    hash: Some(Some(payment_hash)),
                                    preimage: Some(Some(payment_preimage)),
                                    fee_paid_msat: Some(fee_paid_msat),
                                    status: Some(PaymentStatus::Succeeded),
                                    ..PaymentDetailsUpdate::new(record_id)
                                };
                                updated.details.update(update).then_some(updated)
                            },
                        )
                        .await
                        .map_err(|e| {
                            log_error!(self.logger, "Failed to access payment store: {}", e);
                            ReplayEvent()
                        })?;
                    match (binding, PaymentId(payment_hash.0)) {
                        (SuccessBinding::OtherPayment, key) if key != record_id => record_id = key,
                        _ => break,
                    }
                }
                if binding == SuccessBinding::Absent
                    && self
                        .removed_since_lookup(payment_id, Some(payment_hash))
                        .await?
                {
                    log_info!(
                        self.logger,
                        "Ignoring payment success with ID {}: its payment was removed.",
                        payment_id
                    );
                    return Ok(());
                }

                let payment_id = match binding {
                    SuccessBinding::Completes => {
                        log_info!(
                            self.logger,
                            "Successfully sent payment{}{} with payment hash {}",
                            amount_msat
                                .map(|amt| format!(" of {}msat", amt))
                                .unwrap_or_default(),
                            fee_paid_msat
                                .map(|fee| format!(" (fee {} msat)", fee))
                                .unwrap_or_default(),
                            hex_utils::to_string(&payment_hash.0),
                        );
                        record_id
                    }
                    SuccessBinding::NotOutbound => {
                        log_info!(
							self.logger,
							"Ignoring payment success with ID {}: it names no outbound Lightning payment.",
							payment_id
						);
                        return Ok(());
                    }
                    SuccessBinding::NotAnAttempt
                    | SuccessBinding::OtherPayment
                    | SuccessBinding::Absent => {
                        log_info!(
                            self.logger,
                            "Payment with ID {} succeeded without a matching record.",
                            payment_id
                        );
                        payment_id
                    }
                };
                let event = Event::PaymentSuccessful {
                    payment_id,
                    payment_hash,
                    payment_preimage: Some(payment_preimage),
                    fee_paid_msat,
                    bolt12_invoice: bolt12_invoice.map(Into::into),
                };

                let commit = self.emit_single_event(&event).await?;
                if let Some(attempt) = ended_attempt {
                    self.end_released(record_id, attempt).await;
                }
                self.push_commit(commit);
                return Ok(());
            }
            LdkEvent::PaymentFailed {
                payment_id,
                payment_hash,
                reason,
                ..
            } => {
                let mut record_id = match self.locate_outbound(payment_id, payment_hash).await {
                    Ok(Located::Record(record_id)) => record_id,
                    Ok(Located::Absent) => payment_id,
                    Ok(Located::NotOutbound) => {
                        log_info!(
							self.logger,
							"Ignoring payment failure with ID {}: it names no outbound Lightning payment.",
							payment_id
						);
                        return Ok(());
                    }
                    Ok(Located::Removed) => {
                        log_info!(
                            self.logger,
                            "Ignoring payment failure with ID {}: its payment was removed.",
                            payment_id
                        );
                        return Ok(());
                    }
                    Err(e) => {
                        log_error!(self.logger, "Failed to access payment store: {}", e);
                        return Err(ReplayEvent());
                    }
                };

                #[cfg(test)]
                crate::fail_stop::TestHooks::pass(&self.fail_stop.hooks.after_locate).await;
                let mut binding = FailureBinding::Absent;
                let mut ended_attempt = None;
                loop {
                    self.payment_store
                        .mutate_outbound_with_hash_index_guarded(
                            &record_id,
                            payment_hash,
                            &self.payment_hash_index,
                            &self.fail_stop,
                            FailStopOperation::PaymentFailedWrite,
                            |current| {
                                binding = bind_failure(current, payment_id, payment_hash.as_ref());
                                let current =
                                    current.filter(|_| binding == FailureBinding::Releases)?;
                                ended_attempt = current.attempt;
                                let mut updated = current.clone();
                                let update = PaymentDetailsUpdate {
                                    hash: Some(payment_hash),
                                    status: Some(PaymentStatus::Failed),
                                    ..PaymentDetailsUpdate::new(record_id)
                                };
                                let details_changed = updated.details.update(update);
                                let recorded =
                                    updated.attempt.is_some() && updated.failure_reason == reason;
                                updated.attempt = Some(current_attempt(current));
                                updated.failure_reason = reason;
                                updated.details.stamp();
                                (details_changed || !recorded).then_some(updated)
                            },
                        )
                        .await
                        .map_err(|e| {
                            log_error!(self.logger, "Failed to access payment store: {}", e);
                            ReplayEvent()
                        })?;
                    match (binding, payment_hash.map(|hash| PaymentId(hash.0))) {
                        (FailureBinding::OtherPayment, Some(key)) if key != record_id => {
                            record_id = key
                        }
                        _ => break,
                    }
                }
                if binding == FailureBinding::Absent
                    && self.removed_since_lookup(payment_id, payment_hash).await?
                {
                    log_info!(
                        self.logger,
                        "Ignoring payment failure with ID {}: its payment was removed.",
                        payment_id
                    );
                    return Ok(());
                }

                match binding {
                    FailureBinding::Releases | FailureBinding::Absent => {}
                    // LDK may emit PaymentFailed after PaymentSent. Ignore the entire late failure so
                    // it cannot alter payment metadata or emit a contradictory event.
                    FailureBinding::AfterSuccess => {
                        log_info!(
							self.logger,
							"Ignoring late payment failure for already-succeeded payment with ID {}.",
							record_id
						);
                        return Ok(());
                    }
                    FailureBinding::NotOutbound => {
                        log_info!(
							self.logger,
							"Ignoring payment failure with ID {}: it names no outbound Lightning payment.",
							payment_id
						);
                        return Ok(());
                    }
                    FailureBinding::OtherPayment => {
                        log_info!(
                            self.logger,
                            "Ignoring payment failure with ID {}: record {} is another payment's.",
                            payment_id,
                            record_id
                        );
                        return Ok(());
                    }
                    FailureBinding::OtherAttempt { current } => {
                        log_info!(
							self.logger,
							"Ignoring failure of payment ID {}: record {} is at attempt {}, which it does not name.",
							payment_id,
							record_id,
							current
						);
                        return Ok(());
                    }
                }

                // An unchanged or absent record must still emit the event, including on replay
                // after the payment update succeeded but event-queue persistence failed.
                log_info!(
                    self.logger,
                    "Failed to send payment with ID {} due to {:?}.",
                    payment_id,
                    reason
                );
                let event = Event::PaymentFailed {
                    payment_id: record_id,
                    payment_hash,
                    reason,
                };
                let commit = self.emit_single_event(&event).await?;
                if let Some(attempt) = ended_attempt {
                    self.end_released(record_id, attempt).await;
                }
                self.push_commit(commit);
                return Ok(());
            }

            LdkEvent::PaymentPathSuccessful { .. } => {}
            LdkEvent::PaymentPathFailed { .. } => {}
            LdkEvent::ProbeSuccessful { .. } => {}
            LdkEvent::ProbeFailed { .. } => {}
            LdkEvent::HTLCHandlingFailed {
                failure_type,
                failure_reason,
                ..
            } => {
                if let HTLCHandlingFailureType::Receive { payment_hash } = &failure_type {
                    let reason = self
                        .receive_failures
                        .lock()
                        .expect("lock")
                        .get(payment_hash)
                        .copied()
                        .unwrap_or(PaymentReceiveFailureReason::Other);
                    log_info!(
                        self.logger,
                        "Failed back inbound payment with hash {}: {:?} (LDK: {:?})",
                        hex_utils::to_string(&payment_hash.0),
                        reason,
                        failure_reason,
                    );
                    let event = Event::PaymentReceiveFailed {
                        payment_hash: *payment_hash,
                        reason,
                    };
                    let commit = self.emit_single_event(&event).await?;
                    // Only once delivered, so a replay of this event still finds the reason.
                    self.receive_failures
                        .lock()
                        .expect("lock")
                        .remove(payment_hash);
                    self.push_commit(commit);
                }
            }
            LdkEvent::SpendableOutputs {
                outputs,
                channel_id,
                counterparty_node_id,
            } => {
                let spendable_outpoints = sweepable_outpoints(&outputs);
                let directly_paid_outpoints = direct_outpoints(&outputs);

                // Static outputs are excluded from the sweeper; `sweepable_outpoints` leaves them
                // out of the spendable record below, and `direct_outpoints` has them recorded as
                // paid straight to the wallet instead.
                match self
                    .output_sweeper
                    .track_spendable_outputs(outputs, channel_id, counterparty_node_id, true, None)
                    .await
                {
                    Ok(_) => {}
                    Err(_) => {
                        log_error!(self.logger, "Failed to track spendable outputs");
                        return Err(ReplayEvent());
                    }
                };

                // Record which channel resolved these outputs only once the sweeper tracks them:
                // the sweep itself must never wait on bookkeeping, and the sweeper's own record
                // is durable, so a failure here costs a label rather than the funds.
                if let (Some(counterparty_node_id), Some(channel_id)) =
                    (counterparty_node_id, channel_id)
                {
                    let channel = Channel {
                        counterparty_node_id,
                        channel_id,
                    };
                    let spendable = ChannelTxFacts::per_transaction(
                        &channel,
                        None,
                        ChannelOutputRole::Spendable,
                        spendable_outpoints,
                    );
                    let directly_paid = ChannelTxFacts::per_transaction(
                        &channel,
                        None,
                        ChannelOutputRole::Direct,
                        directly_paid_outpoints,
                    );
                    for facts in spendable.into_iter().chain(directly_paid) {
                        self.record_channel_tx_facts(facts).await;
                    }
                }
            }
            LdkEvent::OpenChannelRequest {
                temporary_channel_id,
                counterparty_node_id,
                inbound_channel_request_counter,
                funding_satoshis,
                channel_type,
                channel_negotiation_type: _,
                is_announced,
                params: _,
            } => {
                if let Err(refusal) = check_inbound_channel(
                    self.config.inbound_channel_peer_allowlist.as_deref(),
                    self.config.zero_fee_commitments_policy,
                    &counterparty_node_id,
                    &channel_type,
                ) {
                    log_warn!(
                        self.logger,
                        "Rejecting inbound channel from peer {}: {}",
                        counterparty_node_id,
                        refusal,
                    );
                    self.channel_manager
                        .force_close_broadcasting_latest_txn(
                            &temporary_channel_id,
                            &counterparty_node_id,
                            refusal.to_string(),
                        )
                        .unwrap_or_else(|e| {
                            log_error!(self.logger, "Failed to reject channel: {:?}", e);
                        });
                    return Ok(());
                }

                if is_announced {
                    if let Err(err) = may_announce_channel(&*self.config) {
                        log_error!(self.logger, "Rejecting inbound announced channel from peer {} due to missing configuration: {}", counterparty_node_id, err);

                        self.channel_manager
                            .force_close_broadcasting_latest_txn(
                                &temporary_channel_id,
                                &counterparty_node_id,
                                "Channel request rejected".to_string(),
                            )
                            .unwrap_or_else(|e| {
                                log_error!(self.logger, "Failed to reject channel: {:?}", e);
                            });
                        return Ok(());
                    }
                }

                let anchor_channel = crate::requires_anchor_channel_type(&channel_type);
                let required_reserve_sats = crate::new_channel_anchor_reserve_sats(
                    &self.config,
                    &counterparty_node_id,
                    anchor_channel,
                );

                if required_reserve_sats > 0 {
                    let cur_anchor_reserve_sats = crate::total_anchor_channels_reserve_sats(
                        &self.channel_manager,
                        &self.config,
                    );
                    let spendable_amount_sats = self
                        .wallet
                        .get_spendable_amount_sats(cur_anchor_reserve_sats)
                        .unwrap_or(0);

                    if spendable_amount_sats < required_reserve_sats {
                        log_error!(
							self.logger,
							"Rejecting inbound Anchor channel from peer {} due to insufficient available on-chain reserves. Available: {}/{}sats",
							counterparty_node_id,
							spendable_amount_sats,
							required_reserve_sats,
						);
                        self.channel_manager
                            .force_close_broadcasting_latest_txn(
                                &temporary_channel_id,
                                &counterparty_node_id,
                                "Channel request rejected".to_string(),
                            )
                            .unwrap_or_else(|e| {
                                log_error!(self.logger, "Failed to reject channel: {:?}", e);
                            });
                        return Ok(());
                    }
                }

                let user_channel_id: u128 = u128::from_ne_bytes(
                    self.keys_manager.get_secure_random_bytes()[..16]
                        .try_into()
                        .expect("slice is exactly 16 bytes"),
                );
                // If the peer is a configured LSP node, its trust_peer_0conf flag is honored too.
                let allow_0conf =
                    trusts_peer_0conf(&self.config, &self.liquidity_source, &counterparty_node_id);

                let mut channel_override_config = None;

                // This must not depend on protocol discovery having succeeded: an LSP may open a
                // channel for a JIT invoice we issued before our last restart. We never set the
                // override on an accepted channel ourselves, so the fee-skimmed payment would be
                // rejected unless the user set it via `Node::update_channel_config` in time.
                if self.liquidity_source.is_lsps_node(&counterparty_node_id) {
                    // When we're an LSPS2 client, allow claiming underpaying HTLCs as the LSP will skim off some fee. We'll
                    // check that they don't take too much before claiming.
                    channel_override_config = Some(ChannelConfigOverrides {
                        update_overrides: Some(ChannelConfigUpdate {
                            accept_underpaying_htlcs: Some(true),
                            ..Default::default()
                        }),
                        ..Default::default()
                    });

                    // LSPS2 channels are unannounced; rely on LDK's default of 100%
                    // inbound HTLC value-in-flight so the LSP can forward the initial
                    // payment in full.
                    debug_assert_eq!(
                        self.channel_manager
                            .get_current_config()
                            .channel_handshake_config
                            .unannounced_channel_max_inbound_htlc_value_in_flight_percentage,
                        100
                    );
                }
                let res = if allow_0conf {
                    self.channel_manager
                        .accept_inbound_channel_from_trusted_peer(
                            &temporary_channel_id,
                            &counterparty_node_id,
                            inbound_channel_request_counter,
                            user_channel_id,
                            TrustedChannelFeatures::ZeroConf,
                            channel_override_config,
                        )
                } else {
                    self.channel_manager.accept_inbound_channel(
                        &temporary_channel_id,
                        &counterparty_node_id,
                        inbound_channel_request_counter,
                        user_channel_id,
                        channel_override_config,
                    )
                };

                match res {
                    Ok(()) => {
                        log_info!(
                            self.logger,
                            "Accepting inbound{}{} channel of {}sats from{} peer {}",
                            if allow_0conf { " 0conf" } else { "" },
                            if anchor_channel { " Anchor" } else { "" },
                            funding_satoshis,
                            if allow_0conf { " trusted" } else { "" },
                            counterparty_node_id,
                        );
                    }
                    Err(e) => {
                        log_error!(
                            self.logger,
                            "Error while accepting inbound{}{} channel from{} peer {}: {:?}",
                            if allow_0conf { " 0conf" } else { "" },
                            if anchor_channel { " Anchor" } else { "" },
                            counterparty_node_id,
                            if allow_0conf { " trusted" } else { "" },
                            e,
                        );
                    }
                }
            }
            LdkEvent::PaymentForwarded {
                prev_htlcs,
                next_htlcs,
                total_fee_earned_msat,
                skimmed_fee_msat,
                claim_from_onchain_tx,
                outbound_amount_forwarded_msat,
            } => {
                {
                    let read_only_network_graph = self.network_graph.read_only();
                    let nodes = read_only_network_graph.nodes();
                    let channels = self.channel_manager.list_channels();

                    let node_str = |channel_id: &ChannelId| {
                        channels
                            .iter()
                            .find(|c| c.channel_id == *channel_id)
                            .and_then(|channel| {
                                nodes.get(&NodeId::from_pubkey(&channel.counterparty.node_id))
                            })
                            .map_or("private_node".to_string(), |node| {
                                node.announcement_info
                                    .as_ref()
                                    .map_or("unnamed node".to_string(), |ann| {
                                        format!("node {}", ann.alias())
                                    })
                            })
                    };
                    let from_prev_str: String = prev_htlcs
                        .iter()
                        .map(|htlc| {
                            format!("with {} on {}", node_str(&htlc.channel_id), htlc.channel_id)
                        })
                        .collect::<Vec<_>>()
                        .join(", ");

                    let to_next_str: String = next_htlcs
                        .iter()
                        .map(|htlc| {
                            format!("with {} on {}", node_str(&htlc.channel_id), htlc.channel_id)
                        })
                        .collect::<Vec<_>>()
                        .join(", ");

                    let fee_earned = total_fee_earned_msat.unwrap_or(0);
                    if claim_from_onchain_tx {
                        log_info!(
						self.logger,
						"Forwarded payment with {} inbound HTLC(s) ({}) and {} outbound HTLC(s) ({}) of {}msat, earning {}msat in fees from claiming onchain.",
						prev_htlcs.len(),
						from_prev_str,
						next_htlcs.len(),
						to_next_str,
						outbound_amount_forwarded_msat,
						fee_earned,
					);
                    } else {
                        log_info!(
							self.logger,
							"Forwarded payment with {} inbound HTLC(s) ({}) and {} outbound HTLC(s) ({}) of {}msat, earning {}msat in fees.",
							prev_htlcs.len(),
							from_prev_str,
							next_htlcs.len(),
							to_next_str,
							outbound_amount_forwarded_msat,
							fee_earned,
						);
                    }
                }

                // We only expect multiple next_htlcs when we have a trampoline forward, and we do
                // not support JIT channels in combination with trampoline. We're not at risk of
                // double-reporting a skimmed fee when we have multiple next_htlcs because we
                // expect our skimmed fee to be zero.
                if skimmed_fee_msat.is_some() {
                    debug_assert_eq!(
                        next_htlcs.len(),
                        1,
                        "unexpected skimmed fee for trampoline forward, fee may be double counted"
                    );
                }

                let event = Event::PaymentForwarded {
                    prev_htlcs: prev_htlcs.into_iter().map(HTLCLocator::from).collect(),
                    next_htlcs: next_htlcs.into_iter().map(HTLCLocator::from).collect(),
                    total_fee_earned_msat,
                    skimmed_fee_msat,
                    claim_from_onchain_tx,
                    outbound_amount_forwarded_msat,
                };
                let commit = self.emit_single_event(&event).await?;
                self.push_commit(commit);
            }
            LdkEvent::ChannelPending {
                channel_id,
                user_channel_id,
                former_temporary_channel_id,
                counterparty_node_id,
                funding_txo,
                ..
            } => {
                log_info!(
					self.logger,
					"New channel {} with counterparty {} has been created and is pending confirmation on chain.",
					channel_id,
					counterparty_node_id,
				);

                let former_temporary_channel_id = former_temporary_channel_id.expect(
					"LDK Node has only ever persisted ChannelPending events from rust-lightning 0.0.115 or later",
				);

                // The channel's minimum depth is known by now, so keep its splices zero-conf if it
                // is. Channels this misses, e.g., if the node stops before, are covered on startup.
                if let Some(channel) = self
                    .channel_manager
                    .list_channels_with_counterparty(&counterparty_node_id)
                    .iter()
                    .find(|channel| channel.channel_id == channel_id)
                {
                    let trusted = trusts_peer_0conf(
                        &self.config,
                        &self.liquidity_source,
                        &counterparty_node_id,
                    );
                    if let Err(e) = apply_zero_conf_splice_min_depths(
                        &self.channel_manager,
                        channel,
                        trusted,
                        &self.config,
                        &self.liquidity_source,
                    ) {
                        log_error!(
                            self.logger,
                            "Failed to set splice minimum depths of zero-conf channel {}: {:?}",
                            channel_id,
                            e
                        );
                    }
                }

                // The funding output alone says what the transaction is, and says it for every
                // channel a batched funding opens: each channel reports its own output, and the
                // reports of one transaction are kept together.
                let channel = Channel {
                    counterparty_node_id,
                    channel_id,
                };
                let facts = ChannelTxFacts::new(funding_txo.txid).with_outputs(
                    &channel,
                    Some(UserChannelId(user_channel_id)),
                    ChannelOutputRole::Funding,
                    [funding_txo.vout],
                );
                self.record_channel_tx_facts(facts).await;

                let event = Event::ChannelPending {
                    channel_id,
                    user_channel_id: UserChannelId(user_channel_id),
                    former_temporary_channel_id,
                    counterparty_node_id,
                    funding_txo,
                };
                let pending_commit = self.emit_single_event(&event).await?;

                let peer_to_store = {
                    let network_graph = self.network_graph.read_only();
                    let channels = self
                        .channel_manager
                        .list_channels_with_counterparty(&counterparty_node_id);
                    channels
                        .into_iter()
                        .find(|c| c.channel_id == channel_id)
                        .filter(|pending_channel| {
                            !pending_channel.is_outbound
                                && self.peer_store.get_peer(&counterparty_node_id).is_none()
                        })
                        .and_then(|_| {
                            network_graph
                                .nodes()
                                .get(&NodeId::from_pubkey(&counterparty_node_id))
                                .and_then(|node_info| node_info.announcement_info.as_ref())
                                .and_then(|ann_info| ann_info.addresses().first())
                                .map(|address| PeerInfo {
                                    node_id: counterparty_node_id,
                                    address: address.clone(),
                                })
                        })
                };
                if let Some(peer) = peer_to_store {
                    self.peer_store.add_peer(peer).await.unwrap_or_else(|e| {
                        log_error!(
                            self.logger,
                            "Failed to add peer {} to peer store: {}",
                            counterparty_node_id,
                            e
                        );
                    });
                }
                self.push_commit(pending_commit);
            }
            LdkEvent::ChannelReady {
                channel_id,
                user_channel_id,
                counterparty_node_id,
                funding_txo,
                user_splice_id: _,
                ..
            } => {
                if let Some(funding_txo) = funding_txo {
                    log_info!(
                        self.logger,
                        "Channel {} with counterparty {} ready to be used with funding_txo {}",
                        channel_id,
                        counterparty_node_id,
                        funding_txo,
                    );
                } else {
                    log_info!(
                        self.logger,
                        "Channel {} with counterparty {} ready to be used",
                        channel_id,
                        counterparty_node_id,
                    );
                }

                // The funding this channel now runs on is either the one it opened with or the
                // splice round that just locked, so recording it here also catches a round that
                // locked before anything else reported it.
                if let Some(funding_txo) = funding_txo {
                    let channel = Channel {
                        counterparty_node_id,
                        channel_id,
                    };
                    let facts = ChannelTxFacts::new(funding_txo.txid).with_outputs(
                        &channel,
                        Some(UserChannelId(user_channel_id)),
                        ChannelOutputRole::Funding,
                        [funding_txo.vout],
                    );
                    self.record_channel_tx_facts(facts).await;
                }

                // A splice round LDK promoted to the funding — a zero-conf splice before its
                // transaction confirms — can still confirm once a later splice builds on it and
                // once the channel closes, when LDK no longer tracks it, so its funding payment
                // records the promotion and is kept at the close (see
                // `closed_channel_tracked_rounds`). LDK discards the round's siblings as it
                // promotes the round, so the channel's other funding payments are resolved now,
                // by the rounds the channel manager lists once the channel is updated — the
                // promoted round, and whatever was negotiated behind it — or left to the close for
                // a channel the manager no longer lists (see
                // `Wallet::resolve_promoted_splice_round`).
                if let Some(funding_txo) = funding_txo {
                    if let Err(e) = self
                        .wallet
                        .promote_round(channel_id, funding_txo.txid)
                        .await
                    {
                        log_error!(
                            self.logger,
                            "Failed to record splice round {} of channel {} as its funding: {}",
                            funding_txo.txid,
                            channel_id,
                            e,
                        );
                        if e == OwnerError::FailStopped {
                            return Err(ReplayEvent());
                        }
                    }
                }

                let arm_key = ArmRetryKey::ChannelReady {
                    channel_id,
                    funding_txo,
                };
                let existing_arm = self.arm_retries.lock().expect("lock").remove(&arm_key);
                let mut arm = match existing_arm {
                    Some(arm) => arm,
                    None => {
                        let discards = if let Some(funding_txo) = funding_txo {
                            let tracked_rounds =
                                self.tracked_splice_rounds(counterparty_node_id, channel_id);
                            match self
                                .wallet
                                .prepare_promoted_splice_round_discards(
                                    channel_id,
                                    funding_txo.txid,
                                    tracked_rounds.as_deref(),
                                )
                                .await
                            {
                                Ok(discards) => discards,
                                Err(e) => {
                                    log_error!(
                                        self.logger,
                                        "Failed to resolve the funding payments of channel {} as splice round \
										{} locked: {}",
                                        channel_id,
                                        funding_txo.txid,
                                        e,
                                    );
                                    return Err(self.backoff_transient().await);
                                }
                            }
                        } else {
                            crate::wallet::PendingSpliceDiscards::default()
                        };

                        let event = Event::ChannelReady {
                            channel_id,
                            user_channel_id: UserChannelId(user_channel_id),
                            counterparty_node_id: Some(counterparty_node_id),
                            funding_txo,
                        };
                        let mut pending_events = VecDeque::with_capacity(1 + discards.events.len());
                        pending_events.push_back(event);
                        pending_events.extend(discards.events.iter().cloned());
                        ArmRetryState {
                            pending_events,
                            discards,
                            commits: Vec::new(),
                        }
                    }
                };
                if let Err(replay) = self.deliver_arm_events(&arm_key, &mut arm).await {
                    self.arm_retries.lock().expect("lock").insert(arm_key, arm);
                    return Err(replay);
                }
                if let Err(e) = self.wallet.finish_discarded_entries(&arm.discards).await {
                    log_error!(
                        self.logger,
                        "Failed to remove discarded splice tracker entries of channel {}: {}",
                        channel_id,
                        e,
                    );
                    self.arm_retries.lock().expect("lock").insert(arm_key, arm);
                    return Err(self.backoff_transient().await);
                }
                self.reset_backoff();
                self.push_commits(arm.commits);
            }
            LdkEvent::ChannelClosed {
                channel_id,
                reason,
                user_channel_id,
                counterparty_node_id,
                channel_funding_txo,
                last_local_balance_msat,
                ..
            } => {
                self.close_commit_state
                    .mark_channel_closed_unhandled(channel_id);
                log_info!(
                    self.logger,
                    "Channel {} closed due to: {}",
                    channel_id,
                    reason
                );

                // Clean up any funding fee-rate override still pending if the channel went
                // away before the funding transaction was generated.
                self.pending_funding_fee_rates
                    .lock()
                    .expect("lock")
                    .remove(&user_channel_id);

                // A splice round this node signed dies with the channel unless LDK had already
                // handed it to the broadcaster. Whatever the channel manager reports for a round
                // still awaiting the counterparty's signatures when the channel closes is queued
                // after this event, so its record is taken back here. The channel manager lists
                // only the closed channel's last funding, but the channel's monitor still watches
                // every pending round the counterparty committed to and the background processor
                // has flushed to it, and our signatures may have left the node for such a round, so
                // it is kept (see `closed_channel_tracked_rounds`). A payment left with no round
                // of ours the monitor watches, and none LDK promoted to the funding before, is
                // failed: the monitor's `DiscardFunding` events settle such payments once the
                // close matures, but reach the handler ahead of this event when one sync delivers
                // the close and its maturity, and then find the channel still listed with every
                // one of its rounds. The monitor's guard is not `Send`, so its watched
                // transactions are collected before anything is awaited.
                // `counterparty_node_id` has been set on every `ChannelClosed` since LDK 0.0.117.
                let arm_key = ArmRetryKey::ChannelClosed { channel_id };
                let existing_arm = self.arm_retries.lock().expect("lock").remove(&arm_key);
                let counterparty_node_id = counterparty_node_id
                    .expect("counterparty_node_id is always set since LDK 0.0.117");

                // Drop the peer once its last channel with us has reached a terminal state.
                // For `HolderForceClosed`, retain it through one recovery reconnect so that
                // `channel_reestablish` can retransmit the force-close error before cleanup.
                // This also cleans up peers persisted for a channel that closed before funding
                // (e.g. `CounterpartyCoopClosedUnfundedChannel`), which would otherwise be
                // retried forever.
                // We exclude `channel_id` from the count because LDK emits `ChannelClosed`
                // before removing it from its internal list.
                let has_other_channels = self
                    .channel_manager
                    .list_channels_with_counterparty(&counterparty_node_id)
                    .iter()
                    .any(|c| c.channel_id != channel_id);
                let peer_to_reconnect = if !has_other_channels
                    && matches!(reason, ClosureReason::HolderForceClosed { .. })
                {
                    self.peer_store.get_peer(&counterparty_node_id)
                } else {
                    None
                };

                let mut arm = match existing_arm {
                    Some(arm) => arm,
                    None => {
                        let watched_txids: Vec<Txid> = self
                            .chain_monitor
                            .get_monitor(channel_id)
                            .map(|monitor| {
                                monitor
                                    .get_outputs_to_watch()
                                    .into_iter()
                                    .map(|(txid, _)| txid)
                                    .collect()
                            })
                            .unwrap_or_default();
                        let tracked_rounds =
                            closed_channel_tracked_rounds(channel_funding_txo, watched_txids);
                        let closed_discards = match self
                            .wallet
                            .prepare_closed_channel_splice_round_discards(
                                channel_id,
                                &tracked_rounds,
                                false,
                            )
                            .await
                        {
                            Ok(discards) => discards,
                            Err(e) => {
                                log_error!(
                                    self.logger,
                                    "Failed to resolve the funding payments of channel {} at its close: {}",
                                    channel_id,
                                    e,
                                );
                                return Err(self.backoff_transient().await);
                            }
                        };

                        if let Err(e) = self.wallet.retire_absent_opens().await {
                            log_error!(
                                self.logger,
                                "Failed to retire the wallet's input owners at the close of channel {}: {}",
                                channel_id,
                                e,
                            );
                            if e == OwnerError::FailStopped {
                                return Err(ReplayEvent());
                            }
                        }

                        if !has_other_channels
                            && !matches!(reason, ClosureReason::HolderForceClosed { .. })
                        {
                            if let Err(e) = self.peer_store.remove_peer(&counterparty_node_id).await
                            {
                                log_error!(
                                    self.logger,
                                    "Failed to remove peer {} from peer store: {}",
                                    counterparty_node_id,
                                    e
                                );
                                return Err(self.backoff_transient().await);
                            }
                        }

                        let event = Event::ChannelClosed {
                            channel_id,
                            user_channel_id: UserChannelId(user_channel_id),
                            counterparty_node_id,
                            reason: Some(reason),
                            last_local_balance_msat,
                            channel_funding_txo: channel_funding_txo
                                .map(|txo| txo.into_bitcoin_outpoint()),
                        };
                        let mut pending_events =
                            VecDeque::with_capacity(1 + closed_discards.events.len());
                        pending_events.push_back(event);
                        pending_events.extend(closed_discards.events.iter().cloned());
                        ArmRetryState {
                            pending_events,
                            discards: closed_discards,
                            commits: Vec::new(),
                        }
                    }
                };

                if let Err(replay) = self.deliver_arm_events(&arm_key, &mut arm).await {
                    self.arm_retries.lock().expect("lock").insert(arm_key, arm);
                    return Err(replay);
                }
                if let Err(e) = self.wallet.finish_discarded_entries(&arm.discards).await {
                    log_error!(
                        self.logger,
                        "Failed to remove discarded splice tracker entries of closed channel {}: {}",
                        channel_id,
                        e,
                    );
                    self.arm_retries.lock().expect("lock").insert(arm_key, arm);
                    return Err(self.backoff_transient().await);
                }
                self.close_commit_state.record_channel_closed(channel_id);
                self.reset_backoff();
                self.push_commits(arm.commits);

                if let Some(peer_info) = peer_to_reconnect {
                    self.remove_peer_after_reconnect(peer_info, channel_id);
                }
            }
            LdkEvent::DiscardFunding {
                channel_id,
                funding_info,
            } => {
                // LDK lets a splice round go with this event — a sibling round locked, or the
                // channel's close matured. The event refers to this node's contribution to the
                // round rather than to the round itself, so the event itself resolves no funding
                // payment. For a channel the manager lists, the payments were resolved as the
                // sibling's promotion was handled, from the rounds the manager lists (see
                // `Wallet::resolve_promoted_splice_round`), and the event only takes back a round
                // that was never broadcast and that the manager no longer tracks: its pending
                // rounds and its funding, the monitor left out — its updates land after the
                // manager's, deferred to the background processor's flush, so it may still watch
                // a round the manager let go. For a channel the manager no longer lists — the
                // monitor's events for the rounds of a closed channel — the funding its monitor
                // settled on and whatever it still watches decide, as at `ChannelClosed`. The
                // monitor's guard is not `Send`, so its state is collected before anything is
                // awaited.
                let open_tracked_rounds = self
                    .channel_manager
                    .list_channels()
                    .into_iter()
                    .find(|channel| channel.channel_id == channel_id)
                    .map(|channel| {
                        tracked_splice_rounds(channel.splice_details.as_ref(), channel.funding_txo)
                    });
                self.resolve_discard_funding(
                    channel_id,
                    open_tracked_rounds.as_deref(),
                    funding_info,
                )
                .await?;
            }
            LdkEvent::HTLCIntercepted { .. } => {}
            LdkEvent::InvoiceReceived { .. } => {
                debug_assert!(false, "We currently don't handle BOLT12 invoices manually, so this event should never be emitted.");
            }
            LdkEvent::ConnectionNeeded { node_id, addresses } => {
                let spawn_logger = self.logger.clone();
                let spawn_cm = Arc::clone(&self.connection_manager);
                let future = async move {
                    for addr in &addresses {
                        match spawn_cm
                            .connect_peer_if_necessary(node_id, addr.clone())
                            .await
                        {
                            Ok(()) => {
                                return;
                            }
                            Err(e) => {
                                log_error!(
                                    spawn_logger,
                                    "Failed to establish connection to peer {}@{}: {}",
                                    node_id,
                                    addr,
                                    e
                                );
                            }
                        }
                    }
                };
                self.runtime.spawn_cancellable_background_task(future);
            }
            LdkEvent::BumpTransaction(bte) => {
                match bte {
                    BumpTransactionEvent::ChannelClose {
                        ref channel_id,
                        ref counterparty_node_id,
                        ..
                    } => {
                        // Skip bumping channel closes if our counterparty is trusted.
                        if self
                            .config
                            .anchor_channels_config
                            .trusted_peers_no_reserve
                            .contains(counterparty_node_id)
                        {
                            log_debug!(self.logger,
								"Ignoring BumpTransactionEvent::ChannelClose for channel {} due to trusted counterparty {}",
								channel_id, counterparty_node_id
							);
                            return Ok(());
                        }
                    }
                    BumpTransactionEvent::HTLCResolution { .. } => {}
                }

                self.close_bump
                    .handle_event(
                        &bte,
                        &self.chain_monitor,
                        self.channel_manager.current_best_block().height,
                    )
                    .await;

                // Record what the claim is spending only once it has been made: a claim must
                // never wait on bookkeeping, and LDK re-offers the event until the claim
                // resolves, so a failure here costs a label rather than the funds.
                let facts = match &bte {
                    BumpTransactionEvent::ChannelClose {
                        channel_id,
                        counterparty_node_id,
                        commitment_tx,
                        anchor_descriptor,
                        pending_htlcs,
                        ..
                    } => {
                        let channel = Channel {
                            counterparty_node_id: *counterparty_node_id,
                            channel_id: *channel_id,
                        };
                        // An HTLC below the dust limit is paid to fees instead of to an output of
                        // its own, and so has no output index to record.
                        let htlc_vouts = pending_htlcs
                            .iter()
                            .filter_map(|htlc| htlc.transaction_output_index);
                        vec![ChannelTxFacts::new(commitment_tx.compute_txid())
                            .with_outputs(
                                &channel,
                                None,
                                ChannelOutputRole::Anchor,
                                [anchor_descriptor.outpoint.vout],
                            )
                            .with_outputs(&channel, None, ChannelOutputRole::Htlc, htlc_vouts)
                            .with_self_role(TransactionType::UnilateralClose {
                                counterparty_node_id: *counterparty_node_id,
                                channel_id: *channel_id,
                            })]
                    }
                    BumpTransactionEvent::HTLCResolution {
                        channel_id,
                        counterparty_node_id,
                        htlc_descriptors,
                        ..
                    } => {
                        let channel = Channel {
                            counterparty_node_id: *counterparty_node_id,
                            channel_id: *channel_id,
                        };
                        ChannelTxFacts::per_transaction(
                            &channel,
                            None,
                            ChannelOutputRole::Htlc,
                            htlc_descriptors.iter().map(|descriptor| {
                                let outpoint = descriptor.outpoint();
                                (outpoint.txid, outpoint.vout)
                            }),
                        )
                    }
                };
                for facts in facts {
                    self.record_channel_tx_facts(facts).await;
                }
                self.wallet.finish_bump_broadcast().await;
            }
            LdkEvent::OnionMessageIntercepted { .. } => {}
            LdkEvent::OnionMessagePeerConnected { .. } => {}
            LdkEvent::PersistStaticInvoice { .. } => {}
            LdkEvent::StaticInvoiceRequested { .. } => {}
            LdkEvent::FundingTransactionReadyForSigning {
                channel_id,
                counterparty_node_id,
                unsigned_transaction,
                ..
            } => {
                let round = RoundToSign {
                    counterparty_node_id,
                    channel_id,
                    txid: unsigned_transaction.compute_txid(),
                };
                match self.wallet.sign_owned_inputs(unsigned_transaction) {
                    Ok((partially_signed_tx, signed_inputs)) => {
                        let prev_funding = self
                            .channel_manager
                            .list_channels_with_counterparty(&counterparty_node_id)
                            .into_iter()
                            .find(|channel| channel.channel_id == channel_id)
                            .and_then(|channel| channel.funding_txo)
                            .map(|txo| txo.into_bitcoin_outpoint());
                        let Some(prev_funding) = prev_funding else {
                            log_error!(
								self.logger,
								"Not signing the funding transaction for channel {}: the channel has no funding",
								channel_id,
							);
                            self.cancel_splice(&self.begin_hand_over().await?, round);
                            return Ok(());
                        };
                        // The round owns its inputs' locks before any signature leaves the node.
                        match self
                            .wallet
                            .record_signed_round(
                                channel_id,
                                &partially_signed_tx,
                                &signed_inputs,
                                prev_funding,
                            )
                            .await
                        {
                            Ok(()) => {}
                            Err(SignedRoundError::ChannelStateUnavailable) => {
                                log_error!(
									self.logger,
									"Failed to check bump reservations before signing splice round of channel {}",
									channel_id,
								);
                                return Err(ReplayEvent());
                            }
                            Err(SignedRoundError::FailStopped) => {
                                log_error!(
                                    self.logger,
                                    "Failed to record the owner of the splice round of channel {}",
                                    channel_id,
                                );
                                return Err(ReplayEvent());
                            }
                            Err(SignedRoundError::Refused(refusal)) => {
                                log_error!(
									self.logger,
									"Not signing the funding transaction for channel {}, aborting the splice: {:?}",
									channel_id,
									refusal,
								);
                                self.cancel_splice(&self.begin_hand_over().await?, round);
                                return Ok(());
                            }
                        }
                        // Record the splice round before handing our signatures to LDK:
                        // `funding_transaction_signed` releases them to the counterparty, after which
                        // either party may broadcast — and wallet sync could observe the transaction
                        // before this node has recorded what it is. The round's place in the channel's
                        // splice history is written from that history, and the round's broadcast adds
                        // nothing to it. On a failed write, replay rather than proceed unrecorded: LDK
                        // re-offers the event in-session and regenerates it across restarts while the
                        // transaction is unsigned.
                        let candidates =
                            self.pending_splice_rounds(counterparty_node_id, channel_id);
                        let record = match self
                            .wallet
                            .record_signed_funding(&partially_signed_tx, &candidates)
                            .await
                        {
                            Ok(record) => record,
                            Err(e) => {
                                log_error!(
                                    self.logger,
                                    "Failed to record the signed splice round of channel {}: {}",
                                    channel_id,
                                    e,
                                );
                                return Err(ReplayEvent());
                            }
                        };
                        if record == SignedFundingRecord::Unmeasurable {
                            // The round was not recorded and our signatures have not left the node, so
                            // the splice is cancelled rather than replayed. A replay would meet the
                            // same refusal, and an event that fails every time it is offered holds back
                            // every event queued behind it — including the ones that claim inbound
                            // HTLCs before they expire. Bounding the loss to this splice is the cheaper
                            // failure.
                            log_error!(
                                self.logger,
                                "Not signing the funding transaction for channel {}, aborting the \
							splice: this node's share of the round is not on record",
                                channel_id,
                            );
                            self.cancel_splice(&self.begin_hand_over().await?, round);
                            return Ok(());
                        }
                        // Held until LDK has the signatures, so that no other splice can take the round's place
                        // after it is recorded below.
                        let hand_over = self.begin_hand_over().await?;
                        match self
                            .watch_splice_out(&hand_over, round, &partially_signed_tx)
                            .await
                        {
                            Ok(()) => {}
                            Err(WatchSpliceOutError::Persist(e)) => {
                                log_error!(
									self.logger,
									"Failed to persist the watch of the splice round of channel {}: {}",
									channel_id,
									e,
								);
                                return Err(ReplayEvent());
                            }
                            Err(WatchSpliceOutError::Unsignable(Unsignable::Dropped)) => {
                                log_info!(
                                    self.logger,
                                    "Not signing splice round {} of channel {}: LDK dropped it",
                                    round.txid,
                                    channel_id,
                                );
                                return Ok(());
                            }
                            Err(WatchSpliceOutError::Unsignable(
                                refusal @ (Unsignable::NoId | Unsignable::UnknownFunding),
                            )) => {
                                // Cancelled rather than replayed: a replay would meet the same refusal
                                // and hold back every event queued behind it.
                                log_error!(
									self.logger,
									"Not signing splice-out {} of channel {}, aborting the splice: {:?}",
									round.txid,
									channel_id,
									refusal,
								);
                                self.cancel_splice(&hand_over, round);
                                return Ok(());
                            }
                        }
                        // The write above can have taken long enough for the node to fail-stop.
                        self.refuse_if_fail_stopped()?;
                        match self.channel_manager.funding_transaction_signed(
                            &channel_id,
                            &counterparty_node_id,
                            partially_signed_tx,
                        ) {
                            Ok(()) => {
                                log_info!(
								self.logger,
								"Signed funding transaction for channel {} with counterparty {}",
								channel_id,
								counterparty_node_id
							);
                            }
                            Err(e) => {
                                // The signed transaction never reached LDK, so it can never be
                                // broadcast: cancel the splice, which also takes back the record
                                // written above.
                                log_error!(
                                    self.logger,
                                    "LDK refused the signed funding transaction for channel {}, \
								aborting the splice: {:?}",
                                    channel_id,
                                    e,
                                );
                                self.cancel_splice(&hand_over, round);
                            }
                        }
                    }
                    Err(()) => {
                        // No record has been written for this transaction yet, so there is nothing to
                        // unwind: cancel the splice.
                        log_error!(
						self.logger,
						"Failed signing the funding transaction for channel {}, aborting the splice",
						channel_id,
					);
                        self.cancel_splice(&self.begin_hand_over().await?, round);
                    }
                }
            }
            LdkEvent::SpliceNegotiated {
                channel_id,
                user_channel_id,
                counterparty_node_id,
                new_funding_txo,
                user_splice_id,
                ..
            } => {
                log_info!(
                    self.logger,
                    "Channel {} with counterparty {} negotiated splice with funding_txo {}",
                    channel_id,
                    counterparty_node_id,
                    new_funding_txo,
                );

                let channel = Channel {
                    counterparty_node_id,
                    channel_id,
                };
                let facts = ChannelTxFacts::new(new_funding_txo.txid)
                    .with_outputs(
                        &channel,
                        Some(UserChannelId(user_channel_id)),
                        ChannelOutputRole::Funding,
                        [new_funding_txo.vout],
                    )
                    .with_self_role(TransactionType::InteractiveFunding {
                        channels: vec![channel.clone()],
                    });
                self.record_channel_tx_facts(facts).await;

                // LDK emits this event only once our `tx_signatures` for the round are ready to
                // send, so the counterparty may already have them and may broadcast the round
                // without us. The round, recorded when it was signed, therefore no longer awaits
                // broadcast. On a failed write, replay: LDK re-offers the event in-session and
                // persists it across restarts.
                if let Err(e) = self
                    .wallet
                    .record_broadcast_splice_round(channel_id, new_funding_txo.txid)
                    .await
                {
                    log_error!(
                        self.logger,
                        "Failed to mark splice round {} of channel {} as broadcast: {}",
                        new_funding_txo.txid,
                        channel_id,
                        e,
                    );
                    return Err(self.backoff_transient().await);
                }

                let event = Event::SpliceNegotiated {
                    channel_id,
                    user_channel_id: UserChannelId(user_channel_id),
                    counterparty_node_id,
                    new_funding_txo,
                    user_splice_id: user_splice_id.map(UserSpliceId),
                };

                let commit = self.emit_single_event(&event).await?;
                self.push_commit(commit);
            }
            LdkEvent::SpliceNegotiationFailed {
                channel_id,
                user_channel_id,
                counterparty_node_id,
                reason,
                contribution,
            } => {
                log_info!(
                    self.logger,
                    "Channel {} with counterparty {} splice negotiation failed",
                    channel_id,
                    counterparty_node_id,
                );

                // A round this node signed was recorded when signing; if the failed round was
                // among them, it can no longer be broadcast, so take its record back. The
                // rounds LDK still tracks tell which recorded ones it abandoned (a contribution
                // can fail while an earlier signed round still awaits its signatures). A closed
                // channel is left to its `ChannelClosed` event: LDK queues one for every channel it
                // removes — before the failures a force-close reports, after the one a cooperative
                // close reports — and that event carries the channel's last funding, which this
                // handler can no longer read from the channel.
                if let Some(tracked_rounds) =
                    self.tracked_splice_rounds(counterparty_node_id, channel_id)
                {
                    // `Event::SpliceNegotiationFailed` is queued below for this failure, so do not
                    // emit a second `Event::SpliceDiscarded` for the abandoned round.
                    if let Err(e) = self
                        .wallet
                        .drop_abandoned_splice_rounds(channel_id, &tracked_rounds, false)
                        .await
                    {
                        log_error!(
                            self.logger,
                            "Failed to drop the abandoned splice round of channel {} from its \
							funding payment: {}",
                            channel_id,
                            e,
                        );
                        return Err(self.backoff_transient().await);
                    }
                }

                if let Err(e) = self.wallet.reconcile_owners(channel_id).await {
                    log_error!(
                        self.logger,
                        "Failed to reconcile the inputs of channel {} after its failed splice: {}",
                        channel_id,
                        e,
                    );
                    if e == OwnerError::FailStopped {
                        return Err(ReplayEvent());
                    }
                }

                let user_splice_id = contribution
                    .as_ref()
                    .and_then(|c| c.contribution().user_splice_id());
                let parameters = contribution
                    .as_ref()
                    .map(|c| SpliceParameters::from(c.contribution()));
                let event = Event::SpliceNegotiationFailed {
                    channel_id,
                    user_channel_id: UserChannelId(user_channel_id),
                    counterparty_node_id,
                    reason: Some(reason.into()),
                    parameters,
                    user_splice_id: user_splice_id.map(UserSpliceId),
                };

                let commit = self.emit_single_event(&event).await?;
                *self.replayed_failure.lock().expect("lock") = None;
                self.push_commit(commit);
            }
        }
        Ok(())
    }
}

/// The outpoints among `outputs` that the sweeper takes charge of, which are the ones a sweep
/// will spend. LDK reports an output paying a script of this wallet's own — its destination
/// script, or the shutdown script of a cooperative close — as a `StaticOutput`; the sweeper is
/// told to leave those alone, and the record does not call them spendable: whatever spends such
/// an output next is an ordinary wallet transaction, not a sweep. See `direct_outpoints` for
/// what is recorded about them instead.
fn sweepable_outpoints(outputs: &[SpendableOutputDescriptor]) -> Vec<(Txid, u32)> {
    outputs
        .iter()
        .filter(|output| !matches!(output, SpendableOutputDescriptor::StaticOutput { .. }))
        .map(|output| {
            let outpoint = output.spendable_outpoint();
            (outpoint.txid, outpoint.index as u32)
        })
        .collect()
}

/// The outpoints among `outputs` that LDK reports as `StaticOutput`s: those paying a script of
/// this wallet's own, which are the proceeds of a claim or the shutdown output of a cooperative
/// close. They are recorded as the channel's payment straight to the wallet, which is what
/// classifies the transaction as a claim.
fn direct_outpoints(outputs: &[SpendableOutputDescriptor]) -> Vec<(Txid, u32)> {
    outputs
        .iter()
        .filter(|output| matches!(output, SpendableOutputDescriptor::StaticOutput { .. }))
        .map(|output| {
            let outpoint = output.spendable_outpoint();
            (outpoint.txid, outpoint.index as u32)
        })
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use std::collections::{HashMap, VecDeque};
    use std::str::FromStr;
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Mutex};

    use lightning::ln::outbound_payment::RecipientOnionFields;
    use lightning::util::persist::KVStore;
    use lightning::util::test_utils::TestLogger;
    use lightning_types::payment::PaymentSecret;

    use super::*;
    use crate::builder::NodeBuilder;
    use crate::entropy::NodeEntropy;
    use crate::io::test_utils::InMemoryStore;
    use crate::payment::store::LSPS2Parameters;

    fn htlc_locator(channel_byte: u8) -> HTLCLocator {
        HTLCLocator {
            channel_id: ChannelId([channel_byte; 32]),
            amount_msat: Some(channel_byte as u64),
            user_channel_id: Some(UserChannelId(channel_byte as u128)),
            node_id: None,
        }
    }

    #[test]
    fn payment_receive_failed_round_trips() {
        let reasons = [
            PaymentReceiveFailureReason::CircularPayment,
            PaymentReceiveFailureReason::DuplicatePayment,
            PaymentReceiveFailureReason::ExcessiveSkimmedFee {
                counterparty_skimmed_fee_msat: 2_000_000,
                max_total_opening_fee_msat: 1_000_000,
            },
            PaymentReceiveFailureReason::UnexpectedSkimmedFee {
                counterparty_skimmed_fee_msat: 1_000,
            },
            PaymentReceiveFailureReason::UnknownPaymentHash,
            PaymentReceiveFailureReason::UnknownPreimage,
            PaymentReceiveFailureReason::UnknownRequiredTlv { tlv_type: 65_536 },
            PaymentReceiveFailureReason::Other,
        ];
        for reason in reasons {
            let event = Event::PaymentReceiveFailed {
                payment_hash: PaymentHash([7; 32]),
                reason,
            };
            let read = <Event as Readable>::read(&mut &event.encode()[..]).unwrap();
            assert_eq!(read, event);
        }
    }

    #[test]
    fn lsps2_payment_metadata_decodes_total_fee_limit() {
        let metadata = PaymentMetadata {
            lsps2_parameters: Some(LSPS2Parameters {
                max_total_opening_fee_msat: Some(42_000),
                max_proportional_opening_fee_ppm_msat: None,
                min_opening_fee_msat: 1_000,
            }),
            lsps2_lease_parameters: None,
        };

        for (gross_amount_msat, expected) in [
            (41_999, None),
            (42_000, Some(42_000)),
            (100_000, Some(42_000)),
        ] {
            assert_eq!(
				EventHandler::<Arc<TestLogger>>::lsps2_max_total_opening_fee_msat(
					&metadata.encode(),
					gross_amount_msat,
					0,
				),
				expected,
				"The total fee limit must not exceed the gross payment amount of {gross_amount_msat} msat"
			);
        }
    }

    #[test]
    fn lsps2_payment_metadata_honors_minimum_fee() {
        // Variable-amount metadata with 10,000 ppm (type 2) and a 1,000-msat minimum
        // (type 3), encoded in the payment metadata TLV format.
        let metadata =
            crate::hex_utils::to_vec("1700151402080000000000002710030800000000000003e8").unwrap();
        for (amount_msat, expected_fee_msat) in [
            (50_000, 1_000),
            (100_000, 1_000),
            (100_001, 1_001),
            (200_000, 2_000),
        ] {
            assert_eq!(
				EventHandler::<Arc<TestLogger>>::lsps2_max_total_opening_fee_msat(
					&metadata,
					amount_msat,
					0,
				),
				Some(expected_fee_msat),
				"The fee allowance must include the negotiated minimum and round up proportional fees"
			);
        }
    }

    #[test]
    fn lsps2_payment_metadata_bounds_variable_fees_by_gross_amount() {
        for (gross_amount_msat, proportional, expected) in [
            (100_000, 600_000, Some(60_000)),
            (100_000, 1_000_000, Some(100_000)),
            (100_000, 1_000_001, None),
            (100_000, u64::MAX, None),
        ] {
            let metadata = PaymentMetadata {
                lsps2_parameters: Some(LSPS2Parameters {
                    max_total_opening_fee_msat: None,
                    max_proportional_opening_fee_ppm_msat: Some(proportional),
                    min_opening_fee_msat: 0,
                }),
                lsps2_lease_parameters: None,
            };
            assert_eq!(
                EventHandler::<Arc<TestLogger>>::lsps2_max_total_opening_fee_msat(
                    &metadata.encode(),
                    gross_amount_msat,
                    0,
                ),
                expected
            );
        }
    }

    #[test]
    fn lsps2_payment_metadata_applies_stricter_fee_limit() {
        let metadata = PaymentMetadata {
            lsps2_parameters: Some(LSPS2Parameters {
                max_total_opening_fee_msat: Some(42_000),
                max_proportional_opening_fee_ppm_msat: Some(10_000),
                min_opening_fee_msat: 0,
            }),
            lsps2_lease_parameters: None,
        };

        assert_eq!(
            EventHandler::<Arc<TestLogger>>::lsps2_max_total_opening_fee_msat(
                &metadata.encode(),
                100_000,
                0,
            ),
            Some(1_000)
        );
    }

    #[test]
    fn lsps2_proportional_fee_uses_gross_payment_amount() {
        let metadata = PaymentMetadata {
            lsps2_parameters: Some(LSPS2Parameters {
                max_total_opening_fee_msat: None,
                max_proportional_opening_fee_ppm_msat: Some(10_000),
                min_opening_fee_msat: 0,
            }),
            lsps2_lease_parameters: None,
        };

        assert_eq!(
            EventHandler::<Arc<TestLogger>>::lsps2_max_total_opening_fee_msat(
                &metadata.encode(),
                198_000,
                2_000,
            ),
            Some(2_000)
        );
    }

    #[test]
    fn lsps2_payment_metadata_missing_or_malformed_limit_is_rejected() {
        let empty_metadata = PaymentMetadata {
            lsps2_parameters: None,
            lsps2_lease_parameters: None,
        }
        .encode();
        let metadata_without_fee_limit = PaymentMetadata {
            lsps2_parameters: Some(LSPS2Parameters {
                max_total_opening_fee_msat: None,
                max_proportional_opening_fee_ppm_msat: None,
                min_opening_fee_msat: 1_000,
            }),
            lsps2_lease_parameters: None,
        }
        .encode();

        assert_eq!(
            EventHandler::<Arc<TestLogger>>::lsps2_max_total_opening_fee_msat(
                &empty_metadata,
                100_000,
                0,
            ),
            None
        );
        assert_eq!(
            EventHandler::<Arc<TestLogger>>::lsps2_max_total_opening_fee_msat(&[0xff], 100_000, 0,),
            None
        );
        assert_eq!(
            EventHandler::<Arc<TestLogger>>::lsps2_max_total_opening_fee_msat(
                &metadata_without_fee_limit,
                100_000,
                0,
            ),
            None
        );
    }

    #[test]
    fn bolt12_lsps2_payment_metadata_decodes_fee_limit() {
        let metadata = PaymentMetadata {
            lsps2_parameters: Some(LSPS2Parameters {
                max_total_opening_fee_msat: None,
                max_proportional_opening_fee_ppm_msat: Some(10_000),
                min_opening_fee_msat: 0,
            }),
            lsps2_lease_parameters: None,
        }
        .encode_as_bolt12_payment_metadata();

        assert_eq!(
            EventHandler::<Arc<TestLogger>>::lsps2_bolt12_max_total_opening_fee_msat(
                &metadata, 100_000, 0,
            ),
            Some(1_000)
        );
    }

    #[test]
    fn bolt12_lsps2_payment_metadata_requires_fee_limit() {
        let empty_metadata = BTreeMap::new();
        let metadata_without_fee_limit = PaymentMetadata {
            lsps2_parameters: None,
            lsps2_lease_parameters: None,
        }
        .encode_as_bolt12_payment_metadata();
        let mut malformed_metadata = metadata_without_fee_limit.clone();
        *malformed_metadata.values_mut().next().unwrap() = vec![0xff];

        for metadata in [
            empty_metadata,
            malformed_metadata,
            metadata_without_fee_limit,
        ] {
            assert_eq!(
                EventHandler::<Arc<TestLogger>>::lsps2_bolt12_max_total_opening_fee_msat(
                    &metadata, 100_000, 0,
                ),
                None
            );
        }
    }

    pub(crate) struct RecordingEventSink {
        pub(crate) events: Mutex<VecDeque<Event>>,
        pub(crate) released_commits: Arc<Mutex<Vec<Event>>>,
        pub(crate) splice_watch_wakeups: std::sync::atomic::AtomicUsize,
        pub(crate) fail_transient: std::sync::atomic::AtomicBool,
        pub(crate) fail_transient_after_record: std::sync::atomic::AtomicBool,
        pub(crate) fail_permanent: std::sync::atomic::AtomicBool,
        pub(crate) on_event_gate:
            Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>,
    }

    impl RecordingEventSink {
        pub(crate) fn new() -> Arc<Self> {
            Arc::new(Self {
                events: Mutex::new(VecDeque::new()),
                released_commits: Arc::new(Mutex::new(Vec::new())),
                splice_watch_wakeups: std::sync::atomic::AtomicUsize::new(0),
                fail_transient: std::sync::atomic::AtomicBool::new(false),
                fail_transient_after_record: std::sync::atomic::AtomicBool::new(false),
                fail_permanent: std::sync::atomic::AtomicBool::new(false),
                on_event_gate: Mutex::new(None),
            })
        }

        pub(crate) fn gate_next_on_event(
            &self,
        ) -> (Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>) {
            let entered = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            *self.on_event_gate.lock().expect("lock") =
                Some((Arc::clone(&entered), Arc::clone(&release)));
            (entered, release)
        }

        pub(crate) fn next_event(&self) -> Option<Event> {
            self.events.lock().expect("lock").pop_front()
        }

        pub(crate) fn drain_events(&self) -> Vec<Event> {
            self.events.lock().expect("lock").drain(..).collect()
        }

        pub(crate) fn drain_released_commits(&self) -> Vec<Event> {
            self.released_commits
                .lock()
                .expect("lock")
                .drain(..)
                .collect()
        }

        pub(crate) fn take_splice_watch_wakeups(&self) -> usize {
            self.splice_watch_wakeups
                .swap(0, std::sync::atomic::Ordering::SeqCst)
        }
    }

    impl EventSink for RecordingEventSink {
        fn on_event<'a>(
            &'a self,
            event: &'a Event,
            _delivery: EventDelivery,
        ) -> Pin<Box<dyn Future<Output = Result<EventCommit, EventSinkError>> + Send + 'a>>
        {
            Box::pin(async move {
                let gate = self.on_event_gate.lock().expect("lock").take();
                if let Some((entered, release)) = gate {
                    entered.notify_one();
                    release.notified().await;
                }
                if self
                    .fail_transient
                    .load(std::sync::atomic::Ordering::SeqCst)
                {
                    return Err(EventSinkError::Transient("injected transient".into()));
                }
                if self
                    .fail_permanent
                    .load(std::sync::atomic::Ordering::SeqCst)
                {
                    return Err(EventSinkError::Permanent("injected permanent".into()));
                }
                self.events.lock().expect("lock").push_back(event.clone());
                if self
                    .fail_transient_after_record
                    .load(std::sync::atomic::Ordering::SeqCst)
                {
                    return Err(EventSinkError::Transient(
                        "injected transient after record".into(),
                    ));
                }
                let released_commits = Arc::clone(&self.released_commits);
                let committed = event.clone();
                Ok(EventCommit::new(move || {
                    released_commits.lock().expect("lock").push(committed);
                }))
            })
        }

        fn on_splice_watch_changed(&self) {
            self.splice_watch_wakeups
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
    }

    fn test_node_and_event_handler_with_sink() -> (
        crate::Node,
        EventHandler<Arc<Logger>>,
        Arc<RecordingEventSink>,
    ) {
        let mut builder = NodeBuilder::from_config(Config::default());
        builder.set_log_facade_logger();
        let entropy = NodeEntropy::from_seed_bytes([42; 64]);
        let node = builder
            .build_with_store(entropy, InMemoryStore::new())
            .unwrap();
        let sink = RecordingEventSink::new();
        node.set_event_sink(Arc::clone(&sink) as Arc<dyn EventSink>)
            .unwrap();

        let event_handler = event_handler_for(&node);
        (node, event_handler, sink)
    }

    fn test_node_and_event_handler() -> (crate::Node, EventHandler<Arc<Logger>>) {
        let (node, event_handler, _) = test_node_and_event_handler_with_sink();
        (node, event_handler)
    }

    #[test]
    fn claimable_payment_is_refused_unless_withheld_fee_is_allowed() {
        const MAX_TOTAL_OPENING_FEE_MSAT: u64 = 2_000;
        let allowing_metadata = PaymentMetadata {
            lsps2_parameters: Some(LSPS2Parameters {
                max_total_opening_fee_msat: Some(MAX_TOTAL_OPENING_FEE_MSAT),
                max_proportional_opening_fee_ppm_msat: None,
                min_opening_fee_msat: 1_000,
            }),
            lsps2_lease_parameters: None,
        }
        .encode();

        let (node, event_handler, sink) = test_node_and_event_handler_with_sink();

        // Each payment awaits a manual claim, so that one passing the fee check is surfaced as
        // claimable without `ChannelManager` having to know its HTLCs.
        let cases = [
            (
                1,
                Some(allowing_metadata.clone()),
                MAX_TOTAL_OPENING_FEE_MSAT,
                None,
            ),
            (
                2,
                Some(allowing_metadata),
                MAX_TOTAL_OPENING_FEE_MSAT + 1,
                Some(PaymentReceiveFailureReason::ExcessiveSkimmedFee {
                    counterparty_skimmed_fee_msat: MAX_TOTAL_OPENING_FEE_MSAT + 1,
                    max_total_opening_fee_msat: MAX_TOTAL_OPENING_FEE_MSAT,
                }),
            ),
            (
                3,
                None,
                1,
                Some(PaymentReceiveFailureReason::UnexpectedSkimmedFee {
                    counterparty_skimmed_fee_msat: 1,
                }),
            ),
        ];
        for (hash_byte, payment_metadata, counterparty_skimmed_fee_msat, refusal) in cases {
            let payment_hash = PaymentHash([hash_byte; 32]);
            let payment_id = PaymentId(payment_hash.0);
            let payment_secret = PaymentSecret([hash_byte; 32]);
            let amount_msat = 100_000;
            let payment = PaymentDetails::new(
                payment_id,
                PaymentKind::Bolt11 {
                    hash: payment_hash,
                    preimage: None,
                    secret: Some(payment_secret),
                    counterparty_skimmed_fee_msat: None,
                },
                None,
                None,
                PaymentDirection::Inbound,
                PaymentStatus::Pending,
            );
            let mut onion_fields = RecipientOnionFields::secret_only(payment_secret, amount_msat);
            onion_fields.payment_metadata = payment_metadata;
            let event = LdkEvent::PaymentClaimable {
                receiver_node_id: None,
                payment_hash,
                onion_fields: Some(onion_fields),
                amount_msat,
                counterparty_skimmed_fee_msat,
                purpose: PaymentPurpose::Bolt11InvoicePayment {
                    payment_preimage: None,
                    payment_secret,
                },
                receiving_channel_ids: Vec::new(),
                claim_deadline: None,
                payment_id: Some(payment_id),
            };

            let (status, queued_event) = node.runtime.block_on(async {
                node.payment_store.insert(payment).await.unwrap();
                event_handler.handle_event(event).await.unwrap();
                let status = node
                    .payment_store
                    .get(&payment_id)
                    .await
                    .unwrap()
                    .unwrap()
                    .status;
                let queued_event = sink.next_event();
                (status, queued_event)
            });

            let recorded = event_handler
                .receive_failures
                .lock()
                .expect("lock")
                .get(&payment_hash)
                .copied();
            assert_eq!(
                recorded, refusal,
                "The refusal's reason must be recorded for its event"
            );
            if refusal.is_some() {
                assert_eq!(
                    status,
                    PaymentStatus::Failed,
                    "A withheld fee of {counterparty_skimmed_fee_msat} msat must fail the payment"
                );
                assert_eq!(
                    queued_event, None,
                    "A refused payment must not be offered for claiming"
                );
            } else {
                assert_eq!(
                    status,
                    PaymentStatus::Pending,
                    "A withheld fee of {counterparty_skimmed_fee_msat} msat must be accepted"
                );
                assert!(
                    matches!(queued_event, Some(Event::PaymentClaimable { .. })),
                    "An accepted payment must be offered for claiming, got {queued_event:?}"
                );
            }
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum LegacyEvent {
        ChannelClosed {
            channel_id: ChannelId,
            user_channel_id: UserChannelId,
            counterparty_node_id: Option<PublicKey>,
            reason: Option<ClosureReason>,
        },
        PaymentForwarded {
            prev_htlcs: Vec<HTLCLocator>,
            next_htlcs: Vec<HTLCLocator>,
            total_fee_earned_msat: Option<u64>,
            skimmed_fee_msat: Option<u64>,
            claim_from_onchain_tx: bool,
            outbound_amount_forwarded_msat: Option<u64>,
        },
        SpliceNegotiationFailed {
            channel_id: ChannelId,
            user_channel_id: UserChannelId,
            counterparty_node_id: PublicKey,
        },
    }

    impl_writeable_tlv_based_enum!(LegacyEvent,
        (5, ChannelClosed) => {
            (0, channel_id, required),
            (1, counterparty_node_id, option),
            (2, user_channel_id, required),
            (3, reason, upgradable_option),
        },
        (7, PaymentForwarded) => {
            (8, total_fee_earned_msat, option),
            (10, skimmed_fee_msat, option),
            (12, claim_from_onchain_tx, required),
            (14, outbound_amount_forwarded_msat, option),
            (15, prev_htlcs, (default_value_vec, Vec::new())),
            (17, next_htlcs, (default_value_vec, Vec::new())),
        },
        (9, SpliceNegotiationFailed) => {
            (1, channel_id, required),
            (3, counterparty_node_id, required),
            (5, user_channel_id, required),
        },
    );

    fn encode_legacy_event_queue(event: LegacyEvent) -> Vec<u8> {
        let mut queue = VecDeque::new();
        queue.push_back(event);

        let mut bytes = Vec::new();
        (queue.len() as u16).write(&mut bytes).unwrap();
        for event in queue.iter() {
            event.write(&mut bytes).unwrap();
        }
        bytes
    }

    #[test]
    fn event_queue_reads_legacy_channel_closed_with_counterparty() {
        let counterparty_node_id = PublicKey::from_str(
            "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
        )
        .unwrap();
        let channel_id = ChannelId([42u8; 32]);
        let user_channel_id = UserChannelId(4242);
        let legacy_event = LegacyEvent::ChannelClosed {
            channel_id,
            user_channel_id,
            counterparty_node_id: Some(counterparty_node_id),
            reason: None,
        };
        let persisted_bytes = encode_legacy_event_queue(legacy_event);

        let events = decode_legacy_event_queue(&persisted_bytes).unwrap();
        assert_eq!(
            events,
            vec![Event::ChannelClosed {
                channel_id,
                user_channel_id,
                counterparty_node_id,
                reason: None,
                last_local_balance_msat: None,
                channel_funding_txo: None,
            }]
        );
    }

    #[test]
    fn event_queue_rejects_legacy_channel_closed_without_counterparty() {
        let legacy_event = LegacyEvent::ChannelClosed {
            channel_id: ChannelId([42u8; 32]),
            user_channel_id: UserChannelId(4242),
            counterparty_node_id: None,
            reason: None,
        };
        let persisted_bytes = encode_legacy_event_queue(legacy_event);

        let res = decode_legacy_event_queue(&persisted_bytes);
        assert!(res.is_err());
    }

    #[test]
    fn event_queue_reads_legacy_splice_negotiation_failed() {
        let counterparty_node_id = PublicKey::from_str(
            "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
        )
        .unwrap();
        let channel_id = ChannelId([42u8; 32]);
        let user_channel_id = UserChannelId(4242);
        let legacy_event = LegacyEvent::SpliceNegotiationFailed {
            channel_id,
            user_channel_id,
            counterparty_node_id,
        };
        let persisted_bytes = encode_legacy_event_queue(legacy_event);

        let events = decode_legacy_event_queue(&persisted_bytes).unwrap();
        assert_eq!(
            events,
            vec![Event::SpliceNegotiationFailed {
                channel_id,
                user_channel_id,
                counterparty_node_id,
                reason: None,
                parameters: None,
                user_splice_id: None,
            }]
        );
    }

    #[test]
    fn splice_negotiated_round_trips_user_splice_id() {
        let expected_event = Event::SpliceNegotiated {
            channel_id: ChannelId([42u8; 32]),
            user_channel_id: UserChannelId(4242),
            counterparty_node_id: PublicKey::from_str(
                "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
            )
            .unwrap(),
            new_funding_txo: OutPoint {
                txid: Txid::from_str(
                    "0101010101010101010101010101010101010101010101010101010101010101",
                )
                .unwrap(),
                vout: 1,
            },
            user_splice_id: Some(UserSpliceId(7)),
        };
        let queue = VecDeque::from([expected_event.clone()]);
        let persisted_bytes = EventQueueSerWrapper(&queue).encode();
        assert_eq!(
            decode_legacy_event_queue(&persisted_bytes).unwrap(),
            vec![expected_event]
        );
    }

    #[test]
    fn splice_negotiation_failed_round_trips_reason_and_parameters() {
        let expected_event = Event::SpliceNegotiationFailed {
            channel_id: ChannelId([42u8; 32]),
            user_channel_id: UserChannelId(4242),
            counterparty_node_id: PublicKey::from_str(
                "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
            )
            .unwrap(),
            reason: Some(SpliceFailureReason::CounterpartyAborted {
                msg: UntrustedString("no thanks".to_string()),
            }),
            parameters: Some(SpliceParameters::Out {
                outputs: vec![SpliceOutput {
                    amount_sats: 10_000,
                    script_pubkey: ScriptBuf::new(),
                }],
            }),
            user_splice_id: Some(UserSpliceId(7)),
        };
        let queue = VecDeque::from([expected_event.clone()]);
        let persisted_bytes = EventQueueSerWrapper(&queue).encode();
        assert_eq!(
            decode_legacy_event_queue(&persisted_bytes).unwrap(),
            vec![expected_event]
        );
    }

    #[test]
    fn splice_discarded_round_trips_all_reasons_and_optional_fields() {
        let channel_id = ChannelId([9u8; 32]);
        let txid = bitcoin::hashes::Hash::from_byte_array([0x42; 32]);
        let events = vec![
            Event::SpliceDiscarded {
                channel_id,
                txid: Some(txid),
                reason: SpliceDiscardReason::Abandoned,
                user_splice_id: Some(UserSpliceId(1)),
            },
            Event::SpliceDiscarded {
                channel_id,
                txid: Some(txid),
                reason: SpliceDiscardReason::ChannelClosed,
                user_splice_id: None,
            },
            Event::SpliceDiscarded {
                channel_id,
                txid: None,
                reason: SpliceDiscardReason::Conflicted,
                user_splice_id: Some(UserSpliceId(2)),
            },
            Event::SpliceDiscarded {
                channel_id,
                txid: Some(txid),
                reason: SpliceDiscardReason::Superseded,
                user_splice_id: Some(UserSpliceId(3)),
            },
        ];
        let queue: VecDeque<Event> = events.iter().cloned().collect();
        let persisted_bytes = EventQueueSerWrapper(&queue).encode();
        assert_eq!(decode_legacy_event_queue(&persisted_bytes).unwrap(), events);
    }

    #[test]
    fn legacy_reader_ignores_splice_failure_reason_and_parameters() {
        let counterparty_node_id = PublicKey::from_str(
            "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
        )
        .unwrap();
        let channel_id = ChannelId([42u8; 32]);
        let user_channel_id = UserChannelId(4242);
        let event = Event::SpliceNegotiationFailed {
            channel_id,
            user_channel_id,
            counterparty_node_id,
            reason: Some(SpliceFailureReason::PeerDisconnected),
            parameters: Some(SpliceParameters::In {
                amount_sats: 10_000,
            }),
            user_splice_id: Some(UserSpliceId(7)),
        };

        // The new fields use odd TLVs, so a reader without them — LDK Node v0.7 — must
        // still read the event.
        let mut bytes = Vec::new();
        1u16.write(&mut bytes).unwrap();
        event.write(&mut bytes).unwrap();

        let mut reader = &bytes[..];
        let num_events: u16 = Readable::read(&mut reader).unwrap();
        assert_eq!(num_events, 1);
        let legacy_event: LegacyEvent = Readable::read(&mut reader).unwrap();
        assert_eq!(
            legacy_event,
            LegacyEvent::SpliceNegotiationFailed {
                channel_id,
                user_channel_id,
                counterparty_node_id,
            }
        );
    }

    #[test]
    fn event_queue_defaults_legacy_missing_forwarded_amount() {
        let prev_htlcs = vec![HTLCLocator {
            channel_id: ChannelId([1; 32]),
            amount_msat: None,
            user_channel_id: None,
            node_id: None,
        }];
        let next_htlcs = vec![HTLCLocator {
            channel_id: ChannelId([2; 32]),
            amount_msat: None,
            user_channel_id: None,
            node_id: None,
        }];
        let legacy_event = LegacyEvent::PaymentForwarded {
            prev_htlcs: prev_htlcs.clone(),
            next_htlcs: next_htlcs.clone(),
            total_fee_earned_msat: None,
            skimmed_fee_msat: None,
            claim_from_onchain_tx: true,
            outbound_amount_forwarded_msat: None,
        };
        let expected_event = LegacyEvent::PaymentForwarded {
            prev_htlcs,
            next_htlcs,
            total_fee_earned_msat: None,
            skimmed_fee_msat: None,
            claim_from_onchain_tx: true,
            outbound_amount_forwarded_msat: Some(0),
        };
        let persisted_bytes = encode_legacy_event_queue(legacy_event);

        let events = decode_legacy_event_queue(&persisted_bytes).unwrap();
        assert_eq!(
            events[0].encode(),
            expected_event.encode(),
            "legacy forwarded amount should normalize to zero"
        );
    }

    #[test]
    fn event_queue_reads_legacy_multi_htlc_forward() {
        let prev_htlcs = vec![htlc_locator(1), htlc_locator(2)];
        let next_htlcs = vec![htlc_locator(3)];
        let legacy_event = LegacyEvent::PaymentForwarded {
            prev_htlcs: prev_htlcs.clone(),
            next_htlcs: next_htlcs.clone(),
            total_fee_earned_msat: Some(200),
            skimmed_fee_msat: None,
            claim_from_onchain_tx: false,
            outbound_amount_forwarded_msat: Some(800),
        };
        let persisted_bytes = encode_legacy_event_queue(legacy_event);

        let events = decode_legacy_event_queue(&persisted_bytes).unwrap();
        assert_eq!(
            events,
            vec![Event::PaymentForwarded {
                prev_htlcs,
                next_htlcs,
                total_fee_earned_msat: Some(200),
                skimmed_fee_msat: None,
                claim_from_onchain_tx: false,
                outbound_amount_forwarded_msat: 800,
            }]
        );
    }

    #[test]
    fn payment_forwarded_event_roundtrips() {
        let event = Event::PaymentForwarded {
            prev_htlcs: vec![htlc_locator(1)],
            next_htlcs: vec![htlc_locator(2)],
            total_fee_earned_msat: Some(200),
            skimmed_fee_msat: None,
            claim_from_onchain_tx: false,
            outbound_amount_forwarded_msat: 800,
        };

        assert_eq!(Event::read(&mut &event.encode()[..]).unwrap(), event);
    }

    /// A `StaticOutput` pays a script of this wallet's own, so the sweeper is told to leave it
    /// alone and it is recorded as the channel's payment straight to the wallet rather than as
    /// spendable: the transaction that spends it next is an ordinary wallet transaction, not a
    /// sweep. The outputs the sweeper does take are the ones recorded as spendable.
    #[test]
    fn static_outputs_are_not_recorded_as_spendable() {
        use bitcoin::hashes::Hash;
        use lightning::sign::StaticPaymentOutputDescriptor;

        let outpoint = |byte: u8| LdkOutPoint {
            txid: Txid::from_byte_array([byte; 32]),
            index: byte as u16,
        };
        let output = bitcoin::TxOut {
            value: Amount::from_sat(1_000),
            script_pubkey: bitcoin::ScriptBuf::new(),
        };
        let outputs = vec![
            SpendableOutputDescriptor::StaticOutput {
                outpoint: outpoint(1),
                output: output.clone(),
                channel_keys_id: Some([1u8; 32]),
            },
            SpendableOutputDescriptor::StaticPaymentOutput(StaticPaymentOutputDescriptor {
                outpoint: outpoint(2),
                output,
                channel_keys_id: [2u8; 32],
                channel_value_satoshis: 100_000,
                channel_transaction_parameters: None,
            }),
        ];

        assert_eq!(sweepable_outpoints(&outputs), vec![(outpoint(2).txid, 2)]);
        assert_eq!(direct_outpoints(&outputs), vec![(outpoint(1).txid, 1)]);
    }

    fn test_event_queue(len: usize) -> VecDeque<Event> {
        (0..len)
            .map(|i| Event::ChannelReady {
                channel_id: ChannelId([23u8; 32]),
                user_channel_id: UserChannelId(i as u128),
                counterparty_node_id: None,
                funding_txo: None,
            })
            .collect()
    }

    #[test]
    fn event_queue_round_trips_around_u16_max() {
        for len in [65_534, 65_535, 65_536, 65_540] {
            let queue = test_event_queue(len);
            let bytes = EventQueueSerWrapper(&queue).encode();
            let read_queue: EventQueueDeserWrapper = Readable::read(&mut &bytes[..]).unwrap();
            assert_eq!(read_queue.0.len(), len);
            assert_eq!(read_queue.0, queue);
        }
    }

    #[test]
    fn event_queue_keeps_legacy_encoding_below_u16_max() {
        let queue = test_event_queue(3);

        // Before `CollectionLength`, the count was written as a plain `u16`.
        let mut legacy_bytes = Vec::new();
        (queue.len() as u16).write(&mut legacy_bytes).unwrap();
        for event in queue.iter() {
            event.write(&mut legacy_bytes).unwrap();
        }

        assert_eq!(EventQueueSerWrapper(&queue).encode(), legacy_bytes);
        let read_queue: EventQueueDeserWrapper = Readable::read(&mut &legacy_bytes[..]).unwrap();
        assert_eq!(read_queue.0, queue);
    }

    /// A KV call a test fails or pauses, by primary namespace.
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub(crate) enum KvCall {
        Remove,
        Write,
    }

    /// Where an injected failure lands relative to the call's commit.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum Fault {
        AfterCommit,
        BeforeCommit,
    }

    type Gates = Arc<Mutex<HashMap<(String, KvCall), crate::fail_stop::Gate>>>;

    #[derive(Clone)]
    pub(crate) struct SharedBarrierTestStore {
        pub(crate) inner: Arc<InMemoryStore>,
        faults: Arc<Mutex<HashMap<(String, KvCall), Fault>>>,
        gates: Gates,
        fail_index_writes: Arc<std::sync::atomic::AtomicBool>,
        fail_index_writes_after_commit: Arc<std::sync::atomic::AtomicBool>,
        fail_payment_writes: Arc<std::sync::atomic::AtomicBool>,
        fail_payment_writes_after_commit: Arc<std::sync::atomic::AtomicBool>,
        index_write_barrier:
            Arc<Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>>,
        payment_write_barrier:
            Arc<Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>>,
        payment_write_error: Arc<Mutex<lightning::io::ErrorKind>>,
        fail_tombstone_writes: Arc<std::sync::atomic::AtomicBool>,
        fail_tombstone_writes_after_commit: Arc<std::sync::atomic::AtomicBool>,
        fail_tombstone_reads: Arc<std::sync::atomic::AtomicBool>,
        read_errors: Arc<Mutex<HashMap<(String, String), lightning::io::ErrorKind>>>,
        fail_payment_removes: Arc<std::sync::atomic::AtomicBool>,
        fail_payment_removes_after_commit: Arc<std::sync::atomic::AtomicBool>,
        tombstone_write_barrier:
            Arc<Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>>,
        payment_remove_barrier:
            Arc<Mutex<Option<(Arc<tokio::sync::Notify>, Arc<tokio::sync::Notify>)>>>,
        /// Every `(primary namespace, key)` read, in order.
        pub(crate) reads: Arc<Mutex<Vec<(String, String)>>>,
        /// Every `(primary namespace, key)` removed, in order.
        pub(crate) removes: Arc<Mutex<Vec<(String, String)>>>,
    }

    impl SharedBarrierTestStore {
        pub(crate) fn new() -> Self {
            Self {
                inner: Arc::new(InMemoryStore::new()),
                faults: Arc::new(Mutex::new(HashMap::new())),
                gates: Arc::new(Mutex::new(HashMap::new())),
                fail_index_writes: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                fail_index_writes_after_commit: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                fail_payment_writes: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                fail_payment_writes_after_commit: Arc::new(std::sync::atomic::AtomicBool::new(
                    false,
                )),
                index_write_barrier: Arc::new(Mutex::new(None)),
                payment_write_barrier: Arc::new(Mutex::new(None)),
                payment_write_error: Arc::new(Mutex::new(lightning::io::ErrorKind::Other)),
                fail_tombstone_writes: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                fail_tombstone_writes_after_commit: Arc::new(std::sync::atomic::AtomicBool::new(
                    false,
                )),
                fail_tombstone_reads: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                read_errors: Arc::new(Mutex::new(HashMap::new())),
                fail_payment_removes: Arc::new(std::sync::atomic::AtomicBool::new(false)),
                fail_payment_removes_after_commit: Arc::new(std::sync::atomic::AtomicBool::new(
                    false,
                )),
                tombstone_write_barrier: Arc::new(Mutex::new(None)),
                payment_remove_barrier: Arc::new(Mutex::new(None)),
                reads: Arc::new(Mutex::new(Vec::new())),
                removes: Arc::new(Mutex::new(Vec::new())),
            }
        }

        /// What the inner store holds under the key, past every fault. Only `NotFound` is absence.
        pub(crate) async fn read_present(
            &self,
            primary_namespace: &str,
            secondary_namespace: &str,
            key: &str,
        ) -> Option<Vec<u8>> {
            match self
                .inner
                .read(primary_namespace, secondary_namespace, key)
                .await
            {
                Ok(bytes) => Some(bytes),
                Err(e) if e.kind() == lightning::io::ErrorKind::NotFound => None,
                Err(e) => {
                    panic!(
                        "reading {}/{}/{}: {}",
                        primary_namespace, secondary_namespace, key, e
                    )
                }
            }
        }

        /// Fails every `call` in `namespace` at `fault` until reset.
        pub(crate) fn fail(&self, namespace: &str, call: KvCall, fault: Fault) {
            self.faults
                .lock()
                .unwrap()
                .insert((namespace.to_string(), call), fault);
        }

        /// Pauses the next `call` in `namespace` until the returned release is notified; the
        /// first is notified on arrival.
        pub(crate) fn gate(&self, namespace: &str, call: KvCall) -> crate::fail_stop::Gate {
            let gate = (
                Arc::new(tokio::sync::Notify::new()),
                Arc::new(tokio::sync::Notify::new()),
            );
            self.gates
                .lock()
                .unwrap()
                .insert((namespace.to_string(), call), gate.clone());
            gate
        }

        fn ns_key(primary: &str, secondary: &str) -> String {
            if secondary.is_empty() {
                primary.to_string()
            } else {
                format!("{primary}/{secondary}")
            }
        }

        fn injected(
            &self,
            primary: &str,
            secondary: &str,
            call: KvCall,
        ) -> (Option<Fault>, Option<crate::fail_stop::Gate>) {
            let key = (Self::ns_key(primary, secondary), call);
            let fault = self.faults.lock().unwrap().get(&key).copied();
            let gate = self.gates.lock().unwrap().remove(&key);
            (fault, gate)
        }

        /// Fails every `read` of `(namespace, key)` with `kind` until reset.
        pub(crate) fn fail_read(&self, namespace: &str, key: &str, kind: lightning::io::ErrorKind) {
            self.read_errors
                .lock()
                .unwrap()
                .insert((namespace.to_string(), key.to_string()), kind);
        }

        pub(crate) fn reset_faults(&self) {
            self.faults.lock().unwrap().clear();
            self.read_errors.lock().unwrap().clear();
            self.fail_index_writes.store(false, Ordering::SeqCst);
            self.fail_index_writes_after_commit
                .store(false, Ordering::SeqCst);
            self.fail_payment_writes.store(false, Ordering::SeqCst);
            self.fail_payment_writes_after_commit
                .store(false, Ordering::SeqCst);
            self.fail_tombstone_writes.store(false, Ordering::SeqCst);
            self.fail_tombstone_writes_after_commit
                .store(false, Ordering::SeqCst);
            self.fail_tombstone_reads.store(false, Ordering::SeqCst);
            self.fail_payment_removes.store(false, Ordering::SeqCst);
            self.fail_payment_removes_after_commit
                .store(false, Ordering::SeqCst);
        }
    }

    impl KVStore for SharedBarrierTestStore {
        fn read(
            &self,
            primary_namespace: &str,
            secondary_namespace: &str,
            key: &str,
        ) -> impl Future<Output = Result<Vec<u8>, lightning::io::Error>> + Send + 'static {
            self.reads.lock().unwrap().push((
                Self::ns_key(primary_namespace, secondary_namespace),
                key.to_string(),
            ));
            let fail = primary_namespace
                == crate::payment::tombstone::OUTBOUND_TOMBSTONES_PRIMARY_NAMESPACE
                && self.fail_tombstone_reads.load(Ordering::SeqCst);
            let read_error = self
                .read_errors
                .lock()
                .unwrap()
                .get(&(
                    Self::ns_key(primary_namespace, secondary_namespace),
                    key.to_string(),
                ))
                .copied();
            let read = self.inner.read(primary_namespace, secondary_namespace, key);
            async move {
                if let Some(kind) = read_error {
                    return Err(lightning::io::Error::new(kind, "injected read failure"));
                }
                if fail {
                    return Err(lightning::io::Error::new(
                        lightning::io::ErrorKind::Other,
                        "injected read failure",
                    ));
                }
                read.await
            }
        }

        fn write(
            &self,
            primary_namespace: &str,
            secondary_namespace: &str,
            key: &str,
            buf: Vec<u8>,
        ) -> impl Future<Output = Result<(), lightning::io::Error>> + Send + 'static {
            let is_index = primary_namespace == crate::io::PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE
                && secondary_namespace == crate::io::PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE;
            let is_payments = primary_namespace
                == crate::io::LIGHTNING_PAYMENT_PERSISTENCE_PRIMARY_NAMESPACE
                && secondary_namespace
                    == crate::io::LIGHTNING_PAYMENT_PERSISTENCE_SECONDARY_NAMESPACE;
            let is_tombstones = primary_namespace
                == crate::payment::tombstone::OUTBOUND_TOMBSTONES_PRIMARY_NAMESPACE;

            let fail_before = (is_index && self.fail_index_writes.load(Ordering::SeqCst))
                || (is_payments && self.fail_payment_writes.load(Ordering::SeqCst))
                || (is_tombstones && self.fail_tombstone_writes.load(Ordering::SeqCst));
            let fail_after = (is_index
                && self.fail_index_writes_after_commit.load(Ordering::SeqCst))
                || (is_payments && self.fail_payment_writes_after_commit.load(Ordering::SeqCst))
                || (is_tombstones
                    && self
                        .fail_tombstone_writes_after_commit
                        .load(Ordering::SeqCst));
            let (fault, gate) =
                self.injected(primary_namespace, secondary_namespace, KvCall::Write);
            let fail_before = fail_before || fault == Some(Fault::BeforeCommit);
            let fail_after = fail_after || fault == Some(Fault::AfterCommit);
            let barrier = if gate.is_some() {
                gate
            } else if is_tombstones {
                self.tombstone_write_barrier.lock().expect("lock").take()
            } else if is_index {
                self.index_write_barrier.lock().expect("lock").take()
            } else if is_payments {
                self.payment_write_barrier.lock().expect("lock").take()
            } else {
                None
            };
            let error_kind = if is_payments {
                *self.payment_write_error.lock().expect("lock")
            } else {
                lightning::io::ErrorKind::Other
            };
            let inner = Arc::clone(&self.inner);
            let primary = primary_namespace.to_string();
            let secondary = secondary_namespace.to_string();
            let key = key.to_string();
            async move {
                if let Some((entered, release)) = barrier {
                    entered.notify_one();
                    release.notified().await;
                }
                if fail_before {
                    return Err(lightning::io::Error::new(
                        error_kind,
                        "injected write failure",
                    ));
                }
                inner.write(&primary, &secondary, &key, buf).await?;
                if fail_after {
                    return Err(lightning::io::Error::new(
                        error_kind,
                        "injected ambiguous post-commit write failure",
                    ));
                }
                Ok(())
            }
        }

        fn remove(
            &self,
            primary_namespace: &str,
            secondary_namespace: &str,
            key: &str,
            lazy: bool,
        ) -> impl Future<Output = Result<(), lightning::io::Error>> + Send + 'static {
            self.removes.lock().unwrap().push((
                Self::ns_key(primary_namespace, secondary_namespace),
                key.to_string(),
            ));
            let is_payments = primary_namespace
                == crate::io::LIGHTNING_PAYMENT_PERSISTENCE_PRIMARY_NAMESPACE
                && secondary_namespace
                    == crate::io::LIGHTNING_PAYMENT_PERSISTENCE_SECONDARY_NAMESPACE;
            let fail_before = is_payments && self.fail_payment_removes.load(Ordering::SeqCst);
            let fail_after = is_payments
                && self
                    .fail_payment_removes_after_commit
                    .load(Ordering::SeqCst);
            let (fault, gate) =
                self.injected(primary_namespace, secondary_namespace, KvCall::Remove);
            let fail_before = fail_before || fault == Some(Fault::BeforeCommit);
            let fail_after = fail_after || fault == Some(Fault::AfterCommit);
            let barrier = if gate.is_some() {
                gate
            } else if is_payments {
                self.payment_remove_barrier.lock().expect("lock").take()
            } else {
                None
            };
            let inner = Arc::clone(&self.inner);
            let primary = primary_namespace.to_string();
            let secondary = secondary_namespace.to_string();
            let key = key.to_string();
            async move {
                if let Some((entered, release)) = barrier {
                    entered.notify_one();
                    release.notified().await;
                }
                if fail_before {
                    return Err(lightning::io::Error::new(
                        lightning::io::ErrorKind::Other,
                        "injected remove failure",
                    ));
                }
                inner.remove(&primary, &secondary, &key, lazy).await?;
                if fail_after {
                    return Err(lightning::io::Error::new(
                        lightning::io::ErrorKind::Other,
                        "injected ambiguous post-commit remove failure",
                    ));
                }
                Ok(())
            }
        }

        fn list(
            &self,
            primary_namespace: &str,
            secondary_namespace: &str,
        ) -> impl Future<Output = Result<Vec<String>, lightning::io::Error>> + Send + 'static
        {
            self.inner.list(primary_namespace, secondary_namespace)
        }
    }

    impl lightning::util::persist::PaginatedKVStore for SharedBarrierTestStore {
        fn list_paginated(
            &self,
            primary_namespace: &str,
            secondary_namespace: &str,
            page_token: Option<lightning::util::persist::PageToken>,
        ) -> impl Future<
            Output = Result<lightning::util::persist::PaginatedListResponse, lightning::io::Error>,
        > + Send
               + 'static {
            self.inner
                .list_paginated(primary_namespace, secondary_namespace, page_token)
        }
    }

    impl crate::io::BatchKVStore for SharedBarrierTestStore {
        fn write_batch(
            &self,
            ops: Vec<crate::io::BatchOp>,
        ) -> impl Future<Output = lightning::io::Result<()>> + Send + 'static {
            let mut fail_before = false;
            let mut fail_after = false;
            let mut error_kind = lightning::io::ErrorKind::Other;
            let mut barriers = Vec::new();
            for op in &ops {
                match op {
                    crate::io::BatchOp::Put {
                        primary_namespace,
                        secondary_namespace,
                        ..
                    } => {
                        let is_index = primary_namespace
                            == crate::io::PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE
                            && secondary_namespace
                                == crate::io::PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE;
                        let is_payments = primary_namespace
                            == crate::io::LIGHTNING_PAYMENT_PERSISTENCE_PRIMARY_NAMESPACE
                            && secondary_namespace
                                == crate::io::LIGHTNING_PAYMENT_PERSISTENCE_SECONDARY_NAMESPACE;
                        let is_tombstones = primary_namespace
                            == crate::payment::tombstone::OUTBOUND_TOMBSTONES_PRIMARY_NAMESPACE;
                        let op_before = (is_index && self.fail_index_writes.load(Ordering::SeqCst))
                            || (is_payments && self.fail_payment_writes.load(Ordering::SeqCst))
                            || (is_tombstones && self.fail_tombstone_writes.load(Ordering::SeqCst));
                        let op_after = (is_index
                            && self.fail_index_writes_after_commit.load(Ordering::SeqCst))
                            || (is_payments
                                && self.fail_payment_writes_after_commit.load(Ordering::SeqCst))
                            || (is_tombstones
                                && self
                                    .fail_tombstone_writes_after_commit
                                    .load(Ordering::SeqCst));
                        let (fault, gate) =
                            self.injected(primary_namespace, secondary_namespace, KvCall::Write);
                        if op_before || fault == Some(Fault::BeforeCommit) {
                            fail_before = true;
                            if is_payments {
                                error_kind = *self.payment_write_error.lock().expect("lock");
                            }
                        }
                        if op_after || fault == Some(Fault::AfterCommit) {
                            fail_after = true;
                            if is_payments {
                                error_kind = *self.payment_write_error.lock().expect("lock");
                            }
                        }
                        let barrier = if gate.is_some() {
                            gate
                        } else if is_tombstones {
                            self.tombstone_write_barrier.lock().expect("lock").take()
                        } else if is_index {
                            self.index_write_barrier.lock().expect("lock").take()
                        } else if is_payments {
                            self.payment_write_barrier.lock().expect("lock").take()
                        } else {
                            None
                        };
                        if let Some(b) = barrier {
                            barriers.push(b);
                        }
                    }
                    crate::io::BatchOp::Remove {
                        primary_namespace,
                        secondary_namespace,
                        key,
                    } => {
                        self.removes.lock().unwrap().push((
                            Self::ns_key(primary_namespace, secondary_namespace),
                            key.clone(),
                        ));
                        let is_payments = primary_namespace
                            == crate::io::LIGHTNING_PAYMENT_PERSISTENCE_PRIMARY_NAMESPACE
                            && secondary_namespace
                                == crate::io::LIGHTNING_PAYMENT_PERSISTENCE_SECONDARY_NAMESPACE;
                        let op_before =
                            is_payments && self.fail_payment_removes.load(Ordering::SeqCst);
                        let op_after = is_payments
                            && self
                                .fail_payment_removes_after_commit
                                .load(Ordering::SeqCst);
                        let (fault, gate) =
                            self.injected(primary_namespace, secondary_namespace, KvCall::Remove);
                        if op_before || fault == Some(Fault::BeforeCommit) {
                            fail_before = true;
                        }
                        if op_after || fault == Some(Fault::AfterCommit) {
                            fail_after = true;
                        }
                        let barrier = if gate.is_some() {
                            gate
                        } else if is_payments {
                            self.payment_remove_barrier.lock().expect("lock").take()
                        } else {
                            None
                        };
                        if let Some(b) = barrier {
                            barriers.push(b);
                        }
                    }
                }
            }
            let inner = Arc::clone(&self.inner);
            async move {
                for (entered, release) in barriers {
                    entered.notify_one();
                    release.notified().await;
                }
                if fail_before {
                    return Err(lightning::io::Error::new(
                        error_kind,
                        "injected batch failure",
                    ));
                }
                inner.write_batch(ops).await?;
                if fail_after {
                    return Err(lightning::io::Error::new(
                        error_kind,
                        "injected ambiguous post-commit batch failure",
                    ));
                }
                Ok(())
            }
        }
    }

    fn node_and_event_handler_with_store(
        store: SharedBarrierTestStore,
    ) -> (crate::Node, EventHandler<Arc<Logger>>) {
        let (node, handler, _) = node_and_event_handler_with_store_and_sink(store);
        (node, handler)
    }

    fn node_and_event_handler_with_store_and_sink(
        store: SharedBarrierTestStore,
    ) -> (
        crate::Node,
        EventHandler<Arc<Logger>>,
        Arc<RecordingEventSink>,
    ) {
        node_and_event_handler_with_hooks_and_sink(store, None, None)
    }

    fn node_and_event_handler_with_hooks(
        store: SharedBarrierTestStore,
        fail_stop_handler: Option<Box<dyn Fn(&crate::FailStop) + Send + Sync>>,
        log_writer: Option<Arc<dyn crate::logger::LogWriter>>,
    ) -> (crate::Node, EventHandler<Arc<Logger>>) {
        let (node, handler, _) =
            node_and_event_handler_with_hooks_and_sink(store, fail_stop_handler, log_writer);
        (node, handler)
    }

    fn node_and_event_handler_with_hooks_and_sink(
        store: SharedBarrierTestStore,
        fail_stop_handler: Option<Box<dyn Fn(&crate::FailStop) + Send + Sync>>,
        log_writer: Option<Arc<dyn crate::logger::LogWriter>>,
    ) -> (
        crate::Node,
        EventHandler<Arc<Logger>>,
        Arc<RecordingEventSink>,
    ) {
        let mut config = Config::default();
        config.network = bitcoin::Network::Regtest;
        let mut builder = crate::Builder::from_config(config);
        match log_writer {
            Some(log_writer) => {
                builder.set_custom_logger(log_writer);
            }
            None => {
                builder.set_log_facade_logger();
            }
        }
        if let Some(handler) = fail_stop_handler {
            builder.set_fail_stop_handler(handler);
        }
        let entropy = NodeEntropy::from_seed_bytes([42; 64]);
        let node = builder.build_with_store(entropy, store).unwrap();
        let sink = RecordingEventSink::new();
        node.set_event_sink(Arc::clone(&sink) as Arc<dyn EventSink>)
            .unwrap();
        let event_handler = event_handler_for(&node);
        (node, event_handler, sink)
    }

    /// An event handler over `node`'s own stores, as the node's background processor uses.
    pub(crate) fn event_handler_for(node: &crate::Node) -> EventHandler<Arc<Logger>> {
        EventHandler::new(
            Arc::clone(&node.event_sink),
            Arc::clone(&node.close_commit_state),
            Arc::clone(&node.wallet),
            Arc::clone(&node.close_bump_executor),
            Arc::clone(&node.channel_manager),
            Arc::clone(&node.chain_monitor),
            Arc::clone(&node.connection_manager),
            Arc::clone(&node.output_sweeper),
            Arc::clone(&node.splice_watch),
            Arc::clone(&node.network_graph),
            Arc::clone(&node.liquidity_source),
            Arc::clone(&node.payment_store),
            Arc::clone(&node.tombstones),
            Arc::clone(&node.reservations),
            Arc::clone(&node.payment_hash_index),
            Arc::clone(&node.peer_store),
            Arc::clone(&node.keys_manager),
            Arc::clone(&node.onion_messenger),
            Arc::clone(&node.runtime),
            Arc::clone(&node.logger),
            Arc::clone(&node.config),
            Arc::clone(&node.pending_funding_fee_rates),
            Arc::clone(&node.fail_stop),
            node.background_processor_stop_sender.subscribe(),
        )
    }

    fn bolt11_claimable_event(
        payment_id: PaymentId,
        payment_hash: PaymentHash,
        preimage: Option<PaymentPreimage>,
        payment_secret: PaymentSecret,
        amount_msat: u64,
        onion_fields: Option<RecipientOnionFields>,
        counterparty_skimmed_fee_msat: u64,
    ) -> LdkEvent {
        LdkEvent::PaymentClaimable {
            receiver_node_id: None,
            payment_hash,
            onion_fields,
            amount_msat,
            counterparty_skimmed_fee_msat,
            purpose: PaymentPurpose::Bolt11InvoicePayment {
                payment_preimage: preimage,
                payment_secret,
            },
            receiving_channel_ids: Vec::new(),
            claim_deadline: None,
            payment_id: Some(payment_id),
        }
    }

    fn bolt11_claimed_event(
        payment_id: PaymentId,
        payment_hash: PaymentHash,
        preimage: Option<PaymentPreimage>,
        payment_secret: PaymentSecret,
        amount_msat: u64,
    ) -> LdkEvent {
        LdkEvent::PaymentClaimed {
            receiver_node_id: None,
            payment_hash,
            amount_msat,
            purpose: PaymentPurpose::Bolt11InvoicePayment {
                payment_preimage: preimage,
                payment_secret,
            },
            htlcs: Vec::new(),
            sender_intended_total_msat: Some(amount_msat),
            onion_fields: None,
            payment_id: Some(payment_id),
        }
    }

    #[test]
    fn attempt_a_timeout_then_attempt_b_retry_never_reports_stale_outcome_or_resolves_b_with_a() {
        use crate::payment::InboundPaymentLookup;
        use bitcoin::hashes::sha256::Hash as Sha256;
        use bitcoin::hashes::Hash;

        let store = SharedBarrierTestStore::new();
        let (node, event_handler) = node_and_event_handler_with_store(store.clone());

        let preimage = PaymentPreimage([0x11; 32]);
        let hash = PaymentHash(Sha256::hash(&preimage.0).to_byte_array());
        let secret = PaymentSecret([0x22; 32]);
        let id_a = PaymentId([0xaa; 32]);
        let id_b = PaymentId([0xbb; 32]);
        let id_c = PaymentId([0xcc; 32]);
        let amount_msat = 100_000;

        let ev_a = bolt11_claimable_event(id_a, hash, Some(preimage), secret, amount_msat, None, 0);
        node.channel_manager.push_pending_event(ev_a.clone());
        node.runtime
            .block_on(event_handler.handle_event(ev_a))
            .unwrap();
        assert_eq!(
            node.inbound_payment_by_hash(&hash).unwrap(),
            InboundPaymentLookup::ClaimInProgress {
                payment_id: Some(id_a)
            }
        );

        let _ = node.channel_manager.get_and_clear_pending_events();
        assert_eq!(
            node.inbound_payment_by_hash(&hash).unwrap(),
            InboundPaymentLookup::None
        );
        assert_eq!(
            node.payment(&id_a).unwrap().unwrap().status,
            PaymentStatus::Pending
        );

        node.runtime.block_on(async {
            KVStore::write(
                &store,
                crate::io::PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE,
                crate::io::PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE,
                &hex_utils::to_string(&hash.0),
                crate::payment::hash_index::PaymentHashEntry {
                    inbound: Some(id_a),
                    outbound: None,
                }
                .encode()
                .unwrap(),
            )
            .await
            .unwrap();
        });

        let ev_b_claimable =
            bolt11_claimable_event(id_b, hash, Some(preimage), secret, amount_msat, None, 0);
        let ev_b_claimed = bolt11_claimed_event(id_b, hash, Some(preimage), secret, amount_msat);
        node.channel_manager
            .push_pending_event(ev_b_claimed.clone());
        node.runtime
            .block_on(event_handler.handle_event(ev_b_claimable))
            .unwrap();
        assert_eq!(
            node.inbound_payment_by_hash(&hash).unwrap(),
            InboundPaymentLookup::ClaimInProgress {
                payment_id: Some(id_b)
            }
        );

        node.runtime
            .block_on(event_handler.handle_event(ev_b_claimed))
            .unwrap();
        let _ = node.channel_manager.get_and_clear_pending_events();
        assert_eq!(
            node.payment(&id_a).unwrap().unwrap().status,
            PaymentStatus::Pending
        );
        match node.inbound_payment_by_hash(&hash).unwrap() {
            InboundPaymentLookup::Claimed { details } => {
                assert_eq!(details.id, id_b);
                assert_eq!(details.status, PaymentStatus::Succeeded);
            }
            other => panic!("expected Claimed for attempt B, got {:?}", other),
        }

        let ev_c = bolt11_claimable_event(id_c, hash, Some(preimage), secret, amount_msat, None, 0);
        node.channel_manager.push_pending_event(ev_c.clone());
        node.runtime
            .block_on(event_handler.handle_event(ev_c))
            .unwrap();
        match node.inbound_payment_by_hash(&hash).unwrap() {
            InboundPaymentLookup::Claimed { details } => assert_eq!(details.id, id_b),
            other => panic!("expected Claimed for attempt B, got {:?}", other),
        }
    }

    #[test]
    fn crash_between_barrier_write_and_channel_manager_progress_reports_claim_in_progress_until_reconciled(
    ) {
        use crate::payment::InboundPaymentLookup;
        use bitcoin::hashes::sha256::Hash as Sha256;
        use bitcoin::hashes::Hash;
        use lightning::util::persist::{
            CHANNEL_MANAGER_PERSISTENCE_KEY, CHANNEL_MANAGER_PERSISTENCE_PRIMARY_NAMESPACE,
            CHANNEL_MANAGER_PERSISTENCE_SECONDARY_NAMESPACE,
        };

        let store = SharedBarrierTestStore::new();
        let (node, event_handler) = node_and_event_handler_with_store(store.clone());

        let preimage_live = PaymentPreimage([0x31; 32]);
        let hash_live = PaymentHash(Sha256::hash(&preimage_live.0).to_byte_array());
        let secret_live = PaymentSecret([0x32; 32]);
        let id_live = PaymentId([0x33; 32]);

        let preimage_dead = PaymentPreimage([0x41; 32]);
        let hash_dead = PaymentHash(Sha256::hash(&preimage_dead.0).to_byte_array());
        let secret_dead = PaymentSecret([0x42; 32]);
        let id_dead = PaymentId([0x43; 32]);
        let amount_msat = 75_000;

        let ev_live = bolt11_claimable_event(
            id_live,
            hash_live,
            Some(preimage_live),
            secret_live,
            amount_msat,
            None,
            0,
        );
        node.channel_manager.push_pending_event(ev_live.clone());
        node.runtime.block_on(async {
            KVStore::write(
                &store,
                CHANNEL_MANAGER_PERSISTENCE_PRIMARY_NAMESPACE,
                CHANNEL_MANAGER_PERSISTENCE_SECONDARY_NAMESPACE,
                CHANNEL_MANAGER_PERSISTENCE_KEY,
                node.channel_manager.encode(),
            )
            .await
            .unwrap();
        });

        node.runtime
            .block_on(event_handler.handle_event(ev_live))
            .unwrap();
        let ev_dead = bolt11_claimable_event(
            id_dead,
            hash_dead,
            Some(preimage_dead),
            secret_dead,
            amount_msat,
            None,
            0,
        );
        node.runtime
            .block_on(event_handler.handle_event(ev_dead))
            .unwrap();

        drop(event_handler);
        drop(node);

        let (restarted, restarted_handler) = node_and_event_handler_with_store(store.clone());

        assert_eq!(
            restarted.inbound_payment_by_hash(&hash_live).unwrap(),
            InboundPaymentLookup::ClaimInProgress {
                payment_id: Some(id_live)
            }
        );

        let ev_live_claimed = bolt11_claimed_event(
            id_live,
            hash_live,
            Some(preimage_live),
            secret_live,
            amount_msat,
        );
        restarted
            .runtime
            .block_on(restarted_handler.handle_event(ev_live_claimed))
            .unwrap();
        let _ = restarted.channel_manager.get_and_clear_pending_events();
        match restarted.inbound_payment_by_hash(&hash_live).unwrap() {
            InboundPaymentLookup::Claimed { details } => assert_eq!(details.id, id_live),
            other => panic!(
                "expected Claimed after restart reconciliation, got {:?}",
                other
            ),
        }

        assert_eq!(
            restarted.inbound_payment_by_hash(&hash_dead).unwrap(),
            InboundPaymentLookup::None
        );
        let err = restarted
            .runtime
            .block_on(KVStore::read(
                &store,
                crate::io::PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE,
                crate::io::PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE,
                &hex_utils::to_string(&hash_dead.0),
            ))
            .unwrap_err();
        assert_eq!(err.kind(), lightning::io::ErrorKind::NotFound);
    }

    #[tokio::test]
    async fn the_first_lookup_wins_without_waiting_for_the_second() {
        use std::future::{pending, ready};

        type Found = Result<Option<u8>, &'static str>;
        let some = |value| ready(Found::Ok(Some(value)));
        let alone = tokio::time::timeout(Duration::from_secs(10), first_found(some(1), pending()));
        assert_eq!(
            alone.await.expect("the first answer is enough"),
            Ok(Some(1))
        );
        assert_eq!(
            first_found(some(1), ready(Err("second"))).await,
            Ok(Some(1))
        );
        assert_eq!(first_found(ready(Ok(None)), some(2)).await, Ok(Some(2)));
        assert_eq!(
            first_found(ready(Ok(None)), ready(Found::Ok(None))).await,
            Ok(None)
        );
        assert_eq!(
            first_found(ready(Err("first")), some(2)).await,
            Err("first")
        );
        assert_eq!(
            first_found(ready(Found::Ok(None)), ready(Err("second"))).await,
            Err("second")
        );
    }

    #[tokio::test]
    async fn a_second_lookup_that_fails_early_does_not_hide_the_first() {
        let second_failed = tokio::sync::Notify::new();
        let first = async {
            second_failed.notified().await;
            Ok(Some(1))
        };
        let second = async {
            second_failed.notify_one();
            Err("second")
        };
        assert_eq!(first_found(first, second).await, Ok(Some(1)));
    }

    #[tokio::test]
    async fn the_second_lookup_runs_while_the_first_waits() {
        // Each side finishes only once the other has started, so one after the other would hang.
        let (first_started, second_started) =
            (tokio::sync::Notify::new(), tokio::sync::Notify::new());
        let first = async {
            first_started.notify_one();
            second_started.notified().await;
            Ok::<_, ()>(None)
        };
        let second = async {
            second_started.notify_one();
            first_started.notified().await;
            Ok(Some(2))
        };
        let found = tokio::time::timeout(Duration::from_secs(10), first_found(first, second));
        assert_eq!(found.await.expect("the lookups run together"), Ok(Some(2)));
    }

    #[test]
    fn a_first_seen_claimable_payment_reads_each_possible_id_once() {
        use bitcoin::hashes::sha256::Hash as Sha256;
        use bitcoin::hashes::Hash;

        let store = SharedBarrierTestStore::new();
        let (node, event_handler) = node_and_event_handler_with_store(store.clone());
        let payment_reads = |event: LdkEvent| {
            let before = store.reads.lock().unwrap().len();
            node.runtime
                .block_on(event_handler.handle_event(event))
                .unwrap();
            store.reads.lock().unwrap()[before..]
                .iter()
                .filter(|(namespace, _)| namespace == "tender/payments")
                .map(|(_, key)| key.clone())
                .collect::<Vec<_>>()
        };
        let claimable = |seed: u8, payment_id: Option<PaymentId>| {
            let preimage = PaymentPreimage([seed; 32]);
            let hash = PaymentHash(Sha256::hash(&preimage.0).to_byte_array());
            let secret = PaymentSecret([seed; 32]);
            let mut event = bolt11_claimable_event(
                PaymentId([0; 32]),
                hash,
                Some(preimage),
                secret,
                1_000,
                None,
                0,
            );
            if let LdkEvent::PaymentClaimable { payment_id: id, .. } = &mut event {
                *id = payment_id;
            }
            (hash, event)
        };

        let id = PaymentId([0x71; 32]);
        let (hash, event) = claimable(0x61, Some(id));
        assert_eq!(
            payment_reads(event),
            vec![hex_utils::to_string(&id.0), hex_utils::to_string(&hash.0)]
        );
        assert_eq!(
            node.payment(&id).unwrap().unwrap().status,
            PaymentStatus::Pending
        );

        // Without an id of LDK's, the record's key is one a send can use, so the insert reads it
        // again.
        let (hash, event) = claimable(0x62, None);
        assert_eq!(payment_reads(event), vec![hex_utils::to_string(&hash.0); 2]);
        let recorded = node.payment(&PaymentId(hash.0)).unwrap().unwrap();
        assert_eq!(recorded.status, PaymentStatus::Pending);
    }

    #[test]
    fn rejected_payment_writes_no_inbound_hash_barrier() {
        use crate::payment::InboundPaymentLookup;
        use bitcoin::hashes::sha256::Hash as Sha256;
        use bitcoin::hashes::Hash;
        use lightning::ln::outbound_payment::RecipientCustomTlvs;

        let store = SharedBarrierTestStore::new();
        let (node, event_handler) = node_and_event_handler_with_store(store.clone());
        let amount_msat = 100_000;

        let assert_no_barrier = |hash: &PaymentHash| {
            let err = node
                .runtime
                .block_on(KVStore::read(
                    &store,
                    crate::io::PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE,
                    crate::io::PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE,
                    &hex_utils::to_string(&hash.0),
                ))
                .unwrap_err();
            assert_eq!(err.kind(), lightning::io::ErrorKind::NotFound);
            assert_eq!(
                node.inbound_payment_by_hash(hash).unwrap(),
                InboundPaymentLookup::None
            );
        };

        let preimage_tlv = PaymentPreimage([0x51; 32]);
        let hash_tlv = PaymentHash(Sha256::hash(&preimage_tlv.0).to_byte_array());
        let onion_even = RecipientOnionFields::secret_only(PaymentSecret([0x51; 32]), amount_msat)
            .with_custom_tlvs(RecipientCustomTlvs::new(vec![(65_536, vec![1])]).unwrap());
        let ev_tlv = bolt11_claimable_event(
            PaymentId([0x51; 32]),
            hash_tlv,
            Some(preimage_tlv),
            PaymentSecret([0x51; 32]),
            amount_msat,
            Some(onion_even),
            0,
        );
        node.runtime
            .block_on(event_handler.handle_event(ev_tlv))
            .unwrap();
        assert_no_barrier(&hash_tlv);

        let preimage_out = PaymentPreimage([0x52; 32]);
        let hash_out = PaymentHash(Sha256::hash(&preimage_out.0).to_byte_array());
        let id_out = PaymentId([0x52; 32]);
        node.runtime
            .block_on(node.payment_store.insert(PaymentDetails::new(
                id_out,
                PaymentKind::Bolt11 {
                    hash: hash_out,
                    preimage: None,
                    secret: None,
                    counterparty_skimmed_fee_msat: None,
                },
                Some(amount_msat),
                None,
                PaymentDirection::Outbound,
                PaymentStatus::Pending,
            )))
            .unwrap();
        let ev_out = bolt11_claimable_event(
            id_out,
            hash_out,
            Some(preimage_out),
            PaymentSecret([0x52; 32]),
            amount_msat,
            None,
            0,
        );
        node.runtime
            .block_on(event_handler.handle_event(ev_out))
            .unwrap();
        assert_no_barrier(&hash_out);

        let preimage_fee = PaymentPreimage([0x53; 32]);
        let hash_fee = PaymentHash(Sha256::hash(&preimage_fee.0).to_byte_array());
        let ev_fee = bolt11_claimable_event(
            PaymentId([0x53; 32]),
            hash_fee,
            Some(preimage_fee),
            PaymentSecret([0x53; 32]),
            amount_msat,
            None,
            500,
        );
        node.runtime
            .block_on(event_handler.handle_event(ev_fee))
            .unwrap();
        assert_no_barrier(&hash_fee);

        let hash_unknown = PaymentHash([0x54; 32]);
        let ev_unknown = bolt11_claimable_event(
            PaymentId([0x54; 32]),
            hash_unknown,
            None,
            PaymentSecret([0x54; 32]),
            amount_msat,
            None,
            0,
        );
        node.runtime
            .block_on(event_handler.handle_event(ev_unknown))
            .unwrap();
        assert_no_barrier(&hash_unknown);
    }

    #[test]
    fn barrier_write_failure_replays_event_without_calling_claim_funds() {
        use bitcoin::hashes::sha256::Hash as Sha256;
        use bitcoin::hashes::Hash;

        let store = SharedBarrierTestStore::new();
        let (node, event_handler) = node_and_event_handler_with_store(store.clone());

        let preimage = PaymentPreimage([0x61; 32]);
        let hash = PaymentHash(Sha256::hash(&preimage.0).to_byte_array());
        let secret = PaymentSecret([0x62; 32]);
        let payment_id = PaymentId([0x63; 32]);
        let amount_msat = 90_000;

        let ev = bolt11_claimable_event(
            payment_id,
            hash,
            Some(preimage),
            secret,
            amount_msat,
            None,
            0,
        );

        let _ = node.channel_manager.get_and_clear_needs_persistence();
        store.fail_index_writes.store(true, Ordering::SeqCst);
        let res = node
            .runtime
            .block_on(event_handler.handle_event(ev.clone()));
        assert!(res.is_err());
        // rust-lightning's `claim_payment_internal` unconditionally sets `needs_persist_flag`.
        assert!(!node.channel_manager.get_and_clear_needs_persistence());
        let err = node
            .runtime
            .block_on(KVStore::read(
                &store,
                crate::io::PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE,
                crate::io::PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE,
                &hex_utils::to_string(&hash.0),
            ))
            .unwrap_err();
        assert_eq!(err.kind(), lightning::io::ErrorKind::NotFound);

        store.fail_index_writes.store(false, Ordering::SeqCst);
        node.runtime
            .block_on(event_handler.handle_event(ev))
            .unwrap();
        assert!(node.channel_manager.get_and_clear_needs_persistence());

        let stored = node
            .runtime
            .block_on(KVStore::read(
                &store,
                crate::io::PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE,
                crate::io::PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE,
                &hex_utils::to_string(&hash.0),
            ))
            .unwrap();
        assert_eq!(
            stored,
            crate::payment::hash_index::PaymentHashEntry {
                inbound: Some(payment_id),
                outbound: None,
            }
            .encode()
            .unwrap()
        );
    }

    #[test]
    fn payment_claimed_ensures_hash_index_before_marking_succeeded() {
        use crate::payment::InboundPaymentLookup;
        use bitcoin::hashes::sha256::Hash as Sha256;
        use bitcoin::hashes::Hash;

        let store = SharedBarrierTestStore::new();
        let (node, event_handler) = node_and_event_handler_with_store(store.clone());

        let preimage = PaymentPreimage([0x71; 32]);
        let hash = PaymentHash(Sha256::hash(&preimage.0).to_byte_array());
        let secret = PaymentSecret([0x72; 32]);
        let payment_id = PaymentId([0x73; 32]);
        let amount_msat = 80_000;

        let ev = bolt11_claimed_event(payment_id, hash, Some(preimage), secret, amount_msat);

        store.fail_index_writes.store(true, Ordering::SeqCst);
        assert!(node
            .runtime
            .block_on(event_handler.handle_event(ev.clone()))
            .is_err());
        assert_eq!(node.payment(&payment_id).unwrap(), None);
        let err = node
            .runtime
            .block_on(KVStore::read(
                &store,
                crate::io::PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE,
                crate::io::PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE,
                &hex_utils::to_string(&hash.0),
            ))
            .unwrap_err();
        assert_eq!(err.kind(), lightning::io::ErrorKind::NotFound);

        store.fail_index_writes.store(false, Ordering::SeqCst);
        node.runtime
            .block_on(event_handler.handle_event(ev))
            .unwrap();
        match node.inbound_payment_by_hash(&hash).unwrap() {
            InboundPaymentLookup::Claimed { details } => {
                assert_eq!(details.id, payment_id);
                assert_eq!(details.status, PaymentStatus::Succeeded);
            }
            other => panic!("expected Claimed after PaymentClaimed, got {:?}", other),
        }
    }

    #[test]
    fn manual_claim_for_id_writes_barrier_before_claim_funds() {
        use bitcoin::hashes::sha256::Hash as Sha256;
        use bitcoin::hashes::Hash;

        let store = SharedBarrierTestStore::new();
        let (node, _) = node_and_event_handler_with_store(store.clone());
        *node.is_running.write().expect("lock") = true;

        let preimage = PaymentPreimage([0x81; 32]);
        let hash = PaymentHash(Sha256::hash(&preimage.0).to_byte_array());
        let payment_id = PaymentId([0x82; 32]);

        node.runtime
            .block_on(node.payment_store.insert(PaymentDetails::new(
                payment_id,
                PaymentKind::Bolt11 {
                    hash,
                    preimage: None,
                    secret: Some(PaymentSecret([0x83; 32])),
                    counterparty_skimmed_fee_msat: None,
                },
                Some(50_000),
                None,
                PaymentDirection::Inbound,
                PaymentStatus::Pending,
            )))
            .unwrap();

        let _ = node.channel_manager.get_and_clear_needs_persistence();
        store.fail_index_writes.store(true, Ordering::SeqCst);
        assert_eq!(
            node.bolt11_payment().claim_for_id(payment_id, preimage),
            Err(Error::PersistenceFailed)
        );
        assert!(!node.channel_manager.get_and_clear_needs_persistence());
        let err = node
            .runtime
            .block_on(KVStore::read(
                &store,
                crate::io::PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE,
                crate::io::PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE,
                &hex_utils::to_string(&hash.0),
            ))
            .unwrap_err();
        assert_eq!(err.kind(), lightning::io::ErrorKind::NotFound);

        store.fail_index_writes.store(false, Ordering::SeqCst);
        node.bolt11_payment()
            .claim_for_id(payment_id, preimage)
            .unwrap();
        assert!(node.channel_manager.get_and_clear_needs_persistence());

        let stored = node
            .runtime
            .block_on(KVStore::read(
                &store,
                crate::io::PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE,
                crate::io::PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE,
                &hex_utils::to_string(&hash.0),
            ))
            .unwrap();
        assert_eq!(
            stored,
            crate::payment::hash_index::PaymentHashEntry {
                inbound: Some(payment_id),
                outbound: None,
            }
            .encode()
            .unwrap()
        );
    }

    #[test]
    fn discard_funding_contribution_before_splice_negotiation_failed_preserves_failure_reason() {
        use bitcoin::hashes::Hash as _;
        use bitcoin::transaction::Version;
        use bitcoin::{OutPoint, Sequence, Transaction, TxIn, TxOut, Witness};
        use lightning::chain::chaininterface::{ChannelFunding, FundingPurpose};

        let store = SharedBarrierTestStore::new();
        let (node, event_handler, sink) = node_and_event_handler_with_store_and_sink(store);
        let channel_id = ChannelId([0x41; 32]);
        let counterparty_node_id = PublicKey::from_str(
            "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
        )
        .unwrap();
        let wallet_script = node
            .onchain_payment()
            .new_address()
            .unwrap()
            .script_pubkey();

        let record_round = |byte: u8, splice_id: u128| {
            let splice_out = TxOut {
                value: Amount::from_sat(500_000),
                script_pubkey: ScriptBuf::new(),
            };
            let contribution = crate::wallet::test_utils::test_funding_contribution_with_outputs(
                300,
                253,
                std::slice::from_ref(&splice_out),
            )
            .with_user_splice_id(splice_id);
            let tx = Transaction {
                version: Version::TWO,
                lock_time: LockTime::ZERO,
                input: vec![TxIn {
                    previous_output: OutPoint::new(Txid::from_byte_array([byte; 32]), 0),
                    script_sig: ScriptBuf::new(),
                    sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
                    witness: Witness::new(),
                }],
                output: vec![
                    TxOut {
                        value: Amount::from_sat(50_000),
                        script_pubkey: wallet_script.clone(),
                    },
                    splice_out,
                ],
            };
            let txid = tx.compute_txid();
            let candidates = vec![FundingCandidate {
                txid,
                channels: vec![ChannelFunding {
                    counterparty_node_id,
                    channel_id,
                    purpose: FundingPurpose::Splice,
                    contribution: Some(contribution),
                }],
            }];
            node.runtime
                .block_on(node.wallet.record_signed_funding(&tx, &candidates))
                .unwrap();
            (tx, txid)
        };

        // LDK queues DiscardFunding(Contribution) before SpliceNegotiationFailed on abort.
        let (_tx_aborted, _txid_aborted) = record_round(0x11, 42);
        node.runtime.block_on(async {
            event_handler
                .resolve_discard_funding(
                    channel_id,
                    Some(&[]),
                    FundingInfo::Contribution {
                        inputs: Vec::new(),
                        outputs: Vec::new(),
                    },
                )
                .await
                .unwrap();
            let failure = LdkEvent::SpliceNegotiationFailed {
                channel_id,
                user_channel_id: 7,
                counterparty_node_id,
                contribution: None,
                reason: LdkNegotiationFailureReason::CounterpartyAborted {
                    msg: UntrustedString("tx_abort".to_string()),
                },
            };
            // Handled once LDK offers it again.
            assert!(event_handler.handle_event(failure.clone()).await.is_err());
            event_handler.handle_event(failure).await.unwrap();
        });
        assert_eq!(
            sink.next_event(),
            Some(Event::SpliceNegotiationFailed {
                channel_id,
                user_channel_id: UserChannelId(7),
                counterparty_node_id,
                reason: Some(SpliceFailureReason::CounterpartyAborted {
                    msg: UntrustedString("tx_abort".to_string()),
                }),
                parameters: None,
                user_splice_id: None,
            })
        );
        assert_eq!(sink.next_event(), None);

        // FundingInfo::OutPoint and FundingInfo::Tx still emit SpliceDiscarded(Abandoned).
        let (_tx_outpoint, txid_outpoint) = record_round(0x22, 43);
        node.runtime.block_on(async {
            event_handler
                .resolve_discard_funding(
                    channel_id,
                    Some(&[]),
                    FundingInfo::OutPoint {
                        outpoint: LdkOutPoint {
                            txid: txid_outpoint,
                            index: 0,
                        },
                    },
                )
                .await
                .unwrap();
        });
        assert_eq!(
            sink.next_event(),
            Some(Event::SpliceDiscarded {
                channel_id,
                txid: Some(txid_outpoint),
                reason: SpliceDiscardReason::Abandoned,
                user_splice_id: Some(UserSpliceId(43)),
            })
        );
        assert_eq!(sink.next_event(), None);

        let (tx_full, txid_full) = record_round(0x33, 44);
        node.runtime.block_on(async {
            event_handler
                .resolve_discard_funding(
                    channel_id,
                    Some(&[]),
                    FundingInfo::Tx {
                        transaction: tx_full,
                    },
                )
                .await
                .unwrap();
        });
        assert_eq!(
            sink.next_event(),
            Some(Event::SpliceDiscarded {
                channel_id,
                txid: Some(txid_full),
                reason: SpliceDiscardReason::Abandoned,
                user_splice_id: Some(UserSpliceId(44)),
            })
        );
        assert_eq!(sink.next_event(), None);
    }

    /// A failure that could not be handled was saved all the same, so it waits for no other write.
    #[test]
    fn a_splice_failure_is_held_back_once_however_often_its_handling_fails() {
        let store = SharedBarrierTestStore::new();
        let (node, event_handler, sink) = node_and_event_handler_with_store_and_sink(store);
        let failure = LdkEvent::SpliceNegotiationFailed {
            channel_id: ChannelId([1; 32]),
            user_channel_id: 7,
            counterparty_node_id: node.node_id(),
            contribution: None,
            reason: LdkNegotiationFailureReason::ChannelClosing,
        };
        let handle = || {
            node.runtime
                .block_on(event_handler.handle_event(failure.clone()))
        };
        sink.fail_transient.store(true, Ordering::SeqCst);
        assert!(handle().is_err(), "held back");
        assert!(handle().is_err(), "the sink failed transiently");
        sink.fail_transient.store(false, Ordering::SeqCst);
        assert_eq!(sink.next_event(), None);
        handle().expect("held back again");
        assert!(matches!(
            sink.next_event(),
            Some(Event::SpliceNegotiationFailed { .. })
        ));
        assert!(handle().is_err(), "the next one waits for its own write");
    }

    /// LDK writes its channel manager between two offers of an event.
    #[test]
    fn each_splice_failure_is_handled_when_ldk_offers_it_again() {
        let (node, event_handler, sink) =
            node_and_event_handler_with_store_and_sink(SharedBarrierTestStore::new());
        let failure = |byte: u8| LdkEvent::SpliceNegotiationFailed {
            channel_id: ChannelId([byte; 32]),
            user_channel_id: 7,
            counterparty_node_id: node.node_id(),
            contribution: None,
            reason: LdkNegotiationFailureReason::ChannelClosing,
        };
        // Each is offered from the head of LDK's queue until it is handled, also after one that looks
        // the same.
        for byte in [1, 1, 2, 1] {
            for expected in [None, Some(ChannelId([byte; 32]))] {
                let handled = node
                    .runtime
                    .block_on(event_handler.handle_event(failure(byte)));
                assert_eq!(handled.is_ok(), expected.is_some());
                let reported = sink.next_event().map(|event| match event {
                    Event::SpliceNegotiationFailed { channel_id, .. } => channel_id,
                    event => panic!("{event:?}"),
                });
                assert_eq!(reported, expected);
            }
        }
    }

    #[test]
    fn onchain_wallet_synced_event_round_trips_txs_and_decodes_legacy_without_txs() {
        use bitcoin::hashes::Hash as _;
        use lightning::util::ser::{Readable, Writeable};

        let deposit_txid = Txid::from_byte_array([0x11; 32]);
        let close_txid = Txid::from_byte_array([0x22; 32]);
        let counterparty = PublicKey::from_slice(&[2u8; 33]).unwrap();
        let channel_id = ChannelId::from_bytes([0xaa; 32]);
        let event = Event::OnchainWalletSynced {
            txids: vec![deposit_txid, close_txid],
            tip_height: 42,
            txs: vec![
                OnchainSyncedTx {
                    txid: deposit_txid,
                    direction: PaymentDirection::Inbound,
                    tx_type: None,
                    payment_id: Some(PaymentId(deposit_txid.to_byte_array())),
                },
                OnchainSyncedTx {
                    txid: close_txid,
                    direction: PaymentDirection::Inbound,
                    tx_type: Some(TransactionType::CooperativeClose {
                        counterparty_node_id: counterparty,
                        channel_id,
                    }),
                    payment_id: None,
                },
            ],
        };
        let encoded = event.encode();
        let decoded = Event::read(&mut &encoded[..]).unwrap();
        assert_eq!(decoded, event);

        // Legacy encoding of variant 253 with only TLV 0 (`txids`) and TLV 2 (`tip_height`).
        let mut legacy = Vec::new();
        (|| -> Result<(), lightning::io::Error> {
            253u8.write(&mut legacy)?;
            lightning::write_tlv_fields!(&mut legacy, {
                (0, vec![deposit_txid], required_vec),
                (2, 42u32, required),
            });
            Ok(())
        })()
        .unwrap();
        let decoded_legacy = Event::read(&mut &legacy[..]).unwrap();
        assert_eq!(
            decoded_legacy,
            Event::OnchainWalletSynced {
                txids: vec![deposit_txid],
                tip_height: 42,
                txs: Vec::new(),
            }
        );

        let mut cursor = &encoded[1..];
        let mut legacy_txids: Vec<Txid> = Vec::new();
        let mut legacy_tip: u32 = 0;
        (|| -> Result<(), lightning::ln::msgs::DecodeError> {
            lightning::read_tlv_fields!(&mut cursor, {
                (0, legacy_txids, required_vec),
                (2, legacy_tip, required),
            });
            Ok(())
        })()
        .unwrap();
        assert_eq!(legacy_txids, vec![deposit_txid, close_txid]);
        assert_eq!(legacy_tip, 42);
    }

    #[test]
    fn channel_closed_round_trips_fork_tlvs_and_decodes_legacy_as_none() {
        use bitcoin::hashes::Hash as _;
        use lightning::util::ser::{Readable, Writeable};

        let channel_id = ChannelId([0x12; 32]);
        let user_channel_id = UserChannelId(99);
        let counterparty_node_id = PublicKey::from_str(
            "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
        )
        .unwrap();
        let funding_txo = OutPoint::new(Txid::from_byte_array([0x34; 32]), 1);

        for (last_local_balance_msat, channel_funding_txo) in
            [(Some(123_456_000), Some(funding_txo)), (None, None)]
        {
            let event = Event::ChannelClosed {
                channel_id,
                user_channel_id,
                counterparty_node_id,
                reason: Some(ClosureReason::CounterpartyInitiatedCooperativeClosure),
                last_local_balance_msat,
                channel_funding_txo,
            };
            let encoded = event.encode();
            let decoded = Event::read(&mut &encoded[..]).unwrap();
            assert_eq!(decoded, event);
        }

        // Legacy variant 5 encoding with TLVs 0, 1, 2, 3 only.
        let mut legacy = Vec::new();
        (|| -> Result<(), lightning::io::Error> {
            5u8.write(&mut legacy)?;
            lightning::write_tlv_fields!(&mut legacy, {
                (0, channel_id, required),
                (1, counterparty_node_id, required),
                (2, user_channel_id, required),
                (3, Some(ClosureReason::CounterpartyForceClosed {
                    peer_msg: UntrustedString("bye".to_string()),
                }), upgradable_option),
            });
            Ok(())
        })()
        .unwrap();
        let decoded_legacy = Event::read(&mut &legacy[..]).unwrap();
        assert_eq!(
            decoded_legacy,
            Event::ChannelClosed {
                channel_id,
                user_channel_id,
                counterparty_node_id,
                reason: Some(ClosureReason::CounterpartyForceClosed {
                    peer_msg: UntrustedString("bye".to_string()),
                }),
                last_local_balance_msat: None,
                channel_funding_txo: None,
            }
        );
    }

    #[test]
    fn payment_received_round_trips_claim_id_and_decodes_legacy_as_none() {
        let event = |claim_id, counterparty_skimmed_fee_msat| Event::PaymentReceived {
            payment_id: PaymentId([0x01; 32]),
            payment_hash: PaymentHash([0x02; 32]),
            amount_msat: 1_000,
            custom_records: Vec::new(),
            claim_id,
            counterparty_skimmed_fee_msat,
        };
        for (claim_id, skimmed_fee) in [
            (Some(PaymentId([0x03; 32])), Some(1_500)),
            (Some(PaymentId([0x03; 32])), Some(0)),
            (Some(PaymentId([0x03; 32])), None),
            (None, None),
        ] {
            let ev = event(claim_id, skimmed_fee);
            let encoded = ev.encode();
            assert_eq!(Event::read(&mut &encoded[..]).unwrap(), ev);
            let mut queue = VecDeque::new();
            queue.push_back(ev.clone());
            let queue_bytes = EventQueueSerWrapper(&queue).encode();
            assert_eq!(decode_legacy_event_queue(&queue_bytes).unwrap(), vec![ev]);
        }
        assert!(decode_legacy_event_queue(&[0xff]).is_err());
    }

    #[test]
    fn onchain_synced_tx_round_trips_payment_id_and_decodes_legacy_as_none() {
        use bitcoin::hashes::Hash as _;
        use lightning::util::ser::{Readable, Writeable};

        let txid = Txid::from_byte_array([0x55; 32]);
        let payment_id = PaymentId([0x77; 32]);
        for pid in [Some(payment_id), None] {
            let synced = OnchainSyncedTx {
                txid,
                direction: PaymentDirection::Inbound,
                tx_type: None,
                payment_id: pid,
            };
            let encoded = synced.encode();
            let decoded = OnchainSyncedTx::read(&mut &encoded[..]).unwrap();
            assert_eq!(decoded, synced);
        }

        // Legacy encoding with TLVs 0, 2, 4 only.
        let mut legacy = Vec::new();
        (|| -> Result<(), lightning::io::Error> {
            lightning::write_tlv_fields!(&mut legacy, {
                (0, txid, required),
                (2, PaymentDirection::Outbound, required),
                (4, None::<TransactionType>, option),
            });
            Ok(())
        })()
        .unwrap();
        let decoded_legacy = OnchainSyncedTx::read(&mut &legacy[..]).unwrap();
        assert_eq!(
            decoded_legacy,
            OnchainSyncedTx {
                txid,
                direction: PaymentDirection::Outbound,
                tx_type: None,
                payment_id: None,
            }
        );
    }

    #[test]
    fn payment_claimed_emits_once_and_skips_matching_replay() {
        use bitcoin::hashes::sha256::Hash as Sha256;
        use bitcoin::hashes::Hash;
        use bitcoin::secp256k1::{Secp256k1, SecretKey};
        use lightning::blinded_path::payment::{Bolt12OfferContext, Bolt12RefundContext};
        use lightning::offers::invoice_request::InvoiceRequestFields;
        use lightning::offers::offer::OfferId;

        let store = SharedBarrierTestStore::new();
        let (node, event_handler, sink) = node_and_event_handler_with_store_and_sink(store.clone());

        let preimage = PaymentPreimage([0x91; 32]);
        let hash = PaymentHash(Sha256::hash(&preimage.0).to_byte_array());
        let secret = PaymentSecret([0x92; 32]);
        let payment_id = PaymentId([0x93; 32]);
        let amount_msat = 75_000;

        node.runtime
            .block_on(node.payment_store.insert(PaymentDetails::new(
                payment_id,
                PaymentKind::Bolt11 {
                    hash,
                    preimage: Some(preimage),
                    secret: Some(secret),
                    counterparty_skimmed_fee_msat: None,
                },
                Some(amount_msat),
                None,
                PaymentDirection::Inbound,
                PaymentStatus::Pending,
            )))
            .unwrap();

        let ev = bolt11_claimed_event(payment_id, hash, Some(preimage), secret, amount_msat);
        node.runtime
            .block_on(event_handler.handle_event(ev.clone()))
            .unwrap();
        assert_eq!(
            sink.next_event(),
            Some(Event::PaymentReceived {
                payment_id,
                payment_hash: hash,
                amount_msat,
                custom_records: Vec::new(),
                claim_id: Some(payment_id),
                counterparty_skimmed_fee_msat: Some(0),
            }),
        );
        assert_eq!(
            node.payment(&payment_id).unwrap().unwrap().status,
            PaymentStatus::Succeeded
        );

        node.runtime
            .block_on(event_handler.handle_event(ev.clone()))
            .unwrap();
        assert_eq!(sink.next_event(), None);

        let secp = Secp256k1::new();
        let payer_signing_pubkey =
            PublicKey::from_secret_key(&secp, &SecretKey::from_slice(&[0x11; 32]).unwrap());

        let b12_offer_preimage = PaymentPreimage([0x94; 32]);
        let b12_offer_hash = PaymentHash(Sha256::hash(&b12_offer_preimage.0).to_byte_array());
        let b12_offer_id = PaymentId([0x95; 32]);
        let b12_offer_ev = LdkEvent::PaymentClaimed {
            receiver_node_id: None,
            payment_hash: b12_offer_hash,
            amount_msat: 40_000,
            purpose: PaymentPurpose::Bolt12OfferPayment {
                payment_preimage: Some(b12_offer_preimage),
                payment_secret: PaymentSecret([0x96; 32]),
                payment_context: Bolt12OfferContext {
                    offer_id: OfferId([0x97; 32]),
                    invoice_request: InvoiceRequestFields {
                        payer_signing_pubkey,
                        quantity: None,
                        payer_note_truncated: None,
                        human_readable_name: None,
                    },
                    payment_metadata: None,
                },
            },
            htlcs: Vec::new(),
            sender_intended_total_msat: Some(40_000),
            onion_fields: None,
            payment_id: Some(b12_offer_id),
        };
        node.runtime
            .block_on(event_handler.handle_event(b12_offer_ev.clone()))
            .unwrap();
        assert_eq!(
            sink.next_event(),
            Some(Event::PaymentReceived {
                payment_id: b12_offer_id,
                payment_hash: b12_offer_hash,
                amount_msat: 40_000,
                custom_records: Vec::new(),
                claim_id: Some(b12_offer_id),
                counterparty_skimmed_fee_msat: Some(0),
            }),
        );
        node.runtime
            .block_on(event_handler.handle_event(b12_offer_ev.clone()))
            .unwrap();
        assert_eq!(sink.next_event(), None);

        let b12_refund_preimage = PaymentPreimage([0x98; 32]);
        let b12_refund_hash = PaymentHash(Sha256::hash(&b12_refund_preimage.0).to_byte_array());
        let b12_refund_id = PaymentId([0x99; 32]);
        let b12_refund_ev = LdkEvent::PaymentClaimed {
            receiver_node_id: None,
            payment_hash: b12_refund_hash,
            amount_msat: 45_000,
            purpose: PaymentPurpose::Bolt12RefundPayment {
                payment_preimage: Some(b12_refund_preimage),
                payment_secret: PaymentSecret([0x9a; 32]),
                payment_context: Bolt12RefundContext {
                    payment_metadata: None,
                },
            },
            htlcs: Vec::new(),
            sender_intended_total_msat: Some(45_000),
            onion_fields: None,
            payment_id: Some(b12_refund_id),
        };
        node.runtime
            .block_on(event_handler.handle_event(b12_refund_ev.clone()))
            .unwrap();
        assert_eq!(
            sink.next_event(),
            Some(Event::PaymentReceived {
                payment_id: b12_refund_id,
                payment_hash: b12_refund_hash,
                amount_msat: 45_000,
                custom_records: Vec::new(),
                claim_id: Some(b12_refund_id),
                counterparty_skimmed_fee_msat: Some(0),
            }),
        );
        node.runtime
            .block_on(event_handler.handle_event(b12_refund_ev.clone()))
            .unwrap();
        assert_eq!(sink.next_event(), None);

        let spont_preimage = PaymentPreimage([0x9b; 32]);
        let spont_hash = PaymentHash(Sha256::hash(&spont_preimage.0).to_byte_array());
        let spont_id = PaymentId([0x9c; 32]);
        let spont_ev = LdkEvent::PaymentClaimed {
            receiver_node_id: None,
            payment_hash: spont_hash,
            amount_msat: 50_000,
            purpose: PaymentPurpose::SpontaneousPayment(spont_preimage),
            htlcs: Vec::new(),
            sender_intended_total_msat: Some(50_000),
            onion_fields: None,
            payment_id: Some(spont_id),
        };
        node.runtime
            .block_on(event_handler.handle_event(spont_ev.clone()))
            .unwrap();
        assert_eq!(
            sink.next_event(),
            Some(Event::PaymentReceived {
                payment_id: spont_id,
                payment_hash: spont_hash,
                amount_msat: 50_000,
                custom_records: Vec::new(),
                claim_id: Some(spont_id),
                counterparty_skimmed_fee_msat: Some(0),
            }),
        );
        node.runtime
            .block_on(event_handler.handle_event(spont_ev.clone()))
            .unwrap();
        assert_eq!(sink.next_event(), None);

        // Keysend arriving on a legacy BOLT11 hash must not re-emit on restart.
        let keysend_preimage = PaymentPreimage([0x9d; 32]);
        let keysend_hash = PaymentHash(Sha256::hash(&keysend_preimage.0).to_byte_array());
        let legacy_b11_id = PaymentId(keysend_hash.0);
        let keysend_claim_id = PaymentId([0x9e; 32]);
        node.runtime
            .block_on(node.payment_store.insert(PaymentDetails::new(
                legacy_b11_id,
                PaymentKind::Bolt11 {
                    hash: keysend_hash,
                    preimage: Some(keysend_preimage),
                    secret: Some(PaymentSecret([0x9f; 32])),
                    counterparty_skimmed_fee_msat: None,
                },
                Some(30_000),
                None,
                PaymentDirection::Inbound,
                PaymentStatus::Succeeded,
            )))
            .unwrap();
        let keysend_on_b11_ev = LdkEvent::PaymentClaimed {
            receiver_node_id: None,
            payment_hash: keysend_hash,
            amount_msat: 30_000,
            purpose: PaymentPurpose::SpontaneousPayment(keysend_preimage),
            htlcs: Vec::new(),
            sender_intended_total_msat: Some(30_000),
            onion_fields: None,
            payment_id: Some(keysend_claim_id),
        };
        node.runtime
            .block_on(event_handler.handle_event(keysend_on_b11_ev.clone()))
            .unwrap();
        assert_eq!(
            sink.next_event(),
            Some(Event::PaymentReceived {
                payment_id: legacy_b11_id,
                payment_hash: keysend_hash,
                amount_msat: 30_000,
                custom_records: Vec::new(),
                claim_id: Some(keysend_claim_id),
                counterparty_skimmed_fee_msat: Some(0),
            }),
        );

        let (restarted, restarted_handler, restarted_sink) =
            node_and_event_handler_with_store_and_sink(store);
        for replay in [ev, b12_offer_ev, b12_refund_ev, spont_ev, keysend_on_b11_ev] {
            restarted
                .runtime
                .block_on(restarted_handler.handle_event(replay))
                .unwrap();
        }
        assert_eq!(restarted_sink.next_event(), None);
    }

    #[test]
    fn payment_claimed_upgrade_and_downgrade_reupgrade_emit_once_then_skip() {
        use bitcoin::hashes::sha256::Hash as Sha256;
        use bitcoin::hashes::Hash;

        let store = SharedBarrierTestStore::new();
        let (node, _) = node_and_event_handler_with_store(store.clone());

        let preimage = PaymentPreimage([0xa0; 32]);
        let hash = PaymentHash(Sha256::hash(&preimage.0).to_byte_array());
        let secret = PaymentSecret([0xa1; 32]);
        let payment_id = PaymentId([0xa2; 32]);
        let amount_msat = 60_000;

        let old_succeeded = PaymentDetails::new(
            payment_id,
            PaymentKind::Bolt11 {
                hash,
                preimage: Some(preimage),
                secret: Some(secret),
                counterparty_skimmed_fee_msat: None,
            },
            Some(amount_msat),
            None,
            PaymentDirection::Inbound,
            PaymentStatus::Succeeded,
        );
        // Write old-format bytes (no emitted_claim_ids TLV), simulating an old-binary crash
        // between writing Succeeded and queuing PaymentReceived.
        node.runtime
            .block_on(KVStore::write(
                &store,
                crate::io::LIGHTNING_PAYMENT_PERSISTENCE_PRIMARY_NAMESPACE,
                crate::io::LIGHTNING_PAYMENT_PERSISTENCE_SECONDARY_NAMESPACE,
                &hex_utils::to_string(&payment_id.0),
                old_succeeded.encode(),
            ))
            .unwrap();

        let ev = bolt11_claimed_event(payment_id, hash, Some(preimage), secret, amount_msat);
        let expected = Event::PaymentReceived {
            payment_id,
            payment_hash: hash,
            amount_msat,
            custom_records: Vec::new(),
            claim_id: Some(payment_id),
            counterparty_skimmed_fee_msat: Some(0),
        };

        let (upgraded, upgraded_handler, upgraded_sink) =
            node_and_event_handler_with_store_and_sink(store.clone());
        upgraded
            .runtime
            .block_on(upgraded_handler.handle_event(ev.clone()))
            .unwrap();
        assert_eq!(upgraded_sink.next_event(), Some(expected.clone()));
        assert_eq!(
            upgraded
                .payment_store
                .get_stored(&payment_id)
                .await_sync(&upgraded.runtime)
                .emitted_claim_ids,
            vec![payment_id]
        );

        let (upgraded2, upgraded2_handler, upgraded2_sink) =
            node_and_event_handler_with_store_and_sink(store.clone());
        upgraded2
            .runtime
            .block_on(upgraded2_handler.handle_event(ev.clone()))
            .unwrap();
        assert_eq!(upgraded2_sink.next_event(), None);

        // Simulate downgrade: old binary reads (ignoring odd TLV) and writes back (dropping TLV).
        let raw = node
            .runtime
            .block_on(KVStore::read(
                &store,
                crate::io::LIGHTNING_PAYMENT_PERSISTENCE_PRIMARY_NAMESPACE,
                crate::io::LIGHTNING_PAYMENT_PERSISTENCE_SECONDARY_NAMESPACE,
                &hex_utils::to_string(&payment_id.0),
            ))
            .unwrap();
        let old_decoded = PaymentDetails::read(&mut raw.as_slice()).unwrap();
        node.runtime
            .block_on(KVStore::write(
                &store,
                crate::io::LIGHTNING_PAYMENT_PERSISTENCE_PRIMARY_NAMESPACE,
                crate::io::LIGHTNING_PAYMENT_PERSISTENCE_SECONDARY_NAMESPACE,
                &hex_utils::to_string(&payment_id.0),
                old_decoded.encode(),
            ))
            .unwrap();

        let (reupgraded, reupgraded_handler, reupgraded_sink) =
            node_and_event_handler_with_store_and_sink(store.clone());
        reupgraded
            .runtime
            .block_on(reupgraded_handler.handle_event(ev.clone()))
            .unwrap();
        assert_eq!(reupgraded_sink.next_event(), Some(expected));

        let (reupgraded2, reupgraded2_handler, reupgraded2_sink) =
            node_and_event_handler_with_store_and_sink(store);
        reupgraded2
            .runtime
            .block_on(reupgraded2_handler.handle_event(ev))
            .unwrap();
        assert_eq!(reupgraded2_sink.next_event(), None);
    }

    trait AwaitStoredExt {
        fn await_sync(self, rt: &Runtime) -> StoredPaymentDetails;
    }

    impl<F: Future<Output = Result<Option<StoredPaymentDetails>, Error>>> AwaitStoredExt for F {
        fn await_sync(self, rt: &Runtime) -> StoredPaymentDetails {
            rt.block_on(self).unwrap().unwrap()
        }
    }

    #[test]
    fn payment_claimed_repeated_in_process_replays_while_store_fails_queue_once() {
        use bitcoin::hashes::sha256::Hash as Sha256;
        use bitcoin::hashes::Hash;

        let store = SharedBarrierTestStore::new();
        let (node, event_handler, sink) = node_and_event_handler_with_store_and_sink(store.clone());

        let preimage = PaymentPreimage([0xb8; 32]);
        let hash = PaymentHash(Sha256::hash(&preimage.0).to_byte_array());
        let secret = PaymentSecret([0xb9; 32]);
        let payment_id = PaymentId([0xba; 32]);
        let amount_msat = 70_000;

        node.runtime
            .block_on(node.payment_store.insert(PaymentDetails::new(
                payment_id,
                PaymentKind::Bolt11 {
                    hash,
                    preimage: Some(preimage),
                    secret: Some(secret),
                    counterparty_skimmed_fee_msat: None,
                },
                Some(amount_msat),
                None,
                PaymentDirection::Inbound,
                PaymentStatus::Pending,
            )))
            .unwrap();

        let ev = bolt11_claimed_event(payment_id, hash, Some(preimage), secret, amount_msat);
        let expected = Event::PaymentReceived {
            payment_id,
            payment_hash: hash,
            amount_msat,
            custom_records: Vec::new(),
            claim_id: Some(payment_id),
            counterparty_skimmed_fee_msat: Some(0),
        };

        // Repeated in-process replays while payment_store fails deliver once and retain the commit.
        store.fail_payment_writes.store(true, Ordering::SeqCst);
        for _ in 0..3 {
            assert!(node
                .runtime
                .block_on(event_handler.handle_event(ev.clone()))
                .is_err());
        }
        assert_eq!(sink.drain_events(), vec![expected.clone()]);
        event_handler.drain_pending_batch_commits();
        assert!(sink.drain_released_commits().is_empty());

        // Across crash + reload while store is still down, the new process delivers once and
        // retains its commit across subsequent in-process replays until payment_store succeeds.
        let (restarted, restarted_handler, restarted_sink) =
            node_and_event_handler_with_store_and_sink(store.clone());
        for _ in 0..3 {
            assert!(restarted
                .runtime
                .block_on(restarted_handler.handle_event(ev.clone()))
                .is_err());
        }
        assert_eq!(restarted_sink.drain_events(), vec![expected.clone()]);
        restarted_handler.drain_pending_batch_commits();
        assert!(restarted_sink.drain_released_commits().is_empty());

        store.fail_payment_writes.store(false, Ordering::SeqCst);
        restarted
            .runtime
            .block_on(restarted_handler.handle_event(ev.clone()))
            .unwrap();
        assert_eq!(
            restarted.payment(&payment_id).unwrap().unwrap().status,
            PaymentStatus::Succeeded
        );
        assert!(restarted_handler
            .pending_claim_commits
            .lock()
            .expect("lock")
            .is_empty());
        assert!(restarted_sink.drain_events().is_empty());
        restarted_handler.drain_pending_batch_commits();
        assert_eq!(restarted_sink.drain_released_commits(), vec![expected]);

        // Legacy fallback: failing replays also invoke the sink once in-process and release on commit.
        let legacy_preimage = PaymentPreimage([0xbb; 32]);
        let legacy_hash = PaymentHash(Sha256::hash(&legacy_preimage.0).to_byte_array());
        let legacy_secret = PaymentSecret([0xbc; 32]);
        let legacy_id = PaymentId(legacy_hash.0);
        let legacy_claim_id = PaymentId([0xbd; 32]);
        assert_ne!(legacy_claim_id, legacy_id);

        restarted
            .runtime
            .block_on(restarted.payment_store.insert(PaymentDetails::new(
                legacy_id,
                PaymentKind::Bolt11 {
                    hash: legacy_hash,
                    preimage: None,
                    secret: Some(legacy_secret),
                    counterparty_skimmed_fee_msat: None,
                },
                Some(amount_msat),
                None,
                PaymentDirection::Inbound,
                PaymentStatus::Pending,
            )))
            .unwrap();

        let legacy_ev = bolt11_claimed_event(
            legacy_claim_id,
            legacy_hash,
            Some(legacy_preimage),
            legacy_secret,
            amount_msat,
        );
        let legacy_expected = Event::PaymentReceived {
            payment_id: legacy_id,
            payment_hash: legacy_hash,
            amount_msat,
            custom_records: Vec::new(),
            claim_id: Some(legacy_claim_id),
            counterparty_skimmed_fee_msat: Some(0),
        };

        store.fail_payment_writes.store(true, Ordering::SeqCst);
        for _ in 0..3 {
            assert!(restarted
                .runtime
                .block_on(restarted_handler.handle_event(legacy_ev.clone()))
                .is_err());
        }
        assert_eq!(restarted_sink.drain_events(), vec![legacy_expected.clone()]);
        restarted_handler.drain_pending_batch_commits();
        assert!(restarted_sink.drain_released_commits().is_empty());
        store.fail_payment_writes.store(false, Ordering::SeqCst);
        restarted
            .runtime
            .block_on(restarted_handler.handle_event(legacy_ev))
            .unwrap();
        assert_eq!(
            restarted.payment(&legacy_id).unwrap().unwrap().status,
            PaymentStatus::Succeeded
        );
        assert!(restarted_handler
            .pending_claim_commits
            .lock()
            .expect("lock")
            .is_empty());
        assert!(restarted_sink.drain_events().is_empty());
        restarted_handler.drain_pending_batch_commits();
        assert_eq!(
            restarted_sink.drain_released_commits(),
            vec![legacy_expected]
        );
    }

    #[test]
    fn payment_claimed_ambiguous_store_write_failure_does_not_lose_event() {
        use bitcoin::hashes::sha256::Hash as Sha256;
        use bitcoin::hashes::Hash;

        // (a) Cached-Pending update commits remotely then errors; process stays alive and recovers.
        let store = SharedBarrierTestStore::new();
        let (node, event_handler, sink) = node_and_event_handler_with_store_and_sink(store.clone());

        let preimage = PaymentPreimage([0xb1; 32]);
        let hash = PaymentHash(Sha256::hash(&preimage.0).to_byte_array());
        let secret = PaymentSecret([0xb2; 32]);
        let payment_id = PaymentId([0xb3; 32]);
        let amount_msat = 65_000;

        node.runtime
            .block_on(node.payment_store.insert(PaymentDetails::new(
                payment_id,
                PaymentKind::Bolt11 {
                    hash,
                    preimage: Some(preimage),
                    secret: Some(secret),
                    counterparty_skimmed_fee_msat: None,
                },
                Some(amount_msat),
                None,
                PaymentDirection::Inbound,
                PaymentStatus::Pending,
            )))
            .unwrap();

        let ev = bolt11_claimed_event(payment_id, hash, Some(preimage), secret, amount_msat);
        let expected = Event::PaymentReceived {
            payment_id,
            payment_hash: hash,
            amount_msat,
            custom_records: Vec::new(),
            claim_id: Some(payment_id),
            counterparty_skimmed_fee_msat: Some(0),
        };

        store
            .fail_payment_writes_after_commit
            .store(true, Ordering::SeqCst);
        assert!(node
            .runtime
            .block_on(event_handler.handle_event(ev.clone()))
            .is_err());
        store
            .fail_payment_writes_after_commit
            .store(false, Ordering::SeqCst);

        assert_eq!(sink.next_event(), Some(expected.clone()));
        event_handler.drain_pending_batch_commits();
        assert!(sink.drain_released_commits().is_empty());
        node.runtime
            .block_on(event_handler.handle_event(ev))
            .unwrap();
        assert_eq!(sink.next_event(), None);
        assert!(event_handler
            .pending_claim_commits
            .lock()
            .expect("lock")
            .is_empty());
        event_handler.drain_pending_batch_commits();
        assert_eq!(sink.drain_released_commits(), vec![expected]);

        // (b1) Cache-miss (insert_stored on absent record) commits remotely then errors; replay
        // reads committed record from store, skips, and releases pending_claim_commits.
        let miss_preimage = PaymentPreimage([0xb5; 32]);
        let miss_hash = PaymentHash(Sha256::hash(&miss_preimage.0).to_byte_array());
        let miss_secret = PaymentSecret([0xb6; 32]);
        let miss_id = PaymentId([0xb7; 32]);
        let miss_ev = bolt11_claimed_event(
            miss_id,
            miss_hash,
            Some(miss_preimage),
            miss_secret,
            amount_msat,
        );
        let miss_expected = Event::PaymentReceived {
            payment_id: miss_id,
            payment_hash: miss_hash,
            amount_msat,
            custom_records: Vec::new(),
            claim_id: Some(miss_id),
            counterparty_skimmed_fee_msat: Some(0),
        };
        store
            .fail_payment_writes_after_commit
            .store(true, Ordering::SeqCst);
        assert!(node
            .runtime
            .block_on(event_handler.handle_event(miss_ev.clone()))
            .is_err());
        store
            .fail_payment_writes_after_commit
            .store(false, Ordering::SeqCst);
        assert!(event_handler
            .pending_claim_commits
            .lock()
            .expect("lock")
            .contains_key(&miss_id));

        node.runtime
            .block_on(event_handler.handle_event(miss_ev))
            .unwrap();
        assert!(event_handler
            .pending_claim_commits
            .lock()
            .expect("lock")
            .is_empty());
        assert_eq!(sink.next_event(), Some(miss_expected.clone()));
        assert_eq!(sink.next_event(), None);
        event_handler.drain_pending_batch_commits();
        assert_eq!(sink.drain_released_commits(), vec![miss_expected]);

        // (b2) Cached-Pending update commits remotely then errors, then the LRU entry is evicted
        // before replay; replay reads committed record from KV, skips, and releases
        // pending_claim_commits.
        let evict_preimage = PaymentPreimage([0xb8; 32]);
        let evict_hash = PaymentHash(Sha256::hash(&evict_preimage.0).to_byte_array());
        let evict_secret = PaymentSecret([0xb9; 32]);
        let evict_id = PaymentId([0xba; 32]);
        node.runtime
            .block_on(node.payment_store.insert(PaymentDetails::new(
                evict_id,
                PaymentKind::Bolt11 {
                    hash: evict_hash,
                    preimage: Some(evict_preimage),
                    secret: Some(evict_secret),
                    counterparty_skimmed_fee_msat: None,
                },
                Some(amount_msat),
                None,
                PaymentDirection::Inbound,
                PaymentStatus::Pending,
            )))
            .unwrap();
        let evict_ev = bolt11_claimed_event(
            evict_id,
            evict_hash,
            Some(evict_preimage),
            evict_secret,
            amount_msat,
        );
        let evict_expected = Event::PaymentReceived {
            payment_id: evict_id,
            payment_hash: evict_hash,
            amount_msat,
            custom_records: Vec::new(),
            claim_id: Some(evict_id),
            counterparty_skimmed_fee_msat: Some(0),
        };
        store
            .fail_payment_writes_after_commit
            .store(true, Ordering::SeqCst);
        assert!(node
            .runtime
            .block_on(event_handler.handle_event(evict_ev.clone()))
            .is_err());
        store
            .fail_payment_writes_after_commit
            .store(false, Ordering::SeqCst);
        assert!(event_handler
            .pending_claim_commits
            .lock()
            .expect("lock")
            .contains_key(&evict_id));

        for idx in 0..crate::config::PAYMENT_CACHE_CAPACITY.get() {
            let mut id_bytes = [0u8; 32];
            id_bytes[0] = 0xee;
            id_bytes[1..9].copy_from_slice(&(idx as u64).to_be_bytes());
            node.runtime
                .block_on(node.payment_store.insert(PaymentDetails::new(
                    PaymentId(id_bytes),
                    PaymentKind::Spontaneous {
                        hash: PaymentHash(id_bytes),
                        preimage: None,
                    },
                    Some(1_000),
                    None,
                    PaymentDirection::Outbound,
                    PaymentStatus::Succeeded,
                )))
                .unwrap();
        }

        assert!(!node.payment_store.is_cached(&evict_id));
        node.runtime
            .block_on(event_handler.handle_event(evict_ev))
            .unwrap();
        assert!(event_handler
            .pending_claim_commits
            .lock()
            .expect("lock")
            .is_empty());
        assert_eq!(sink.next_event(), Some(evict_expected.clone()));
        assert_eq!(sink.next_event(), None);
        event_handler.drain_pending_batch_commits();
        assert_eq!(sink.drain_released_commits(), vec![evict_expected]);

        // (c) Ambiguous payment_store error commits Succeeded + emitted_claim_id; restart sees the
        // committed claim and skips re-emitting.
        let crash_preimage = PaymentPreimage([0xbe; 32]);
        let crash_hash = PaymentHash(Sha256::hash(&crash_preimage.0).to_byte_array());
        let crash_secret = PaymentSecret([0xbf; 32]);
        let crash_id = PaymentId([0xc0; 32]);
        let crash_ev = bolt11_claimed_event(
            crash_id,
            crash_hash,
            Some(crash_preimage),
            crash_secret,
            amount_msat,
        );
        let crash_expected = Event::PaymentReceived {
            payment_id: crash_id,
            payment_hash: crash_hash,
            amount_msat,
            custom_records: Vec::new(),
            claim_id: Some(crash_id),
            counterparty_skimmed_fee_msat: Some(0),
        };

        store
            .fail_payment_writes_after_commit
            .store(true, Ordering::SeqCst);
        assert!(node
            .runtime
            .block_on(event_handler.handle_event(crash_ev.clone()))
            .is_err());
        store
            .fail_payment_writes_after_commit
            .store(false, Ordering::SeqCst);
        assert_eq!(sink.next_event(), Some(crash_expected));

        let (restarted, restarted_handler, restarted_sink) =
            node_and_event_handler_with_store_and_sink(store);
        assert_eq!(
            restarted.payment(&crash_id).unwrap().unwrap().status,
            PaymentStatus::Succeeded
        );
        restarted
            .runtime
            .block_on(restarted_handler.handle_event(crash_ev))
            .unwrap();
        assert_eq!(restarted_sink.next_event(), None);
    }

    #[test]
    fn payment_claimed_fault_injection_matrix() {
        use bitcoin::hashes::sha256::Hash as Sha256;
        use bitcoin::hashes::Hash;

        #[derive(Clone, Copy, Debug)]
        enum Shape {
            Normal,
            Legacy,
        }
        #[derive(Clone, Copy, Debug)]
        enum Target {
            Index,
            Payments,
            Sink,
        }
        #[derive(Clone, Copy, Debug)]
        enum Fault {
            AfterCommit,
            BeforeCommit,
            CrashAfterCommit,
        }

        let mut seed = 1u8;
        for shape in [Shape::Normal, Shape::Legacy] {
            for target in [Target::Index, Target::Sink, Target::Payments] {
                for fault in [
                    Fault::BeforeCommit,
                    Fault::AfterCommit,
                    Fault::CrashAfterCommit,
                ] {
                    seed = seed.wrapping_add(1);
                    let store = SharedBarrierTestStore::new();
                    let (node, handler, sink) =
                        node_and_event_handler_with_store_and_sink(store.clone());

                    let preimage = PaymentPreimage([seed; 32]);
                    let hash = PaymentHash(Sha256::hash(&preimage.0).to_byte_array());
                    let secret = PaymentSecret([seed.wrapping_add(100); 32]);
                    let claim_id = PaymentId([seed.wrapping_add(200); 32]);
                    let legacy_id = PaymentId(hash.0);
                    assert_ne!(claim_id, legacy_id);
                    let amount_msat = 80_000;

                    let target_payment_id = match shape {
                        Shape::Normal => claim_id,
                        Shape::Legacy => {
                            node.runtime
                                .block_on(node.payment_store.insert(PaymentDetails::new(
                                    legacy_id,
                                    PaymentKind::Bolt11 {
                                        hash,
                                        preimage: None,
                                        secret: Some(secret),
                                        counterparty_skimmed_fee_msat: None,
                                    },
                                    Some(amount_msat),
                                    None,
                                    PaymentDirection::Inbound,
                                    PaymentStatus::Pending,
                                )))
                                .unwrap();
                            legacy_id
                        }
                    };

                    let ev =
                        bolt11_claimed_event(claim_id, hash, Some(preimage), secret, amount_msat);
                    let expected = Event::PaymentReceived {
                        payment_id: target_payment_id,
                        payment_hash: hash,
                        amount_msat,
                        custom_records: Vec::new(),
                        claim_id: Some(claim_id),
                        counterparty_skimmed_fee_msat: Some(0),
                    };

                    match (target, fault) {
                        (Target::Index, Fault::BeforeCommit) => {
                            store.fail_index_writes.store(true, Ordering::SeqCst);
                        }
                        (Target::Index, Fault::AfterCommit | Fault::CrashAfterCommit) => {
                            store
                                .fail_index_writes_after_commit
                                .store(true, Ordering::SeqCst);
                        }
                        (Target::Sink, Fault::BeforeCommit) => {
                            sink.fail_transient.store(true, Ordering::SeqCst);
                        }
                        (Target::Sink, Fault::AfterCommit | Fault::CrashAfterCommit) => {
                            sink.fail_transient_after_record
                                .store(true, Ordering::SeqCst);
                        }
                        (Target::Payments, Fault::BeforeCommit) => {
                            store.fail_payment_writes.store(true, Ordering::SeqCst);
                        }
                        (Target::Payments, Fault::AfterCommit | Fault::CrashAfterCommit) => {
                            store
                                .fail_payment_writes_after_commit
                                .store(true, Ordering::SeqCst);
                        }
                    }

                    assert!(
                        node.runtime
                            .block_on(handler.handle_event(ev.clone()))
                            .is_err(),
                        "case {:?}/{:?}/{:?}",
                        shape,
                        target,
                        fault
                    );
                    store.reset_faults();
                    sink.fail_transient.store(false, Ordering::SeqCst);
                    sink.fail_transient_after_record
                        .store(false, Ordering::SeqCst);

                    let mut delivered = sink.drain_events();
                    let (active_node, active_handler, active_sink) = match fault {
                        Fault::CrashAfterCommit => {
                            node_and_event_handler_with_store_and_sink(store.clone())
                        }
                        Fault::BeforeCommit | Fault::AfterCommit => (node, handler, sink),
                    };

                    active_node
                        .runtime
                        .block_on(active_handler.handle_event(ev.clone()))
                        .unwrap();
                    delivered.extend(active_sink.drain_events());
                    for got in &delivered {
                        assert_eq!(got, &expected);
                    }

                    let expected_delivered = match (target, fault) {
                        // Sink persisted the event before failing transiently: retry replays it
                        // idempotently into the sink.
                        (Target::Sink, Fault::AfterCommit | Fault::CrashAfterCommit) => 2,
                        // Payment store failed after commit before crash: initial process
                        // delivered once and committed Succeeded, so restarted process skips.
                        _ => 1,
                    };
                    assert_eq!(
                        delivered.len(),
                        expected_delivered,
                        "case {:?}/{:?}/{:?}: delivered {} (expected {})",
                        shape,
                        target,
                        fault,
                        delivered.len(),
                        expected_delivered
                    );

                    let stored = active_node
                        .payment_store
                        .get_stored(&target_payment_id)
                        .await_sync(&active_node.runtime);
                    assert_eq!(stored.details.status, PaymentStatus::Succeeded);
                    assert!(stored.emitted_claim_ids.contains(&claim_id));

                    let (restarted, restarted_handler, restarted_sink) =
                        node_and_event_handler_with_store_and_sink(store);
                    restarted
                        .runtime
                        .block_on(restarted_handler.handle_event(ev))
                        .unwrap();
                    assert_eq!(restarted_sink.next_event(), None);
                }
            }
        }
    }

    #[test]
    fn payment_claimed_legacy_fallback_dedupes_replays_and_emits_repeat_payments() {
        use bitcoin::hashes::sha256::Hash as Sha256;
        use bitcoin::hashes::Hash;

        let store = SharedBarrierTestStore::new();
        let (node, event_handler, sink) = node_and_event_handler_with_store_and_sink(store.clone());

        let preimage = PaymentPreimage([0xc1; 32]);
        let hash = PaymentHash(Sha256::hash(&preimage.0).to_byte_array());
        let secret = PaymentSecret([0xc2; 32]);
        let legacy_id = PaymentId(hash.0);
        let amount_msat = 90_000;

        node.runtime
            .block_on(node.payment_store.insert(PaymentDetails::new(
                legacy_id,
                PaymentKind::Bolt11 {
                    hash,
                    preimage: Some(preimage),
                    secret: Some(secret),
                    counterparty_skimmed_fee_msat: None,
                },
                Some(amount_msat),
                None,
                PaymentDirection::Inbound,
                PaymentStatus::Succeeded,
            )))
            .unwrap();

        let legacy_none_ev = LdkEvent::PaymentClaimed {
            receiver_node_id: None,
            payment_hash: hash,
            amount_msat,
            purpose: PaymentPurpose::Bolt11InvoicePayment {
                payment_preimage: Some(preimage),
                payment_secret: secret,
            },
            htlcs: Vec::new(),
            sender_intended_total_msat: Some(amount_msat),
            onion_fields: None,
            payment_id: None,
        };
        node.runtime
            .block_on(event_handler.handle_event(legacy_none_ev.clone()))
            .unwrap();
        assert_eq!(
            sink.next_event(),
            Some(Event::PaymentReceived {
                payment_id: legacy_id,
                payment_hash: hash,
                amount_msat,
                custom_records: Vec::new(),
                claim_id: Some(legacy_id),
                counterparty_skimmed_fee_msat: Some(0),
            }),
        );
        node.runtime
            .block_on(event_handler.handle_event(legacy_none_ev))
            .unwrap();
        assert_eq!(sink.next_event(), None);

        let legacy_same_id_ev =
            bolt11_claimed_event(legacy_id, hash, Some(preimage), secret, amount_msat);
        node.runtime
            .block_on(event_handler.handle_event(legacy_same_id_ev))
            .unwrap();
        assert_eq!(sink.next_event(), None);

        let first_claim_id = PaymentId([0xd1; 32]);
        assert_ne!(first_claim_id, legacy_id);
        let first_ev =
            bolt11_claimed_event(first_claim_id, hash, Some(preimage), secret, amount_msat);
        node.runtime
            .block_on(event_handler.handle_event(first_ev.clone()))
            .unwrap();

        // Same-amount repeat must not be suppressed.
        let second_claim_id = PaymentId([0xd2; 32]);
        assert_ne!(second_claim_id, legacy_id);
        assert_ne!(second_claim_id, first_claim_id);
        let second_ev =
            bolt11_claimed_event(second_claim_id, hash, Some(preimage), secret, amount_msat);
        node.runtime
            .block_on(event_handler.handle_event(second_ev.clone()))
            .unwrap();

        let third_claim_id = PaymentId([0xd3; 32]);
        let third_amount_msat = 55_000;
        let third_ev = bolt11_claimed_event(
            third_claim_id,
            hash,
            Some(preimage),
            secret,
            third_amount_msat,
        );
        node.runtime
            .block_on(event_handler.handle_event(third_ev.clone()))
            .unwrap();

        assert_eq!(
            sink.next_event(),
            Some(Event::PaymentReceived {
                payment_id: legacy_id,
                payment_hash: hash,
                amount_msat,
                custom_records: Vec::new(),
                claim_id: Some(first_claim_id),
                counterparty_skimmed_fee_msat: Some(0),
            }),
        );
        assert_eq!(
            sink.next_event(),
            Some(Event::PaymentReceived {
                payment_id: legacy_id,
                payment_hash: hash,
                amount_msat,
                custom_records: Vec::new(),
                claim_id: Some(second_claim_id),
                counterparty_skimmed_fee_msat: Some(0),
            }),
        );
        assert_eq!(
            sink.next_event(),
            Some(Event::PaymentReceived {
                payment_id: legacy_id,
                payment_hash: hash,
                amount_msat: third_amount_msat,
                custom_records: Vec::new(),
                claim_id: Some(third_claim_id),
                counterparty_skimmed_fee_msat: Some(0),
            }),
        );
        assert_eq!(sink.next_event(), None);

        let (restarted, restarted_handler, restarted_sink) =
            node_and_event_handler_with_store_and_sink(store.clone());
        restarted
            .runtime
            .block_on(restarted_handler.handle_event(first_ev))
            .unwrap();
        restarted
            .runtime
            .block_on(restarted_handler.handle_event(second_ev))
            .unwrap();
        restarted
            .runtime
            .block_on(restarted_handler.handle_event(third_ev))
            .unwrap();
        assert_eq!(restarted_sink.next_event(), None);

        restarted.remove_payment(&legacy_id).unwrap();
        assert_eq!(restarted.payment(&legacy_id).unwrap(), None);
        assert_eq!(
            restarted.inbound_payment_by_hash(&hash).unwrap(),
            crate::InboundPaymentLookup::None
        );

        let pending_preimage = PaymentPreimage([0xc3; 32]);
        let pending_hash = PaymentHash(Sha256::hash(&pending_preimage.0).to_byte_array());
        let pending_secret = PaymentSecret([0xc4; 32]);
        let pending_legacy_id = PaymentId(pending_hash.0);
        let pending_claim_id = PaymentId([0xd4; 32]);
        assert_ne!(pending_claim_id, pending_legacy_id);

        restarted
            .runtime
            .block_on(restarted.payment_store.insert(PaymentDetails::new(
                pending_legacy_id,
                PaymentKind::Bolt11 {
                    hash: pending_hash,
                    preimage: None,
                    secret: Some(pending_secret),
                    counterparty_skimmed_fee_msat: None,
                },
                Some(amount_msat),
                None,
                PaymentDirection::Inbound,
                PaymentStatus::Pending,
            )))
            .unwrap();

        let pending_ev = bolt11_claimed_event(
            pending_claim_id,
            pending_hash,
            Some(pending_preimage),
            pending_secret,
            amount_msat,
        );
        restarted
            .runtime
            .block_on(restarted_handler.handle_event(pending_ev.clone()))
            .unwrap();
        assert_eq!(
            restarted
                .payment(&pending_legacy_id)
                .unwrap()
                .unwrap()
                .status,
            PaymentStatus::Succeeded,
        );
        assert_eq!(
            restarted_sink.next_event(),
            Some(Event::PaymentReceived {
                payment_id: pending_legacy_id,
                payment_hash: pending_hash,
                amount_msat,
                custom_records: Vec::new(),
                claim_id: Some(pending_claim_id),
                counterparty_skimmed_fee_msat: Some(0),
            }),
        );

        let (restarted2, restarted2_handler, restarted2_sink) =
            node_and_event_handler_with_store_and_sink(store);
        restarted2
            .runtime
            .block_on(restarted2_handler.handle_event(pending_ev))
            .unwrap();
        assert_eq!(restarted2_sink.next_event(), None);
    }

    /// A claimed event from before LDK named inbound payments, its preimage and the send that
    /// holds its record id.
    fn claimed_over_send(seed: u8) -> (LdkEvent, PaymentHash, PaymentDetails) {
        use bitcoin::hashes::sha256::Hash as Sha256;
        use bitcoin::hashes::Hash;

        let preimage = PaymentPreimage([seed; 32]);
        let hash = PaymentHash(Sha256::hash(&preimage.0).to_byte_array());
        let claimed = LdkEvent::PaymentClaimed {
            receiver_node_id: None,
            payment_hash: hash,
            amount_msat: 90_000,
            purpose: PaymentPurpose::Bolt11InvoicePayment {
                payment_preimage: Some(preimage),
                payment_secret: PaymentSecret([0xc2; 32]),
            },
            htlcs: Vec::new(),
            sender_intended_total_msat: Some(90_000),
            onion_fields: None,
            payment_id: None,
        };
        let send = PaymentDetails::new(
            PaymentId(hash.0),
            PaymentKind::Bolt11 {
                hash,
                preimage: None,
                secret: None,
                counterparty_skimmed_fee_msat: None,
            },
            Some(50_000),
            None,
            PaymentDirection::Outbound,
            PaymentStatus::Failed,
        );
        (claimed, hash, send)
    }

    #[test]
    fn a_claimed_event_whose_id_a_failed_send_holds_leaves_the_send_on_every_replay() {
        let store = SharedBarrierTestStore::new();
        let (node, handler, sink) = node_and_event_handler_with_store_and_sink(store.clone());
        let (claimed, hash, send) = claimed_over_send(0xc5);
        node.runtime
            .block_on(node.payment_store.insert(send.clone()))
            .unwrap();
        for _ in 0..2 {
            node.runtime
                .block_on(handler.handle_event(claimed.clone()))
                .unwrap();
            assert_eq!(node.payment(&send.id).unwrap(), Some(send.clone()));
            assert_eq!(sink.next_event(), None);
        }
        assert_eq!(
            node.payment_by_hash(&hash)
                .unwrap()
                .outbound
                .unwrap()
                .details,
            send
        );

        let (restarted, handler, sink) = node_and_event_handler_with_store_and_sink(store.clone());
        restarted
            .runtime
            .block_on(handler.handle_event(claimed))
            .unwrap();
        assert_eq!(restarted.payment(&send.id).unwrap(), Some(send));
        assert_eq!(sink.next_event(), None);

        // Delivered, then replayed because its record was not written, with a send made meanwhile.
        let (claimed, _, send) = claimed_over_send(0xc6);
        store.fail_payment_writes.store(true, Ordering::SeqCst);
        assert!(restarted
            .runtime
            .block_on(handler.handle_event(claimed.clone()))
            .is_err());
        store.fail_payment_writes.store(false, Ordering::SeqCst);
        restarted
            .runtime
            .block_on(restarted.payment_store.insert(send.clone()))
            .unwrap();
        restarted
            .runtime
            .block_on(handler.handle_event(claimed))
            .unwrap();
        assert_eq!(restarted.payment(&send.id).unwrap(), Some(send));
        let delivered = sink.drain_events();
        assert!(matches!(delivered[..], [Event::PaymentReceived { .. }]));
        handler.drain_pending_batch_commits();
        assert_eq!(sink.drain_released_commits(), delivered);
    }

    #[test]
    fn a_send_that_takes_a_claims_id_during_its_delivery_is_not_overwritten() {
        let store = SharedBarrierTestStore::new();
        let (node, handler, sink) = node_and_event_handler_with_store_and_sink(store);
        let (claimed, _, send) = claimed_over_send(0xc7);
        let (entered, release) = sink.gate_next_on_event();

        let runtime = Arc::clone(&node.runtime);
        let (handled, ()) = runtime.block_on(async {
            tokio::join!(handler.handle_event(claimed), async {
                entered.notified().await;
                node.payment_store.insert(send.clone()).await.unwrap();
                release.notify_one();
            })
        });
        handled.unwrap();

        assert_eq!(node.payment(&send.id).unwrap(), Some(send));
        let delivered = sink.drain_events();
        assert!(matches!(delivered[..], [Event::PaymentReceived { .. }]));
        assert!(handler.pending_claim_commits.lock().unwrap().is_empty());
        handler.drain_pending_batch_commits();
        assert_eq!(sink.drain_released_commits(), delivered);
    }

    #[test]
    fn remove_payment_serializes_with_in_flight_claim() {
        use bitcoin::hashes::sha256::Hash as Sha256;
        use bitcoin::hashes::Hash;

        let store = SharedBarrierTestStore::new();
        let (node, event_handler, sink) = node_and_event_handler_with_store_and_sink(store.clone());
        let node = Arc::new(node);
        let event_handler = Arc::new(event_handler);

        let preimage = PaymentPreimage([0xf1; 32]);
        let hash = PaymentHash(Sha256::hash(&preimage.0).to_byte_array());
        let secret = PaymentSecret([0xf2; 32]);
        let payment_id = PaymentId([0xf3; 32]);
        let amount_msat = 85_000;
        let ev = bolt11_claimed_event(payment_id, hash, Some(preimage), secret, amount_msat);
        let expected = Event::PaymentReceived {
            payment_id,
            payment_hash: hash,
            amount_msat,
            custom_records: Vec::new(),
            claim_id: Some(payment_id),
            counterparty_skimmed_fee_msat: Some(0),
        };

        // Pause during the payment_store write where claim_guard is held so remove_payment must
        // serialize behind the claim commit.
        let (entered, release) = store.gate("tender/payments", KvCall::Write);

        let claim_handler = Arc::clone(&event_handler);
        let claim_runtime = Arc::clone(&node.runtime);
        let claim_ev = ev.clone();
        let claim_thread = std::thread::spawn(move || {
            claim_runtime.block_on(claim_handler.handle_event(claim_ev))
        });

        node.runtime.block_on(entered.notified());

        let remove_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let remove_done_flag = Arc::clone(&remove_done);
        let remove_node = Arc::clone(&node);
        let remove_thread = std::thread::spawn(move || {
            remove_node.remove_payment(&payment_id).unwrap();
            remove_done_flag.store(true, Ordering::SeqCst);
        });

        std::thread::sleep(std::time::Duration::from_millis(50));
        assert!(!remove_done.load(Ordering::SeqCst));

        release.notify_one();
        claim_thread.join().unwrap().unwrap();
        remove_thread.join().unwrap();
        assert!(remove_done.load(Ordering::SeqCst));
        assert_eq!(node.payment(&payment_id).unwrap(), None);
        assert_eq!(sink.next_event(), Some(expected.clone()));

        // Replay after remove_payment recreates the record and re-emits PaymentReceived.
        let (restarted, restarted_handler, restarted_sink) =
            node_and_event_handler_with_store_and_sink(store);
        restarted
            .runtime
            .block_on(restarted_handler.handle_event(ev))
            .unwrap();
        assert_eq!(
            restarted.payment(&payment_id).unwrap().unwrap().status,
            PaymentStatus::Succeeded
        );
        assert_eq!(restarted_sink.next_event(), Some(expected));
        assert_eq!(restarted_sink.next_event(), None);
    }

    mod tombstones {
        use bitcoin::hashes::sha256::Hash as Sha256;
        use bitcoin::hashes::Hash;

        use super::*;
        use crate::fail_stop::FailStopCause;
        use crate::payment::attempt::attempt_id;
        use crate::payment::tombstone::{
            OutboundTombstone, OUTBOUND_TOMBSTONES_PRIMARY_NAMESPACE,
            OUTBOUND_TOMBSTONES_SECONDARY_NAMESPACE,
        };

        const PREIMAGE: PaymentPreimage = PaymentPreimage([0x51; 32]);

        fn hash() -> PaymentHash {
            PaymentHash(Sha256::hash(&PREIMAGE.0).to_byte_array())
        }

        fn record_id() -> PaymentId {
            PaymentId(hash().0)
        }

        fn seed(
            node: &crate::Node,
            direction: PaymentDirection,
            status: PaymentStatus,
            attempt: Option<u32>,
        ) {
            let kind = PaymentKind::Bolt11 {
                hash: hash(),
                preimage: None,
                secret: None,
                counterparty_skimmed_fee_msat: None,
            };
            let details =
                PaymentDetails::new(record_id(), kind, Some(5_000), None, direction, status);
            let stored = StoredPaymentDetails {
                attempt,
                ..StoredPaymentDetails::new_unemitted(details)
            };
            node.runtime
                .block_on(node.payment_store.insert_stored(stored))
                .unwrap();
        }

        /// What the KV store holds, past every cache.
        fn persisted(store: &SharedBarrierTestStore) -> (bool, Option<OutboundTombstone>) {
            let key = hex_utils::to_string(&record_id().0);
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            let record = runtime
                .block_on(store.read_present(
                    crate::io::LIGHTNING_PAYMENT_PERSISTENCE_PRIMARY_NAMESPACE,
                    crate::io::LIGHTNING_PAYMENT_PERSISTENCE_SECONDARY_NAMESPACE,
                    &key,
                ))
                .is_some();
            let tombstone = runtime
                .block_on(store.read_present(
                    OUTBOUND_TOMBSTONES_PRIMARY_NAMESPACE,
                    OUTBOUND_TOMBSTONES_SECONDARY_NAMESPACE,
                    &key,
                ))
                .map(|bytes| OutboundTombstone::read(&mut &bytes[..]).unwrap());
            (record, tombstone)
        }

        fn tombstone_at(attempt: u32) -> Option<OutboundTombstone> {
            Some(OutboundTombstone {
                id: record_id(),
                attempt,
            })
        }

        fn sent(payment_id: PaymentId) -> LdkEvent {
            LdkEvent::PaymentSent {
                payment_id: Some(payment_id),
                payment_preimage: PREIMAGE,
                payment_hash: hash(),
                amount_msat: None,
                fee_paid_msat: Some(7),
                bolt12_invoice: None,
            }
        }

        fn failed(payment_id: PaymentId) -> LdkEvent {
            LdkEvent::PaymentFailed {
                payment_id,
                payment_hash: Some(hash()),
                reason: Some(PaymentFailureReason::RecipientRejected),
            }
        }

        fn no_events(sink: &RecordingEventSink) -> bool {
            sink.next_event().is_none()
        }

        #[test]
        fn a_removal_leaves_a_tombstone_at_the_last_attempt_then_deletes() {
            let store = SharedBarrierTestStore::new();
            let (node, _) = node_and_event_handler_with_store(store.clone());
            seed(
                &node,
                PaymentDirection::Outbound,
                PaymentStatus::Succeeded,
                Some(2),
            );
            node.remove_payment(&record_id()).unwrap();
            assert_eq!(persisted(&store), (false, tombstone_at(2)));
            assert_eq!(node.payment(&record_id()).unwrap(), None);
            // A repeated removal finds no record and changes nothing.
            node.remove_payment(&record_id()).unwrap();
            assert_eq!(persisted(&store), (false, tombstone_at(2)));

            // A record from older code leaves attempt 0, and never lowers a larger one (H1).
            seed(
                &node,
                PaymentDirection::Outbound,
                PaymentStatus::Failed,
                None,
            );
            node.remove_payment(&record_id()).unwrap();
            assert_eq!(persisted(&store), (false, tombstone_at(2)));
            let store = SharedBarrierTestStore::new();
            let (node, _) = node_and_event_handler_with_store(store.clone());
            seed(
                &node,
                PaymentDirection::Outbound,
                PaymentStatus::Failed,
                None,
            );
            node.remove_payment(&record_id()).unwrap();
            assert_eq!(persisted(&store), (false, tombstone_at(0)));
        }

        #[test]
        fn a_removal_refuses_only_an_outbound_send_in_flight() {
            let store = SharedBarrierTestStore::new();
            let (node, _) = node_and_event_handler_with_store(store.clone());
            seed(
                &node,
                PaymentDirection::Outbound,
                PaymentStatus::Pending,
                Some(0),
            );
            assert_eq!(
                node.remove_payment(&record_id()),
                Err(Error::PaymentInFlight)
            );
            assert_eq!(persisted(&store), (true, None));
            assert!(node.fail_stop().is_none());

            seed(
                &node,
                PaymentDirection::Inbound,
                PaymentStatus::Pending,
                None,
            );
            node.remove_payment(&record_id()).unwrap();
            assert_eq!(persisted(&store), (false, None));
        }

        #[test]
        fn a_fail_stopped_event_lookup_reads_nothing() {
            let store = SharedBarrierTestStore::new();
            let (node, handler) = node_and_event_handler_with_store(store.clone());
            let error = lightning::io::Error::new(lightning::io::ErrorKind::Other, "injected");
            let armed = node
                .fail_stop
                .arm(FailStopOperation::PaymentSentWrite, record_id());
            let _ = armed.observe::<()>(Err(error));
            let reads = store.reads.lock().unwrap().len();
            let located = node
                .runtime
                .block_on(handler.locate_outbound(record_id(), Some(hash())));
            assert_eq!(located.err(), Some(Error::FailStopped));
            assert_eq!(store.reads.lock().unwrap()[reads..], []);
        }

        #[test]
        fn a_removal_deletes_only_after_its_tombstone_is_acknowledged() {
            for after_commit in [false, true] {
                let store = SharedBarrierTestStore::new();
                let (node, _) = node_and_event_handler_with_store(store.clone());
                seed(
                    &node,
                    PaymentDirection::Outbound,
                    PaymentStatus::Succeeded,
                    Some(1),
                );
                let flag = if after_commit {
                    &store.fail_tombstone_writes_after_commit
                } else {
                    &store.fail_tombstone_writes
                };
                flag.store(true, Ordering::SeqCst);
                assert_eq!(
                    node.remove_payment(&record_id()),
                    Err(Error::PersistenceFailed)
                );
                let stop = node.fail_stop().unwrap();
                assert_eq!(stop.operation, FailStopOperation::TombstoneWrite);
                let expected = if after_commit {
                    (false, tombstone_at(1))
                } else {
                    (true, None)
                };
                assert_eq!(persisted(&store), expected);

                store.reset_faults();
                assert_eq!(node.remove_payment(&record_id()), Err(Error::FailStopped));
                assert_eq!(persisted(&store), expected);
                drop(node);

                let (rebuilt, _) = node_and_event_handler_with_store(store.clone());
                rebuilt.remove_payment(&record_id()).unwrap();
                assert_eq!(persisted(&store), (false, tombstone_at(1)));
            }
        }

        #[test]
        fn a_failed_record_delete_after_its_tombstone_fail_stops_the_node() {
            // Without an existing tombstone, tombstone write + payment delete commit atomically
            // under `TombstoneWrite`.
            for after_commit in [false, true] {
                let store = SharedBarrierTestStore::new();
                let (node, _) = node_and_event_handler_with_store(store.clone());
                seed(
                    &node,
                    PaymentDirection::Outbound,
                    PaymentStatus::Failed,
                    Some(1),
                );
                let flag = if after_commit {
                    &store.fail_payment_removes_after_commit
                } else {
                    &store.fail_payment_removes
                };
                flag.store(true, Ordering::SeqCst);
                assert_eq!(
                    node.remove_payment(&record_id()),
                    Err(Error::PersistenceFailed)
                );
                let stop = node.fail_stop().unwrap();
                assert_eq!(stop.operation, FailStopOperation::TombstoneWrite);
                let expected = if after_commit {
                    (false, tombstone_at(1))
                } else {
                    (true, None)
                };
                assert_eq!(persisted(&store), expected);
            }

            // When a tombstone at >= attempt is already durable, the lone payment delete is
            // guarded under `RecordDelete`.
            for after_commit in [false, true] {
                let store = SharedBarrierTestStore::new();
                let (node, _) = node_and_event_handler_with_store(store.clone());
                seed(
                    &node,
                    PaymentDirection::Outbound,
                    PaymentStatus::Failed,
                    Some(1),
                );
                node.remove_payment(&record_id()).unwrap();
                seed(
                    &node,
                    PaymentDirection::Outbound,
                    PaymentStatus::Failed,
                    Some(1),
                );
                let flag = if after_commit {
                    &store.fail_payment_removes_after_commit
                } else {
                    &store.fail_payment_removes
                };
                flag.store(true, Ordering::SeqCst);
                assert_eq!(
                    node.remove_payment(&record_id()),
                    Err(Error::PersistenceFailed)
                );
                let stop = node.fail_stop().unwrap();
                assert_eq!(stop.operation, FailStopOperation::RecordDelete);
                assert_eq!(persisted(&store), (!after_commit, tombstone_at(1)));
            }
        }

        #[test]
        fn a_dropped_removal_fail_stops_the_node_as_cancelled() {
            for (pre_seeded_tombstone, gate_delete, expected_op) in [
                (false, false, FailStopOperation::TombstoneWrite),
                (false, true, FailStopOperation::TombstoneWrite),
                (true, true, FailStopOperation::RecordDelete),
            ] {
                let store = SharedBarrierTestStore::new();
                let (node, _) = node_and_event_handler_with_store(store.clone());
                if pre_seeded_tombstone {
                    seed(
                        &node,
                        PaymentDirection::Outbound,
                        PaymentStatus::Failed,
                        Some(0),
                    );
                    node.remove_payment(&record_id()).unwrap();
                }
                seed(
                    &node,
                    PaymentDirection::Outbound,
                    PaymentStatus::Failed,
                    Some(0),
                );
                let entered = Arc::new(tokio::sync::Notify::new());
                let release = Arc::new(tokio::sync::Notify::new());
                let barrier = if gate_delete {
                    &store.payment_remove_barrier
                } else {
                    &store.tombstone_write_barrier
                };
                *barrier.lock().unwrap() = Some((Arc::clone(&entered), Arc::clone(&release)));

                let id = record_id();
                node.runtime.block_on(async {
                    let claim_guard = node.payment_hash_index.lock_claim().await;
                    let removal = node.payment_store.remove_leaving_tombstone(
                        &claim_guard,
                        &id,
                        &node.payment_hash_index,
                        &node.tombstones,
                        &node.fail_stop,
                    );
                    tokio::select! {
                        _ = removal => panic!("the store call was held"),
                        _ = entered.notified() => {},
                    }
                });
                let stop = node.fail_stop().unwrap();
                assert_eq!(stop.operation, expected_op);
                assert_eq!(stop.cause, FailStopCause::Cancelled);
                assert_eq!(node.remove_payment(&record_id()), Err(Error::FailStopped));
            }
        }

        #[test]
        fn an_event_of_a_removed_send_changes_and_emits_nothing() {
            for attempt in [0, 1] {
                let store = SharedBarrierTestStore::new();
                let (node, handler, sink) = node_and_event_handler_with_store_and_sink(store);
                seed(
                    &node,
                    PaymentDirection::Outbound,
                    PaymentStatus::Succeeded,
                    Some(attempt),
                );
                node.remove_payment(&record_id()).unwrap();

                let handoff = attempt_id(&hash(), attempt);
                node.runtime
                    .block_on(handler.handle_event(sent(handoff)))
                    .unwrap();
                node.runtime
                    .block_on(handler.handle_event(failed(handoff)))
                    .unwrap();
                assert_eq!(node.payment(&record_id()).unwrap(), None);
                assert_eq!(node.payment(&handoff).unwrap(), None);
                assert!(no_events(&sink));
            }
        }

        #[test]
        fn a_queued_failure_of_a_removed_attempt_never_binds_the_next_one() {
            let store = SharedBarrierTestStore::new();
            let (node, handler, sink) = node_and_event_handler_with_store_and_sink(store);
            seed(
                &node,
                PaymentDirection::Outbound,
                PaymentStatus::Failed,
                Some(0),
            );
            node.remove_payment(&record_id()).unwrap();
            // The next send's record, at the attempt above the tombstone.
            seed(
                &node,
                PaymentDirection::Outbound,
                PaymentStatus::Pending,
                Some(1),
            );

            node.runtime
                .block_on(handler.handle_event(failed(attempt_id(&hash(), 0))))
                .unwrap();
            let stored = node
                .runtime
                .block_on(node.payment_store.get_stored(&record_id()));
            let stored = stored.unwrap().unwrap();
            assert_eq!(
                (stored.attempt, stored.details.status),
                (Some(1), PaymentStatus::Pending)
            );
            assert!(no_events(&sink));
        }

        #[test]
        fn an_event_whose_record_is_removed_after_its_lookup_emits_nothing() {
            for (status, event) in [
                (PaymentStatus::Succeeded, sent(attempt_id(&hash(), 1))),
                (PaymentStatus::Failed, failed(attempt_id(&hash(), 1))),
            ] {
                let store = SharedBarrierTestStore::new();
                let (node, handler, sink) = node_and_event_handler_with_store_and_sink(store);
                seed(&node, PaymentDirection::Outbound, status, Some(1));
                let (located, release) = (
                    Arc::new(tokio::sync::Notify::new()),
                    Arc::new(tokio::sync::Notify::new()),
                );
                *node.fail_stop.hooks.after_locate.lock().unwrap() =
                    Some((Arc::clone(&located), Arc::clone(&release)));

                let (handled, removed) = node.runtime.block_on(async {
                    let removing = async {
                        located.notified().await;
                        let claim_guard = node.payment_hash_index.lock_claim().await;
                        let removed = node
                            .payment_store
                            .remove_leaving_tombstone(
                                &claim_guard,
                                &record_id(),
                                &node.payment_hash_index,
                                &node.tombstones,
                                &node.fail_stop,
                            )
                            .await;
                        release.notify_one();
                        removed
                    };
                    tokio::join!(handler.handle_event(event), removing)
                });
                assert!(handled.is_ok());
                assert_eq!(removed, Ok(()));
                assert_eq!(node.payment(&record_id()).unwrap(), None);
                assert!(no_events(&sink), "{:?}", status);
            }
        }

        #[test]
        fn a_reserve_refuses_the_record_under_its_key_before_any_other_read() {
            use crate::payment::attempt::SendRefusal;
            use crate::payment::reservation::{RepairTemplate, ReserveOutcome, ReserveRefusal};
            for (direction, status, refusal) in [
                (
                    PaymentDirection::Inbound,
                    PaymentStatus::Succeeded,
                    ReserveRefusal::OtherPayment {
                        direction: PaymentDirection::Inbound,
                    },
                ),
                (
                    PaymentDirection::Outbound,
                    PaymentStatus::Pending,
                    ReserveRefusal::Attempt(SendRefusal::InFlightOrSucceeded {
                        attempt: 1,
                        status: PaymentStatus::Pending,
                    }),
                ),
                (
                    PaymentDirection::Outbound,
                    PaymentStatus::Succeeded,
                    ReserveRefusal::Attempt(SendRefusal::InFlightOrSucceeded {
                        attempt: 1,
                        status: PaymentStatus::Succeeded,
                    }),
                ),
            ] {
                let store = SharedBarrierTestStore::new();
                let (node, _) = node_and_event_handler_with_store(store.clone());
                seed(&node, direction, status, Some(1));
                store.fail_tombstone_reads.store(true, Ordering::SeqCst);
                let kind = PaymentKind::Bolt11 {
                    hash: hash(),
                    preimage: None,
                    secret: None,
                    counterparty_skimmed_fee_msat: None,
                };
                let record = PaymentDetails::new(
                    record_id(),
                    kind,
                    Some(5_000),
                    None,
                    PaymentDirection::Outbound,
                    PaymentStatus::Pending,
                );
                let template = RepairTemplate {
                    record,
                    invoice_amount_msat: Some(5_000),
                };
                let listings = std::sync::atomic::AtomicUsize::new(0);
                let reserved = node.runtime.block_on(node.payment_store.reserve(
                    &template,
                    Some(hash()),
                    &node.payment_hash_index,
                    &node.tombstones,
                    node.reservations.index(),
                    &node.fail_stop,
                    || {
                        listings.fetch_add(1, Ordering::SeqCst);
                        Vec::new()
                    },
                ));
                assert_eq!(reserved, Ok(ReserveOutcome::Refused(refusal)));
                assert_eq!(listings.load(Ordering::SeqCst), 0);
            }
        }

        #[test]
        fn a_failed_tombstone_read_replays_the_event() {
            let store = SharedBarrierTestStore::new();
            let (node, _) = node_and_event_handler_with_store(store.clone());
            seed(
                &node,
                PaymentDirection::Outbound,
                PaymentStatus::Succeeded,
                Some(1),
            );
            node.remove_payment(&record_id()).unwrap();
            drop(node);

            // A new build reads the tombstone from the KV store.
            let (node, handler, sink) = node_and_event_handler_with_store_and_sink(store.clone());
            store.fail_tombstone_reads.store(true, Ordering::SeqCst);
            let event = sent(attempt_id(&hash(), 1));
            assert!(node
                .runtime
                .block_on(handler.handle_event(event.clone()))
                .is_err());
            assert!(no_events(&sink));

            store.reset_faults();
            node.runtime.block_on(handler.handle_event(event)).unwrap();
            assert!(no_events(&sink));
            assert_eq!(node.payment(&record_id()).unwrap(), None);
        }

        #[test]
        fn a_success_with_no_record_and_no_tombstone_emits_as_before() {
            let store = SharedBarrierTestStore::new();
            let (node, handler, sink) = node_and_event_handler_with_store_and_sink(store);
            node.runtime
                .block_on(handler.handle_event(sent(record_id())))
                .unwrap();
            match sink.next_event() {
                Some(Event::PaymentSuccessful { payment_id, .. }) => {
                    assert_eq!(payment_id, record_id())
                }
                other => panic!("expected PaymentSuccessful, got {:?}", other),
            }
            assert_eq!(node.payment(&record_id()).unwrap(), None);
        }

        #[test]
        fn an_inbound_payment_for_a_removed_sends_hash_is_not_circular() {
            let store = SharedBarrierTestStore::new();
            let (node, handler) = node_and_event_handler_with_store(store.clone());
            seed(
                &node,
                PaymentDirection::Outbound,
                PaymentStatus::Succeeded,
                Some(0),
            );
            node.remove_payment(&record_id()).unwrap();

            let event = bolt11_claimable_event(
                record_id(),
                hash(),
                Some(PREIMAGE),
                PaymentSecret([0x52; 32]),
                90_000,
                None,
                0,
            );
            let _ = node.channel_manager.get_and_clear_needs_persistence();
            node.runtime.block_on(handler.handle_event(event)).unwrap();
            assert!(node.channel_manager.get_and_clear_needs_persistence());
        }
    }

    /// The reserve against what LDK lists (J9), and the end of a reservation from an event (J10).
    mod reservations {
        use bitcoin::hashes::sha256::Hash as Sha256;
        use bitcoin::hashes::Hash;
        use lightning::ln::channelmanager::RecentPaymentDetails;

        use super::*;
        use crate::data_store::StorableObjectId;
        use crate::event::tests::{Fault, KvCall};
        use crate::fail_stop::FailStopOperation;
        const PAYMENTS: &str = "tender/payments";
        use crate::payment::attempt::attempt_id;
        use crate::payment::reservation::{
            Ended, RepairTemplate, ReservationEntry, ReserveOutcome, ReserveRefusal,
            OUTBOUND_RESERVATIONS_PRIMARY_NAMESPACE as RESERVATIONS,
        };

        const PREIMAGE: PaymentPreimage = PaymentPreimage([0x52; 32]);
        const INVOICE_MSAT: u64 = 5_000;

        fn hash() -> PaymentHash {
            PaymentHash(Sha256::hash(&PREIMAGE.0).to_byte_array())
        }

        fn record_id() -> PaymentId {
            PaymentId(hash().0)
        }

        fn kind() -> PaymentKind {
            PaymentKind::Bolt11 {
                hash: hash(),
                preimage: None,
                secret: None,
                counterparty_skimmed_fee_msat: None,
            }
        }

        fn details(status: PaymentStatus) -> PaymentDetails {
            PaymentDetails::new(
                record_id(),
                kind(),
                Some(INVOICE_MSAT),
                None,
                PaymentDirection::Outbound,
                status,
            )
        }

        fn seed(node: &crate::Node, status: PaymentStatus, attempt: Option<u32>) {
            let stored = StoredPaymentDetails {
                attempt,
                ..StoredPaymentDetails::new_unemitted(details(status))
            };
            node.runtime
                .block_on(node.payment_store.insert_stored(stored))
                .unwrap();
        }

        fn fulfilled(payment_id: PaymentId) -> RecentPaymentDetails {
            RecentPaymentDetails::Fulfilled {
                payment_id,
                payment_hash: Some(hash()),
                fee_paid_msat: Some(7),
            }
        }

        fn reserve_with(
            node: &crate::Node,
            invoice_amount_msat: Option<u64>,
            listed: Vec<RecentPaymentDetails>,
        ) -> Result<ReserveOutcome, Error> {
            let template = RepairTemplate {
                record: details(PaymentStatus::Pending),
                invoice_amount_msat,
            };
            node.runtime.block_on(node.payment_store.reserve(
                &template,
                Some(hash()),
                &node.payment_hash_index,
                &node.tombstones,
                node.reservations.index(),
                &node.fail_stop,
                || listed,
            ))
        }

        fn preimage(record: &StoredPaymentDetails) -> Option<PaymentPreimage> {
            match record.details.kind {
                PaymentKind::Bolt11 { preimage, .. } => preimage,
                ref other => panic!("not BOLT11: {:?}", other),
            }
        }

        fn reserve(
            node: &crate::Node,
            listed: Vec<RecentPaymentDetails>,
        ) -> Result<ReserveOutcome, Error> {
            reserve_with(node, Some(INVOICE_MSAT), listed)
        }

        /// The persisted record and entry, past every cache and lock.
        fn persisted(
            store: &SharedBarrierTestStore,
        ) -> (Option<StoredPaymentDetails>, Option<u32>) {
            let key = record_id().encode_to_hex_str();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            let record = runtime
                .block_on(store.read_present(
                    crate::io::LIGHTNING_PAYMENT_PERSISTENCE_PRIMARY_NAMESPACE,
                    crate::io::LIGHTNING_PAYMENT_PERSISTENCE_SECONDARY_NAMESPACE,
                    &key,
                ))
                .map(|bytes| StoredPaymentDetails::read(&mut &bytes[..]).unwrap());
            let entry = runtime
                .block_on(store.read_present(RESERVATIONS, "", &key))
                .map(|bytes| ReservationEntry::read(&mut &bytes[..]).unwrap().attempt);
            (record, entry)
        }

        fn summary(
            store: &SharedBarrierTestStore,
        ) -> (
            Option<(Option<u32>, PaymentStatus, Option<u64>)>,
            Option<u32>,
        ) {
            let (record, entry) = persisted(store);
            let record = record.map(|r| (r.attempt, r.details.status, r.details.fee_paid_msat));
            (record, entry)
        }

        fn sent(payment_id: PaymentId) -> LdkEvent {
            LdkEvent::PaymentSent {
                payment_id: Some(payment_id),
                payment_preimage: PREIMAGE,
                payment_hash: hash(),
                amount_msat: None,
                fee_paid_msat: Some(7),
                bolt12_invoice: None,
            }
        }

        fn failed(payment_id: PaymentId) -> LdkEvent {
            LdkEvent::PaymentFailed {
                payment_id,
                payment_hash: Some(hash()),
                reason: Some(PaymentFailureReason::RecipientRejected),
            }
        }

        fn events(sink: &RecordingEventSink) -> Vec<Event> {
            sink.drain_events()
        }

        #[test]
        fn every_status_write_stamps_its_update_time() {
            let old = |status: PaymentStatus, attempt: u32| {
                let mut details = details(status);
                details.latest_update_timestamp = 1;
                StoredPaymentDetails {
                    attempt: Some(attempt),
                    ..StoredPaymentDetails::new_unemitted(details)
                }
            };
            let written = |store: &SharedBarrierTestStore| {
                persisted(store)
                    .0
                    .map(|record| record.details.latest_update_timestamp)
            };
            let reason = Some(PaymentFailureReason::RecipientRejected);
            let index_entry = |node: &crate::Node| {
                let index = node.reservations.index();
                node.runtime
                    .block_on(index.insert_for_test(record_id(), 1))
                    .unwrap();
            };

            let store = SharedBarrierTestStore::new();
            let (node, _) = node_and_event_handler_with_store(store.clone());
            node.runtime
                .block_on(
                    node.payment_store
                        .insert_stored(old(PaymentStatus::Pending, 1)),
                )
                .unwrap();
            let id = record_id();
            let rolled_back = node
                .payment_store
                .roll_back(&id, 1, reason, &node.fail_stop);
            assert_eq!(node.runtime.block_on(rolled_back), Ok(true));
            assert!(written(&store) > Some(1), "rollback");

            let store = SharedBarrierTestStore::new();
            let (node, _) = node_and_event_handler_with_store(store.clone());
            node.runtime
                .block_on(
                    node.payment_store
                        .insert_stored(old(PaymentStatus::Failed, 1)),
                )
                .unwrap();
            let repaired = reserve(&node, vec![fulfilled(attempt_id(&hash(), 1))]);
            assert_eq!(repaired, Ok(ReserveOutcome::Repaired { attempt: 1 }));
            assert!(written(&store) > Some(1), "repair");

            let store = SharedBarrierTestStore::new();
            let (node, _) = node_and_event_handler_with_store(store.clone());
            node.runtime
                .block_on(
                    node.payment_store
                        .insert_stored(old(PaymentStatus::Pending, 1)),
                )
                .unwrap();
            index_entry(&node);
            node.runtime
                .block_on(node.reservations.reconcile())
                .unwrap();
            assert_eq!(
                persisted(&store).0.map(|r| r.details.status),
                Some(PaymentStatus::Failed)
            );
            assert!(written(&store) > Some(1), "reconcile");

            let store = SharedBarrierTestStore::new();
            let (node, handler) = node_and_event_handler_with_store(store.clone());
            node.runtime
                .block_on(
                    node.payment_store
                        .insert_stored(old(PaymentStatus::Failed, 1)),
                )
                .unwrap();
            node.runtime
                .block_on(handler.handle_event(failed(attempt_id(&hash(), 1))))
                .unwrap();
            assert_eq!(persisted(&store).0.and_then(|r| r.failure_reason), reason);
            assert!(written(&store) > Some(1), "reason");
        }

        fn operation(node: &crate::Node) -> Option<FailStopOperation> {
            node.fail_stop().map(|stop| stop.operation)
        }

        #[test]
        fn a_success_ldk_still_lists_repairs_an_older_failed_record() {
            let store = SharedBarrierTestStore::new();
            let (node, _) = node_and_event_handler_with_store(store.clone());
            seed(&node, PaymentStatus::Failed, None);
            assert_eq!(
                reserve(&node, vec![fulfilled(record_id())]),
                Ok(ReserveOutcome::Repaired { attempt: 0 })
            );
            assert_eq!(
                summary(&store),
                (Some((Some(0), PaymentStatus::Succeeded, Some(7))), None)
            );

            // A record already Succeeded is left as it is.
            assert_eq!(
                reserve(&node, vec![fulfilled(record_id())]),
                Ok(ReserveOutcome::Refused(ReserveRefusal::Attempt(
                    crate::payment::attempt::SendRefusal::InFlightOrSucceeded {
                        attempt: 0,
                        status: PaymentStatus::Succeeded,
                    }
                )))
            );
            assert_eq!(
                summary(&store),
                (Some((Some(0), PaymentStatus::Succeeded, Some(7))), None)
            );
        }

        #[test]
        fn a_success_at_attempt_one_is_repaired_there_and_its_event_binds() {
            let store = SharedBarrierTestStore::new();
            let (node, handler) = node_and_event_handler_with_store(store.clone());
            seed(&node, PaymentStatus::Failed, Some(1));
            let one = attempt_id(&hash(), 1);
            assert_eq!(
                reserve(&node, vec![fulfilled(one)]),
                Ok(ReserveOutcome::Repaired { attempt: 1 })
            );
            assert_eq!(
                summary(&store),
                (Some((Some(1), PaymentStatus::Succeeded, Some(7))), None)
            );

            node.runtime
                .block_on(handler.handle_event(sent(one)))
                .unwrap();
            let (record, _) = persisted(&store);
            assert_eq!(preimage(&record.unwrap()), Some(PREIMAGE));
        }

        #[test]
        fn a_lost_record_is_rebuilt_with_the_invoices_amount() {
            for (amount, written) in [(Some(INVOICE_MSAT), Some(INVOICE_MSAT)), (None, None)] {
                let store = SharedBarrierTestStore::new();
                let (node, handler, sink) =
                    node_and_event_handler_with_store_and_sink(store.clone());
                assert_eq!(
                    reserve_with(&node, amount, vec![fulfilled(record_id())]),
                    Ok(ReserveOutcome::Repaired { attempt: 0 })
                );
                let (record, entry) = persisted(&store);
                let record = record.unwrap();
                assert_eq!(
                    (
                        record.attempt,
                        record.details.status,
                        record.details.amount_msat,
                        entry
                    ),
                    (Some(0), PaymentStatus::Succeeded, written, None)
                );
                assert_eq!(preimage(&record), None);

                // Its replayed success is handled, and the payer is told.
                node.runtime
                    .block_on(handler.handle_event(sent(record_id())))
                    .unwrap();
                assert!(matches!(
                    events(&sink).as_slice(),
                    [Event::PaymentSuccessful { payment_id, .. }] if *payment_id == record_id()
                ));
            }
        }

        #[test]
        fn a_reserve_looks_at_the_send_of_another_id_the_index_names() {
            use crate::payment::migration::PaymentHashEntry;

            let other = PaymentId([0x53; 32]);
            let refused = |status| {
                Ok(ReserveOutcome::Refused(ReserveRefusal::SentUnderOtherId {
                    payment_id: other,
                    status,
                }))
            };
            let reserved = Ok(ReserveOutcome::Reserved { attempt: 1 });
            let stray = PaymentHash([0x54; 32]);
            for (sent_hash, status, expected) in [
                (hash(), PaymentStatus::Failed, reserved),
                (
                    hash(),
                    PaymentStatus::Pending,
                    refused(PaymentStatus::Pending),
                ),
                (
                    hash(),
                    PaymentStatus::Succeeded,
                    refused(PaymentStatus::Succeeded),
                ),
                (
                    stray,
                    PaymentStatus::Failed,
                    Err(Error::CorruptPaymentRecord),
                ),
            ] {
                let store = SharedBarrierTestStore::new();
                let (node, _) = node_and_event_handler_with_store(store.clone());
                let kind = PaymentKind::Bolt11 {
                    hash: sent_hash,
                    preimage: None,
                    secret: None,
                    counterparty_skimmed_fee_msat: None,
                };
                let details = PaymentDetails {
                    id: other,
                    kind,
                    ..details(status)
                };
                node.runtime
                    .block_on(node.payment_store.insert(details))
                    .unwrap();
                let index_key = hex_utils::to_string(&hash().0);
                let entry = PaymentHashEntry {
                    inbound: None,
                    outbound: Some(other),
                };
                node.runtime
                    .block_on(KVStore::write(
                        &store,
                        crate::io::PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE,
                        crate::io::PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE,
                        &index_key,
                        entry.encode().unwrap(),
                    ))
                    .unwrap();

                assert_eq!(reserve(&node, Vec::new()), expected);

                let indexed = node
                    .runtime
                    .block_on(KVStore::read(
                        &store,
                        crate::io::PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE,
                        crate::io::PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE,
                        &index_key,
                    ))
                    .unwrap();
                let outbound = PaymentHashEntry::decode(&indexed).unwrap().outbound;
                if expected == reserved {
                    assert_eq!(outbound, Some(record_id()));
                    assert_eq!(
                        summary(&store),
                        (Some((Some(1), PaymentStatus::Pending, None)), Some(1))
                    );
                } else {
                    assert_eq!(outbound, Some(other));
                    assert_eq!(summary(&store), (None, None));
                }
            }
        }

        #[test]
        fn a_hash_ldk_still_sends_refuses_and_writes_nothing() {
            let store = SharedBarrierTestStore::new();
            let (node, _) = node_and_event_handler_with_store(store.clone());
            let pending = RecentPaymentDetails::Pending {
                payment_id: record_id(),
                payment_hash: hash(),
                total_msat: INVOICE_MSAT,
                pending_fee_msat: None,
                is_probe: false,
            };
            assert_eq!(
                reserve(&node, vec![pending]),
                Ok(ReserveOutcome::Refused(ReserveRefusal::Unresolved {
                    payment_id: record_id()
                }))
            );
            assert_eq!(summary(&store), (None, None));
        }

        #[test]
        fn a_repair_whose_write_errors_fail_stops_the_node() {
            for (fault, left) in [
                (Fault::BeforeCommit, (None, PaymentStatus::Failed, None)),
                (
                    Fault::AfterCommit,
                    (Some(0), PaymentStatus::Succeeded, Some(7)),
                ),
            ] {
                let store = SharedBarrierTestStore::new();
                let (node, handler, sink) =
                    node_and_event_handler_with_store_and_sink(store.clone());
                seed(&node, PaymentStatus::Failed, None);
                store.fail(PAYMENTS, KvCall::Write, fault);
                assert_eq!(
                    reserve(&node, vec![fulfilled(record_id())]),
                    Err(Error::PersistenceFailed)
                );
                assert_eq!(operation(&node), Some(FailStopOperation::RepairWrite));
                store.reset_faults();
                assert_eq!(summary(&store), (Some(left), None));

                // The retry is refused before LDK is asked, with or without the listing.
                assert_eq!(reserve(&node, vec![]), Err(Error::FailStopped));
                assert_eq!(summary(&store), (Some(left), None));

                // A late failure for attempt 0 is replayed, and changes nothing.
                let late = node
                    .runtime
                    .block_on(handler.handle_event(failed(record_id())));
                assert!(late.is_err());
                assert_eq!(summary(&store), (Some(left), None));
                assert!(events(&sink).is_empty());
            }
        }

        #[test]
        fn a_payment_sent_ends_its_attempts_reservation() {
            let store = SharedBarrierTestStore::new();
            let (node, handler) = node_and_event_handler_with_store(store.clone());
            assert_eq!(
                reserve(&node, vec![]),
                Ok(ReserveOutcome::Reserved { attempt: 1 })
            );
            assert_eq!(
                summary(&store),
                (Some((Some(1), PaymentStatus::Pending, None)), Some(1))
            );
            node.runtime
                .block_on(handler.handle_event(sent(attempt_id(&hash(), 1))))
                .unwrap();
            assert_eq!(
                summary(&store),
                (Some((Some(1), PaymentStatus::Succeeded, Some(7))), None)
            );
        }

        #[test]
        fn a_payment_sent_whose_entry_removal_fails_completes_and_fail_stops() {
            let store = SharedBarrierTestStore::new();
            let (node, handler, sink) = node_and_event_handler_with_store_and_sink(store.clone());
            assert_eq!(
                reserve(&node, vec![]),
                Ok(ReserveOutcome::Reserved { attempt: 1 })
            );
            store.fail(RESERVATIONS, KvCall::Remove, Fault::BeforeCommit);
            node.runtime
                .block_on(handler.handle_event(sent(attempt_id(&hash(), 1))))
                .unwrap();
            assert_eq!(operation(&node), Some(FailStopOperation::IndexRemoval));
            store.reset_faults();
            assert_eq!(
                summary(&store),
                (Some((Some(1), PaymentStatus::Succeeded, Some(7))), Some(1))
            );
            assert_eq!(events(&sink).len(), 1);
        }

        #[test]
        fn a_failure_ends_only_its_own_attempts_reservation() {
            let id = record_id();
            let store = SharedBarrierTestStore::new();
            let (node, handler, sink) = node_and_event_handler_with_store_and_sink(store.clone());
            assert_eq!(
                reserve(&node, vec![]),
                Ok(ReserveOutcome::Reserved { attempt: 1 })
            );
            node.runtime
                .block_on(handler.handle_event(failed(attempt_id(&hash(), 1))))
                .unwrap();
            assert_eq!(
                summary(&store),
                (Some((Some(1), PaymentStatus::Failed, None)), None)
            );
            assert_eq!(events(&sink).len(), 1);

            // The next attempt's entry outlives a late failure and a stale end for attempt 1.
            assert_eq!(
                reserve(&node, vec![]),
                Ok(ReserveOutcome::Reserved { attempt: 2 })
            );
            node.runtime
                .block_on(handler.handle_event(failed(attempt_id(&hash(), 1))))
                .unwrap();
            let stale = node.payment_store.end_reservation(
                &id,
                1,
                Ended::Released,
                node.reservations.index(),
                &node.fail_stop,
            );
            assert_eq!(node.runtime.block_on(stale), Ok(false));
            assert_eq!(
                summary(&store),
                (Some((Some(2), PaymentStatus::Pending, None)), Some(2))
            );
            assert!(events(&sink).is_empty());

            // The hand-off's duplicate leaves the record Pending, and ends only that attempt.
            let still = node.payment_store.end_reservation(
                &id,
                2,
                Ended::StillPending,
                node.reservations.index(),
                &node.fail_stop,
            );
            assert_eq!(node.runtime.block_on(still), Ok(true));
            assert_eq!(
                summary(&store),
                (Some((Some(2), PaymentStatus::Pending, None)), None)
            );
        }

        #[test]
        fn a_failure_whose_publish_fails_is_emitted_on_its_replay() {
            let store = SharedBarrierTestStore::new();
            let (node, handler, sink) = node_and_event_handler_with_store_and_sink(store.clone());
            assert_eq!(
                reserve(&node, vec![]),
                Ok(ReserveOutcome::Reserved { attempt: 1 })
            );
            sink.fail_transient.store(true, Ordering::SeqCst);
            let first = node
                .runtime
                .block_on(handler.handle_event(failed(attempt_id(&hash(), 1))));
            assert!(first.is_err());
            sink.fail_transient.store(false, Ordering::SeqCst);
            assert_eq!(
                summary(&store),
                (Some((Some(1), PaymentStatus::Failed, None)), Some(1))
            );

            node.runtime
                .block_on(handler.handle_event(failed(attempt_id(&hash(), 1))))
                .unwrap();
            assert_eq!(
                summary(&store),
                (Some((Some(1), PaymentStatus::Failed, None)), None)
            );
            assert!(matches!(
                events(&sink).as_slice(),
                [Event::PaymentFailed { payment_id, .. }] if *payment_id == record_id()
            ));
        }
    }

    mod failure_reasons {
        use bitcoin::hashes::sha256::Hash as Sha256;
        use bitcoin::hashes::Hash;

        use super::*;
        use crate::data_store::StorableObjectId;
        use crate::fail_stop::{FailStopCause, FailStopOperation};
        use crate::payment::attempt::attempt_id;
        use crate::payment::reservation::{RepairTemplate, ReserveOutcome};
        use crate::payment::FailureProvenance;
        use lightning::ln::channelmanager::RecentPaymentDetails;

        const PREIMAGE: PaymentPreimage = PaymentPreimage([0x63; 32]);
        const REJECTED: PaymentFailureReason = PaymentFailureReason::RecipientRejected;
        const NO_ROUTE: PaymentFailureReason = PaymentFailureReason::RouteNotFound;

        fn hash() -> PaymentHash {
            PaymentHash(Sha256::hash(&PREIMAGE.0).to_byte_array())
        }

        fn record_id() -> PaymentId {
            PaymentId(hash().0)
        }

        fn details(status: PaymentStatus, amount_msat: u64) -> PaymentDetails {
            let kind = PaymentKind::Bolt11 {
                hash: hash(),
                preimage: None,
                secret: None,
                counterparty_skimmed_fee_msat: None,
            };
            let direction = PaymentDirection::Outbound;
            PaymentDetails::new(
                record_id(),
                kind,
                Some(amount_msat),
                None,
                direction,
                status,
            )
        }

        fn seed(
            node: &crate::Node,
            status: PaymentStatus,
            attempt: Option<u32>,
            amount_msat: u64,
            failure_reason: Option<PaymentFailureReason>,
        ) {
            let stored = StoredPaymentDetails {
                attempt,
                failure_reason,
                ..StoredPaymentDetails::new_unemitted(details(status, amount_msat))
            };
            node.runtime
                .block_on(node.payment_store.insert_stored(stored))
                .unwrap();
        }

        fn failed(attempt: u32, reason: PaymentFailureReason) -> LdkEvent {
            LdkEvent::PaymentFailed {
                payment_id: attempt_id(&hash(), attempt),
                payment_hash: Some(hash()),
                reason: Some(reason),
            }
        }

        fn failure(node: &crate::Node) -> Option<FailureProvenance> {
            node.payment_record(&record_id()).unwrap().unwrap().failure
        }

        /// The persisted record's attempt and reason, past every cache.
        fn persisted(
            store: &SharedBarrierTestStore,
        ) -> (Option<u32>, PaymentStatus, Option<PaymentFailureReason>) {
            let key = record_id().encode_to_hex_str();
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            let bytes = runtime
                .block_on(store.inner.read(
                    crate::io::LIGHTNING_PAYMENT_PERSISTENCE_PRIMARY_NAMESPACE,
                    crate::io::LIGHTNING_PAYMENT_PERSISTENCE_SECONDARY_NAMESPACE,
                    &key,
                ))
                .unwrap();
            let record = StoredPaymentDetails::read(&mut &bytes[..]).unwrap();
            (record.attempt, record.details.status, record.failure_reason)
        }

        fn emitted_reasons(sink: &RecordingEventSink) -> Vec<Option<PaymentFailureReason>> {
            sink.drain_events()
                .into_iter()
                .filter_map(|event| match event {
                    Event::PaymentFailed { reason, .. } => Some(reason),
                    _ => None,
                })
                .collect()
        }

        #[test]
        fn a_failure_of_an_attempt_the_build_failed_records_ldks_reason() {
            let store = SharedBarrierTestStore::new();
            let (node, handler, sink) =
                node_and_event_handler_with_hooks_and_sink(store.clone(), None, None);
            seed(&node, PaymentStatus::Failed, Some(0), 5_000, None);
            assert_eq!(failure(&node), Some(FailureProvenance::Recorded(None)));

            node.runtime
                .block_on(handler.handle_event(failed(0, NO_ROUTE)))
                .unwrap();
            assert_eq!(
                failure(&node),
                Some(FailureProvenance::Recorded(Some(NO_ROUTE)))
            );
            assert_eq!(
                persisted(&store),
                (Some(0), PaymentStatus::Failed, Some(NO_ROUTE))
            );
            assert_eq!(emitted_reasons(&sink), vec![Some(NO_ROUTE)]);
        }

        #[test]
        fn a_failure_records_its_attempts_reason_with_that_attempts_amount() {
            let store = SharedBarrierTestStore::new();
            let (node, handler) = node_and_event_handler_with_hooks(store.clone(), None, None);
            seed(&node, PaymentStatus::Pending, Some(1), 6_000, None);
            assert_eq!(failure(&node), None);

            node.runtime
                .block_on(handler.handle_event(failed(1, NO_ROUTE)))
                .unwrap();
            let record = node.payment_record(&record_id()).unwrap().unwrap();
            assert_eq!(record.details.amount_msat, Some(6_000));
            assert_eq!(
                record.failure,
                Some(FailureProvenance::Recorded(Some(NO_ROUTE)))
            );

            // A late failure of the earlier attempt binds nothing.
            node.runtime
                .block_on(handler.handle_event(failed(0, REJECTED)))
                .unwrap();
            assert_eq!(
                failure(&node),
                Some(FailureProvenance::Recorded(Some(NO_ROUTE)))
            );
            assert_eq!(
                persisted(&store),
                (Some(1), PaymentStatus::Failed, Some(NO_ROUTE))
            );
        }

        #[test]
        fn an_older_code_send_bound_as_attempt_zero_records_ldks_reason() {
            let store = SharedBarrierTestStore::new();
            let (node, handler) = node_and_event_handler_with_hooks(store.clone(), None, None);
            seed(&node, PaymentStatus::Pending, None, 5_000, None);

            node.runtime
                .block_on(handler.handle_event(failed(0, REJECTED)))
                .unwrap();
            assert_eq!(
                persisted(&store),
                (Some(0), PaymentStatus::Failed, Some(REJECTED))
            );
            assert_eq!(
                failure(&node),
                Some(FailureProvenance::Recorded(Some(REJECTED)))
            );
        }

        #[test]
        fn an_older_code_failure_is_legacy() {
            let (node, _) = test_node_and_event_handler();
            seed(&node, PaymentStatus::Failed, None, 5_000, None);
            assert_eq!(failure(&node), Some(FailureProvenance::Legacy));
        }

        #[test]
        fn a_new_attempt_clears_the_reason() {
            let store = SharedBarrierTestStore::new();
            let (node, _) = node_and_event_handler_with_hooks(store.clone(), None, None);
            seed(&node, PaymentStatus::Failed, Some(0), 5_000, Some(NO_ROUTE));

            let template = RepairTemplate {
                record: details(PaymentStatus::Pending, 7_000),
                invoice_amount_msat: None,
            };
            let outcome = node.runtime.block_on(node.payment_store.reserve(
                &template,
                Some(hash()),
                &node.payment_hash_index,
                &node.tombstones,
                node.reservations.index(),
                &node.fail_stop,
                Vec::new,
            ));
            assert_eq!(outcome.unwrap(), ReserveOutcome::Reserved { attempt: 1 });
            assert_eq!(persisted(&store), (Some(1), PaymentStatus::Pending, None));
            assert_eq!(failure(&node), None);
        }

        #[test]
        fn a_success_clears_the_reason() {
            let store = SharedBarrierTestStore::new();
            let (node, handler) = node_and_event_handler_with_hooks(store.clone(), None, None);
            seed(&node, PaymentStatus::Failed, Some(0), 5_000, Some(NO_ROUTE));
            let sent = LdkEvent::PaymentSent {
                payment_id: Some(attempt_id(&hash(), 0)),
                payment_preimage: PREIMAGE,
                payment_hash: hash(),
                amount_msat: None,
                fee_paid_msat: Some(7),
                bolt12_invoice: None,
            };
            node.runtime.block_on(handler.handle_event(sent)).unwrap();
            assert_eq!(persisted(&store), (Some(0), PaymentStatus::Succeeded, None));
        }

        #[test]
        fn a_success_whose_write_has_an_unknown_outcome_is_read_from_the_store() {
            for (after_commit, status) in [
                (false, PaymentStatus::Pending),
                (true, PaymentStatus::Succeeded),
            ] {
                let store = SharedBarrierTestStore::new();
                let (node, handler) = node_and_event_handler_with_hooks(store.clone(), None, None);
                seed(&node, PaymentStatus::Pending, Some(0), 5_000, None);
                let flag = if after_commit {
                    &store.fail_payment_writes_after_commit
                } else {
                    &store.fail_payment_writes
                };
                flag.store(true, Ordering::SeqCst);
                let sent = LdkEvent::PaymentSent {
                    payment_id: Some(attempt_id(&hash(), 0)),
                    payment_preimage: PREIMAGE,
                    payment_hash: hash(),
                    amount_msat: None,
                    fee_paid_msat: Some(7),
                    bolt12_invoice: None,
                };
                assert!(node.runtime.block_on(handler.handle_event(sent)).is_err());

                let record = node.payment_record(&record_id()).unwrap().unwrap();
                assert_eq!(record.details.status, status);
                let by_hash = node.payment_by_hash(&hash()).unwrap().outbound.unwrap();
                assert_eq!(by_hash.details.status, status);
            }
        }

        #[test]
        fn a_repaired_success_clears_the_reason() {
            let store = SharedBarrierTestStore::new();
            let (node, _) = node_and_event_handler_with_hooks(store.clone(), None, None);
            seed(&node, PaymentStatus::Failed, Some(0), 5_000, Some(NO_ROUTE));
            let fulfilled = RecentPaymentDetails::Fulfilled {
                payment_id: attempt_id(&hash(), 0),
                payment_hash: Some(hash()),
                fee_paid_msat: Some(7),
            };
            let template = RepairTemplate {
                record: details(PaymentStatus::Pending, 5_000),
                invoice_amount_msat: None,
            };
            let outcome = node.runtime.block_on(node.payment_store.reserve(
                &template,
                Some(hash()),
                &node.payment_hash_index,
                &node.tombstones,
                node.reservations.index(),
                &node.fail_stop,
                || vec![fulfilled],
            ));
            assert_eq!(outcome.unwrap(), ReserveOutcome::Repaired { attempt: 0 });
            assert_eq!(persisted(&store), (Some(0), PaymentStatus::Succeeded, None));
        }

        #[test]
        fn a_reason_update_whose_write_fails_fail_stops_the_node() {
            for after_commit in [false, true] {
                for kind in [
                    lightning::io::ErrorKind::Other,
                    lightning::io::ErrorKind::TimedOut,
                ] {
                    let store = SharedBarrierTestStore::new();
                    let (node, handler, sink) =
                        node_and_event_handler_with_hooks_and_sink(store.clone(), None, None);
                    seed(&node, PaymentStatus::Failed, Some(0), 5_000, None);
                    *store.payment_write_error.lock().unwrap() = kind;
                    let flag = if after_commit {
                        &store.fail_payment_writes_after_commit
                    } else {
                        &store.fail_payment_writes
                    };
                    flag.store(true, Ordering::SeqCst);

                    assert!(node
                        .runtime
                        .block_on(handler.handle_event(failed(0, NO_ROUTE)))
                        .is_err());
                    let stop = node
                        .fail_stop()
                        .expect("the reason update must fail-stop the node");
                    assert_eq!(stop.operation, FailStopOperation::PaymentFailedWrite);
                    assert!(matches!(stop.cause, FailStopCause::Io { kind: k, .. } if k == kind));
                    let landed = after_commit.then_some(NO_ROUTE);
                    assert_eq!(persisted(&store), (Some(0), PaymentStatus::Failed, landed));

                    store.reset_faults();
                    assert!(node
                        .runtime
                        .block_on(handler.handle_event(failed(0, NO_ROUTE)))
                        .is_err());
                    assert_eq!(persisted(&store), (Some(0), PaymentStatus::Failed, landed));
                    assert_eq!(emitted_reasons(&sink), Vec::new());
                }
            }
        }

        #[test]
        fn a_dropped_reason_update_fail_stops_the_node_as_cancelled() {
            let store = SharedBarrierTestStore::new();
            let (node, handler) = node_and_event_handler_with_hooks(store.clone(), None, None);
            seed(&node, PaymentStatus::Failed, Some(0), 5_000, None);
            let entered = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            *store.payment_write_barrier.lock().unwrap() =
                Some((Arc::clone(&entered), Arc::clone(&release)));

            node.runtime.block_on(async {
                tokio::select! {
                    _ = handler.handle_event(failed(0, NO_ROUTE)) => panic!("the write was held"),
                    _ = entered.notified() => {},
                }
            });
            let stop = node
                .fail_stop()
                .expect("a dropped write must fail-stop the node");
            assert_eq!(stop.operation, FailStopOperation::PaymentFailedWrite);
            assert_eq!(stop.cause, FailStopCause::Cancelled);
        }
    }

    mod fail_stop_events {
        use std::sync::atomic::AtomicBool;

        use bitcoin::hashes::sha256::Hash as Sha256;
        use bitcoin::hashes::Hash;

        use super::*;
        use crate::fail_stop::FailStopCause;
        use crate::logger::{LogRecord, LogWriter};
        use crate::FailStop;

        const PREIMAGE: PaymentPreimage = PaymentPreimage([0x41; 32]);
        const LOGGED_FAILURE: &str = "Failed to access payment store";

        fn hash() -> PaymentHash {
            PaymentHash(Sha256::hash(&PREIMAGE.0).to_byte_array())
        }

        fn record_id() -> PaymentId {
            PaymentId(hash().0)
        }

        /// Sets its flag once a payment store failure is logged.
        struct FailureLogged(Arc<AtomicBool>);

        impl LogWriter for FailureLogged {
            fn log<'a>(&self, record: LogRecord<'a>) {
                if record.args.to_string().contains(LOGGED_FAILURE) {
                    self.0.store(true, Ordering::SeqCst);
                }
            }
        }

        /// What the handler saw: each cause, and whether the failure had been logged by then.
        #[derive(Default)]
        struct Seen {
            causes: Mutex<Vec<(FailStop, bool)>>,
        }

        fn node_with_recording_handler(
            store: SharedBarrierTestStore,
        ) -> (crate::Node, EventHandler<Arc<Logger>>, Arc<Seen>) {
            let seen = Arc::new(Seen::default());
            let logged = Arc::new(AtomicBool::new(false));
            let handler_seen = Arc::clone(&seen);
            let handler_logged = Arc::clone(&logged);
            let handler = Box::new(move |stop: &FailStop| {
                let logged = handler_logged.load(Ordering::SeqCst);
                handler_seen
                    .causes
                    .lock()
                    .unwrap()
                    .push((stop.clone(), logged));
            });
            let (node, event_handler) = node_and_event_handler_with_hooks(
                store,
                Some(handler),
                Some(Arc::new(FailureLogged(logged))),
            );
            (node, event_handler, seen)
        }

        fn seed_pending(node: &crate::Node) {
            let kind = PaymentKind::Bolt11 {
                hash: hash(),
                preimage: None,
                secret: None,
                counterparty_skimmed_fee_msat: None,
            };
            let details = PaymentDetails::new(
                record_id(),
                kind,
                Some(5_000),
                None,
                PaymentDirection::Outbound,
                PaymentStatus::Pending,
            );
            let stored = StoredPaymentDetails {
                attempt: Some(0),
                ..StoredPaymentDetails::new_unemitted(details)
            };
            node.runtime
                .block_on(node.payment_store.insert_stored(stored))
                .unwrap();
        }

        fn sent() -> LdkEvent {
            LdkEvent::PaymentSent {
                payment_id: Some(record_id()),
                payment_preimage: PREIMAGE,
                payment_hash: hash(),
                amount_msat: None,
                fee_paid_msat: Some(7),
                bolt12_invoice: None,
            }
        }

        fn failed() -> LdkEvent {
            LdkEvent::PaymentFailed {
                payment_id: record_id(),
                payment_hash: Some(hash()),
                reason: Some(PaymentFailureReason::RecipientRejected),
            }
        }

        fn status(node: &crate::Node) -> PaymentStatus {
            node.payment(&record_id()).unwrap().unwrap().status
        }

        /// Fails the event's payment write as `fault` says, and checks the node fail-stops on it
        /// once, before the failure is logged, and refuses the event's replay. The payment reads as
        /// the store holds it: `written` if the write landed, else still pending.
        fn fail_stops_on(
            event: LdkEvent,
            operation: FailStopOperation,
            written: PaymentStatus,
            after_commit: bool,
            kind: lightning::io::ErrorKind,
        ) {
            let store = SharedBarrierTestStore::new();
            let (node, event_handler, seen) = node_with_recording_handler(store.clone());
            seed_pending(&node);
            *store.payment_write_error.lock().unwrap() = kind;
            let flag = if after_commit {
                &store.fail_payment_writes_after_commit
            } else {
                &store.fail_payment_writes
            };
            flag.store(true, Ordering::SeqCst);
            let stored = if after_commit {
                written
            } else {
                PaymentStatus::Pending
            };

            assert!(node
                .runtime
                .block_on(event_handler.handle_event(event.clone()))
                .is_err());
            let stop = node
                .fail_stop()
                .expect("the write's failure must fail-stop the node");
            assert_eq!(stop.operation, operation);
            assert_eq!(stop.record, crate::FailStopRecord::Payment(record_id()));
            assert!(matches!(stop.cause, FailStopCause::Io { kind: k, .. } if k == kind));
            assert_eq!(*seen.causes.lock().unwrap(), vec![(stop, false)]);
            assert_eq!(status(&node), stored);

            store.reset_faults();
            assert!(node
                .runtime
                .block_on(event_handler.handle_event(event))
                .is_err());
            assert_eq!(seen.causes.lock().unwrap().len(), 1);
            assert_eq!(status(&node), stored);
        }

        #[test]
        fn a_failed_success_write_fail_stops_the_node_before_it_logs() {
            for after_commit in [false, true] {
                for kind in [
                    lightning::io::ErrorKind::Other,
                    lightning::io::ErrorKind::TimedOut,
                ] {
                    fail_stops_on(
                        sent(),
                        FailStopOperation::PaymentSentWrite,
                        PaymentStatus::Succeeded,
                        after_commit,
                        kind,
                    );
                }
            }
        }

        #[test]
        fn a_failed_failure_write_fail_stops_the_node_before_it_logs() {
            for after_commit in [false, true] {
                for kind in [
                    lightning::io::ErrorKind::Other,
                    lightning::io::ErrorKind::TimedOut,
                ] {
                    fail_stops_on(
                        failed(),
                        FailStopOperation::PaymentFailedWrite,
                        PaymentStatus::Failed,
                        after_commit,
                        kind,
                    );
                }
            }
        }

        #[test]
        fn a_dropped_success_write_fail_stops_the_node_as_cancelled() {
            let store = SharedBarrierTestStore::new();
            let (node, event_handler, seen) = node_with_recording_handler(store.clone());
            seed_pending(&node);
            let entered = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            *store.payment_write_barrier.lock().unwrap() =
                Some((Arc::clone(&entered), Arc::clone(&release)));

            node.runtime.block_on(async {
                tokio::select! {
                    _ = event_handler.handle_event(sent()) => panic!("the write was held"),
                    _ = entered.notified() => {},
                }
            });
            let stop = node
                .fail_stop()
                .expect("a dropped write must fail-stop the node");
            assert_eq!(stop.operation, FailStopOperation::PaymentSentWrite);
            assert_eq!(stop.cause, FailStopCause::Cancelled);
            assert_eq!(*seen.causes.lock().unwrap(), vec![(stop, false)]);
        }

        #[test]
        fn a_panicking_handler_on_the_event_path_still_stops_the_node() {
            let store = SharedBarrierTestStore::new();
            let handler = Box::new(|_: &FailStop| panic!("host handler panicked"));
            let (node, event_handler) =
                node_and_event_handler_with_hooks(store.clone(), Some(handler), None);
            seed_pending(&node);
            let (stopped, watch) = std::sync::mpsc::channel();
            *node.fail_stop.hooks.stopped.lock().unwrap() = Some(stopped);
            store.fail_payment_writes.store(true, Ordering::SeqCst);

            assert!(node
                .runtime
                .block_on(event_handler.handle_event(sent()))
                .is_err());
            assert!(node.fail_stop().is_some());
            watch
                .recv_timeout(std::time::Duration::from_secs(120))
                .unwrap();
            assert!(!node.is_running.is_poisoned());
            assert!(!node.status().is_running);
        }

        #[test]
        fn a_fail_stopped_node_refuses_an_inbound_claim() {
            let store = SharedBarrierTestStore::new();
            let (node, event_handler, _) = node_with_recording_handler(store.clone());
            seed_pending(&node);
            store.fail_payment_writes.store(true, Ordering::SeqCst);
            assert!(node
                .runtime
                .block_on(event_handler.handle_event(failed()))
                .is_err());
            store.reset_faults();

            let preimage = PaymentPreimage([0x42; 32]);
            let inbound_hash = PaymentHash(Sha256::hash(&preimage.0).to_byte_array());
            let event = bolt11_claimable_event(
                PaymentId([0x43; 32]),
                inbound_hash,
                Some(preimage),
                PaymentSecret([0x44; 32]),
                90_000,
                None,
                0,
            );
            let _ = node.channel_manager.get_and_clear_needs_persistence();
            assert!(node
                .runtime
                .block_on(event_handler.handle_event(event))
                .is_err());
            assert!(!node.channel_manager.get_and_clear_needs_persistence());
            assert_eq!(node.payment(&PaymentId([0x43; 32])).unwrap(), None);
        }

        #[test]
        fn a_claim_paused_past_the_entry_check_never_reaches_ldk_once_stopped() {
            let store = SharedBarrierTestStore::new();
            let (node, event_handler, _) = node_with_recording_handler(store.clone());
            let preimage = PaymentPreimage([0x45; 32]);
            let inbound_hash = PaymentHash(Sha256::hash(&preimage.0).to_byte_array());
            let event = bolt11_claimable_event(
                PaymentId([0x46; 32]),
                inbound_hash,
                Some(preimage),
                PaymentSecret([0x47; 32]),
                90_000,
                None,
                0,
            );
            let entered = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            *store.index_write_barrier.lock().unwrap() =
                Some((Arc::clone(&entered), Arc::clone(&release)));
            let _ = node.channel_manager.get_and_clear_needs_persistence();

            let handled = node.runtime.block_on(async {
                let handling = event_handler.handle_event(event);
                tokio::pin!(handling);
                tokio::select! {
                    _ = &mut handling => panic!("the index write was held"),
                    _ = entered.notified() => {},
                }
                let error = lightning::io::Error::new(lightning::io::ErrorKind::Other, "injected");
                let _ = node
                    .fail_stop
                    .arm(FailStopOperation::PaymentFailedWrite, record_id())
                    .observe::<()>(Err(error));
                release.notify_one();
                handling.await
            });
            assert!(handled.is_err());
            assert!(!node.channel_manager.get_and_clear_needs_persistence());
        }
    }

    mod attempts {
        use bitcoin::hashes::sha256::Hash as Sha256;
        use bitcoin::hashes::Hash;

        use super::*;
        use crate::payment::attempt::{
            attempt_id, next_attempt, SendRefusal, FIRST_NUMBERED_ATTEMPT,
        };

        const PREIMAGE: PaymentPreimage = PaymentPreimage([0x31; 32]);

        fn hash() -> PaymentHash {
            PaymentHash(Sha256::hash(&PREIMAGE.0).to_byte_array())
        }

        fn bolt11_details(
            direction: PaymentDirection,
            status: PaymentStatus,
            amount_msat: Option<u64>,
        ) -> PaymentDetails {
            let kind = PaymentKind::Bolt11 {
                hash: hash(),
                preimage: None,
                secret: None,
                counterparty_skimmed_fee_msat: None,
            };
            PaymentDetails::new(
                PaymentId(hash().0),
                kind,
                amount_msat,
                None,
                direction,
                status,
            )
        }

        fn seed(node: &crate::Node, stored: StoredPaymentDetails) {
            node.runtime
                .block_on(node.payment_store.insert_stored(stored))
                .unwrap();
        }

        fn seed_attempt(node: &crate::Node, status: PaymentStatus, attempt: Option<u32>) {
            let details = bolt11_details(PaymentDirection::Outbound, status, Some(5_000));
            seed(
                node,
                StoredPaymentDetails {
                    attempt,
                    ..StoredPaymentDetails::new_unemitted(details)
                },
            );
        }

        fn failed(payment_id: PaymentId) -> LdkEvent {
            LdkEvent::PaymentFailed {
                payment_id,
                payment_hash: Some(hash()),
                reason: Some(PaymentFailureReason::RecipientRejected),
            }
        }

        fn sent(payment_id: PaymentId) -> LdkEvent {
            LdkEvent::PaymentSent {
                payment_id: Some(payment_id),
                payment_preimage: PREIMAGE,
                payment_hash: hash(),
                amount_msat: None,
                fee_paid_msat: Some(7),
                bolt12_invoice: None,
            }
        }

        fn handle(node: &crate::Node, handler: &EventHandler<Arc<Logger>>, event: LdkEvent) {
            node.runtime.block_on(handler.handle_event(event)).unwrap();
        }

        fn record(node: &crate::Node) -> StoredPaymentDetails {
            node.runtime
                .block_on(node.payment_store.get_stored(&PaymentId(hash().0)))
                .unwrap()
                .unwrap()
        }

        fn take_events(sink: &RecordingEventSink) -> Vec<Event> {
            sink.drain_events()
        }

        #[test]
        fn an_attempt_after_the_first_binds_its_events_to_the_record() {
            let (node, handler, sink) = test_node_and_event_handler_with_sink();
            seed_attempt(&node, PaymentStatus::Pending, Some(1));

            handle(&node, &handler, sent(attempt_id(&hash(), 1)));
            let stored = record(&node);
            assert_eq!(stored.details.status, PaymentStatus::Succeeded);
            assert_eq!(stored.attempt, Some(1));
            match take_events(&sink).as_slice() {
                [Event::PaymentSuccessful { payment_id, .. }] => {
                    assert_eq!(*payment_id, PaymentId(hash().0))
                }
                other => panic!("expected one PaymentSuccessful, got {:?}", other),
            }

            let (node, handler, sink) = test_node_and_event_handler_with_sink();
            seed_attempt(&node, PaymentStatus::Pending, Some(1));
            handle(&node, &handler, failed(attempt_id(&hash(), 1)));
            assert_eq!(record(&node).details.status, PaymentStatus::Failed);
            match take_events(&sink).as_slice() {
                [Event::PaymentFailed { payment_id, .. }] => {
                    assert_eq!(*payment_id, PaymentId(hash().0))
                }
                other => panic!("expected one PaymentFailed, got {:?}", other),
            }
        }

        #[test]
        fn a_replayed_failure_of_an_earlier_attempt_never_releases_the_next() {
            let (node, handler, sink) = test_node_and_event_handler_with_sink();
            seed_attempt(&node, PaymentStatus::Pending, Some(1));

            handle(&node, &handler, failed(attempt_id(&hash(), 0)));
            let stored = record(&node);
            assert_eq!(
                (stored.details.status, stored.attempt),
                (PaymentStatus::Pending, Some(1))
            );
            assert!(take_events(&sink).is_empty());
            assert_eq!(
                next_attempt(Some(&stored), None, FIRST_NUMBERED_ATTEMPT),
                Err(SendRefusal::InFlightOrSucceeded {
                    attempt: 1,
                    status: PaymentStatus::Pending
                })
            );

            handle(&node, &handler, sent(attempt_id(&hash(), 1)));
            assert_eq!(record(&node).details.status, PaymentStatus::Succeeded);
        }

        #[test]
        fn a_record_from_older_code_binds_its_failure_as_attempt_zero() {
            let (node, handler, sink) = test_node_and_event_handler_with_sink();
            seed_attempt(&node, PaymentStatus::Pending, None);

            handle(&node, &handler, failed(PaymentId(hash().0)));
            assert_eq!(record(&node).details.status, PaymentStatus::Failed);
            assert!(matches!(
                take_events(&sink).as_slice(),
                [Event::PaymentFailed { .. }]
            ));
        }

        #[test]
        fn an_outbound_event_never_changes_an_inbound_record_under_its_id() {
            let (node, handler, sink) = test_node_and_event_handler_with_sink();
            let inbound = StoredPaymentDetails::new_unemitted(bolt11_details(
                PaymentDirection::Inbound,
                PaymentStatus::Pending,
                Some(5_000),
            ));
            seed(&node, inbound.clone());

            handle(&node, &handler, failed(PaymentId(hash().0)));
            handle(&node, &handler, sent(PaymentId(hash().0)));
            assert_eq!(record(&node), inbound);
            assert!(take_events(&sink).is_empty());
        }

        #[test]
        fn a_success_completes_a_record_with_no_amount() {
            let (node, handler) = test_node_and_event_handler();
            let details = bolt11_details(PaymentDirection::Outbound, PaymentStatus::Pending, None);
            seed(&node, StoredPaymentDetails::new_attempt(details, 0));

            handle(&node, &handler, sent(PaymentId(hash().0)));
            let stored = record(&node);
            assert_eq!(stored.details.status, PaymentStatus::Succeeded);
            assert_eq!(stored.details.amount_msat, None);
        }

        #[test]
        fn an_attempt_is_stored_under_the_hash_and_not_under_its_hand_off_id() {
            let (node, _handler) = test_node_and_event_handler();
            seed_attempt(&node, PaymentStatus::Pending, Some(1));
            let by_hash = node.payment(&PaymentId(hash().0)).unwrap().unwrap();
            assert_eq!(by_hash.status, PaymentStatus::Pending);
            assert_eq!(node.payment(&attempt_id(&hash(), 1)).unwrap(), None);
        }
    }

    #[test]
    fn payment_claimed_revalidates_hash_barrier_after_concurrent_remove_payment() {
        use bitcoin::hashes::sha256::Hash as Sha256;
        use bitcoin::hashes::Hash;

        let store = SharedBarrierTestStore::new();
        let (node, handler, sink) = node_and_event_handler_with_store_and_sink(store);
        let node = Arc::new(node);
        let handler = Arc::new(handler);

        let preimage = PaymentPreimage([0xd1; 32]);
        let hash = PaymentHash(Sha256::hash(&preimage.0).to_byte_array());
        let secret = PaymentSecret([0xd2; 32]);
        let payment_id = PaymentId([0xd3; 32]);
        assert_ne!(payment_id.0, hash.0);
        let amount_msat = 60_000;

        node.runtime
            .block_on(node.payment_store.insert(PaymentDetails::new(
                payment_id,
                PaymentKind::Bolt11 {
                    hash,
                    preimage: Some(preimage),
                    secret: Some(secret),
                    counterparty_skimmed_fee_msat: None,
                },
                Some(amount_msat),
                None,
                PaymentDirection::Inbound,
                PaymentStatus::Pending,
            )))
            .unwrap();
        let ev = bolt11_claimed_event(payment_id, hash, Some(preimage), secret, amount_msat);
        let (entered, release) = sink.gate_next_on_event();

        let claim_handler = Arc::clone(&handler);
        let claim_runtime = Arc::clone(&node.runtime);
        let claim_thread =
            std::thread::spawn(move || claim_runtime.block_on(claim_handler.handle_event(ev)));

        node.runtime.block_on(entered.notified());
        // During the unlocked `on_event` gap, remove_payment clears the barrier and payment record.
        node.remove_payment(&payment_id).unwrap();
        assert_eq!(
            node.inbound_payment_by_hash(&hash).unwrap(),
            crate::InboundPaymentLookup::None
        );

        release.notify_one();
        claim_thread.join().unwrap().unwrap();
        assert!(matches!(
            node.inbound_payment_by_hash(&hash).unwrap(),
            crate::InboundPaymentLookup::Claimed { details } if details.id == payment_id
        ));
        assert_eq!(
            node.payment(&payment_id).unwrap().unwrap().status,
            PaymentStatus::Succeeded
        );
        assert!(node.is_claim_committed(hash, payment_id).unwrap());
    }

    #[test]
    fn payment_claimed_permanent_sink_error_still_commits_succeeded_and_barrier() {
        use bitcoin::hashes::sha256::Hash as Sha256;
        use bitcoin::hashes::Hash;

        let store = SharedBarrierTestStore::new();
        let (node, handler, sink) = node_and_event_handler_with_store_and_sink(store);

        let preimage = PaymentPreimage([0xe1; 32]);
        let hash = PaymentHash(Sha256::hash(&preimage.0).to_byte_array());
        let secret = PaymentSecret([0xe2; 32]);
        let payment_id = PaymentId([0xe3; 32]);
        let amount_msat = 70_000;

        node.runtime
            .block_on(node.payment_store.insert(PaymentDetails::new(
                payment_id,
                PaymentKind::Bolt11 {
                    hash,
                    preimage: Some(preimage),
                    secret: Some(secret),
                    counterparty_skimmed_fee_msat: None,
                },
                Some(amount_msat),
                None,
                PaymentDirection::Inbound,
                PaymentStatus::Pending,
            )))
            .unwrap();
        sink.fail_permanent.store(true, Ordering::SeqCst);

        let ev = bolt11_claimed_event(payment_id, hash, Some(preimage), secret, amount_msat);
        node.runtime.block_on(handler.handle_event(ev)).unwrap();

        let stored = node
            .payment_store
            .get_stored(&payment_id)
            .await_sync(&node.runtime);
        assert_eq!(stored.details.status, PaymentStatus::Succeeded);
        assert!(stored.emitted_claim_ids.contains(&payment_id));
        assert!(matches!(
            node.inbound_payment_by_hash(&hash).unwrap(),
            crate::InboundPaymentLookup::Claimed { details } if details.id == payment_id
        ));
        assert!(handler
            .pending_claim_commits
            .lock()
            .expect("lock")
            .is_empty());
        handler.drain_pending_batch_commits();
        assert!(sink.drain_released_commits().is_empty());
    }

    #[test]
    fn transient_sink_error_backs_off_and_wakes_immediately_on_processor_stop() {
        let store = SharedBarrierTestStore::new();
        let (node, handler, sink) = node_and_event_handler_with_store_and_sink(store);
        sink.fail_transient.store(true, Ordering::SeqCst);
        let event = LdkEvent::ChannelReady {
            channel_id: ChannelId([0x71; 32]),
            user_channel_id: 1,
            counterparty_node_id: node.node_id(),
            channel_type: lightning_types::features::ChannelTypeFeatures::empty(),
            funding_txo: None,
            user_splice_id: None,
        };

        let started = std::time::Instant::now();
        let stop_sender = node.background_processor_stop_sender.clone();
        let res = node.runtime.block_on(async {
            let wake = tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                let _ = stop_sender.send(());
            });
            let res = handler.handle_event(event).await;
            wake.await.unwrap();
            res
        });
        assert!(res.is_err());
        assert!(
            started.elapsed() < std::time::Duration::from_millis(200),
            "backoff must wake immediately on processor_stop, took {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn multi_step_arm_transient_failure_withholds_arm_commits_and_replays_cleanly() {
        use bitcoin::hashes::Hash as _;
        use bitcoin::transaction::Version;
        use bitcoin::{OutPoint, Sequence, Transaction, TxIn, TxOut, Witness};
        use lightning::chain::chaininterface::{ChannelFunding, FundingPurpose};

        struct FailNthSink {
            fail_on_call: std::sync::atomic::AtomicUsize,
            calls: std::sync::atomic::AtomicUsize,
            events: Mutex<Vec<Event>>,
            released: Arc<Mutex<Vec<Event>>>,
        }

        impl EventSink for FailNthSink {
            fn on_event<'a>(
                &'a self,
                event: &'a Event,
                _delivery: EventDelivery,
            ) -> Pin<Box<dyn Future<Output = Result<EventCommit, EventSinkError>> + Send + 'a>>
            {
                let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
                let fail_on = self.fail_on_call.load(Ordering::SeqCst);
                let ev = event.clone();
                let released = Arc::clone(&self.released);
                Box::pin(async move {
                    if fail_on != 0 && call == fail_on {
                        return Err(EventSinkError::Transient("injected nth failure".into()));
                    }
                    self.events.lock().expect("lock").push(ev.clone());
                    Ok(EventCommit::new(move || {
                        released.lock().expect("lock").push(ev);
                    }))
                })
            }

            fn on_splice_watch_changed(&self) {}
        }

        let store = SharedBarrierTestStore::new();
        let mut config = Config::default();
        config.network = bitcoin::Network::Regtest;
        let mut builder = crate::Builder::from_config(config);
        builder.set_log_facade_logger();
        let node = builder
            .build_with_store(NodeEntropy::from_seed_bytes([43; 64]), store)
            .unwrap();
        let sink = Arc::new(FailNthSink {
            fail_on_call: std::sync::atomic::AtomicUsize::new(3),
            calls: std::sync::atomic::AtomicUsize::new(0),
            events: Mutex::new(Vec::new()),
            released: Arc::new(Mutex::new(Vec::new())),
        });
        node.set_event_sink(Arc::clone(&sink) as Arc<dyn EventSink>)
            .unwrap();
        let handler = event_handler_for(&node);
        let cp = PublicKey::from_str(
            "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
        )
        .unwrap();
        let wallet_script = node
            .onchain_payment()
            .new_address()
            .unwrap()
            .script_pubkey();

        // Call 1: earlier healthy event in the same batch.
        let healthy = LdkEvent::ChannelReady {
            channel_id: ChannelId([0x60; 32]),
            user_channel_id: 1,
            counterparty_node_id: cp,
            channel_type: lightning_types::features::ChannelTypeFeatures::empty(),
            funding_txo: None,
            user_splice_id: None,
        };
        node.runtime
            .block_on(handler.handle_event(healthy))
            .unwrap();

        // Seed a signed splice round on channel 0x61 so ChannelClosed emits ChannelClosed (call 2)
        // followed by SpliceDiscarded (call 3, which fails transiently).
        let channel_id = ChannelId([0x61; 32]);
        let splice_out = TxOut {
            value: Amount::from_sat(400_000),
            script_pubkey: ScriptBuf::new(),
        };
        let contribution = crate::wallet::test_utils::test_funding_contribution_with_outputs(
            300,
            253,
            std::slice::from_ref(&splice_out),
        )
        .with_user_splice_id(61);
        let tx = Transaction {
            version: Version::TWO,
            lock_time: LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint::new(Txid::from_byte_array([0x61; 32]), 0),
                script_sig: ScriptBuf::new(),
                sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
                witness: Witness::new(),
            }],
            output: vec![
                TxOut {
                    value: Amount::from_sat(50_000),
                    script_pubkey: wallet_script,
                },
                splice_out,
            ],
        };
        let txid = tx.compute_txid();
        let candidates = vec![FundingCandidate {
            txid,
            channels: vec![ChannelFunding {
                counterparty_node_id: cp,
                channel_id,
                purpose: FundingPurpose::Splice,
                contribution: Some(contribution),
            }],
        }];
        node.runtime
            .block_on(node.wallet.record_signed_funding(&tx, &candidates))
            .unwrap();
        node.runtime
            .block_on(node.wallet.record_broadcast_splice_round(channel_id, txid))
            .unwrap();

        let closed = LdkEvent::ChannelClosed {
            channel_id,
            user_channel_id: 2,
            reason: ClosureReason::CounterpartyForceClosed {
                peer_msg: UntrustedString("bye".into()),
            },
            counterparty_node_id: Some(cp),
            channel_capacity_sats: None,
            channel_funding_txo: None,
            last_local_balance_msat: None,
        };
        assert!(node
            .runtime
            .block_on(handler.handle_event(closed.clone()))
            .is_err());

        // Batch drain releases ONLY the earlier healthy event, zero commits from the failed arm.
        handler.drain_pending_batch_commits();
        let released = std::mem::take(&mut *sink.released.lock().expect("lock"));
        assert_eq!(released.len(), 1);
        assert!(matches!(released[0], Event::ChannelReady { .. }));

        // Replay succeeds: both ChannelClosed and SpliceDiscarded commits release once.
        sink.fail_on_call.store(0, Ordering::SeqCst);
        node.runtime.block_on(handler.handle_event(closed)).unwrap();
        handler.drain_pending_batch_commits();
        let released_after = std::mem::take(&mut *sink.released.lock().expect("lock"));
        assert_eq!(released_after.len(), 2);
        assert!(matches!(released_after[0], Event::ChannelClosed { .. }));
        assert!(matches!(released_after[1], Event::SpliceDiscarded { .. }));
    }

    #[test]
    fn concurrent_channel_closed_and_distinct_discard_funding_arms_track_independently() {
        use bitcoin::hashes::Hash as _;
        use bitcoin::transaction::Version;
        use bitcoin::{OutPoint, Sequence, Transaction, TxIn, TxOut, Witness};
        use lightning::chain::chaininterface::{ChannelFunding, FundingPurpose};

        let store = SharedBarrierTestStore::new();
        let (node, handler, sink) = node_and_event_handler_with_store_and_sink(store);
        let cp = PublicKey::from_str(
            "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
        )
        .unwrap();
        let wallet_script = node
            .onchain_payment()
            .new_address()
            .unwrap()
            .script_pubkey();
        let ch_closed = ChannelId([0x71; 32]);
        let ch_discard = ChannelId([0x72; 32]);

        let seed_round = |channel_id: ChannelId, byte: u8, splice_id: u128| {
            let splice_out = TxOut {
                value: Amount::from_sat(300_000),
                script_pubkey: ScriptBuf::new(),
            };
            let contribution = crate::wallet::test_utils::test_funding_contribution_with_outputs(
                300,
                253,
                std::slice::from_ref(&splice_out),
            )
            .with_user_splice_id(splice_id);
            let tx = Transaction {
                version: Version::TWO,
                lock_time: LockTime::ZERO,
                input: vec![TxIn {
                    previous_output: OutPoint::new(Txid::from_byte_array([byte; 32]), 0),
                    script_sig: ScriptBuf::new(),
                    sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
                    witness: Witness::new(),
                }],
                output: vec![
                    TxOut {
                        value: Amount::from_sat(50_000),
                        script_pubkey: wallet_script.clone(),
                    },
                    splice_out,
                ],
            };
            let txid = tx.compute_txid();
            let candidates = vec![FundingCandidate {
                txid,
                channels: vec![ChannelFunding {
                    counterparty_node_id: cp,
                    channel_id,
                    purpose: FundingPurpose::Splice,
                    contribution: Some(contribution),
                }],
            }];
            node.runtime
                .block_on(node.wallet.record_signed_funding(&tx, &candidates))
                .unwrap();
            txid
        };

        let closed_txid = seed_round(ch_closed, 0x81, 81);
        node.runtime
            .block_on(
                node.wallet
                    .record_broadcast_splice_round(ch_closed, closed_txid),
            )
            .unwrap();
        let discard_txid_1 = seed_round(ch_discard, 0x82, 82);
        let discard_txid_2 = Txid::from_byte_array([0x83; 32]);

        let closed_ev = LdkEvent::ChannelClosed {
            channel_id: ch_closed,
            user_channel_id: 1,
            reason: ClosureReason::CounterpartyForceClosed {
                peer_msg: UntrustedString("closed".into()),
            },
            counterparty_node_id: Some(cp),
            channel_capacity_sats: None,
            channel_funding_txo: None,
            last_local_balance_msat: None,
        };
        let discard_1 = LdkEvent::DiscardFunding {
            channel_id: ch_discard,
            funding_info: FundingInfo::OutPoint {
                outpoint: LdkOutPoint {
                    txid: discard_txid_1,
                    index: 0,
                },
            },
        };
        let discard_2 = LdkEvent::DiscardFunding {
            channel_id: ch_discard,
            funding_info: FundingInfo::OutPoint {
                outpoint: LdkOutPoint {
                    txid: discard_txid_2,
                    index: 0,
                },
            },
        };

        // Fail all three transiently in one pass (short-circuiting backoff via stop signal).
        sink.fail_transient.store(true, Ordering::SeqCst);
        let _ = node.background_processor_stop_sender.send(());
        assert!(node
            .runtime
            .block_on(handler.handle_event(closed_ev.clone()))
            .is_err());
        assert!(node
            .runtime
            .block_on(handler.handle_event(discard_1.clone()))
            .is_err());
        assert!(node
            .runtime
            .block_on(handler.handle_event(discard_2.clone()))
            .is_err());

        assert_eq!(handler.arm_retries.lock().expect("lock").len(), 3);
        handler.drain_pending_batch_commits();
        assert!(sink.drain_released_commits().is_empty());

        sink.fail_transient.store(false, Ordering::SeqCst);
        node.runtime
            .block_on(handler.handle_event(closed_ev))
            .unwrap();
        node.runtime
            .block_on(handler.handle_event(discard_1))
            .unwrap();
        node.runtime
            .block_on(handler.handle_event(discard_2))
            .unwrap();
        assert!(handler.arm_retries.lock().expect("lock").is_empty());

        handler.drain_pending_batch_commits();
        let released = sink.drain_released_commits();
        assert_eq!(released.len(), 4);
        assert!(released.iter().any(
            |e| matches!(e, Event::ChannelClosed { channel_id, .. } if *channel_id == ch_closed)
        ));
        assert!(released.iter().any(|e| matches!(
            e,
            Event::SpliceDiscarded {
                user_splice_id: Some(UserSpliceId(81)),
                ..
            }
        )));
        assert_eq!(
            released
                .iter()
                .filter(|e| matches!(
                    e,
                    Event::SpliceDiscarded {
                        user_splice_id: Some(UserSpliceId(82)),
                        ..
                    }
                ))
                .count(),
            2
        );
    }

    #[test]
    fn post_sink_payment_claimed_store_failure_backs_off_and_wakes_on_stop() {
        use bitcoin::hashes::sha256::Hash as Sha256;
        use bitcoin::hashes::Hash;

        let store = SharedBarrierTestStore::new();
        let (node, handler, sink) = node_and_event_handler_with_store_and_sink(store.clone());

        let preimage = PaymentPreimage([0xf1; 32]);
        let hash = PaymentHash(Sha256::hash(&preimage.0).to_byte_array());
        let secret = PaymentSecret([0xf2; 32]);
        let payment_id = PaymentId([0xf3; 32]);
        let amount_msat = 80_000;

        node.runtime
            .block_on(node.payment_store.insert(PaymentDetails::new(
                payment_id,
                PaymentKind::Bolt11 {
                    hash,
                    preimage: Some(preimage),
                    secret: Some(secret),
                    counterparty_skimmed_fee_msat: None,
                },
                Some(amount_msat),
                None,
                PaymentDirection::Inbound,
                PaymentStatus::Pending,
            )))
            .unwrap();

        // Fail post-sink payment_store updates transiently while EventSink::on_event succeeds.
        store.fail_payment_writes.store(true, Ordering::SeqCst);
        let ev = bolt11_claimed_event(payment_id, hash, Some(preimage), secret, amount_msat);

        let start = std::time::Instant::now();
        let err = node.runtime.block_on(handler.handle_event(ev.clone()));
        assert!(err.is_err());
        assert!(
            start.elapsed() >= Duration::from_millis(200),
            "post-sink store failure must back off instead of busy-spinning, took {:?}",
            start.elapsed()
        );
        assert_eq!(sink.events.lock().expect("lock").len(), 1);

        // Next failure would sleep 500 ms unless processor_stop wakes it promptly.
        let stop_sender = node.background_processor_stop_sender.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            let _ = stop_sender.send(());
        });
        let start_stop = std::time::Instant::now();
        let err2 = node.runtime.block_on(handler.handle_event(ev.clone()));
        assert!(err2.is_err());
        assert!(
            start_stop.elapsed() < Duration::from_millis(350),
            "post-sink backoff must wake on processor_stop, took {:?}",
            start_stop.elapsed()
        );

        // Once the store recovers, replay finishes without re-calling EventSink::on_event.
        store.fail_payment_writes.store(false, Ordering::SeqCst);
        node.runtime.block_on(handler.handle_event(ev)).unwrap();
        assert_eq!(sink.events.lock().expect("lock").len(), 1);
        assert!(node.is_claim_committed(hash, payment_id).unwrap());
    }

    #[test]
    fn channel_close_commit_state_tracks_replays_and_unhandled_closes() {
        let state = ChannelCloseCommitState::new();
        let ch = ChannelId([0xaa; 32]);
        let cp = PublicKey::from_str(
            "0279be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798",
        )
        .unwrap();
        let tracked_event = LdkEvent::ChannelReady {
            channel_id: ch,
            user_channel_id: 1,
            counterparty_node_id: cp,
            channel_type: lightning_types::features::ChannelTypeFeatures::empty(),
            funding_txo: None,
            user_splice_id: None,
        };

        assert!(!state.is_committed(ch));

        // A tracked replay followed by multiple sleeper drain marks keeps the gate closed.
        state.record_replayed_event(tracked_event.clone());
        state.mark_event_batch_drained();
        state.mark_event_batch_drained();
        assert!(!state.is_committed(ch));

        // Excluded chain-monitor events never pin the startup gate once tracked replays clear.
        let spendable = LdkEvent::SpendableOutputs {
            outputs: Vec::new(),
            channel_id: Some(ch),
            counterparty_node_id: Some(cp),
        };
        let bump = LdkEvent::BumpTransaction(BumpTransactionEvent::HTLCResolution {
            channel_id: ch,
            counterparty_node_id: cp,
            claim_id: lightning::chain::ClaimId([0xbb; 32]),
            target_feerate_sat_per_1000_weight: 500,
            htlc_descriptors: Vec::new(),
            tx_lock_time: LockTime::ZERO,
        });
        state.record_replayed_event(spendable);
        state.record_replayed_event(bump);

        // Clearing the tracked replay and draining a clean batch opens the startup gate.
        state.clear_replayed_event(&tracked_event);
        state.mark_event_batch_drained();
        assert!(state.is_committed(ch));

        // A ChannelClosed stays uncommitted while Unhandled, even across a completed CM persist.
        state.mark_channel_closed_unhandled(ch);
        assert!(!state.is_committed(ch));
        let persist_while_unhandled = state.begin_cm_persist();
        state.finish_cm_persist(persist_while_unhandled);
        assert!(!state.is_committed(ch));

        // A persist begun before record_channel_closed cannot commit the close.
        let stale_persist = state.begin_cm_persist();
        state.record_channel_closed(ch);
        state.finish_cm_persist(stale_persist);
        assert!(!state.is_committed(ch));

        // A failed persist (begin without finish) leaves the close uncommitted.
        let _failed_persist = state.begin_cm_persist();
        assert!(!state.is_committed(ch));

        // A persist begun and finished after record_channel_closed commits the close.
        let committing_persist = state.begin_cm_persist();
        assert!(!state.is_committed(ch));
        state.finish_cm_persist(committing_persist);
        assert!(state.is_committed(ch));
    }

    #[test]
    fn inbound_identity_isolation_refuses_second_id_and_preserves_first_claim() {
        use crate::payment::migration::PaymentHashEntry;
        use bitcoin::hashes::sha256::Hash as Sha256;
        use bitcoin::hashes::Hash;

        let store = SharedBarrierTestStore::new();
        let (node, event_handler) = node_and_event_handler_with_store(store.clone());

        let preimage = PaymentPreimage([0x91; 32]);
        let hash = PaymentHash(Sha256::hash(&preimage.0).to_byte_array());
        let secret = PaymentSecret([0x92; 32]);
        let id_1 = PaymentId([0xa1; 32]);
        let id_2 = PaymentId([0xa2; 32]);

        node.runtime
            .block_on(event_handler.handle_event(bolt11_claimable_event(
                id_1,
                hash,
                Some(preimage),
                secret,
                100_000,
                None,
                0,
            )))
            .unwrap();
        node.runtime
            .block_on(event_handler.handle_event(bolt11_claimed_event(
                id_1,
                hash,
                Some(preimage),
                secret,
                100_000,
            )))
            .unwrap();

        let id_1_key = hex_utils::to_string(&id_1.0);
        let hash_key = hex_utils::to_string(&hash.0);
        let id_1_bytes_before = node
            .runtime
            .block_on(KVStore::read(
                &store,
                crate::io::LIGHTNING_PAYMENT_PERSISTENCE_PRIMARY_NAMESPACE,
                crate::io::LIGHTNING_PAYMENT_PERSISTENCE_SECONDARY_NAMESPACE,
                &id_1_key,
            ))
            .unwrap();
        let index_bytes = node
            .runtime
            .block_on(KVStore::read(
                &store,
                crate::io::PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE,
                crate::io::PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE,
                &hash_key,
            ))
            .unwrap();
        assert_eq!(
            PaymentHashEntry::decode(&index_bytes).unwrap(),
            PaymentHashEntry {
                inbound: Some(id_1),
                outbound: None,
            }
        );

        // Second PaymentClaimable with distinct id_2 and over-limit skim is refused without
        // touching id_1 or treating id_2 as committed.
        node.runtime
            .block_on(event_handler.handle_event(bolt11_claimable_event(
                id_2,
                hash,
                Some(preimage),
                secret,
                100_000,
                None,
                500,
            )))
            .unwrap();
        assert_eq!(
            event_handler.receive_failures.lock().unwrap().remove(&hash),
            Some(PaymentReceiveFailureReason::UnexpectedSkimmedFee {
                counterparty_skimmed_fee_msat: 500,
            })
        );
        let id_1_bytes_after = node
            .runtime
            .block_on(KVStore::read(
                &store,
                crate::io::LIGHTNING_PAYMENT_PERSISTENCE_PRIMARY_NAMESPACE,
                crate::io::LIGHTNING_PAYMENT_PERSISTENCE_SECONDARY_NAMESPACE,
                &id_1_key,
            ))
            .unwrap();
        assert_eq!(id_1_bytes_after, id_1_bytes_before);
        assert!(node.is_claim_committed(hash, id_1).unwrap());
        assert!(!node.is_claim_committed(hash, id_2).unwrap());
    }

    #[test]
    fn circular_payment_checks_active_outbound_allows_failed_and_preserves_reclaim() {
        use crate::payment::migration::PaymentHashEntry;
        use bitcoin::hashes::sha256::Hash as Sha256;
        use bitcoin::hashes::Hash;

        let store = SharedBarrierTestStore::new();
        let (node, event_handler) = node_and_event_handler_with_store(store.clone());

        let seed_outbound =
            |out_id: PaymentId, hash: PaymentHash, kind: PaymentKind, status: PaymentStatus| {
                let details = PaymentDetails::new(
                    out_id,
                    kind,
                    Some(50_000),
                    None,
                    PaymentDirection::Outbound,
                    status,
                );
                node.runtime
                    .block_on(node.payment_store.insert(details))
                    .unwrap();
                let entry = PaymentHashEntry {
                    inbound: None,
                    outbound: Some(out_id),
                };
                node.runtime
                    .block_on(KVStore::write(
                        &store,
                        crate::io::PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE,
                        crate::io::PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE,
                        &hex_utils::to_string(&hash.0),
                        entry.encode().unwrap(),
                    ))
                    .unwrap();
            };

        // 1. Pending BOLT11 outbound refuses PaymentClaimable as CircularPayment.
        let p1 = PaymentPreimage([0xb1; 32]);
        let h1 = PaymentHash(Sha256::hash(&p1.0).to_byte_array());
        seed_outbound(
            PaymentId(h1.0),
            h1,
            PaymentKind::Bolt11 {
                hash: h1,
                preimage: None,
                secret: None,
                counterparty_skimmed_fee_msat: None,
            },
            PaymentStatus::Pending,
        );
        node.runtime
            .block_on(event_handler.handle_event(bolt11_claimable_event(
                PaymentId([0xc1; 32]),
                h1,
                Some(p1),
                PaymentSecret([0xd1; 32]),
                50_000,
                None,
                0,
            )))
            .unwrap();
        assert_eq!(
            event_handler.receive_failures.lock().unwrap().remove(&h1),
            Some(PaymentReceiveFailureReason::CircularPayment)
        );
        assert!(node.payment(&PaymentId([0xc1; 32])).unwrap().is_none());

        // 2. Succeeded BOLT12 outbound with arbitrary PaymentId refuses CircularPayment.
        let p2 = PaymentPreimage([0xb2; 32]);
        let h2 = PaymentHash(Sha256::hash(&p2.0).to_byte_array());
        let out_b12 = PaymentId([0xe2; 32]);
        seed_outbound(
            out_b12,
            h2,
            PaymentKind::Bolt12Offer {
                hash: Some(h2),
                preimage: Some(p2),
                secret: None,
                offer_id: lightning::offers::offer::OfferId([0x22; 32]),
                payer_note: None,
                quantity: None,
                counterparty_skimmed_fee_msat: None,
            },
            PaymentStatus::Succeeded,
        );
        node.runtime
            .block_on(event_handler.handle_event(bolt11_claimable_event(
                PaymentId([0xc2; 32]),
                h2,
                Some(p2),
                PaymentSecret([0xd2; 32]),
                50_000,
                None,
                0,
            )))
            .unwrap();
        assert_eq!(
            event_handler.receive_failures.lock().unwrap().remove(&h2),
            Some(PaymentReceiveFailureReason::CircularPayment)
        );

        // 3. Failed outbound allows modern event_payment_id claim and keeps entry.outbound.
        let p3 = PaymentPreimage([0xb3; 32]);
        let h3 = PaymentHash(Sha256::hash(&p3.0).to_byte_array());
        let out_failed = PaymentId(h3.0);
        let in_id_3 = PaymentId([0xc3; 32]);
        seed_outbound(
            out_failed,
            h3,
            PaymentKind::Bolt11 {
                hash: h3,
                preimage: None,
                secret: None,
                counterparty_skimmed_fee_msat: None,
            },
            PaymentStatus::Failed,
        );
        node.runtime
            .block_on(event_handler.handle_event(bolt11_claimable_event(
                in_id_3,
                h3,
                Some(p3),
                PaymentSecret([0xd3; 32]),
                50_000,
                None,
                0,
            )))
            .unwrap();
        assert_eq!(
            event_handler.receive_failures.lock().unwrap().remove(&h3),
            None
        );
        assert_eq!(
            node.payment(&in_id_3).unwrap().unwrap().direction,
            PaymentDirection::Inbound
        );
        let entry_3 = PaymentHashEntry::decode(
            &node
                .runtime
                .block_on(KVStore::read(
                    &store,
                    crate::io::PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE,
                    crate::io::PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE,
                    &hex_utils::to_string(&h3.0),
                ))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            entry_3,
            PaymentHashEntry {
                inbound: Some(in_id_3),
                outbound: Some(out_failed),
            }
        );

        // 4. Legacy event_payment_id == None colliding with Failed outbound at PaymentId(hash.0)
        //    refuses CircularPayment and never overwrites the outbound record.
        let p4 = PaymentPreimage([0xb4; 32]);
        let h4 = PaymentHash(Sha256::hash(&p4.0).to_byte_array());
        seed_outbound(
            PaymentId(h4.0),
            h4,
            PaymentKind::Bolt11 {
                hash: h4,
                preimage: None,
                secret: None,
                counterparty_skimmed_fee_msat: None,
            },
            PaymentStatus::Failed,
        );
        let mut legacy_ev = bolt11_claimable_event(
            PaymentId([0; 32]),
            h4,
            Some(p4),
            PaymentSecret([0xd4; 32]),
            50_000,
            None,
            0,
        );
        if let LdkEvent::PaymentClaimable { payment_id, .. } = &mut legacy_ev {
            *payment_id = None;
        }
        node.runtime
            .block_on(event_handler.handle_event(legacy_ev))
            .unwrap();
        assert_eq!(
            event_handler.receive_failures.lock().unwrap().remove(&h4),
            Some(PaymentReceiveFailureReason::CircularPayment)
        );
        assert_eq!(
            node.payment(&PaymentId(h4.0)).unwrap().unwrap().direction,
            PaymentDirection::Outbound
        );

        // 5. Re-claim exemption: existing Succeeded inbound at event_payment_id still re-claims
        //    even if an active outbound exists for the same hash.
        let p5 = PaymentPreimage([0xb5; 32]);
        let h5 = PaymentHash(Sha256::hash(&p5.0).to_byte_array());
        let in_id_5 = PaymentId([0xc5; 32]);
        let out_id_5 = PaymentId([0xe5; 32]);
        node.runtime
            .block_on(node.payment_store.insert(PaymentDetails::new(
                in_id_5,
                PaymentKind::Bolt11 {
                    hash: h5,
                    preimage: Some(p5),
                    secret: Some(PaymentSecret([0xd5; 32])),
                    counterparty_skimmed_fee_msat: None,
                },
                Some(50_000),
                None,
                PaymentDirection::Inbound,
                PaymentStatus::Succeeded,
            )))
            .unwrap();
        seed_outbound(
            out_id_5,
            h5,
            PaymentKind::Bolt11 {
                hash: h5,
                preimage: None,
                secret: None,
                counterparty_skimmed_fee_msat: None,
            },
            PaymentStatus::Pending,
        );
        node.runtime
            .block_on(event_handler.handle_event(bolt11_claimable_event(
                in_id_5,
                h5,
                Some(p5),
                PaymentSecret([0xd5; 32]),
                50_000,
                None,
                0,
            )))
            .unwrap();
        assert_eq!(
            event_handler.receive_failures.lock().unwrap().remove(&h5),
            None
        );

        // A replay of a claim whose own record is still Pending is exempt the same way.
        let p7 = PaymentPreimage([0xb7; 32]);
        let h7 = PaymentHash(Sha256::hash(&p7.0).to_byte_array());
        let in_id_7 = PaymentId([0xc7; 32]);
        node.runtime
            .block_on(node.payment_store.insert(PaymentDetails::new(
                in_id_7,
                PaymentKind::Bolt11 {
                    hash: h7,
                    preimage: Some(p7),
                    secret: Some(PaymentSecret([0xd7; 32])),
                    counterparty_skimmed_fee_msat: None,
                },
                Some(50_000),
                None,
                PaymentDirection::Inbound,
                PaymentStatus::Pending,
            )))
            .unwrap();
        seed_outbound(
            PaymentId(h7.0),
            h7,
            PaymentKind::Bolt11 {
                hash: h7,
                preimage: None,
                secret: None,
                counterparty_skimmed_fee_msat: None,
            },
            PaymentStatus::Pending,
        );
        node.runtime
            .block_on(event_handler.handle_event(bolt11_claimable_event(
                in_id_7,
                h7,
                Some(p7),
                PaymentSecret([0xd7; 32]),
                50_000,
                None,
                0,
            )))
            .unwrap();
        assert_eq!(
            event_handler.receive_failures.lock().unwrap().remove(&h7),
            None
        );

        // 6. Manual-claim (preimage: None) refuses CircularPayment when active outbound exists.
        let p6 = PaymentPreimage([0xb6; 32]);
        let h6 = PaymentHash(Sha256::hash(&p6.0).to_byte_array());
        let in_id_6 = PaymentId([0xc6; 32]);
        node.runtime
            .block_on(node.payment_store.insert(PaymentDetails::new(
                in_id_6,
                PaymentKind::Bolt11 {
                    hash: h6,
                    preimage: None,
                    secret: Some(PaymentSecret([0xd6; 32])),
                    counterparty_skimmed_fee_msat: None,
                },
                Some(50_000),
                None,
                PaymentDirection::Inbound,
                PaymentStatus::Pending,
            )))
            .unwrap();
        seed_outbound(
            PaymentId(h6.0),
            h6,
            PaymentKind::Bolt11 {
                hash: h6,
                preimage: None,
                secret: None,
                counterparty_skimmed_fee_msat: None,
            },
            PaymentStatus::Pending,
        );
        node.runtime
            .block_on(event_handler.handle_event(bolt11_claimable_event(
                in_id_6,
                h6,
                None,
                PaymentSecret([0xd6; 32]),
                50_000,
                None,
                0,
            )))
            .unwrap();
        assert_eq!(
            event_handler.receive_failures.lock().unwrap().remove(&h6),
            Some(PaymentReceiveFailureReason::CircularPayment)
        );
        *node.is_running.write().expect("lock") = true;
        assert_eq!(
            node.bolt11_payment().claim_for_id(in_id_6, p6),
            Err(Error::DuplicatePayment)
        );
        *node.is_running.write().expect("lock") = false;
    }

    #[test]
    fn a_claim_is_held_while_the_index_names_the_send_of_another_hash() {
        use crate::payment::migration::PaymentHashEntry;
        use bitcoin::hashes::sha256::Hash as Sha256;
        use bitcoin::hashes::Hash;

        let store = SharedBarrierTestStore::new();
        let (node, event_handler) = node_and_event_handler_with_store(store.clone());
        let preimage = PaymentPreimage([0xa1; 32]);
        let hash = PaymentHash(Sha256::hash(&preimage.0).to_byte_array());
        let (in_id, stray) = (PaymentId([0xa2; 32]), PaymentId([0xa3; 32]));
        let bolt11 = |hash| PaymentKind::Bolt11 {
            hash,
            preimage: None,
            secret: Some(PaymentSecret([0xa4; 32])),
            counterparty_skimmed_fee_msat: None,
        };
        // Failed, so that only the hash it is of can hold the claim.
        for (id, hash, direction, status) in [
            (
                stray,
                PaymentHash([0xa5; 32]),
                PaymentDirection::Outbound,
                PaymentStatus::Failed,
            ),
            (
                in_id,
                hash,
                PaymentDirection::Inbound,
                PaymentStatus::Pending,
            ),
        ] {
            let details =
                PaymentDetails::new(id, bolt11(hash), Some(50_000), None, direction, status);
            node.runtime
                .block_on(node.payment_store.insert(details))
                .unwrap();
        }
        let entry = PaymentHashEntry {
            inbound: None,
            outbound: Some(stray),
        };
        node.runtime
            .block_on(KVStore::write(
                &store,
                crate::io::PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE,
                crate::io::PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE,
                &hex_utils::to_string(&hash.0),
                entry.encode().unwrap(),
            ))
            .unwrap();
        let _ = node.channel_manager.get_and_clear_needs_persistence();

        // A new payment's claim, and the arrival of one that is claimed by hand.
        for (id, known_preimage) in [(PaymentId([0xa6; 32]), Some(preimage)), (in_id, None)] {
            let handled =
                node.runtime
                    .block_on(event_handler.handle_event(bolt11_claimable_event(
                        id,
                        hash,
                        known_preimage,
                        PaymentSecret([0xa4; 32]),
                        50_000,
                        None,
                        0,
                    )));
            assert!(matches!(handled, Err(ReplayEvent())));
        }
        assert!(event_handler.receive_failures.lock().unwrap().is_empty());

        *node.is_running.write().expect("lock") = true;
        assert_eq!(
            node.bolt11_payment().claim_for_id(in_id, preimage),
            Err(Error::CorruptPaymentRecord)
        );
        *node.is_running.write().expect("lock") = false;
        assert!(!node.channel_manager.get_and_clear_needs_persistence());
    }

    #[test]
    fn remove_payment_clears_only_removed_direction_in_hash_index() {
        use crate::payment::migration::PaymentHashEntry;
        use bitcoin::hashes::sha256::Hash as Sha256;
        use bitcoin::hashes::Hash;

        let store = SharedBarrierTestStore::new();
        let (node, _event_handler) = node_and_event_handler_with_store(store.clone());

        let preimage = PaymentPreimage([0xf1; 32]);
        let hash = PaymentHash(Sha256::hash(&preimage.0).to_byte_array());
        let in_id = PaymentId([0xf2; 32]);
        let out_id = PaymentId(hash.0);

        let in_details = PaymentDetails::new(
            in_id,
            PaymentKind::Bolt11 {
                hash,
                preimage: Some(preimage),
                secret: Some(PaymentSecret([0xf3; 32])),
                counterparty_skimmed_fee_msat: None,
            },
            Some(20_000),
            None,
            PaymentDirection::Inbound,
            PaymentStatus::Succeeded,
        );
        let out_details = PaymentDetails::new(
            out_id,
            PaymentKind::Bolt11 {
                hash,
                preimage: None,
                secret: None,
                counterparty_skimmed_fee_msat: None,
            },
            Some(20_000),
            None,
            PaymentDirection::Outbound,
            PaymentStatus::Failed,
        );
        let out_stored = StoredPaymentDetails::new_attempt(out_details, 1);

        node.runtime
            .block_on(node.payment_store.insert(in_details))
            .unwrap();
        node.runtime
            .block_on(KVStore::write(
                &store,
                crate::io::LIGHTNING_PAYMENT_PERSISTENCE_PRIMARY_NAMESPACE,
                crate::io::LIGHTNING_PAYMENT_PERSISTENCE_SECONDARY_NAMESPACE,
                &hex_utils::to_string(&out_id.0),
                out_stored.encode(),
            ))
            .unwrap();
        let initial_entry = PaymentHashEntry {
            inbound: Some(in_id),
            outbound: Some(out_id),
        };
        node.runtime
            .block_on(KVStore::write(
                &store,
                crate::io::PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE,
                crate::io::PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE,
                &hex_utils::to_string(&hash.0),
                initial_entry.encode().unwrap(),
            ))
            .unwrap();

        // Removing inbound removes only tender/payments/<in_id> and clears entry.inbound.
        node.remove_payment(&in_id).unwrap();
        assert!(node.payment(&in_id).unwrap().is_none());
        let after_in = PaymentHashEntry::decode(
            &node
                .runtime
                .block_on(KVStore::read(
                    &store,
                    crate::io::PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE,
                    crate::io::PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE,
                    &hex_utils::to_string(&hash.0),
                ))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            after_in,
            PaymentHashEntry {
                inbound: None,
                outbound: Some(out_id),
            }
        );
        assert!(node.payment_by_hash(&hash).unwrap().outbound.is_some());

        // Removing outbound writes tombstone, deletes payment, and removes empty hash key.
        node.remove_payment(&out_id).unwrap();
        assert!(node.payment(&out_id).unwrap().is_none());
        let hash_err = node
            .runtime
            .block_on(KVStore::read(
                &store,
                crate::io::PAYMENT_HASH_INDEX_PRIMARY_NAMESPACE,
                crate::io::PAYMENT_HASH_INDEX_SECONDARY_NAMESPACE,
                &hex_utils::to_string(&hash.0),
            ))
            .unwrap_err();
        assert_eq!(hash_err.kind(), lightning::io::ErrorKind::NotFound);
        let tombstone_bytes = node
            .runtime
            .block_on(KVStore::read(
                &store,
                crate::payment::tombstone::OUTBOUND_TOMBSTONES_PRIMARY_NAMESPACE,
                "",
                &hex_utils::to_string(&out_id.0),
            ))
            .unwrap();
        assert!(!tombstone_bytes.is_empty());
        assert_eq!(
            node.payment_by_hash(&hash).unwrap(),
            crate::payment::PaymentHashLookup {
                has_inbound: false,
                outbound: None,
            }
        );
    }
}
