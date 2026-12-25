//! Spec 01, The API: the CLI's valid-only domain types, converted from `tender_api` wire structs
//! at the HTTP/SSE boundary so invalid combinations never reach logic or rendering.

use std::fmt::{self, Write as _};
use std::num::NonZeroU32;
use std::str::FromStr;
use std::time::Duration;

use tender_api::time::{NotRfc3339, parse_rfc3339};
use tender_api::{
    self as wire, EVENT_INVOICE_EXPIRED, EVENT_INVOICE_PAID, EVENT_INVOICE_PAYMENT_FAILED,
    EVENT_LAGGED, EVENT_ONCHAIN_PAYMENT_BUMP_FAILED, EVENT_ONCHAIN_PAYMENT_CONFIRMED,
    EVENT_ONCHAIN_PAYMENT_CONFIRMING, EVENT_ONCHAIN_PAYMENT_CONFLICTED,
    EVENT_ONCHAIN_PAYMENT_FAILED, EVENT_PAYMENT_FAILED, EVENT_PAYMENT_SUCCEEDED,
};
use tender_core::amount::Msat;
use tender_core::balance::{PendingPart, SignedSplice};
use tender_core::closing::Unlocks;
use tender_core::fee_limit::MaxRoutingFee;
use tender_core::fee_rate::{MaxOnchainFeeRate, SatPerVb};
use tender_core::invoice::Paid;
use tender_core::splice_in::MaxSpliceInFeeShare;

/// A response or event that parsed as JSON but broke the API's invariants.
#[derive(Debug, Eq, PartialEq, thiserror::Error)]
pub enum InvalidResponse {
    #[error("channel {channel_id} reports {confirmations} confirmations with no funding output")]
    ConfirmationsWithoutFunding {
        channel_id: String,
        confirmations: u32,
    },
    #[error("the daemon returned an empty address")]
    EmptyAddress,
    #[error("a failure object has an empty reason")]
    EmptyFailureReason,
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
    #[error("event {kind} for {path} is missing its failure object")]
    EventMissingFailure { kind: &'static str, path: String },
    #[error("event {kind} for {path} carries an unexpected failure")]
    EventWithUnexpectedFailure { kind: &'static str, path: String },
    #[error("event {kind} for {path} carries an unexpected held part")]
    EventWithUnexpectedHeld { kind: &'static str, path: String },
    #[error("channel {channel_id} names a funding txid or vout without the other")]
    HalfAFunding { channel_id: String },
    #[error("pending splicing part names a txid or confirmations without the other")]
    HalfSignedSplice,
    #[error("pending {reason} part has zero {field}")]
    InvalidFeeRate {
        field: &'static str,
        reason: &'static str,
    },
    #[error("pending fee_over_share part has max_share_percent {percent} outside 1..=99")]
    InvalidFeeShare { percent: u8 },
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

/// What amount an on-chain send asks for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OnchainAmount {
    All,
    Exact(Msat),
}

/// A named on-chain fee rate, optionally allowed below the current estimate.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct OnchainFeeRate {
    pub sat_per_vb: u64,
    pub below_estimate: bool,
}

/// Outgoing on-chain send parameters.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct OnchainPaymentRequest {
    pub id: OnchainSendId,
    pub address: String,
    pub amount: OnchainAmount,
    pub fee_rate: Option<OnchainFeeRate>,
    pub send_anyway: bool,
}

impl fmt::Display for OnchainPaymentRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.amount {
            OnchainAmount::All => write!(f, "pay {} all (id {})", self.address, self.id),
            OnchainAmount::Exact(amount) => {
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
    pub amount: Option<Msat>,
    pub max_routing_fee: Option<MaxRoutingFee>,
}

impl fmt::Display for PaymentRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "pay {}", self.bolt11)?;
        if let Some(amount) = self.amount {
            write!(f, " ({amount})")?;
        }
        Ok(())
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
        } => {
            if channel_id.is_empty() {
                return Err(InvalidResponse::EmptyPendingChannelId);
            }
            Ok(PendingPart::Closing {
                amount: amount_msat.0,
                channel: channel_id,
                unlocks: unlock_height.map_or(Unlocks::Released, Unlocks::AtHeight),
            })
        }
        wire::PendingPart::FeeOverLimit {
            amount_msat,
            estimate_sat_per_vb,
            limit_sat_per_vb,
        } => Ok(PendingPart::FeeOverLimit {
            amount: amount_msat.0,
            estimate: rate(estimate_sat_per_vb, "fee_over_limit", "estimate_sat_per_vb")?,
            limit: MaxOnchainFeeRate(rate(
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
    pub fee_rate: SatPerVb,
    pub estimate: SatPerVb,
    pub state: OnchainPaymentState,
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
        let fee_rate = SatPerVb::new(payment.fee_rate_sat_per_vb).map_err(|_| {
            InvalidResponse::OnchainInvalidRate {
                id: payment.id.clone(),
                field: "fee_rate_sat_per_vb",
            }
        })?;
        let estimate = SatPerVb::new(payment.estimate_sat_per_vb).map_err(|_| {
            InvalidResponse::OnchainInvalidRate {
                id: payment.id.clone(),
                field: "estimate_sat_per_vb",
            }
        })?;
        let state = onchain_state_from_wire(
            payment.id,
            payment.state,
            payment.txid,
            payment.fee_msat,
            payment.confirmations,
            payment.failure,
        )?;
        Ok(Self {
            id,
            address: payment.address,
            amount: payment.amount_msat.map(|amount| amount.0),
            fee_rate,
            estimate,
            state,
        })
    }
}

/// A validated event from the daemon's SSE stream.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StreamEvent {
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
        EVENT_INVOICE_EXPIRED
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

/// Parses and validates one SSE event into a domain [`StreamEvent`].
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
    let no_held = |name: &'static str, changed: wire::Changed| {
        if changed.held.is_some() {
            Err(invalid(InvalidResponse::EventWithUnexpectedHeld {
                kind: name,
                path: changed.path,
            }))
        } else {
            Ok(changed)
        }
    };
    let no_failure = |name: &'static str, changed: wire::Changed| {
        let changed = no_held(name, changed)?;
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
        let changed = no_held(name, changed)?;
        let failure = changed.failure.ok_or_else(|| {
            invalid(InvalidResponse::EventMissingFailure {
                kind: name,
                path: changed.path.clone(),
            })
        })?;
        Ok((changed.path, Failure::try_from(failure).map_err(invalid)?))
    };
    match kind {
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
            let (path, failure) = with_failure(EVENT_ONCHAIN_PAYMENT_BUMP_FAILED, changed)?;
            Ok(StreamEvent::OnchainPaymentBumpFailed { path, failure })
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
        for (height, unlocks) in [("144", Unlocks::AtHeight(144)), ("null", Unlocks::Released)] {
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
            "fee_rate_sat_per_vb":2,"estimate_sat_per_vb":3,{extra}}}"#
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
    fn random_onchain_send_id_round_trips_through_from_str() {
        let id = OnchainSendId::random().unwrap();
        assert_eq!(id.to_string().parse::<OnchainSendId>(), Ok(id));
    }
}
