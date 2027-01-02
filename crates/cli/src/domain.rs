//! Spec 01, The API: the CLI's valid-only domain types, converted from `tender_api` wire structs
//! at the HTTP/SSE boundary so invalid combinations never reach logic or rendering.

use std::fmt::{self, Write as _};
use std::num::NonZeroU32;
use std::str::FromStr;
use std::time::Duration;

use tender_api::time::{NotRfc3339, parse_rfc3339};
use tender_api::{
    self as wire, EVENT_CHANNEL_CLOSED, EVENT_INVOICE_EXPIRED, EVENT_INVOICE_PAID,
    EVENT_INVOICE_PAYMENT_FAILED, EVENT_LAGGED, EVENT_ONCHAIN_PAYMENT_BUMP_FAILED,
    EVENT_ONCHAIN_PAYMENT_CONFIRMED, EVENT_ONCHAIN_PAYMENT_CONFIRMING,
    EVENT_ONCHAIN_PAYMENT_CONFLICTED, EVENT_ONCHAIN_PAYMENT_FAILED, EVENT_PAYMENT_FAILED,
    EVENT_PAYMENT_SUCCEEDED, MsatString,
};
use tender_core::activity::{ActivityId, ActivityIdError, SignedMsat};
use tender_core::amount::{Msat, Sat};
use tender_core::balance::{CloseFundingNeeded, PendingPart, SignedSplice};
use tender_core::closing::{ClosingHold, MaxSweepFeeShare, Unlocks};
use tender_core::fee_limit::MaxRoutingFee;
use tender_core::fee_rate::{MaxSpliceInFeeRate, MaxSweepFeeRate, SatPerKvb, SatPerVb};
use tender_core::invoice::Paid;
use tender_core::lnurl::LnurlTarget;
use tender_core::onchain_send::FeeSelection;
use tender_core::splice_in::MaxSpliceInFeeShare;

/// A response or event that parsed as JSON but broke the API's invariants.
#[derive(Debug, Eq, PartialEq, thiserror::Error)]
pub enum InvalidResponse {
    #[error("activity entry {id} carries a failure but is not a failed send")]
    ActivityFailureNotFailed { id: ActivityId },
    #[error("an entry's id is not an activity id")]
    ActivityId(#[source] ActivityIdError),
    #[error("{field} is {amount}, not a whole number of satoshis")]
    AmountNotWholeSats { field: &'static str, amount: Msat },
    #[error("channel close {id} carries {field}, which its closing type and state rule out")]
    CloseFieldRuledOut { id: ActivityId, field: &'static str },
    #[error("close_needs_coins.{field} is {amount}, not a whole number of satoshis")]
    CloseFundingNotWholeSats { field: &'static str, amount: Msat },
    #[error("channel {channel_id} reports {confirmations} confirmations with no funding output")]
    ConfirmationsWithoutFunding {
        channel_id: String,
        confirmations: u32,
    },
    #[error("the daemon returned an empty address")]
    EmptyAddress,
    #[error("a failure object has an empty reason")]
    EmptyFailureReason,
    #[error("the daemon returned an empty {field}")]
    EmptyField { field: &'static str },
    #[error("the daemon returned an empty node ID")]
    EmptyNodeId,
    #[error("pending closing part has an empty channel ID")]
    EmptyPendingChannelId,
    #[error("pending outgoing part has an empty payment hash")]
    EmptyPendingPaymentHash,
    #[error("pending {reason} part has an empty txid")]
    EmptyPendingTxid { reason: &'static str },
    #[error("invoice {payment_hash} is {state} yet carries a failure")]
    EndedInvoiceWithFailure {
        payment_hash: String,
        state: &'static str,
    },
    #[error("event {kind} for {path} is missing its channel or closing type")]
    EventMissingClose { kind: &'static str, path: String },
    #[error("event {kind} for {path} is missing its failure object")]
    EventMissingFailure { kind: &'static str, path: String },
    #[error("event {kind} for {path} carries an unexpected bump_id")]
    EventWithUnexpectedBumpId { kind: &'static str, path: String },
    #[error("event {kind} for {path} carries an unexpected channel close")]
    EventWithUnexpectedClose { kind: &'static str, path: String },
    #[error("event {kind} for {path} carries an unexpected failure")]
    EventWithUnexpectedFailure { kind: &'static str, path: String },
    #[error("event {kind} for {path} carries an unexpected held part")]
    EventWithUnexpectedHeld { kind: &'static str, path: String },
    #[error("pending closing part has estimate ({estimate}) not above limit ({limit})")]
    FeeEstimateNotOverLimit { estimate: SatPerVb, limit: SatPerVb },
    #[error("channel {channel_id} names a funding txid or vout without the other")]
    HalfAFunding { channel_id: String },
    #[error("pending splicing part names a txid or confirmations without the other")]
    HalfSignedSplice,
    #[error("bump_id {value:?} is not 32 lowercase hex digits")]
    InvalidBumpId { value: String },
    #[error("pending {reason} part has zero {field}")]
    InvalidFeeRate {
        field: &'static str,
        reason: &'static str,
    },
    #[error("pending fee_over_share part has max_share_percent {percent} outside 1..=99")]
    InvalidFeeShare { percent: u8 },
    #[error("invoice entry path {path:?} is not the path of invoice {payment_hash:?}")]
    InvoicePath {
        path: String,
        payment_hash: Option<String>,
    },
    #[error("pending closing part has both unlock_height ({unlock_height}) and a sweep hold")]
    LockedClosingWithHold { unlock_height: u32 },
    #[error("invoice {payment_hash} names an LSP fee of {lsp_fee}, not below its amount {amount}")]
    LspFeeNotBelowAmount {
        payment_hash: String,
        lsp_fee: Msat,
        amount: Msat,
    },
    #[error("invoice {payment_hash} was made {state}, not open")]
    MadeEnded {
        payment_hash: String,
        state: &'static str,
    },
    #[error("invoice {payment_hash} was made without amount_msat")]
    MadeWithoutAmount { payment_hash: String },
    #[error("invoice {payment_hash} was made without lsp_fee_msat")]
    NoLspFee { payment_hash: String },
    #[error("payment {payment_hash} is {state} yet carries a failure")]
    NonFailedPaymentWithFailure {
        payment_hash: String,
        state: &'static str,
    },
    #[error("the daemon's invoice holds a character no invoice has")]
    NotAnInvoice,
    #[error("{field} {value:?} is not 64 lowercase hex digits")]
    NotHex32 { field: &'static str, value: String },
    #[error("on-chain payment {id} is {state} with {confirmations} confirmations, expected 0")]
    OnchainConfirmationsNonZero {
        id: String,
        state: &'static str,
        confirmations: u32,
    },
    #[error("on-chain payment {id} is confirmed with zero confirmations")]
    OnchainConfirmedZeroConfirmations { id: String },
    #[error("on-chain payment {id} has an empty address")]
    OnchainEmptyAddress { id: String },
    #[error("on-chain payment {id} is failed without a failure object")]
    OnchainFailedMissingFailure { id: String },
    #[error("on-chain payment has invalid id {id:?}")]
    OnchainInvalidId { id: String },
    #[error("on-chain payment {id} has zero {field}")]
    OnchainInvalidRate { id: String, field: &'static str },
    #[error("on-chain payment {id} is {state} yet carries a failure")]
    OnchainNonFailedWithFailure { id: String, state: &'static str },
    #[error("on-chain payment {id} is {state} without confirmations")]
    OnchainSignedMissingConfirmations { id: String, state: &'static str },
    #[error("on-chain payment {id} is {state} without a fee_msat field")]
    OnchainSignedMissingFee { id: String, state: &'static str },
    #[error("on-chain payment {id} is {state} without a non-empty txid")]
    OnchainSignedMissingTxid { id: String, state: &'static str },
    #[error("on-chain payment {id} is {state} yet carries a bump_id")]
    OnchainUnsignedWithBumpId { id: String, state: &'static str },
    #[error("on-chain payment {id} is {state} yet carries signed fields")]
    OnchainUnsignedWithSignedFields { id: String, state: &'static str },
    #[error("invoice {payment_hash} is paid without received_msat and withheld_msat")]
    PaidMissingAmounts { payment_hash: String },
    #[error(
        "balance pending_msat ({pending}) does not equal the sum of its pending parts \
         ({parts_sum_msat} msat)"
    )]
    PendingSumMismatch { parts_sum_msat: u128, pending: Msat },
    #[error("failure {reason:?} names quoted_msat ({quoted}) without withheld_msat")]
    QuotedWithoutWithheld { reason: String, quoted: Msat },
    #[error("payment {payment_hash} succeeded without a fee_msat field")]
    SucceededMissingFee { payment_hash: String },
    #[error("balance synced_at is not an RFC 3339 UTC timestamp")]
    SyncedAt(#[source] NotRfc3339),
    #[error("{field} is not an RFC 3339 UTC timestamp")]
    Time {
        field: &'static str,
        #[source]
        source: NotRfc3339,
    },
    #[error("invoice {payment_hash} is {state} yet carries received or withheld amounts")]
    UnpaidWithAmounts {
        payment_hash: String,
        state: &'static str,
    },
    #[error("payment {payment_hash} is {state} yet carries a fee_msat field")]
    UnsucceededWithFee {
        payment_hash: String,
        state: &'static str,
    },
}

/// A payment hash as the API writes it: 64 lowercase hex digits.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PaymentHash(String);

/// Text that is not 64 lowercase hex digits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NotPaymentHash;

impl FromStr for PaymentHash {
    type Err = NotPaymentHash;

    fn from_str(text: &str) -> Result<Self, NotPaymentHash> {
        tender_api::hex::bytes32(text)
            .map(|_| Self(text.to_string()))
            .ok_or(NotPaymentHash)
    }
}

impl fmt::Display for PaymentHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// An on-chain payment id as the API writes it: 64 lowercase hex digits.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OnchainSendId(String);

/// Text that is not 64 lowercase hex digits.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("expected 64 lowercase hex characters")]
pub struct NotOnchainSendId;

impl OnchainSendId {
    /// Generates a new random 32-byte id from OS entropy.
    pub fn random() -> Result<Self, getrandom::Error> {
        let mut bytes = [0_u8; 32];
        getrandom::fill(&mut bytes)?;
        let hex = bytes
            .iter()
            .fold(String::with_capacity(64), |mut hex, byte| {
                let _ = write!(hex, "{byte:02x}");
                hex
            });
        Ok(Self(hex))
    }
}

impl FromStr for OnchainSendId {
    type Err = NotOnchainSendId;

    fn from_str(text: &str) -> Result<Self, NotOnchainSendId> {
        tender_api::hex::bytes32(text)
            .map(|_| Self(text.to_string()))
            .ok_or(NotOnchainSendId)
    }
}

impl fmt::Display for OnchainSendId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A splice fee bump's id as the API writes it: 32 lowercase hex digits.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BumpId(String);

impl BumpId {
    fn read(value: String) -> Result<Self, InvalidResponse> {
        let hex = |byte: u8| matches!(byte, b'0'..=b'9' | b'a'..=b'f');
        if value.len() == 32 && value.bytes().all(hex) {
            Ok(Self(value))
        } else {
            Err(InvalidResponse::InvalidBumpId { value })
        }
    }
}

/// What amount a Lightning or on-chain send asks for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SendAmount {
    All,
    Exact(Msat),
}

/// Outgoing on-chain send parameters.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OnchainPaymentRequest {
    pub id: OnchainSendId,
    pub address: String,
    pub amount: SendAmount,
    /// `None` leaves the daemon's default.
    pub fee: Option<FeeSelection>,
    pub send_anyway: bool,
}

impl fmt::Display for OnchainPaymentRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.amount {
            SendAmount::All => write!(f, "pay {} all (id {})", self.address, self.id),
            SendAmount::Exact(amount) => {
                write!(f, "pay {} {amount} (id {})", self.address, self.id)
            }
        }
    }
}

/// An optional amount as the CLI renders it.
pub fn shown(amount: Option<Msat>) -> String {
    amount.map_or_else(|| "unknown".to_string(), |amount| amount.to_string())
}

/// Outgoing invoice creation parameters.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InvoiceRequest {
    pub amount: Msat,
    pub description: String,
    pub expiry_secs: Option<u32>,
}

impl fmt::Display for InvoiceRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "receive {}", self.amount)?;
        if let Some(expiry) = self.expiry_secs {
            write!(f, " (expiry {expiry}s)")?;
        }
        Ok(())
    }
}

/// Outgoing send parameters.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PaymentRequest {
    pub bolt11: String,
    /// `None` pays the invoice's own amount.
    pub amount: Option<SendAmount>,
    pub max_routing_fee: Option<MaxRoutingFee>,
}

impl fmt::Display for PaymentRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "pay {}", self.bolt11)?;
        match self.amount {
            Some(SendAmount::All) => f.write_str(" (all)"),
            Some(SendAmount::Exact(amount)) => write!(f, " ({amount})"),
            None => Ok(()),
        }
    }
}

/// An invoice to ask an LNURL-pay service for.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LnurlInvoiceRequest {
    pub target: LnurlTarget,
    pub amount: SendAmount,
    pub max_routing_fee: Option<MaxRoutingFee>,
}

/// The invoice the daemon got from the service and checked, not yet paid.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LnurlInvoice {
    /// Printable ASCII with no space, so it is safe to print and to paste into a command.
    pub invoice: String,
    pub amount: Msat,
    pub max_routing_fee: MaxRoutingFee,
    pub clamped: bool,
}

impl TryFrom<wire::LnurlInvoice> for LnurlInvoice {
    type Error = InvalidResponse;

    fn try_from(invoice: wire::LnurlInvoice) -> Result<Self, Self::Error> {
        if invoice.invoice.is_empty() || !invoice.invoice.bytes().all(|b| b.is_ascii_graphic()) {
            return Err(InvalidResponse::NotAnInvoice);
        }
        Ok(Self {
            invoice: invoice.invoice,
            amount: invoice.amount_msat.0,
            max_routing_fee: MaxRoutingFee(invoice.max_routing_fee_msat.0),
            clamped: invoice.clamped,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Node {
    id: String,
}

impl Node {
    pub fn id(&self) -> &str {
        &self.id
    }
}

impl TryFrom<wire::Node> for Node {
    type Error = InvalidResponse;

    fn try_from(node: wire::Node) -> Result<Self, Self::Error> {
        if node.id.is_empty() {
            return Err(InvalidResponse::EmptyNodeId);
        }
        Ok(Self { id: node.id })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Address {
    address: String,
}

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.address)
    }
}

impl TryFrom<wire::Address> for Address {
    type Error = InvalidResponse;

    fn try_from(address: wire::Address) -> Result<Self, Self::Error> {
        if address.address.is_empty() {
            return Err(InvalidResponse::EmptyAddress);
        }
        Ok(Self {
            address: address.address,
        })
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Balance {
    pub spendable: Msat,
    pub pending: Msat,
    pub pending_parts: Vec<PendingPart<String>>,
    pub uncounted: bool,
    pub synced_at: Option<Duration>,
    pub close_needs_coins: Option<CloseFundingNeeded>,
}

fn close_funding_from_wire(
    need: wire::CloseFundingNeeded,
) -> Result<CloseFundingNeeded, InvalidResponse> {
    let sats = |field, MsatString(amount): MsatString| {
        if amount.0.is_multiple_of(1_000) {
            Ok(Sat(amount.0 / 1_000))
        } else {
            Err(InvalidResponse::CloseFundingNotWholeSats { field, amount })
        }
    };
    Ok(CloseFundingNeeded {
        min: sats("min_msat", need.min_msat)?,
        recommended: sats("recommended_msat", need.recommended_msat)?,
        unconfirmed: sats("unconfirmed_msat", need.unconfirmed_msat)?,
    })
}

fn closing_hold_from_wire(hold: wire::ClosingHold) -> Result<ClosingHold, InvalidResponse> {
    let rate = |value, field| {
        SatPerVb::new(value).map_err(|_| InvalidResponse::InvalidFeeRate {
            field,
            reason: "closing",
        })
    };
    match hold {
        wire::ClosingHold::FeeOverLimit {
            estimate_sat_per_vb,
            limit_sat_per_vb,
        } => {
            let estimate = rate(estimate_sat_per_vb, "estimate_sat_per_vb")?;
            let limit = rate(limit_sat_per_vb, "limit_sat_per_vb")?;
            if estimate <= limit {
                return Err(InvalidResponse::FeeEstimateNotOverLimit { estimate, limit });
            }
            Ok(ClosingHold::FeeOverLimit {
                estimate,
                limit: MaxSweepFeeRate(limit),
            })
        }
        wire::ClosingHold::FeeOverShare {
            fee_msat,
            max_share_percent,
        } => Ok(ClosingHold::FeeOverShare {
            fee: fee_msat.0,
            max_share: MaxSweepFeeShare::new(max_share_percent).map_err(|_| {
                InvalidResponse::InvalidFeeShare {
                    percent: max_share_percent,
                }
            })?,
        }),
        wire::ClosingHold::Uneconomic { fee_msat } => {
            Ok(ClosingHold::Uneconomic { fee: fee_msat.0 })
        }
    }
}

#[expect(clippy::too_many_lines, reason = "one arm per kind of part")]
fn pending_part_from_wire(part: wire::PendingPart) -> Result<PendingPart<String>, InvalidResponse> {
    let rate = |value, reason, field| {
        SatPerVb::new(value).map_err(|_| InvalidResponse::InvalidFeeRate { field, reason })
    };
    match part {
        wire::PendingPart::BelowDust {
            amount_msat,
            added_msat,
            limit_msat,
        } => Ok(PendingPart::BelowDust {
            amount: amount_msat.0,
            added: added_msat.0,
            limit: limit_msat.0,
        }),
        wire::PendingPart::BelowFee {
            amount_msat,
            fee_rate_sat_per_vb,
        } => Ok(PendingPart::BelowFee {
            amount: amount_msat.0,
            rate: rate(fee_rate_sat_per_vb, "below_fee", "fee_rate_sat_per_vb")?,
        }),
        wire::PendingPart::Closing {
            amount_msat,
            channel_id,
            unlock_height,
            held,
        } => {
            if channel_id.is_empty() {
                return Err(InvalidResponse::EmptyPendingChannelId);
            }
            let unlocks = match (unlock_height, held) {
                (Some(unlock_height), Some(_)) => {
                    return Err(InvalidResponse::LockedClosingWithHold { unlock_height });
                }
                (Some(height), None) => Unlocks::AtHeight(height),
                (None, held) => Unlocks::Released {
                    held: held.map(closing_hold_from_wire).transpose()?,
                },
            };
            Ok(PendingPart::Closing {
                amount: amount_msat.0,
                channel: channel_id,
                unlocks,
            })
        }
        wire::PendingPart::FeeOverLimit {
            amount_msat,
            estimate_sat_per_vb,
            limit_sat_per_vb,
        } => Ok(PendingPart::FeeOverLimit {
            amount: amount_msat.0,
            estimate: rate(estimate_sat_per_vb, "fee_over_limit", "estimate_sat_per_vb")?,
            limit: MaxSpliceInFeeRate(rate(
                limit_sat_per_vb,
                "fee_over_limit",
                "limit_sat_per_vb",
            )?),
        }),
        wire::PendingPart::FeeOverShare {
            amount_msat,
            fee_msat,
            max_share_percent,
        } => Ok(PendingPart::FeeOverShare {
            amount: amount_msat.0,
            fee: fee_msat.0,
            max_share: MaxSpliceInFeeShare::new(max_share_percent).map_err(|_| {
                InvalidResponse::InvalidFeeShare {
                    percent: max_share_percent,
                }
            })?,
        }),
        wire::PendingPart::IncomingPayment { amount_msat } => Ok(PendingPart::IncomingPayment {
            amount: amount_msat.0,
        }),
        wire::PendingPart::NoChannel { amount_msat } => Ok(PendingPart::NoChannel {
            amount: amount_msat.0,
        }),
        wire::PendingPart::Outgoing {
            amount_msat,
            payment_hash,
            timeout_height,
        } => {
            if payment_hash.is_empty() {
                return Err(InvalidResponse::EmptyPendingPaymentHash);
            }
            Ok(PendingPart::Outgoing {
                amount: amount_msat.0,
                payment_hash,
                timeout_height,
            })
        }
        wire::PendingPart::Splicing {
            amount_msat,
            txid,
            confirmations,
        } => {
            let signed = match (txid, confirmations) {
                (None, None) => None,
                (Some(txid), Some(confirmations)) => {
                    if txid.is_empty() {
                        return Err(InvalidResponse::EmptyPendingTxid { reason: "splicing" });
                    }
                    Some(SignedSplice {
                        txid,
                        confirmations,
                    })
                }
                _ => return Err(InvalidResponse::HalfSignedSplice),
            };
            Ok(PendingPart::Splicing {
                amount: amount_msat.0,
                signed,
            })
        }
        wire::PendingPart::Unconfirmed { amount_msat, txid } => {
            if txid.is_empty() {
                return Err(InvalidResponse::EmptyPendingTxid {
                    reason: "unconfirmed",
                });
            }
            Ok(PendingPart::Unconfirmed {
                amount: amount_msat.0,
                txid,
            })
        }
        wire::PendingPart::Waiting { amount_msat } => Ok(PendingPart::Waiting {
            amount: amount_msat.0,
        }),
    }
}

impl TryFrom<wire::Balance> for Balance {
    type Error = InvalidResponse;

    fn try_from(balance: wire::Balance) -> Result<Self, Self::Error> {
        let synced_at = balance
            .synced_at
            .as_deref()
            .map(parse_rfc3339)
            .transpose()
            .map_err(InvalidResponse::SyncedAt)?;
        let pending_parts = balance
            .pending
            .into_iter()
            .map(pending_part_from_wire)
            .collect::<Result<Vec<_>, _>>()?;
        let parts_sum_msat: u128 = pending_parts
            .iter()
            .map(|part| u128::from(part.amount().0))
            .sum();
        if parts_sum_msat != u128::from(balance.pending_msat.0.0) {
            return Err(InvalidResponse::PendingSumMismatch {
                parts_sum_msat,
                pending: balance.pending_msat.0,
            });
        }
        Ok(Self {
            spendable: balance.spendable_msat.0,
            pending: balance.pending_msat.0,
            pending_parts,
            uncounted: balance.uncounted,
            synced_at,
            close_needs_coins: balance
                .close_needs_coins
                .map(close_funding_from_wire)
                .transpose()?,
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChannelState {
    Closing,
    Offline,
    Opening,
    Usable,
}

impl From<wire::ChannelState> for ChannelState {
    fn from(state: wire::ChannelState) -> Self {
        match state {
            wire::ChannelState::Closing => Self::Closing,
            wire::ChannelState::Offline => Self::Offline,
            wire::ChannelState::Opening => Self::Opening,
            wire::ChannelState::Usable => Self::Usable,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Commitments {
    Anchors,
    Other,
    ZeroFee,
}

impl From<wire::Commitments> for Commitments {
    fn from(commitments: wire::Commitments) -> Self {
        match commitments {
            wire::Commitments::Anchors => Self::Anchors,
            wire::Commitments::Other => Self::Other,
            wire::Commitments::ZeroFee => Self::ZeroFee,
        }
    }
}

/// The output that funds a channel, and its confirmations where the daemon knows them.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Funding {
    pub txid: String,
    pub vout: u32,
    pub confirmations: Option<u32>,
}

/// A channel the daemon listed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Channel {
    pub id: String,
    pub counterparty: String,
    pub state: ChannelState,
    pub capacity: Msat,
    pub spendable: Msat,
    pub receivable: Msat,
    pub funding: Option<Funding>,
    pub zero_conf: Option<bool>,
    pub commitments: Option<Commitments>,
}

impl TryFrom<wire::Channel> for Channel {
    type Error = InvalidResponse;

    fn try_from(channel: wire::Channel) -> Result<Self, Self::Error> {
        let funding = match (
            channel.funding_txid,
            channel.funding_vout,
            channel.confirmations,
        ) {
            (Some(txid), Some(vout), confirmations) => Some(Funding {
                txid,
                vout,
                confirmations,
            }),
            (None, None, None) => None,
            (None, None, Some(confirmations)) => {
                return Err(InvalidResponse::ConfirmationsWithoutFunding {
                    channel_id: channel.channel_id,
                    confirmations,
                });
            }
            _ => {
                return Err(InvalidResponse::HalfAFunding {
                    channel_id: channel.channel_id,
                });
            }
        };
        Ok(Self {
            id: channel.channel_id,
            counterparty: channel.counterparty,
            state: channel.state.into(),
            capacity: channel.capacity_msat.0,
            spendable: channel.spendable_msat.0,
            receivable: channel.receivable_msat.0,
            funding,
            zero_conf: channel.zero_conf,
            commitments: channel.commitments.map(Commitments::from),
        })
    }
}

/// What the LSP withheld (and quoted, when overcharged) on a failed payment.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LspFee {
    Overcharged { withheld: Msat, quoted: Msat },
    Withheld(Msat),
}

/// Why a payment failed: non-empty reason code and any LSP fee mismatch.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Failure {
    reason: String,
    lsp_fee: Option<LspFee>,
}

impl TryFrom<wire::Failure> for Failure {
    type Error = InvalidResponse;

    fn try_from(failure: wire::Failure) -> Result<Self, Self::Error> {
        if failure.reason.is_empty() {
            return Err(InvalidResponse::EmptyFailureReason);
        }
        let lsp_fee = match (failure.withheld_msat, failure.quoted_msat) {
            (None, None) => None,
            (None, Some(quoted)) => {
                return Err(InvalidResponse::QuotedWithoutWithheld {
                    reason: failure.reason,
                    quoted: quoted.0,
                });
            }
            (Some(withheld), None) => Some(LspFee::Withheld(withheld.0)),
            (Some(withheld), Some(quoted)) => Some(LspFee::Overcharged {
                withheld: withheld.0,
                quoted: quoted.0,
            }),
        };
        Ok(Self {
            reason: failure.reason,
            lsp_fee,
        })
    }
}

impl Failure {
    pub fn aborted_by_counterparty(&self) -> bool {
        self.reason == "counterparty_aborted"
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.reason)?;
        match self.lsp_fee {
            None => Ok(()),
            Some(LspFee::Overcharged { withheld, quoted }) => {
                write!(f, ", the LSP withheld {withheld} of the {quoted} it quoted")
            }
            Some(LspFee::Withheld(withheld)) => write!(f, ", the LSP withheld {withheld}"),
        }
    }
}

/// Why, as the CLI prints it, where the wallet may have recorded no reason.
pub fn because(failure: Option<&Failure>) -> String {
    failure.map_or_else(|| "no reason was recorded".to_string(), ToString::to_string)
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InvoiceState {
    Expired,
    Open { failure: Option<Failure> },
    Paid(Paid),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Invoice {
    pub bolt11: String,
    pub state: InvoiceState,
}

impl TryFrom<wire::Invoice> for Invoice {
    type Error = InvalidResponse;

    fn try_from(invoice: wire::Invoice) -> Result<Self, Self::Error> {
        let state = match invoice.state {
            wire::InvoiceState::Expired => {
                if invoice.received_msat.is_some() || invoice.withheld_msat.is_some() {
                    return Err(InvalidResponse::UnpaidWithAmounts {
                        payment_hash: invoice.payment_hash,
                        state: "expired",
                    });
                }
                if invoice.failure.is_some() {
                    return Err(InvalidResponse::EndedInvoiceWithFailure {
                        payment_hash: invoice.payment_hash,
                        state: "expired",
                    });
                }
                InvoiceState::Expired
            }
            wire::InvoiceState::Open => {
                if invoice.received_msat.is_some() || invoice.withheld_msat.is_some() {
                    return Err(InvalidResponse::UnpaidWithAmounts {
                        payment_hash: invoice.payment_hash,
                        state: "open",
                    });
                }
                InvoiceState::Open {
                    failure: invoice.failure.map(Failure::try_from).transpose()?,
                }
            }
            wire::InvoiceState::Paid => {
                if invoice.failure.is_some() {
                    return Err(InvalidResponse::EndedInvoiceWithFailure {
                        payment_hash: invoice.payment_hash,
                        state: "paid",
                    });
                }
                match (invoice.received_msat, invoice.withheld_msat) {
                    (Some(received), Some(withheld)) => InvoiceState::Paid(Paid {
                        received: received.0,
                        withheld: withheld.0,
                    }),
                    _ => {
                        return Err(InvalidResponse::PaidMissingAmounts {
                            payment_hash: invoice.payment_hash,
                        });
                    }
                }
            }
        };
        Ok(Self {
            bolt11: invoice.bolt11,
            state,
        })
    }
}

/// An invoice the daemon made, open, and the most the LSP may withhold from its payment.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Made {
    pub bolt11: String,
    pub lsp_fee: Msat,
}

impl TryFrom<wire::Invoice> for Made {
    type Error = InvalidResponse;

    /// Requires the open state, `amount_msat` and `lsp_fee_msat` below it that `POST /invoices`
    /// returns (spec 01, The API; spec 00, Fee limits).
    fn try_from(invoice: wire::Invoice) -> Result<Self, Self::Error> {
        let payment_hash = invoice.payment_hash.clone();
        let amount = invoice.amount_msat.map(|amount| amount.0);
        let lsp_fee = invoice.lsp_fee_msat.map(|fee| fee.0);
        let Invoice { bolt11, state } = Invoice::try_from(invoice)?;
        let ended = |state| InvalidResponse::MadeEnded {
            payment_hash: payment_hash.clone(),
            state,
        };
        match state {
            InvoiceState::Expired => return Err(ended("expired")),
            InvoiceState::Open { .. } => {}
            InvoiceState::Paid(_) => return Err(ended("paid")),
        }
        match (lsp_fee, amount) {
            (None, _) => Err(InvalidResponse::NoLspFee { payment_hash }),
            (Some(_), None) => Err(InvalidResponse::MadeWithoutAmount { payment_hash }),
            (Some(lsp_fee), Some(amount)) if lsp_fee >= amount => {
                Err(InvalidResponse::LspFeeNotBelowAmount {
                    payment_hash,
                    lsp_fee,
                    amount,
                })
            }
            (Some(lsp_fee), Some(_)) => Ok(Self { bolt11, lsp_fee }),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PaymentState {
    Failed { failure: Option<Failure> },
    Pending,
    Succeeded { fee: Option<Msat> },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Payment {
    pub amount: Option<Msat>,
    pub state: PaymentState,
}

impl TryFrom<wire::Payment> for Payment {
    type Error = InvalidResponse;

    fn try_from(payment: wire::Payment) -> Result<Self, Self::Error> {
        let state = match payment.state {
            wire::PaymentState::Failed => {
                if !payment.fee_msat.is_not_yet() {
                    return Err(InvalidResponse::UnsucceededWithFee {
                        payment_hash: payment.payment_hash,
                        state: "failed",
                    });
                }
                PaymentState::Failed {
                    failure: payment.failure.map(Failure::try_from).transpose()?,
                }
            }
            wire::PaymentState::Pending => {
                if !payment.fee_msat.is_not_yet() {
                    return Err(InvalidResponse::UnsucceededWithFee {
                        payment_hash: payment.payment_hash,
                        state: "pending",
                    });
                }
                if payment.failure.is_some() {
                    return Err(InvalidResponse::NonFailedPaymentWithFailure {
                        payment_hash: payment.payment_hash,
                        state: "pending",
                    });
                }
                PaymentState::Pending
            }
            wire::PaymentState::Succeeded => {
                if payment.failure.is_some() {
                    return Err(InvalidResponse::NonFailedPaymentWithFailure {
                        payment_hash: payment.payment_hash,
                        state: "succeeded",
                    });
                }
                let fee = match payment.fee_msat {
                    wire::Fee::Known(fee) => Some(fee.0),
                    wire::Fee::NotYet => {
                        return Err(InvalidResponse::SucceededMissingFee {
                            payment_hash: payment.payment_hash,
                        });
                    }
                    wire::Fee::Unknown => None,
                };
                PaymentState::Succeeded { fee }
            }
        };
        Ok(Self {
            amount: payment.amount_msat.map(|amount| amount.0),
            state,
        })
    }
}

/// State of an on-chain payment as the daemon reported it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OnchainPaymentState {
    Confirmed {
        txid: String,
        fee: Option<Msat>,
        confirmations: NonZeroU32,
    },
    Confirming {
        txid: String,
        fee: Option<Msat>,
    },
    Conflicted {
        txid: String,
        fee: Option<Msat>,
    },
    Failed {
        failure: Failure,
    },
    Negotiating,
}

/// A validated on-chain payment resource from the daemon.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OnchainPayment {
    pub id: OnchainSendId,
    pub address: String,
    pub amount: Option<Msat>,
    pub fee_rate: SatPerKvb,
    pub estimate: SatPerKvb,
    pub state: OnchainPaymentState,
    /// `None` from a daemon that does not name bumps, or before any splice bump.
    pub bump_id: Option<BumpId>,
}

fn signed_onchain_fields(
    id: &str,
    state: &'static str,
    txid: Option<String>,
    fee_msat: wire::Fee,
    confirmations: Option<u32>,
    failure: Option<&wire::Failure>,
) -> Result<(String, Option<Msat>, u32), InvalidResponse> {
    if failure.is_some() {
        return Err(InvalidResponse::OnchainNonFailedWithFailure {
            id: id.to_string(),
            state,
        });
    }
    let txid = txid.filter(|txid| !txid.is_empty()).ok_or_else(|| {
        InvalidResponse::OnchainSignedMissingTxid {
            id: id.to_string(),
            state,
        }
    })?;
    let fee = match fee_msat {
        wire::Fee::Known(fee) => Some(fee.0),
        wire::Fee::NotYet => {
            return Err(InvalidResponse::OnchainSignedMissingFee {
                id: id.to_string(),
                state,
            });
        }
        wire::Fee::Unknown => None,
    };
    let confirmations =
        confirmations.ok_or_else(|| InvalidResponse::OnchainSignedMissingConfirmations {
            id: id.to_string(),
            state,
        })?;
    Ok((txid, fee, confirmations))
}

fn onchain_state_from_wire(
    id: String,
    state: wire::OnchainPaymentState,
    txid: Option<String>,
    fee_msat: wire::Fee,
    confirmations: Option<u32>,
    failure: Option<wire::Failure>,
) -> Result<OnchainPaymentState, InvalidResponse> {
    match state {
        wire::OnchainPaymentState::Confirmed => {
            let (txid, fee, confirmations) = signed_onchain_fields(
                &id,
                "confirmed",
                txid,
                fee_msat,
                confirmations,
                failure.as_ref(),
            )?;
            let confirmations = NonZeroU32::new(confirmations)
                .ok_or(InvalidResponse::OnchainConfirmedZeroConfirmations { id })?;
            Ok(OnchainPaymentState::Confirmed {
                txid,
                fee,
                confirmations,
            })
        }
        wire::OnchainPaymentState::Confirming => {
            let (txid, fee, confirmations) = signed_onchain_fields(
                &id,
                "confirming",
                txid,
                fee_msat,
                confirmations,
                failure.as_ref(),
            )?;
            if confirmations != 0 {
                return Err(InvalidResponse::OnchainConfirmationsNonZero {
                    id,
                    state: "confirming",
                    confirmations,
                });
            }
            Ok(OnchainPaymentState::Confirming { txid, fee })
        }
        wire::OnchainPaymentState::Conflicted => {
            let (txid, fee, confirmations) = signed_onchain_fields(
                &id,
                "conflicted",
                txid,
                fee_msat,
                confirmations,
                failure.as_ref(),
            )?;
            if confirmations != 0 {
                return Err(InvalidResponse::OnchainConfirmationsNonZero {
                    id,
                    state: "conflicted",
                    confirmations,
                });
            }
            Ok(OnchainPaymentState::Conflicted { txid, fee })
        }
        wire::OnchainPaymentState::Failed => {
            if txid.is_some() || !fee_msat.is_not_yet() || confirmations.is_some() {
                return Err(InvalidResponse::OnchainUnsignedWithSignedFields {
                    id,
                    state: "failed",
                });
            }
            let failure = failure.ok_or(InvalidResponse::OnchainFailedMissingFailure { id })?;
            Ok(OnchainPaymentState::Failed {
                failure: Failure::try_from(failure)?,
            })
        }
        wire::OnchainPaymentState::Negotiating => {
            if txid.is_some() || !fee_msat.is_not_yet() || confirmations.is_some() {
                return Err(InvalidResponse::OnchainUnsignedWithSignedFields {
                    id,
                    state: "negotiating",
                });
            }
            if failure.is_some() {
                return Err(InvalidResponse::OnchainNonFailedWithFailure {
                    id,
                    state: "negotiating",
                });
            }
            Ok(OnchainPaymentState::Negotiating)
        }
    }
}

impl TryFrom<wire::OnchainPayment> for OnchainPayment {
    type Error = InvalidResponse;

    fn try_from(payment: wire::OnchainPayment) -> Result<Self, Self::Error> {
        let id =
            payment
                .id
                .parse::<OnchainSendId>()
                .map_err(|_| InvalidResponse::OnchainInvalidId {
                    id: payment.id.clone(),
                })?;
        if payment.address.is_empty() {
            return Err(InvalidResponse::OnchainEmptyAddress { id: payment.id });
        }
        let fee_rate = SatPerKvb::new(payment.fee_rate_sat_per_kvb).map_err(|_| {
            InvalidResponse::OnchainInvalidRate {
                id: payment.id.clone(),
                field: "fee_rate_sat_per_kvb",
            }
        })?;
        let estimate = SatPerKvb::new(payment.estimate_sat_per_kvb).map_err(|_| {
            InvalidResponse::OnchainInvalidRate {
                id: payment.id.clone(),
                field: "estimate_sat_per_kvb",
            }
        })?;
        let state = onchain_state_from_wire(
            payment.id.clone(),
            payment.state,
            payment.txid,
            payment.fee_msat,
            payment.confirmations,
            payment.failure,
        )?;
        let bump_id = payment.bump_id.map(BumpId::read).transpose()?;
        let unsigned = match state {
            OnchainPaymentState::Confirmed { .. }
            | OnchainPaymentState::Confirming { .. }
            | OnchainPaymentState::Conflicted { .. } => None,
            OnchainPaymentState::Failed { .. } => Some("failed"),
            OnchainPaymentState::Negotiating => Some("negotiating"),
        };
        if let Some(state) = unsigned.filter(|_| bump_id.is_some()) {
            return Err(InvalidResponse::OnchainUnsignedWithBumpId {
                id: payment.id,
                state,
            });
        }
        Ok(Self {
            id,
            address: payment.address,
            amount: payment.amount_msat.map(|amount| amount.0),
            fee_rate,
            estimate,
            state,
            bump_id,
        })
    }
}

/// A validated event from the daemon's SSE stream.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StreamEvent {
    ChannelClosed {
        channel_id: Hex32,
        closing_type: ClosingType,
    },
    InvoiceExpired {
        path: String,
    },
    InvoicePaid {
        path: String,
    },
    InvoicePaymentFailed {
        path: String,
        failure: Failure,
    },
    Lagged,
    OnchainPaymentBumpFailed {
        path: String,
        bump_id: Option<BumpId>,
        failure: Failure,
    },
    OnchainPaymentConfirmed {
        path: String,
    },
    OnchainPaymentConfirming {
        path: String,
    },
    OnchainPaymentConflicted {
        path: String,
    },
    OnchainPaymentFailed {
        path: String,
        failure: Failure,
    },
    /// An event type this CLI does not know, from a newer daemon.
    Other,
    PaymentFailed {
        path: String,
        failure: Failure,
    },
    PaymentSucceeded {
        path: String,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum EventError {
    #[error("invalid {kind} event: {data}")]
    Invalid {
        kind: String,
        data: String,
        #[source]
        source: InvalidResponse,
    },
    #[error("bad data in a {kind} event: {data}")]
    Json {
        kind: String,
        data: String,
        #[source]
        source: serde_json::Error,
    },
}

fn is_known_event(kind: &str) -> bool {
    matches!(
        kind,
        EVENT_CHANNEL_CLOSED
            | EVENT_INVOICE_EXPIRED
            | EVENT_INVOICE_PAID
            | EVENT_INVOICE_PAYMENT_FAILED
            | EVENT_ONCHAIN_PAYMENT_BUMP_FAILED
            | EVENT_ONCHAIN_PAYMENT_CONFIRMED
            | EVENT_ONCHAIN_PAYMENT_CONFIRMING
            | EVENT_ONCHAIN_PAYMENT_CONFLICTED
            | EVENT_ONCHAIN_PAYMENT_FAILED
            | EVENT_PAYMENT_FAILED
            | EVENT_PAYMENT_SUCCEEDED
    )
}

/// Refuses the fields that belong to one event kind each, where `name` is not it.
fn only_failure(
    name: &'static str,
    changed: wire::Changed,
) -> Result<wire::Changed, InvalidResponse> {
    if changed.bump_id.is_some() {
        Err(InvalidResponse::EventWithUnexpectedBumpId {
            kind: name,
            path: changed.path,
        })
    } else if changed.held.is_some() {
        Err(InvalidResponse::EventWithUnexpectedHeld {
            kind: name,
            path: changed.path,
        })
    } else if changed.channel_id.is_some() || changed.closing_type.is_some() {
        Err(InvalidResponse::EventWithUnexpectedClose {
            kind: name,
            path: changed.path,
        })
    } else {
        Ok(changed)
    }
}

/// Parses and validates one SSE event into a domain [`StreamEvent`].
#[expect(clippy::too_many_lines, reason = "one arm per event type")]
pub fn parse_event(kind: &str, data: &str) -> Result<StreamEvent, EventError> {
    if kind == EVENT_LAGGED {
        let _: wire::Lagged = serde_json::from_str(data).map_err(|source| EventError::Json {
            kind: kind.to_string(),
            data: data.to_string(),
            source,
        })?;
        return Ok(StreamEvent::Lagged);
    }
    if !is_known_event(kind) {
        return Ok(StreamEvent::Other);
    }
    let changed: wire::Changed = serde_json::from_str(data).map_err(|source| EventError::Json {
        kind: kind.to_string(),
        data: data.to_string(),
        source,
    })?;
    let invalid = |source| EventError::Invalid {
        kind: kind.to_string(),
        data: data.to_string(),
        source,
    };
    let no_failure = |name: &'static str, changed: wire::Changed| {
        let changed = only_failure(name, changed).map_err(invalid)?;
        if changed.failure.is_some() {
            Err(invalid(InvalidResponse::EventWithUnexpectedFailure {
                kind: name,
                path: changed.path,
            }))
        } else {
            Ok(changed.path)
        }
    };
    let with_failure = |name: &'static str, changed: wire::Changed| {
        let changed = only_failure(name, changed).map_err(invalid)?;
        let failure = changed.failure.ok_or_else(|| {
            invalid(InvalidResponse::EventMissingFailure {
                kind: name,
                path: changed.path.clone(),
            })
        })?;
        Ok((changed.path, Failure::try_from(failure).map_err(invalid)?))
    };
    match kind {
        EVENT_CHANNEL_CLOSED => {
            let mut changed = changed;
            let (channel, closing_type) = (changed.channel_id.take(), changed.closing_type.take());
            let path = no_failure(EVENT_CHANNEL_CLOSED, changed)?;
            let (Some(channel), Some(closing_type)) = (channel, closing_type) else {
                return Err(invalid(InvalidResponse::EventMissingClose {
                    kind: EVENT_CHANNEL_CLOSED,
                    path,
                }));
            };
            Ok(StreamEvent::ChannelClosed {
                channel_id: Hex32::read("channel_id", channel).map_err(invalid)?,
                closing_type: closing_type.into(),
            })
        }
        EVENT_INVOICE_EXPIRED => Ok(StreamEvent::InvoiceExpired {
            path: no_failure(EVENT_INVOICE_EXPIRED, changed)?,
        }),
        EVENT_INVOICE_PAID => Ok(StreamEvent::InvoicePaid {
            path: no_failure(EVENT_INVOICE_PAID, changed)?,
        }),
        EVENT_INVOICE_PAYMENT_FAILED => {
            let (path, failure) = with_failure(EVENT_INVOICE_PAYMENT_FAILED, changed)?;
            Ok(StreamEvent::InvoicePaymentFailed { path, failure })
        }
        EVENT_ONCHAIN_PAYMENT_BUMP_FAILED => {
            let mut changed = changed;
            let bump_id = changed
                .bump_id
                .take()
                .map(BumpId::read)
                .transpose()
                .map_err(invalid)?;
            let (path, failure) = with_failure(EVENT_ONCHAIN_PAYMENT_BUMP_FAILED, changed)?;
            Ok(StreamEvent::OnchainPaymentBumpFailed {
                path,
                bump_id,
                failure,
            })
        }
        EVENT_ONCHAIN_PAYMENT_CONFIRMED => Ok(StreamEvent::OnchainPaymentConfirmed {
            path: no_failure(EVENT_ONCHAIN_PAYMENT_CONFIRMED, changed)?,
        }),
        EVENT_ONCHAIN_PAYMENT_CONFIRMING => Ok(StreamEvent::OnchainPaymentConfirming {
            path: no_failure(EVENT_ONCHAIN_PAYMENT_CONFIRMING, changed)?,
        }),
        EVENT_ONCHAIN_PAYMENT_CONFLICTED => Ok(StreamEvent::OnchainPaymentConflicted {
            path: no_failure(EVENT_ONCHAIN_PAYMENT_CONFLICTED, changed)?,
        }),
        EVENT_ONCHAIN_PAYMENT_FAILED => {
            let (path, failure) = with_failure(EVENT_ONCHAIN_PAYMENT_FAILED, changed)?;
            Ok(StreamEvent::OnchainPaymentFailed { path, failure })
        }
        EVENT_PAYMENT_FAILED => {
            let (path, failure) = with_failure(EVENT_PAYMENT_FAILED, changed)?;
            Ok(StreamEvent::PaymentFailed { path, failure })
        }
        EVENT_PAYMENT_SUCCEEDED => Ok(StreamEvent::PaymentSucceeded {
            path: no_failure(EVENT_PAYMENT_SUCCEEDED, changed)?,
        }),
        _ => Ok(StreamEvent::Other),
    }
}

/// A list's opaque cursor, as the daemon gave it or the user handed it back.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Cursor(String);

#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[error("a cursor cannot be empty")]
pub struct EmptyCursor;

impl FromStr for Cursor {
    type Err = EmptyCursor;

    fn from_str(text: &str) -> Result<Self, EmptyCursor> {
        if text.is_empty() {
            return Err(EmptyCursor);
        }
        Ok(Self(text.to_string()))
    }
}

impl fmt::Display for Cursor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A txid, channel ID or other 32 bytes as lowercase hex.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Hex32(String);

#[derive(Debug, Eq, PartialEq, thiserror::Error)]
#[error("{text:?} is not 64 lowercase hex digits")]
pub struct NotHex32 {
    text: String,
}

impl FromStr for Hex32 {
    type Err = NotHex32;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        match tender_api::hex::bytes32(text) {
            None => Err(NotHex32 {
                text: text.to_string(),
            }),
            Some(_) => Ok(Self(text.to_string())),
        }
    }
}

impl Hex32 {
    pub fn read(field: &'static str, value: String) -> Result<Self, InvalidResponse> {
        match tender_api::hex::bytes32(&value) {
            None => Err(InvalidResponse::NotHex32 { field, value }),
            Some(_) => Ok(Self(value)),
        }
    }
}

impl fmt::Display for Hex32 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A domain enum with the same variants as a wire enum, shown by the API's name for each.
macro_rules! mirrored {
    ($(#[$doc:meta])* $name:ident = $wire:ident { $($variant:ident => $shown:literal),+ $(,)? }) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        pub enum $name {
            $($variant),+
        }

        impl From<wire::$wire> for $name {
            fn from(value: wire::$wire) -> Self {
                match value {
                    $(wire::$wire::$variant => Self::$variant),+
                }
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(match self {
                    $(Self::$variant => $shown),+
                })
            }
        }
    };
}

mirrored!(ActivityStatus = ActivityStatus {
    Failed => "failed",
    Pending => "pending",
    Settled => "settled",
});
mirrored!(ClosingType = ActivityClosingType {
    Cooperative => "cooperative",
    LocalForce => "local_force",
    Other => "other",
    RemoteForce => "remote_force",
    Revoked => "revoked",
});
mirrored!(CloseMode = CloseMode {
    Cooperative => "cooperative",
    Force => "force",
});

impl From<CloseMode> for wire::CloseMode {
    fn from(mode: CloseMode) -> Self {
        match mode {
            CloseMode::Cooperative => Self::Cooperative,
            CloseMode::Force => Self::Force,
        }
    }
}

/// A close the daemon has started.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CloseAccepted {
    pub channel_id: Hex32,
    /// The node ID of the channel's other end; never empty.
    pub counterparty: String,
    pub requested_mode: CloseMode,
}

impl TryFrom<wire::CloseChannelResponse> for CloseAccepted {
    type Error = InvalidResponse;

    fn try_from(accepted: wire::CloseChannelResponse) -> Result<Self, Self::Error> {
        if accepted.counterparty.is_empty() {
            return Err(InvalidResponse::EmptyField {
                field: "counterparty",
            });
        }
        Ok(Self {
            channel_id: Hex32::read("channel_id", accepted.channel_id)?,
            counterparty: accepted.counterparty,
            requested_mode: accepted.requested_mode.into(),
        })
    }
}

/// What a recovery from the seed found and did.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Recovery {
    pub new_sweeps: Vec<Sweep>,
    pub pending_sweeps: Vec<Sweep>,
    pub previewed_sweeps: Vec<SweepPreview>,
    pub skipped_uneconomic_outputs: u32,
    pub unconfirmed_outputs_count: u32,
    pub unconfirmed: Sat,
}

/// A sweep transaction the daemon handed to its chain source.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Sweep {
    pub txid: Hex32,
    pub swept: Sat,
    pub fee: Sat,
}

/// A sweep a dry run would make.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SweepPreview {
    pub inputs: u32,
    pub swept: Sat,
    pub fee: Sat,
    pub replaces: Option<Hex32>,
}

fn whole_sats(field: &'static str, amount: MsatString) -> Result<Sat, InvalidResponse> {
    let amount = amount.0;
    if amount.0.is_multiple_of(1_000) {
        Ok(Sat(amount.0 / 1_000))
    } else {
        Err(InvalidResponse::AmountNotWholeSats { field, amount })
    }
}

impl TryFrom<wire::RecoverSweep> for Sweep {
    type Error = InvalidResponse;

    fn try_from(sweep: wire::RecoverSweep) -> Result<Self, Self::Error> {
        Ok(Self {
            txid: Hex32::read("txid", sweep.txid)?,
            swept: whole_sats("swept_msat", sweep.swept_msat)?,
            fee: whole_sats("fee_msat", sweep.fee_msat)?,
        })
    }
}

impl TryFrom<wire::RecoverPreview> for SweepPreview {
    type Error = InvalidResponse;

    fn try_from(preview: wire::RecoverPreview) -> Result<Self, Self::Error> {
        Ok(Self {
            inputs: preview.inputs,
            swept: whole_sats("swept_msat", preview.swept_msat)?,
            fee: whole_sats("fee_msat", preview.fee_msat)?,
            replaces: preview
                .replaces
                .map(|txid| Hex32::read("replaces", txid))
                .transpose()?,
        })
    }
}

impl TryFrom<wire::RecoverResponse> for Recovery {
    type Error = InvalidResponse;

    fn try_from(found: wire::RecoverResponse) -> Result<Self, Self::Error> {
        let sweeps = |sweeps: Vec<wire::RecoverSweep>| {
            sweeps
                .into_iter()
                .map(Sweep::try_from)
                .collect::<Result<Vec<_>, _>>()
        };
        Ok(Self {
            new_sweeps: sweeps(found.new_sweeps)?,
            pending_sweeps: sweeps(found.pending_sweeps)?,
            previewed_sweeps: found
                .previewed_sweeps
                .into_iter()
                .map(SweepPreview::try_from)
                .collect::<Result<Vec<_>, _>>()?,
            skipped_uneconomic_outputs: found.skipped_uneconomic_outputs,
            unconfirmed_outputs_count: found.unconfirmed_outputs_count,
            unconfirmed: whole_sats("unconfirmed_msat", found.unconfirmed_msat)?,
        })
    }
}
mirrored!(CloseState = ActivityCloseState {
    Closing => "closing",
    Settled => "settled",
});
mirrored!(SendState = OnchainPaymentState {
    Confirmed => "confirmed",
    Confirming => "confirming",
    Conflicted => "conflicted",
    Failed => "failed",
    Negotiating => "negotiating",
});
mirrored!(SpliceState = ActivitySpliceState {
    Confirmed => "confirmed",
    Conflicted => "conflicted",
    Failed => "failed",
    Unconfirmed => "unconfirmed",
});
mirrored!(TxState = ActivityTxState {
    Confirmed => "confirmed",
    Conflicted => "conflicted",
    Unconfirmed => "unconfirmed",
});

/// A close the wallet did not agree with the peer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Forced {
    LocalForce,
    Other,
    RemoteForce,
    Revoked,
}

/// Where a cooperative close is, with what it lost beyond its fee once that is known.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CooperativeStage {
    Closing,
    Settled { loss: Option<SignedMsat> },
}

/// How a channel was closed; only a cooperative close has a balance from before it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Close {
    Cooperative {
        balance: Option<Msat>,
        stage: CooperativeStage,
    },
    Forced {
        how: Forced,
        state: CloseState,
    },
}

impl Close {
    pub fn closing_type(self) -> ClosingType {
        match self {
            Self::Cooperative { .. } => ClosingType::Cooperative,
            Self::Forced { how, .. } => match how {
                Forced::LocalForce => ClosingType::LocalForce,
                Forced::Other => ClosingType::Other,
                Forced::RemoteForce => ClosingType::RemoteForce,
                Forced::Revoked => ClosingType::Revoked,
            },
        }
    }

    fn read(
        id: ActivityId,
        closing_type: wire::ActivityClosingType,
        state: CloseState,
        balance: Option<Msat>,
        loss: Option<SignedMsat>,
    ) -> Result<Self, InvalidResponse> {
        let ruled_out = |field| InvalidResponse::CloseFieldRuledOut { id, field };
        let how = match closing_type {
            wire::ActivityClosingType::Cooperative => {
                let progress = match (state, loss) {
                    (CloseState::Closing, None) => CooperativeStage::Closing,
                    (CloseState::Closing, Some(_)) => return Err(ruled_out("close_loss_msat")),
                    (CloseState::Settled, loss) => CooperativeStage::Settled { loss },
                };
                return Ok(Self::Cooperative {
                    balance,
                    stage: progress,
                });
            }
            wire::ActivityClosingType::LocalForce => Forced::LocalForce,
            wire::ActivityClosingType::Other => Forced::Other,
            wire::ActivityClosingType::RemoteForce => Forced::RemoteForce,
            wire::ActivityClosingType::Revoked => Forced::Revoked,
        };
        if balance.is_some() {
            return Err(ruled_out("channel_balance_msat"));
        }
        if loss.is_some() {
            return Err(ruled_out("close_loss_msat"));
        }
        Ok(Self::Forced { how, state })
    }

    pub fn state(self) -> CloseState {
        match self {
            Self::Cooperative {
                stage: CooperativeStage::Closing,
                ..
            } => CloseState::Closing,
            Self::Cooperative {
                stage: CooperativeStage::Settled { .. },
                ..
            } => CloseState::Settled,
            Self::Forced { state, .. } => state,
        }
    }
}

/// A transaction output.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Outpoint {
    pub txid: Hex32,
    pub vout: u32,
}

/// What an activity entry records.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ActivityKind {
    AnchorBump {
        channel_id: Option<Hex32>,
        confirmations: u32,
        fee: Option<Msat>,
        state: TxState,
        txid: Hex32,
    },
    ChannelClose {
        channel_id: Hex32,
        claimed: SignedMsat,
        close: Close,
        fee: Option<Msat>,
        funding: Option<Outpoint>,
        unlock_height: Option<u32>,
    },
    LnReceive {
        amount: Msat,
        fee: Msat,
        payment_hash: PaymentHash,
    },
    LnSend {
        amount: Msat,
        failure: Option<Failure>,
        fee: Option<Msat>,
        payment_hash: PaymentHash,
    },
    OnchainDeposit {
        amount: Msat,
        confirmations: u32,
        state: TxState,
        txid: Hex32,
    },
    OnchainSend {
        address: String,
        amount: Option<Msat>,
        confirmations: u32,
        fee: Option<Msat>,
        id: OnchainSendId,
        returned: Msat,
        state: SendState,
        txid: Option<Hex32>,
    },
    SpliceIn {
        added: Msat,
        confirmations: u32,
        fee: Msat,
        state: SpliceState,
        txid: Option<Hex32>,
    },
    Unattributed,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActivityEntry {
    pub id: ActivityId,
    pub created_at: Duration,
    pub status: ActivityStatus,
    pub delta: Option<SignedMsat>,
    pub finalized: bool,
    pub kind: ActivityKind,
}

/// The daemon's problem with one entry of a list, which leaves the rest of the page served.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ItemProblem {
    kind: String,
    title: String,
    detail: String,
    causes: Vec<String>,
}

impl TryFrom<wire::ProblemDetails> for ItemProblem {
    type Error = InvalidResponse;

    fn try_from(problem: wire::ProblemDetails) -> Result<Self, Self::Error> {
        if problem.kind.is_empty() {
            return Err(InvalidResponse::EmptyField {
                field: "problem type",
            });
        }
        Ok(Self {
            kind: problem.kind,
            title: problem.title,
            detail: problem.detail,
            causes: problem.causes,
        })
    }
}

impl fmt::Display for ItemProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({}). {}", self.title, self.kind, self.detail)?;
        self.causes
            .iter()
            .try_for_each(|cause| write!(f, "\n  because: {cause}"))
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ActivityItem {
    Entry(Box<ActivityEntry>),
    Problem {
        id: Option<ActivityId>,
        problem: Box<ItemProblem>,
    },
}

/// What the feed no longer lists, folded into totals.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Checkpoint {
    pub opening_balance: Option<SignedMsat>,
    pub balance: SignedMsat,
    pub count: u64,
    pub updated_at: Duration,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ActivityPage {
    pub entries: Vec<ActivityItem>,
    pub checkpoint: Option<Checkpoint>,
    pub next: Option<Cursor>,
}

fn time(field: &'static str, text: &str) -> Result<Duration, InvalidResponse> {
    parse_rfc3339(text).map_err(|source| InvalidResponse::Time { field, source })
}

fn non_empty(field: &'static str, value: String) -> Result<String, InvalidResponse> {
    if value.is_empty() {
        return Err(InvalidResponse::EmptyField { field });
    }
    Ok(value)
}

fn activity_id(id: &str) -> Result<ActivityId, InvalidResponse> {
    id.parse().map_err(InvalidResponse::ActivityId)
}

fn payment_hash(value: String) -> Result<PaymentHash, InvalidResponse> {
    value.parse().map_err(|_| InvalidResponse::NotHex32 {
        field: "payment_hash",
        value,
    })
}

fn cursor(next: Option<String>) -> Result<Option<Cursor>, InvalidResponse> {
    next.map(|next| {
        next.parse()
            .map_err(|EmptyCursor| InvalidResponse::EmptyField { field: "next" })
    })
    .transpose()
}

#[expect(clippy::too_many_lines, reason = "one arm per kind of entry")]
fn activity_kind(
    id: ActivityId,
    status: ActivityStatus,
    kind: wire::ActivityKind,
) -> Result<ActivityKind, InvalidResponse> {
    let msat = |amount: MsatString| amount.0;
    Ok(match kind {
        wire::ActivityKind::AnchorBump {
            channel_id,
            confirmations,
            fee_msat,
            state,
            txid,
        } => ActivityKind::AnchorBump {
            channel_id: channel_id
                .map(|id| Hex32::read("channel_id", id))
                .transpose()?,
            confirmations,
            fee: fee_msat.map(msat),
            state: state.into(),
            txid: Hex32::read("txid", txid)?,
        },
        wire::ActivityKind::ChannelClose {
            channel_id,
            closing_type,
            channel_balance_msat,
            claimed_msat,
            fee_msat,
            close_loss_msat,
            funding_txid,
            funding_vout,
            state,
            unlock_height,
        } => {
            let funding = match (funding_txid, funding_vout) {
                (None, None) => None,
                (Some(txid), Some(vout)) => Some(Outpoint {
                    txid: Hex32::read("funding_txid", txid)?,
                    vout,
                }),
                _ => return Err(InvalidResponse::HalfAFunding { channel_id }),
            };
            ActivityKind::ChannelClose {
                channel_id: Hex32::read("channel_id", channel_id)?,
                claimed: claimed_msat.0,
                close: Close::read(
                    id,
                    closing_type,
                    state.into(),
                    channel_balance_msat.map(msat),
                    close_loss_msat.map(|loss| loss.0),
                )?,
                fee: fee_msat.map(msat),
                funding,
                unlock_height,
            }
        }
        wire::ActivityKind::LnReceive {
            amount_msat,
            fee_msat,
            payment_hash: hash,
        } => ActivityKind::LnReceive {
            amount: amount_msat.0,
            fee: fee_msat.0,
            payment_hash: payment_hash(hash)?,
        },
        wire::ActivityKind::LnSend {
            amount_msat,
            failure,
            fee_msat,
            payment_hash: hash,
        } => {
            if failure.is_some() && status != ActivityStatus::Failed {
                return Err(InvalidResponse::ActivityFailureNotFailed { id });
            }
            ActivityKind::LnSend {
                amount: amount_msat.0,
                failure: failure.map(Failure::try_from).transpose()?,
                fee: fee_msat.map(msat),
                payment_hash: payment_hash(hash)?,
            }
        }
        wire::ActivityKind::OnchainDeposit {
            amount_msat,
            confirmations,
            state,
            txid,
        } => ActivityKind::OnchainDeposit {
            amount: amount_msat.0,
            confirmations,
            state: state.into(),
            txid: Hex32::read("txid", txid)?,
        },
        wire::ActivityKind::OnchainSend {
            onchain_payment_id,
            address,
            amount_msat,
            fee_msat,
            returned_msat,
            confirmations,
            state,
            txid,
        } => ActivityKind::OnchainSend {
            address: non_empty("address", address)?,
            amount: amount_msat.map(msat),
            confirmations,
            fee: fee_msat.map(msat),
            id: onchain_payment_id
                .parse()
                .map_err(|_| InvalidResponse::NotHex32 {
                    field: "onchain_payment_id",
                    value: onchain_payment_id,
                })?,
            returned: returned_msat.0,
            state: state.into(),
            txid: txid.map(|txid| Hex32::read("txid", txid)).transpose()?,
        },
        wire::ActivityKind::SpliceIn {
            added_msat,
            confirmations,
            fee_msat,
            state,
            txid,
        } => ActivityKind::SpliceIn {
            added: added_msat.0,
            confirmations,
            fee: fee_msat.0,
            state: state.into(),
            txid: txid.map(|txid| Hex32::read("txid", txid)).transpose()?,
        },
        wire::ActivityKind::Unattributed {} => ActivityKind::Unattributed,
    })
}

impl TryFrom<wire::ActivityPageItem> for ActivityItem {
    type Error = InvalidResponse;

    fn try_from(item: wire::ActivityPageItem) -> Result<Self, Self::Error> {
        Ok(match item {
            wire::ActivityPageItem::Entry(entry) => {
                let id = activity_id(&entry.id)?;
                let status = entry.status.into();
                Self::Entry(Box::new(ActivityEntry {
                    id,
                    created_at: time("created_at", &entry.created_at)?,
                    status,
                    delta: entry.delta_msat.map(|delta| delta.0),
                    finalized: entry.finalized,
                    kind: activity_kind(id, status, entry.kind)?,
                }))
            }
            wire::ActivityPageItem::Problem { id, problem } => Self::Problem {
                id: id.as_deref().map(activity_id).transpose()?,
                problem: Box::new(ItemProblem::try_from(*problem)?),
            },
        })
    }
}

impl TryFrom<wire::ActivityPage> for ActivityPage {
    type Error = InvalidResponse;

    fn try_from(page: wire::ActivityPage) -> Result<Self, Self::Error> {
        Ok(Self {
            entries: page
                .entries
                .into_iter()
                .map(ActivityItem::try_from)
                .collect::<Result<_, _>>()?,
            checkpoint: page
                .checkpoint
                .map(|checkpoint| {
                    Ok::<_, InvalidResponse>(Checkpoint {
                        opening_balance: checkpoint.opening_balance_msat.map(|msat| msat.0),
                        balance: checkpoint.checkpoint_balance_msat.0,
                        count: checkpoint.checkpoint_count,
                        updated_at: time("updated_at", &checkpoint.updated_at)?,
                    })
                })
                .transpose()?,
            next: cursor(page.next)?,
        })
    }
}

/// An invoice as a page of them lists it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ListedInvoice {
    pub created_at: Duration,
    pub payment_hash: PaymentHash,
    pub amount: Option<Msat>,
    pub description: String,
    pub expires_at: Option<Duration>,
    pub invoice: Invoice,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum InvoiceItem {
    Invoice(Box<ListedInvoice>),
    Problem {
        payment_hash: Option<PaymentHash>,
        created_at: Option<Duration>,
        problem: Box<ItemProblem>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct InvoicePage {
    pub entries: Vec<InvoiceItem>,
    pub next: Option<Cursor>,
}

fn invoice_path(payment_hash: &PaymentHash) -> String {
    format!("/invoices/{payment_hash}")
}

impl TryFrom<wire::InvoiceEntry> for InvoiceItem {
    type Error = InvalidResponse;

    fn try_from(entry: wire::InvoiceEntry) -> Result<Self, Self::Error> {
        Ok(match entry {
            wire::InvoiceEntry::Invoice {
                path,
                created_at,
                invoice,
            } => {
                let hash = payment_hash(invoice.payment_hash.clone())?;
                if path != invoice_path(&hash) {
                    return Err(InvalidResponse::InvoicePath {
                        path,
                        payment_hash: Some(invoice.payment_hash),
                    });
                }
                Self::Invoice(Box::new(ListedInvoice {
                    created_at: time("created_at", &created_at)?,
                    payment_hash: hash,
                    amount: invoice.amount_msat.map(|amount| amount.0),
                    description: invoice.description.clone(),
                    expires_at: invoice
                        .expires_at
                        .as_deref()
                        .map(|at| time("expires_at", at))
                        .transpose()?,
                    invoice: Invoice::try_from(*invoice)?,
                }))
            }
            wire::InvoiceEntry::Problem {
                path,
                created_at,
                problem,
            } => Self::Problem {
                payment_hash: path
                    .map(|path| {
                        path.strip_prefix("/invoices/")
                            .and_then(|hash| hash.parse().ok())
                            .ok_or(InvalidResponse::InvoicePath {
                                path,
                                payment_hash: None,
                            })
                    })
                    .transpose()?,
                created_at: created_at
                    .as_deref()
                    .map(|at| time("created_at", at))
                    .transpose()?,
                problem: Box::new(ItemProblem::try_from(*problem)?),
            },
        })
    }
}

impl TryFrom<wire::Invoices> for InvoicePage {
    type Error = InvalidResponse;

    fn try_from(page: wire::Invoices) -> Result<Self, Self::Error> {
        Ok(Self {
            entries: page
                .entries
                .into_iter()
                .map(InvoiceItem::try_from)
                .collect::<Result<_, _>>()?,
            next: cursor(page.next)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_payment_hash_is_64_lowercase_hex_digits() {
        let hash = "0123456789abcdef".repeat(4);
        assert_eq!(
            hash.parse::<PaymentHash>().map(|h| h.to_string()),
            Ok(hash.clone())
        );
        for text in [
            hash.to_uppercase(),
            hash.chars().skip(1).collect(),
            format!("{hash}0"),
            format!("{}g", hash.chars().skip(1).collect::<String>()),
            String::new(),
        ] {
            assert_eq!(text.parse::<PaymentHash>(), Err(NotPaymentHash), "{text}");
        }
    }

    fn parse_channel(funding: &str, confirmations: &str) -> Result<Channel, InvalidResponse> {
        let raw: wire::Channel = serde_json::from_str(&format!(
            r#"{{"channel_id":"01","counterparty":"02","state":"usable","capacity_msat":"3",
            "spendable_msat":"2","receivable_msat":"1",{funding},"confirmations":{confirmations},
            "zero_conf":null,"commitments":"zero_fee"}}"#
        ))
        .unwrap();
        Channel::try_from(raw)
    }

    #[test]
    fn a_channel_funded_by_an_output_reads_with_it() {
        let read = parse_channel(r#""funding_txid":"ab","funding_vout":1"#, "null").unwrap();
        let funding = read.funding.unwrap();
        assert_eq!((funding.txid.as_str(), funding.vout), ("ab", 1));
        assert!(
            parse_channel(r#""funding_txid":null,"funding_vout":null"#, "null")
                .unwrap()
                .funding
                .is_none()
        );
    }

    #[test]
    fn a_funding_txid_without_its_vout_is_refused_naming_the_channel() {
        let refused =
            parse_channel(r#""funding_txid":"ab","funding_vout":null"#, "null").unwrap_err();
        assert_eq!(
            refused,
            InvalidResponse::HalfAFunding {
                channel_id: "01".to_string()
            }
        );
    }

    #[test]
    fn confirmations_without_funding_are_refused() {
        let refused = parse_channel(r#""funding_txid":null,"funding_vout":null"#, "3").unwrap_err();
        assert_eq!(
            refused,
            InvalidResponse::ConfirmationsWithoutFunding {
                channel_id: "01".to_string(),
                confirmations: 3
            }
        );
    }

    #[test]
    fn a_balance_reads_when_it_synced_or_that_it_never_has() {
        let parse = |synced_at: &str| {
            let raw: wire::Balance = serde_json::from_str(&format!(
                r#"{{"spendable_msat":"0","pending_msat":"0","pending":[],"uncounted":false,"synced_at":{synced_at}}}"#
            ))
            .unwrap();
            Balance::try_from(raw)
        };
        assert_eq!(
            parse(r#""1970-01-01T00:01:40Z""#).unwrap().synced_at,
            Some(Duration::from_secs(100))
        );
        assert_eq!(parse("null").unwrap().synced_at, None);
        assert!(matches!(
            parse(r#""yesterday""#),
            Err(InvalidResponse::SyncedAt(_))
        ));
    }

    #[test]
    fn pending_parts_validate_invariants_at_the_wire_boundary() {
        let parse = |part: &str| {
            let raw: wire::Balance = serde_json::from_str(&format!(
                r#"{{"spendable_msat":"0","pending_msat":"1000","pending":[{part}],"uncounted":false,"synced_at":null}}"#
            ))
            .unwrap();
            Balance::try_from(raw)
        };

        assert_eq!(
            parse(r#"{"reason":"splicing","amount_msat":"1000","txid":null,"confirmations":null}"#)
                .unwrap()
                .pending_parts,
            vec![PendingPart::Splicing {
                amount: Msat(1_000),
                signed: None,
            }]
        );
        let closing = |channel: &str, height: &str| {
            parse(&format!(
                r#"{{"reason":"closing","amount_msat":"1000","channel_id":"{channel}","unlock_height":{height}}}"#
            ))
            .map(|balance| balance.pending_parts)
        };
        for (height, unlocks) in [
            ("144", Unlocks::AtHeight(144)),
            ("null", Unlocks::Released { held: None }),
        ] {
            assert_eq!(
                closing("cc", height),
                Ok(vec![PendingPart::Closing {
                    amount: Msat(1_000),
                    channel: "cc".to_string(),
                    unlocks,
                }])
            );
        }
        assert_eq!(
            closing("", "null"),
            Err(InvalidResponse::EmptyPendingChannelId)
        );
        let outgoing = |hash: &str| {
            parse(&format!(
                r#"{{"reason":"outgoing","amount_msat":"1000","payment_hash":"{hash}","timeout_height":344}}"#
            ))
            .map(|balance| balance.pending_parts)
        };
        assert_eq!(
            outgoing("ee"),
            Ok(vec![PendingPart::Outgoing {
                amount: Msat(1_000),
                payment_hash: "ee".to_string(),
                timeout_height: 344,
            }])
        );
        assert_eq!(outgoing(""), Err(InvalidResponse::EmptyPendingPaymentHash));
        assert_eq!(
            parse(r#"{"reason":"splicing","amount_msat":"1000","txid":"aa","confirmations":null}"#),
            Err(InvalidResponse::HalfSignedSplice)
        );
        assert_eq!(
            parse(r#"{"reason":"splicing","amount_msat":"1000","txid":null,"confirmations":0}"#),
            Err(InvalidResponse::HalfSignedSplice)
        );
        assert_eq!(
            parse(r#"{"reason":"splicing","amount_msat":"1000","txid":"","confirmations":0}"#),
            Err(InvalidResponse::EmptyPendingTxid { reason: "splicing" })
        );
        assert_eq!(
            parse(r#"{"reason":"unconfirmed","amount_msat":"1000","txid":""}"#),
            Err(InvalidResponse::EmptyPendingTxid {
                reason: "unconfirmed"
            })
        );
        assert_eq!(
            parse(r#"{"reason":"below_fee","amount_msat":"1000","fee_rate_sat_per_vb":0}"#),
            Err(InvalidResponse::InvalidFeeRate {
                field: "fee_rate_sat_per_vb",
                reason: "below_fee",
            })
        );
        assert_eq!(
            parse(
                r#"{"reason":"fee_over_limit","amount_msat":"1000","estimate_sat_per_vb":0,"limit_sat_per_vb":25}"#
            ),
            Err(InvalidResponse::InvalidFeeRate {
                field: "estimate_sat_per_vb",
                reason: "fee_over_limit",
            })
        );
        assert_eq!(
            parse(
                r#"{"reason":"fee_over_share","amount_msat":"1000","fee_msat":"400","max_share_percent":100}"#
            ),
            Err(InvalidResponse::InvalidFeeShare { percent: 100 })
        );
    }

    #[test]
    fn closing_holds_decode_and_reject_impossible_wire_combinations() {
        let parse = |part: &str| {
            let raw: wire::Balance = serde_json::from_str(&format!(
                r#"{{"spendable_msat":"0","pending_msat":"1000","pending":[{part}],"uncounted":false,"synced_at":null}}"#
            ))
            .unwrap();
            Balance::try_from(raw).map(|balance| balance.pending_parts)
        };

        for (held_json, expected) in [
            (
                r#"{"reason":"fee_over_limit","estimate_sat_per_vb":40,"limit_sat_per_vb":25}"#,
                ClosingHold::FeeOverLimit {
                    estimate: SatPerVb::new(40).unwrap(),
                    limit: MaxSweepFeeRate(SatPerVb::new(25).unwrap()),
                },
            ),
            (
                r#"{"reason":"fee_over_share","fee_msat":"500000","max_share_percent":30}"#,
                ClosingHold::FeeOverShare {
                    fee: Msat(500_000),
                    max_share: MaxSweepFeeShare::new(30).unwrap(),
                },
            ),
            (
                r#"{"reason":"uneconomic","fee_msat":"1200000"}"#,
                ClosingHold::Uneconomic {
                    fee: Msat(1_200_000),
                },
            ),
        ] {
            assert_eq!(
                parse(&format!(
                    r#"{{"reason":"closing","amount_msat":"1000","channel_id":"cc","unlock_height":null,"held":{held_json}}}"#
                )),
                Ok(vec![PendingPart::Closing {
                    amount: Msat(1_000),
                    channel: "cc".to_string(),
                    unlocks: Unlocks::Released {
                        held: Some(expected),
                    },
                }])
            );
        }

        assert_eq!(
            parse(
                r#"{"reason":"closing","amount_msat":"1000","channel_id":"cc","unlock_height":144,"held":{"reason":"uneconomic","fee_msat":"1200000"}}"#
            ),
            Err(InvalidResponse::LockedClosingWithHold { unlock_height: 144 })
        );
        for (estimate, limit) in [(25_u64, 25_u64), (20, 25)] {
            assert_eq!(
                parse(&format!(
                    r#"{{"reason":"closing","amount_msat":"1000","channel_id":"cc","unlock_height":null,"held":{{"reason":"fee_over_limit","estimate_sat_per_vb":{estimate},"limit_sat_per_vb":{limit}}}}}"#
                )),
                Err(InvalidResponse::FeeEstimateNotOverLimit {
                    estimate: SatPerVb::new(estimate).unwrap(),
                    limit: SatPerVb::new(limit).unwrap(),
                })
            );
        }
        assert_eq!(
            parse(
                r#"{"reason":"closing","amount_msat":"1000","channel_id":"cc","unlock_height":null,"held":{"reason":"fee_over_limit","estimate_sat_per_vb":0,"limit_sat_per_vb":25}}"#
            ),
            Err(InvalidResponse::InvalidFeeRate {
                field: "estimate_sat_per_vb",
                reason: "closing",
            })
        );
        assert_eq!(
            parse(
                r#"{"reason":"closing","amount_msat":"1000","channel_id":"cc","unlock_height":null,"held":{"reason":"fee_over_share","fee_msat":"500","max_share_percent":100}}"#
            ),
            Err(InvalidResponse::InvalidFeeShare { percent: 100 })
        );
    }

    #[test]
    fn balance_refuses_pending_msat_that_does_not_equal_the_sum_of_its_parts() {
        let raw: wire::Balance = serde_json::from_str(
            r#"{"spendable_msat":"0","pending_msat":"1500","pending":[{"reason":"waiting","amount_msat":"1000"}],"uncounted":false,"synced_at":null}"#,
        )
        .unwrap();
        assert_eq!(
            Balance::try_from(raw),
            Err(InvalidResponse::PendingSumMismatch {
                parts_sum_msat: 1_000,
                pending: Msat(1_500),
            })
        );
        let overflow: wire::Balance = serde_json::from_str(&format!(
            r#"{{"spendable_msat":"0","pending_msat":"0","pending":[{{"reason":"waiting","amount_msat":"{max}"}},{{"reason":"no_channel","amount_msat":"1"}}],"uncounted":false,"synced_at":null}}"#,
            max = u64::MAX,
        ))
        .unwrap();
        assert_eq!(
            Balance::try_from(overflow),
            Err(InvalidResponse::PendingSumMismatch {
                parts_sum_msat: u128::from(u64::MAX) + 1,
                pending: Msat(0),
            })
        );
    }

    #[test]
    fn an_empty_node_id_is_refused() {
        assert_eq!(
            Node::try_from(wire::Node { id: String::new() }),
            Err(InvalidResponse::EmptyNodeId)
        );
    }

    fn parse_invoice(extra: &str) -> Result<Invoice, InvalidResponse> {
        let raw: wire::Invoice = serde_json::from_str(&format!(
            r#"{{"payment_hash":"07","bolt11":"lnbcrt1","qr":"bitcoin:?lightning=LNBCRT1","amount_msat":"1000","description":"","expires_at":null,{extra}}}"#
        ))
        .unwrap();
        Invoice::try_from(raw)
    }

    #[test]
    fn a_paid_invoice_requires_received_and_withheld_amounts_and_no_failure() {
        let paid =
            parse_invoice(r#""state":"paid","received_msat":"900","withheld_msat":"100""#).unwrap();
        assert_eq!(
            paid.state,
            InvoiceState::Paid(Paid {
                received: Msat(900),
                withheld: Msat(100)
            })
        );
        assert_eq!(
            parse_invoice(r#""state":"paid","received_msat":"900""#),
            Err(InvalidResponse::PaidMissingAmounts {
                payment_hash: "07".to_string()
            })
        );
        assert_eq!(
            parse_invoice(
                r#""state":"paid","received_msat":"900","withheld_msat":"100","failure":{"reason":"other"}"#
            ),
            Err(InvalidResponse::EndedInvoiceWithFailure {
                payment_hash: "07".to_string(),
                state: "paid"
            })
        );
    }

    #[test]
    fn an_open_or_expired_invoice_refuses_paid_amounts_and_expired_refuses_failure() {
        assert_eq!(
            parse_invoice(r#""state":"open","received_msat":"900""#),
            Err(InvalidResponse::UnpaidWithAmounts {
                payment_hash: "07".to_string(),
                state: "open"
            })
        );
        assert_eq!(
            parse_invoice(r#""state":"expired","withheld_msat":"100""#),
            Err(InvalidResponse::UnpaidWithAmounts {
                payment_hash: "07".to_string(),
                state: "expired"
            })
        );
        assert_eq!(
            parse_invoice(r#""state":"expired","failure":{"reason":"other"}"#),
            Err(InvalidResponse::EndedInvoiceWithFailure {
                payment_hash: "07".to_string(),
                state: "expired"
            })
        );
    }

    fn parse_made(extra: &str) -> Result<Made, InvalidResponse> {
        parse_made_of(r#""1000""#, r#""open""#, extra)
    }

    fn parse_made_of(amount: &str, state: &str, extra: &str) -> Result<Made, InvalidResponse> {
        let raw: wire::Invoice = serde_json::from_str(&format!(
            r#"{{"payment_hash":"07","bolt11":"lnbcrt1","qr":"bitcoin:?lightning=LNBCRT1","amount_msat":{amount},"description":"","expires_at":null,"state":{state}{extra}}}"#
        ))
        .unwrap();
        Made::try_from(raw)
    }

    #[test]
    fn a_made_invoice_requires_an_lsp_fee_below_its_amount() {
        assert_eq!(
            parse_made(r#","lsp_fee_msat":"999""#),
            Ok(Made {
                bolt11: "lnbcrt1".to_string(),
                lsp_fee: Msat(999),
            })
        );
        assert_eq!(
            parse_made(""),
            Err(InvalidResponse::NoLspFee {
                payment_hash: "07".to_string()
            })
        );
        assert_eq!(
            parse_made_of("null", r#""open""#, r#","lsp_fee_msat":"0""#),
            Err(InvalidResponse::MadeWithoutAmount {
                payment_hash: "07".to_string()
            })
        );
        assert_eq!(
            parse_made(r#","lsp_fee_msat":"1000""#),
            Err(InvalidResponse::LspFeeNotBelowAmount {
                payment_hash: "07".to_string(),
                lsp_fee: Msat(1_000),
                amount: Msat(1_000),
            })
        );
        assert_eq!(
            parse_made(r#","lsp_fee_msat":"1001""#),
            Err(InvalidResponse::LspFeeNotBelowAmount {
                payment_hash: "07".to_string(),
                lsp_fee: Msat(1_001),
                amount: Msat(1_000),
            })
        );
    }

    #[test]
    fn a_made_invoice_must_be_open() {
        assert_eq!(
            parse_made_of(r#""1000""#, r#""expired""#, r#","lsp_fee_msat":"0""#),
            Err(InvalidResponse::MadeEnded {
                payment_hash: "07".to_string(),
                state: "expired"
            })
        );
        assert_eq!(
            parse_made_of(
                r#""1000""#,
                r#""paid""#,
                r#","received_msat":"1000","withheld_msat":"0","lsp_fee_msat":"0""#
            ),
            Err(InvalidResponse::MadeEnded {
                payment_hash: "07".to_string(),
                state: "paid"
            })
        );
    }

    fn parse_payment(extra: &str) -> Result<Payment, InvalidResponse> {
        let raw: wire::Payment = serde_json::from_str(&format!(
            r#"{{"payment_hash":"07","amount_msat":null,{extra}}}"#
        ))
        .unwrap();
        Payment::try_from(raw)
    }

    #[test]
    fn a_succeeded_payment_requires_fee_msat_and_no_failure() {
        assert_eq!(
            parse_payment(r#""state":"succeeded","fee_msat":null"#)
                .unwrap()
                .state,
            PaymentState::Succeeded { fee: None }
        );
        assert_eq!(
            parse_payment(r#""state":"succeeded","fee_msat":"1000""#)
                .unwrap()
                .state,
            PaymentState::Succeeded {
                fee: Some(Msat(1_000))
            }
        );
        assert_eq!(
            parse_payment(r#""state":"succeeded""#),
            Err(InvalidResponse::SucceededMissingFee {
                payment_hash: "07".to_string()
            })
        );
        assert_eq!(
            parse_payment(r#""state":"succeeded","fee_msat":"1000","failure":{"reason":"other"}"#),
            Err(InvalidResponse::NonFailedPaymentWithFailure {
                payment_hash: "07".to_string(),
                state: "succeeded"
            })
        );
    }

    #[test]
    fn a_pending_or_failed_payment_refuses_fee_msat_and_pending_refuses_failure() {
        assert_eq!(
            parse_payment(r#""state":"pending","fee_msat":"10""#),
            Err(InvalidResponse::UnsucceededWithFee {
                payment_hash: "07".to_string(),
                state: "pending"
            })
        );
        assert_eq!(
            parse_payment(r#""state":"failed","fee_msat":null"#),
            Err(InvalidResponse::UnsucceededWithFee {
                payment_hash: "07".to_string(),
                state: "failed"
            })
        );
        assert_eq!(
            parse_payment(r#""state":"pending","failure":{"reason":"other"}"#),
            Err(InvalidResponse::NonFailedPaymentWithFailure {
                payment_hash: "07".to_string(),
                state: "pending"
            })
        );
    }

    #[test]
    fn a_failure_refuses_an_empty_reason_or_a_quote_without_withheld() {
        let raw: wire::Failure =
            serde_json::from_str(r#"{"reason":"","withheld_msat":null}"#).unwrap();
        assert_eq!(
            Failure::try_from(raw),
            Err(InvalidResponse::EmptyFailureReason)
        );
        let raw: wire::Failure =
            serde_json::from_str(r#"{"reason":"lsp_overcharged","quoted_msat":"1000"}"#).unwrap();
        assert_eq!(
            Failure::try_from(raw),
            Err(InvalidResponse::QuotedWithoutWithheld {
                reason: "lsp_overcharged".to_string(),
                quoted: Msat(1_000)
            })
        );
    }

    #[test]
    fn a_failure_shows_its_reason_and_what_the_lsp_kept() {
        let event = parse_event(
            "invoice_payment_failed",
            r#"{"path":"/invoices/07","failure":{"reason":"lsp_overcharged","withheld_msat":"2000000","quoted_msat":"1000000"}}"#,
        )
        .unwrap();
        let StreamEvent::InvoicePaymentFailed { failure, .. } = event else {
            panic!("unexpected {event:?}");
        };
        assert_eq!(
            because(Some(&failure)),
            "lsp_overcharged, the LSP withheld 2000000 msat of the 1000000 msat it quoted"
        );
    }

    #[test]
    fn an_event_refuses_missing_or_unexpected_failure() {
        assert!(matches!(
            parse_event("payment_failed", r#"{"path":"/payments/07"}"#),
            Err(EventError::Invalid {
                source: InvalidResponse::EventMissingFailure { .. },
                ..
            })
        ));
        assert!(matches!(
            parse_event(
                "payment_succeeded",
                r#"{"path":"/payments/07","failure":{"reason":"other"}}"#
            ),
            Err(EventError::Invalid {
                source: InvalidResponse::EventWithUnexpectedFailure { .. },
                ..
            })
        ));
    }

    #[test]
    fn an_invoice_or_payment_event_with_a_held_part_is_refused() {
        let held = r#""held":{"reason":"fee_over_limit","amount_msat":"1000","estimate_sat_per_vb":5,"limit_sat_per_vb":4}"#;
        assert!(matches!(
            parse_event(
                "invoice_paid",
                &format!(r#"{{"path":"/invoices/07",{held}}}"#)
            ),
            Err(EventError::Invalid {
                source: InvalidResponse::EventWithUnexpectedHeld {
                    kind: "invoice_paid",
                    ..
                },
                ..
            })
        ));
        assert!(matches!(
            parse_event(
                "payment_failed",
                &format!(r#"{{"path":"/payments/07","failure":{{"reason":"other"}},{held}}}"#)
            ),
            Err(EventError::Invalid {
                source: InvalidResponse::EventWithUnexpectedHeld {
                    kind: "payment_failed",
                    ..
                },
                ..
            })
        ));
    }

    #[test]
    fn an_unknown_event_type_is_other_and_lagged_is_lagged() {
        assert_eq!(
            parse_event("channel_ready", "not json").unwrap(),
            StreamEvent::Other
        );
        assert_eq!(
            parse_event("lagged", r#"{"missed":3}"#).unwrap(),
            StreamEvent::Lagged
        );
        assert!(matches!(
            parse_event("lagged", "{}"),
            Err(EventError::Json { .. })
        ));
    }

    #[test]
    fn an_empty_address_is_refused() {
        assert_eq!(
            Address::try_from(wire::Address {
                address: String::new(),
                qr: String::new(),
            }),
            Err(InvalidResponse::EmptyAddress)
        );
        let addr = Address::try_from(wire::Address {
            address: "bcrt1qexample".to_string(),
            qr: "bitcoin:BCRT1QEXAMPLE".to_string(),
        })
        .unwrap();
        assert_eq!(addr.to_string(), "bcrt1qexample");
    }

    fn parse_onchain(extra: &str) -> Result<OnchainPayment, InvalidResponse> {
        let id = "ab".repeat(32);
        let raw: wire::OnchainPayment = serde_json::from_str(&format!(
            r#"{{"id":"{id}","address":"bcrt1qexample","amount_msat":"50000000",
            "fee_rate_sat_per_kvb":2000,"estimate_sat_per_kvb":3000,{extra}}}"#
        ))
        .unwrap();
        OnchainPayment::try_from(raw)
    }

    #[test]
    fn onchain_payment_validates_every_state_and_signed_fields() {
        let id = "ab".repeat(32);
        assert_eq!(
            parse_onchain(r#""state":"negotiating""#).unwrap().state,
            OnchainPaymentState::Negotiating
        );
        assert_eq!(
            parse_onchain(
                r#""state":"confirming","txid":"cd","fee_msat":"700000","confirmations":0"#
            )
            .unwrap()
            .state,
            OnchainPaymentState::Confirming {
                txid: "cd".to_string(),
                fee: Some(Msat(700_000)),
            }
        );
        assert_eq!(
            parse_onchain(r#""state":"confirmed","txid":"cd","fee_msat":null,"confirmations":2"#)
                .unwrap()
                .state,
            OnchainPaymentState::Confirmed {
                txid: "cd".to_string(),
                fee: None,
                confirmations: NonZeroU32::new(2).unwrap(),
            }
        );
        assert_eq!(
            parse_onchain(r#""state":"conflicted","txid":"cd","fee_msat":null,"confirmations":0"#)
                .unwrap()
                .state,
            OnchainPaymentState::Conflicted {
                txid: "cd".to_string(),
                fee: None,
            }
        );
        assert!(matches!(
            parse_onchain(r#""state":"failed","failure":{"reason":"peer_disconnected"}"#)
                .unwrap()
                .state,
            OnchainPaymentState::Failed { .. }
        ));
        assert_eq!(
            parse_onchain(r#""state":"negotiating","txid":"cd""#),
            Err(InvalidResponse::OnchainUnsignedWithSignedFields {
                id: id.clone(),
                state: "negotiating",
            })
        );
        assert_eq!(
            parse_onchain(r#""state":"failed""#),
            Err(InvalidResponse::OnchainFailedMissingFailure { id: id.clone() })
        );
        assert_eq!(
            parse_onchain(r#""state":"confirming","txid":"cd","confirmations":0"#),
            Err(InvalidResponse::OnchainSignedMissingFee {
                id: id.clone(),
                state: "confirming",
            })
        );
        assert_eq!(
            parse_onchain(
                r#""state":"confirming","txid":"cd","fee_msat":"700000","confirmations":1"#
            ),
            Err(InvalidResponse::OnchainConfirmationsNonZero {
                id: id.clone(),
                state: "confirming",
                confirmations: 1,
            })
        );
        assert_eq!(
            parse_onchain(
                r#""state":"confirmed","txid":"cd","fee_msat":"700000","confirmations":0"#
            ),
            Err(InvalidResponse::OnchainConfirmedZeroConfirmations { id })
        );
    }

    #[test]
    fn onchain_payment_events_parse_and_validate_failures() {
        let path = format!("/onchain-payments/{}", "ab".repeat(32));
        assert_eq!(
            parse_event(
                EVENT_ONCHAIN_PAYMENT_CONFIRMING,
                &format!(r#"{{"path":"{path}"}}"#)
            )
            .unwrap(),
            StreamEvent::OnchainPaymentConfirming { path: path.clone() }
        );
        assert_eq!(
            parse_event(
                EVENT_ONCHAIN_PAYMENT_CONFIRMED,
                &format!(r#"{{"path":"{path}"}}"#)
            )
            .unwrap(),
            StreamEvent::OnchainPaymentConfirmed { path: path.clone() }
        );
        assert_eq!(
            parse_event(
                EVENT_ONCHAIN_PAYMENT_CONFLICTED,
                &format!(r#"{{"path":"{path}"}}"#)
            )
            .unwrap(),
            StreamEvent::OnchainPaymentConflicted { path: path.clone() }
        );
        assert!(matches!(
            parse_event(
                EVENT_ONCHAIN_PAYMENT_BUMP_FAILED,
                &format!(r#"{{"path":"{path}","failure":{{"reason":"fee_rate_too_low"}}}}"#)
            )
            .unwrap(),
            StreamEvent::OnchainPaymentBumpFailed { .. }
        ));
        assert!(matches!(
            parse_event(
                EVENT_ONCHAIN_PAYMENT_BUMP_FAILED,
                &format!(r#"{{"path":"{path}"}}"#)
            ),
            Err(EventError::Invalid {
                source: InvalidResponse::EventMissingFailure { .. },
                ..
            })
        ));
        assert!(matches!(
            parse_event(
                EVENT_ONCHAIN_PAYMENT_FAILED,
                &format!(r#"{{"path":"{path}","failure":{{"reason":"peer_disconnected"}}}}"#)
            )
            .unwrap(),
            StreamEvent::OnchainPaymentFailed { .. }
        ));
        assert!(matches!(
            parse_event(
                EVENT_ONCHAIN_PAYMENT_FAILED,
                &format!(r#"{{"path":"{path}"}}"#)
            ),
            Err(EventError::Invalid {
                source: InvalidResponse::EventMissingFailure { .. },
                ..
            })
        ));
    }

    #[test]
    fn a_bump_id_is_32_lowercase_hex_digits_on_a_signed_send_or_its_bump_failure() {
        let id = "ab".repeat(32);
        let bump = "4f".repeat(16);
        let signed = r#""state":"confirming","txid":"cd","fee_msat":null,"confirmations":0"#;
        assert_eq!(
            parse_onchain(&format!(r#"{signed},"bump_id":"{bump}""#))
                .unwrap()
                .bump_id,
            Some(BumpId(bump.clone()))
        );
        for bad in [
            String::new(),
            "4F".repeat(16),
            "g".repeat(32),
            "4f".repeat(15),
        ] {
            assert_eq!(
                parse_onchain(&format!(r#"{signed},"bump_id":"{bad}""#)),
                Err(InvalidResponse::InvalidBumpId { value: bad.clone() })
            );
            assert!(matches!(
                parse_event(
                    EVENT_ONCHAIN_PAYMENT_BUMP_FAILED,
                    &format!(
                        r#"{{"path":"/p","bump_id":"{bad}","failure":{{"reason":"other"}}}}"#
                    )
                ),
                Err(EventError::Invalid {
                    source: InvalidResponse::InvalidBumpId { value },
                    ..
                }) if value == bad
            ));
        }
        for (fields, state) in [
            (r#""state":"negotiating""#, "negotiating"),
            (r#""state":"failed","failure":{"reason":"other"}"#, "failed"),
        ] {
            assert_eq!(
                parse_onchain(&format!(r#"{fields},"bump_id":"{bump}""#)),
                Err(InvalidResponse::OnchainUnsignedWithBumpId {
                    id: id.clone(),
                    state,
                })
            );
        }
        assert!(matches!(
            parse_event(
                EVENT_ONCHAIN_PAYMENT_CONFIRMING,
                &format!(r#"{{"path":"/p","bump_id":"{bump}"}}"#)
            ),
            Err(EventError::Invalid {
                source: InvalidResponse::EventWithUnexpectedBumpId { .. },
                ..
            })
        ));
    }

    #[test]
    fn random_onchain_send_id_round_trips_through_from_str() {
        let id = OnchainSendId::random().unwrap();
        assert_eq!(id.to_string().parse::<OnchainSendId>(), Ok(id));
    }

    use serde_json::{Value, json};

    fn h(byte: &str) -> String {
        byte.repeat(32)
    }

    fn problem() -> Value {
        json!({"type": "/problems/activity-unreadable", "title": "t", "status": 500,
               "detail": "d", "causes": ["c"], "record": "r"})
    }

    fn entry(id: &str, status: &str, delta: Option<&str>, kind: &Value) -> Value {
        let mut entry = json!({"id": id, "created_at": "2026-12-25T14:00:00Z",
                               "status": status, "delta_msat": delta, "finalized": true});
        entry
            .as_object_mut()
            .unwrap()
            .extend(kind.as_object().unwrap().clone());
        entry
    }

    fn close(closing_type: &str, state: &str, balance: Option<&str>, loss: Option<&str>) -> Value {
        json!({"kind": "channel_close", "channel_id": h("cc"), "closing_type": closing_type,
               "channel_balance_msat": balance, "claimed_msat": "-3", "fee_msat": null,
               "close_loss_msat": loss, "funding_txid": h("ff"), "funding_vout": 1,
               "state": state, "unlock_height": 9})
    }

    fn activity(value: Value) -> Result<ActivityPage, InvalidResponse> {
        ActivityPage::try_from(serde_json::from_value::<wire::ActivityPage>(value).unwrap())
    }

    fn one_entry(value: &Value) -> Result<ActivityPage, InvalidResponse> {
        activity(json!({"entries": [value], "checkpoint": null, "next": null}))
    }

    fn hex(byte: &str) -> Hex32 {
        Hex32(h(byte))
    }

    #[test]
    #[expect(clippy::too_many_lines, reason = "one case per kind of entry")]
    fn every_activity_kind_converts_to_its_domain_type() {
        let read = |kind: Value| {
            let id = format!("lr_{}", h("01"));
            let page = one_entry(&entry(&id, "failed", Some("-4"), &kind)).unwrap();
            let [ActivityItem::Entry(read)] = page.entries.as_slice() else {
                panic!("{page:?}");
            };
            assert_eq!(
                (
                    read.id,
                    read.created_at,
                    read.status,
                    read.delta,
                    read.finalized
                ),
                (
                    id.parse().unwrap(),
                    parse_rfc3339("2026-12-25T14:00:00Z").unwrap(),
                    ActivityStatus::Failed,
                    Some(SignedMsat(-4)),
                    true
                )
            );
            read.kind.clone()
        };
        assert_eq!(
            read(
                json!({"kind": "anchor_bump", "channel_id": h("cc"), "confirmations": 2,
                "fee_msat": "3", "state": "confirmed", "txid": h("aa")})
            ),
            ActivityKind::AnchorBump {
                channel_id: Some(hex("cc")),
                confirmations: 2,
                fee: Some(Msat(3)),
                state: TxState::Confirmed,
                txid: hex("aa"),
            }
        );
        let closed = |close| ActivityKind::ChannelClose {
            channel_id: hex("cc"),
            claimed: SignedMsat(-3),
            close,
            fee: None,
            funding: Some(Outpoint {
                txid: hex("ff"),
                vout: 1,
            }),
            unlock_height: Some(9),
        };
        assert_eq!(
            read(close("cooperative", "settled", Some("5"), Some("2"))),
            closed(Close::Cooperative {
                balance: Some(Msat(5)),
                stage: CooperativeStage::Settled {
                    loss: Some(SignedMsat(2))
                },
            })
        );
        assert_eq!(
            read(close("cooperative", "closing", Some("5"), None)),
            closed(Close::Cooperative {
                balance: Some(Msat(5)),
                stage: CooperativeStage::Closing,
            })
        );
        for (closing_type, how) in [
            ("local_force", Forced::LocalForce),
            ("other", Forced::Other),
            ("remote_force", Forced::RemoteForce),
            ("revoked", Forced::Revoked),
        ] {
            assert_eq!(
                read(close(closing_type, "closing", None, None)),
                closed(Close::Forced {
                    how,
                    state: CloseState::Closing
                })
            );
        }
        assert_eq!(
            read(
                json!({"kind": "ln_receive", "amount_msat": "9007199254740993",
                "fee_msat": "0", "payment_hash": h("ee")})
            ),
            ActivityKind::LnReceive {
                amount: Msat(9_007_199_254_740_993),
                fee: Msat(0),
                payment_hash: h("ee").parse().unwrap(),
            }
        );
        assert_eq!(
            read(json!({"kind": "ln_send", "amount_msat": "1",
                "failure": {"reason": "route_not_found"}, "fee_msat": null,
                "payment_hash": h("ee")})),
            ActivityKind::LnSend {
                amount: Msat(1),
                failure: Some(Failure {
                    reason: "route_not_found".to_string(),
                    lsp_fee: None
                }),
                fee: None,
                payment_hash: h("ee").parse().unwrap(),
            }
        );
        assert_eq!(
            read(
                json!({"kind": "onchain_deposit", "amount_msat": "1", "confirmations": 0,
                "state": "conflicted", "txid": h("aa")})
            ),
            ActivityKind::OnchainDeposit {
                amount: Msat(1),
                confirmations: 0,
                state: TxState::Conflicted,
                txid: hex("aa"),
            }
        );
        assert_eq!(
            read(
                json!({"kind": "onchain_send", "onchain_payment_id": h("04"),
                "address": "bcrt1q", "amount_msat": null, "fee_msat": "1", "returned_msat": "2",
                "confirmations": 0, "state": "negotiating", "txid": null})
            ),
            ActivityKind::OnchainSend {
                address: "bcrt1q".to_string(),
                amount: None,
                confirmations: 0,
                fee: Some(Msat(1)),
                id: h("04").parse().unwrap(),
                returned: Msat(2),
                state: SendState::Negotiating,
                txid: None,
            }
        );
        assert_eq!(
            read(
                json!({"kind": "splice_in", "added_msat": "5", "confirmations": 1,
                "fee_msat": "3", "state": "unconfirmed", "txid": h("aa")})
            ),
            ActivityKind::SpliceIn {
                added: Msat(5),
                confirmations: 1,
                fee: Msat(3),
                state: SpliceState::Unconfirmed,
                txid: Some(hex("aa")),
            }
        );
        assert_eq!(
            read(json!({"kind": "unattributed"})),
            ActivityKind::Unattributed
        );
    }

    #[test]
    fn a_page_converts_its_checkpoint_cursor_and_unreadable_entries() {
        let id = format!("lr_{}", h("07"));
        let page = activity(json!({
            "entries": [{"id": id, "problem": problem()}, {"problem": problem()}],
            "checkpoint": {"opening_balance_msat": null, "checkpoint_balance_msat": "-7",
                "checkpoint_count": 50, "updated_at": "2026-12-25T14:00:00Z"},
            "next": "activity.31",
        }))
        .unwrap();
        let problem = Box::new(ItemProblem {
            kind: "/problems/activity-unreadable".to_string(),
            title: "t".to_string(),
            detail: "d".to_string(),
            causes: vec!["c".to_string()],
        });
        assert_eq!(
            page,
            ActivityPage {
                entries: vec![
                    ActivityItem::Problem {
                        id: Some(id.parse().unwrap()),
                        problem: problem.clone()
                    },
                    ActivityItem::Problem { id: None, problem },
                ],
                checkpoint: Some(Checkpoint {
                    opening_balance: None,
                    balance: SignedMsat(-7),
                    count: 50,
                    updated_at: parse_rfc3339("2026-12-25T14:00:00Z").unwrap(),
                }),
                next: Some("activity.31".parse().unwrap()),
            }
        );
    }

    #[test]
    fn invalid_activity_data_is_refused_naming_what_is_wrong() {
        let id = format!("lr_{}", h("01"));
        let parsed: ActivityId = id.parse().unwrap();
        let receive = |hash: &str| {
            json!({"kind": "ln_receive", "amount_msat": "1", "fee_msat": "0",
                   "payment_hash": hash})
        };
        assert_eq!(
            one_entry(&entry(&id, "settled", None, &receive("ee"))),
            Err(InvalidResponse::NotHex32 {
                field: "payment_hash",
                value: "ee".to_string()
            })
        );
        assert!(matches!(
            one_entry(&entry("zz_00", "settled", None, &receive(&h("ee")))),
            Err(InvalidResponse::ActivityId(ActivityIdError::UnknownPrefix { key, .. }))
                if key == "zz_00"
        ));
        let mut yesterday = entry(&id, "settled", None, &receive(&h("ee")));
        yesterday["created_at"] = json!("yesterday");
        assert!(matches!(
            one_entry(&yesterday),
            Err(InvalidResponse::Time {
                field: "created_at",
                ..
            })
        ));
        for (closing_type, state, balance, loss, field) in [
            (
                "revoked",
                "settled",
                Some("5"),
                None,
                "channel_balance_msat",
            ),
            ("local_force", "settled", None, Some("1"), "close_loss_msat"),
            (
                "cooperative",
                "closing",
                Some("5"),
                Some("1"),
                "close_loss_msat",
            ),
        ] {
            assert_eq!(
                one_entry(&entry(
                    &id,
                    "settled",
                    None,
                    &close(closing_type, state, balance, loss)
                )),
                Err(InvalidResponse::CloseFieldRuledOut { id: parsed, field })
            );
        }
        let mut half = close("revoked", "settled", None, None);
        half["funding_vout"] = Value::Null;
        assert_eq!(
            one_entry(&entry(&id, "settled", None, &half)),
            Err(InvalidResponse::HalfAFunding {
                channel_id: h("cc")
            })
        );
        let pending = json!({"kind": "ln_send", "amount_msat": "1",
            "failure": {"reason": "route_not_found"}, "fee_msat": null, "payment_hash": h("ee")});
        assert_eq!(
            one_entry(&entry(&id, "pending", None, &pending)),
            Err(InvalidResponse::ActivityFailureNotFailed { id: parsed })
        );
        assert_eq!(
            activity(json!({"entries": [], "checkpoint": null, "next": ""})),
            Err(InvalidResponse::EmptyField { field: "next" })
        );
        let mut untyped = problem();
        untyped["type"] = json!("");
        assert_eq!(
            one_entry(&json!({ "problem": untyped })),
            Err(InvalidResponse::EmptyField {
                field: "problem type"
            })
        );
    }

    fn invoice(state: &str, extra: &Value) -> Value {
        let mut invoice = json!({"payment_hash": h("ab"), "bolt11": "lnbcrt1",
            "qr": "bitcoin:?lightning=LNBCRT1", "amount_msat": "1000",
            "description": "coffee", "expires_at": "2026-12-25T15:00:00Z", "state": state});
        invoice
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        json!({"path": format!("/invoices/{}", h("ab")),
               "created_at": "2026-12-25T14:00:00Z", "invoice": invoice})
    }

    fn invoices(value: Value) -> Result<InvoicePage, InvalidResponse> {
        InvoicePage::try_from(serde_json::from_value::<wire::Invoices>(value).unwrap())
    }

    #[test]
    fn every_invoice_entry_converts_to_its_domain_type() {
        let page = invoices(json!({"entries": [
            invoice("open", &json!({})),
            invoice("open", &json!({"failure":
                {"reason": "fee", "withheld_msat": "2", "quoted_msat": "1"}})),
            invoice("expired", &json!({})),
            invoice("paid", &json!({"received_msat": "999", "withheld_msat": "1"})),
            {"path": format!("/invoices/{}", h("cd")), "created_at": null, "problem": problem()},
            {"created_at": "2026-12-25T14:00:00Z", "problem": problem()},
        ], "next": "invoices.31"}))
        .unwrap();
        let listed = |state| {
            InvoiceItem::Invoice(Box::new(ListedInvoice {
                created_at: parse_rfc3339("2026-12-25T14:00:00Z").unwrap(),
                payment_hash: h("ab").parse().unwrap(),
                amount: Some(Msat(1_000)),
                description: "coffee".to_string(),
                expires_at: Some(parse_rfc3339("2026-12-25T15:00:00Z").unwrap()),
                invoice: Invoice {
                    bolt11: "lnbcrt1".to_string(),
                    state,
                },
            }))
        };
        let unreadable = |payment_hash, created_at| InvoiceItem::Problem {
            payment_hash,
            created_at,
            problem: Box::new(
                ItemProblem::try_from(
                    serde_json::from_value::<wire::ProblemDetails>(problem()).unwrap(),
                )
                .unwrap(),
            ),
        };
        assert_eq!(
            page,
            InvoicePage {
                entries: vec![
                    listed(InvoiceState::Open { failure: None }),
                    listed(InvoiceState::Open {
                        failure: Some(Failure {
                            reason: "fee".to_string(),
                            lsp_fee: Some(LspFee::Overcharged {
                                withheld: Msat(2),
                                quoted: Msat(1)
                            }),
                        })
                    }),
                    listed(InvoiceState::Expired),
                    listed(InvoiceState::Paid(Paid {
                        received: Msat(999),
                        withheld: Msat(1)
                    })),
                    unreadable(Some(h("cd").parse().unwrap()), None),
                    unreadable(None, Some(parse_rfc3339("2026-12-25T14:00:00Z").unwrap())),
                ],
                next: Some("invoices.31".parse().unwrap()),
            }
        );
    }

    #[test]
    fn invalid_invoice_entries_are_refused_naming_what_is_wrong() {
        let one = |entry: Value| invoices(json!({"entries": [entry], "next": null}));
        let mut elsewhere = invoice("open", &json!({}));
        elsewhere["path"] = json!("/invoices/other");
        assert_eq!(
            one(elsewhere),
            Err(InvalidResponse::InvoicePath {
                path: "/invoices/other".to_string(),
                payment_hash: Some(h("ab"))
            })
        );
        assert_eq!(
            one(json!({"path": "/payments/1", "created_at": null, "problem": problem()})),
            Err(InvalidResponse::InvoicePath {
                path: "/payments/1".to_string(),
                payment_hash: None
            })
        );
        assert_eq!(
            one(invoice("paid", &json!({}))),
            Err(InvalidResponse::PaidMissingAmounts {
                payment_hash: h("ab")
            })
        );
        assert!(matches!(
            one(invoice("open", &json!({"expires_at": "soon"}))),
            Err(InvalidResponse::Time {
                field: "expires_at",
                ..
            })
        ));
    }

    #[test]
    fn a_channel_closed_event_needs_its_channel_and_closing_type_and_only_it_may_carry_them() {
        let id = "cc".repeat(32);
        let data =
            format!(r#"{{"path":"/channels","channel_id":"{id}","closing_type":"cooperative"}}"#);
        assert_eq!(
            parse_event("channel_closed", &data).unwrap(),
            StreamEvent::ChannelClosed {
                channel_id: id.parse().unwrap(),
                closing_type: ClosingType::Cooperative,
            }
        );
        let missing = parse_event("channel_closed", r#"{"path":"/channels"}"#);
        assert!(matches!(
            missing,
            Err(EventError::Invalid {
                source: InvalidResponse::EventMissingClose { .. },
                ..
            })
        ));
        let elsewhere = parse_event("invoice_paid", &data);
        assert!(matches!(
            elsewhere,
            Err(EventError::Invalid {
                source: InvalidResponse::EventWithUnexpectedClose { .. },
                ..
            })
        ));
    }

    #[test]
    fn a_balances_close_deposit_is_read_in_whole_satoshis() {
        let read = |min: &str| {
            let raw: wire::Balance = serde_json::from_str(&format!(
                r#"{{"spendable_msat":"0","pending_msat":"0","pending":[],"uncounted":false,
                "close_needs_coins":{{"min_msat":"{min}","recommended_msat":"1200000",
                "unconfirmed_msat":"0"}}}}"#
            ))
            .unwrap();
            Balance::try_from(raw).map(|balance| balance.close_needs_coins)
        };
        assert_eq!(
            read("546000"),
            Ok(Some(CloseFundingNeeded {
                min: Sat(546),
                recommended: Sat(1_200),
                unconfirmed: Sat(0),
            }))
        );
        assert_eq!(
            read("546001"),
            Err(InvalidResponse::CloseFundingNotWholeSats {
                field: "min_msat",
                amount: Msat(546_001),
            })
        );
    }

    #[test]
    fn a_recovery_response_validates_txids_and_whole_satoshis() {
        let txid = "ab".repeat(32);
        let parse = |body: &str| {
            let raw: wire::RecoverResponse = serde_json::from_str(body).unwrap();
            Recovery::try_from(raw)
        };
        let valid = parse(&format!(
            r#"{{"scanned_scripts":2000,"outputs_found":2,"new_sweeps":[{{"txid":"{txid}","swept_msat":"49000000","fee_msat":"1000000"}}],"pending_sweeps":[],"previewed_sweeps":[{{"inputs":1,"swept_msat":"49000000","fee_msat":"1000000"}},{{"inputs":1,"swept_msat":"48000000","fee_msat":"2000000","replaces":"{txid}"}}],"skipped_uneconomic_outputs":0,"unconfirmed_outputs_count":1,"unconfirmed_msat":"5000000"}}"#
        ))
        .unwrap();
        assert_eq!(valid.new_sweeps.len(), 1);
        assert_eq!(valid.new_sweeps[0].swept, Sat(49_000));
        assert_eq!(valid.new_sweeps[0].fee, Sat(1_000));
        assert_eq!(valid.previewed_sweeps[0].inputs, 1);
        assert_eq!(valid.previewed_sweeps[0].replaces, None);
        assert_eq!(
            valid.previewed_sweeps[1]
                .replaces
                .as_ref()
                .map(ToString::to_string),
            Some(txid.clone())
        );
        assert_eq!(valid.unconfirmed_outputs_count, 1);
        assert_eq!(valid.unconfirmed, Sat(5_000));

        assert!(matches!(
            parse(
                r#"{"scanned_scripts":2000,"outputs_found":1,"new_sweeps":[],"pending_sweeps":[],"previewed_sweeps":[{"inputs":1,"swept_msat":"48000000","fee_msat":"2000000","replaces":"not-a-txid"}],"skipped_uneconomic_outputs":0,"unconfirmed_outputs_count":0,"unconfirmed_msat":"0"}"#
            ),
            Err(InvalidResponse::NotHex32 {
                field: "replaces",
                ..
            })
        ));

        assert_eq!(
            parse(&format!(
                r#"{{"scanned_scripts":2000,"outputs_found":1,"new_sweeps":[{{"txid":"{txid}","swept_msat":"49000001","fee_msat":"1000000"}}],"pending_sweeps":[],"previewed_sweeps":[],"skipped_uneconomic_outputs":0,"unconfirmed_outputs_count":0,"unconfirmed_msat":"0"}}"#
            )),
            Err(InvalidResponse::AmountNotWholeSats {
                field: "swept_msat",
                amount: Msat(49_000_001),
            })
        );

        assert!(matches!(
            parse(
                r#"{"scanned_scripts":2000,"outputs_found":1,"new_sweeps":[{"txid":"not-a-txid","swept_msat":"49000000","fee_msat":"1000000"}],"pending_sweeps":[],"previewed_sweeps":[],"skipped_uneconomic_outputs":0,"unconfirmed_outputs_count":0,"unconfirmed_msat":"0"}"#
            ),
            Err(InvalidResponse::NotHex32 { field: "txid", .. })
        ));
    }
}
