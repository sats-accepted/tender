//! Spec 01, The API: shared wire types, RFC 3339 timestamps, lowercase-hex hashes and the SSE
//! stream parser for `tenderd`'s HTTP API. Spec 01, Boundaries & constraints: the socket's default
//! path.

mod amount;
pub mod hex;
pub mod sse;
pub mod time;

use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};
use tender_core::fee_rate;
use tender_core::network::Network;

pub use self::amount::{MsatString, SignedMsatString};

/// The socket's path under `XDG_RUNTIME_DIR` when none is named, for a daemon of `network`.
pub fn default_socket(network: Network) -> PathBuf {
    Path::new("tender").join(network.dir()).join("tenderd.sock")
}

/// Prefix of every RFC 9457 `type` URI the daemon answers.
pub const PROBLEM_PREFIX: &str = "/problems/";
/// RFC 9457 `type` URI when the channel to close is already closing.
pub const PROBLEM_CHANNEL_ALREADY_CLOSING: &str = "/problems/channel-already-closing";
/// RFC 9457 `type` URI when another send to the same address and amount may still confirm.
pub const PROBLEM_ONCHAIN_PAYMENT_DUPLICATE: &str = "/problems/onchain-payment-duplicate";
/// RFC 9457 `type` URI when a send on chain under this id already exists and cannot be retried.
pub const PROBLEM_ONCHAIN_PAYMENT_EXISTS: &str = "/problems/onchain-payment-exists";
/// RFC 9457 `type` URI when a send on chain's id is reused with a different request.
pub const PROBLEM_ONCHAIN_PAYMENT_ID_CONFLICT: &str = "/problems/onchain-payment-id-conflict";
/// RFC 9457 `type` URI when the text to pay names another invoice the wallet already sent to.
pub const PROBLEM_OTHER_INVOICE_SENT: &str = "/problems/other-invoice-sent";
/// RFC 9457 `type` URI when a send to the invoice is already pending or succeeded.
pub const PROBLEM_PAYMENT_EXISTS: &str = "/problems/payment-exists";
/// RFC 9457 `type` URI when the wallet is stopping.
pub const PROBLEM_STOPPING: &str = "/problems/stopping";

pub const EVENT_CHANNEL_CLOSED: &str = "channel_closed";
pub const EVENT_INVOICE_EXPIRED: &str = "invoice_expired";
pub const EVENT_INVOICE_PAID: &str = "invoice_paid";
pub const EVENT_INVOICE_PAYMENT_FAILED: &str = "invoice_payment_failed";
pub const EVENT_LAGGED: &str = "lagged";
pub const EVENT_ONCHAIN_PAYMENT_BUMP_FAILED: &str = "onchain_payment_bump_failed";
pub const EVENT_ONCHAIN_PAYMENT_CONFIRMED: &str = "onchain_payment_confirmed";
pub const EVENT_ONCHAIN_PAYMENT_CONFIRMING: &str = "onchain_payment_confirming";
pub const EVENT_ONCHAIN_PAYMENT_CONFLICTED: &str = "onchain_payment_conflicted";
pub const EVENT_ONCHAIN_PAYMENT_FAILED: &str = "onchain_payment_failed";
pub const EVENT_ONCHAIN_RECEIVED: &str = "onchain_received";
pub const EVENT_PAYMENT_FAILED: &str = "payment_failed";
pub const EVENT_PAYMENT_SUCCEEDED: &str = "payment_succeeded";
pub const EVENT_SPLICE_IN_CONFIRMED: &str = "splice_in_confirmed";
pub const EVENT_SPLICE_IN_FAILED: &str = "splice_in_failed";
pub const EVENT_SPLICE_IN_HELD: &str = "splice_in_held";
pub const EVENT_SPLICE_IN_STARTED: &str = "splice_in_started";

/// Every event type the daemon's stream sends, in the order of the constants above: a client
/// built from it listens for these and no others.
pub const EVENT_NAMES: [&str; 17] = [
    EVENT_CHANNEL_CLOSED,
    EVENT_INVOICE_EXPIRED,
    EVENT_INVOICE_PAID,
    EVENT_INVOICE_PAYMENT_FAILED,
    EVENT_LAGGED,
    EVENT_ONCHAIN_PAYMENT_BUMP_FAILED,
    EVENT_ONCHAIN_PAYMENT_CONFIRMED,
    EVENT_ONCHAIN_PAYMENT_CONFIRMING,
    EVENT_ONCHAIN_PAYMENT_CONFLICTED,
    EVENT_ONCHAIN_PAYMENT_FAILED,
    EVENT_ONCHAIN_RECEIVED,
    EVENT_PAYMENT_FAILED,
    EVENT_PAYMENT_SUCCEEDED,
    EVENT_SPLICE_IN_CONFIRMED,
    EVENT_SPLICE_IN_FAILED,
    EVENT_SPLICE_IN_HELD,
    EVENT_SPLICE_IN_STARTED,
];

/// The wallet's Lightning node.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Node {
    /// The node's ID: its public key, as hex.
    pub id: String,
}

/// Whether an activity entry's money has moved (spec 01, The API).
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum ActivityStatus {
    Failed,
    Pending,
    Settled,
}

/// Where a channel close is in its life.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum ActivityCloseState {
    Closing,
    Settled,
}

/// Where the transaction of a deposit or an anchor bump is.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum ActivityTxState {
    Confirmed,
    Conflicted,
    Unconfirmed,
}

/// Where a splice-in is in its life.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum ActivitySpliceState {
    Confirmed,
    Conflicted,
    Failed,
    Unconfirmed,
}

/// How a channel was closed.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum ActivityClosingType {
    Cooperative,
    LocalForce,
    Other,
    RemoteForce,
    Revoked,
}

/// What an activity entry records, tagged by `kind` (spec 01, The API; spec 03, The activity
/// feed).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ActivityKind {
    AnchorBump {
        channel_id: Option<String>,
        confirmations: u32,
        fee_msat: Option<MsatString>,
        state: ActivityTxState,
        txid: String,
    },
    ChannelClose {
        channel_id: String,
        closing_type: ActivityClosingType,
        /// The wallet's balance before a cooperative close; null for any other.
        channel_balance_msat: Option<MsatString>,
        claimed_msat: SignedMsatString,
        fee_msat: Option<MsatString>,
        /// What a settled cooperative close lost beyond its fee; null until then.
        close_loss_msat: Option<SignedMsatString>,
        funding_txid: Option<String>,
        funding_vout: Option<u32>,
        state: ActivityCloseState,
        unlock_height: Option<u32>,
    },
    LnReceive {
        amount_msat: MsatString,
        fee_msat: MsatString,
        payment_hash: String,
    },
    /// Its state is the entry's `status`.
    LnSend {
        amount_msat: MsatString,
        failure: Option<Failure>,
        fee_msat: Option<MsatString>,
        payment_hash: String,
    },
    OnchainDeposit {
        amount_msat: MsatString,
        confirmations: u32,
        state: ActivityTxState,
        txid: String,
    },
    OnchainSend {
        /// The send's id at `/onchain-payments/{id}`.
        onchain_payment_id: String,
        address: String,
        amount_msat: Option<MsatString>,
        fee_msat: Option<MsatString>,
        /// What of the amount and fee came back to the wallet's own addresses.
        returned_msat: MsatString,
        confirmations: u32,
        state: OnchainPaymentState,
        txid: Option<String>,
    },
    SpliceIn {
        added_msat: MsatString,
        confirmations: u32,
        fee_msat: MsatString,
        state: ActivitySpliceState,
        txid: Option<String>,
    },
    /// A change of the balance that no other entry accounts for.
    Unattributed {},
}

/// One entry of the activity feed.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ActivityEntry {
    pub id: String,
    /// When the entry was first recorded, as RFC 3339 in UTC.
    pub created_at: String,
    pub status: ActivityStatus,
    /// The entry's change to the wallet's balance; null while it is not yet known.
    pub delta_msat: Option<SignedMsatString>,
    /// Whether the entry is final, by confirmation depth where it has one, and so may be folded
    /// into the checkpoint; a late sweep or coalesced drift can still update it.
    pub finalized: bool,
    #[serde(flatten)]
    pub kind: ActivityKind,
}

/// One item in a page of activity: either the entry or a problem reading it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(untagged)]
pub enum ActivityPageItem {
    Entry(Box<ActivityEntry>),
    Problem {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        problem: Box<ProblemDetails>,
    },
}

/// What the feed no longer lists, folded into totals, and the balance it began from.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ActivityCheckpoint {
    /// The balance from before the feed's first entry; null until the wallet records it.
    pub opening_balance_msat: Option<SignedMsatString>,
    /// The sum of the folded entries' changes.
    pub checkpoint_balance_msat: SignedMsatString,
    /// How many entries were folded.
    pub checkpoint_count: u64,
    pub updated_at: String,
}

/// One page of the activity feed, newest first by creation order (spec 01, The API).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ActivityPage {
    pub entries: Vec<ActivityPageItem>,
    /// Null on every page but the last.
    pub checkpoint: Option<ActivityCheckpoint>,
    pub next: Option<String>,
}

/// A new address of the node's on-chain wallet (spec 03, Addresses and deposits).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Address {
    pub address: String,
    /// The text of its QR code: the BIP 321 URI `bitcoin:` and `address`, uppercase if it is
    /// segwit.
    pub qr: String,
}

/// Why a released closed-channel output is currently held from automatic sweeping (spec 03, The
/// balance). When several released outputs of one channel are held, `fee_msat` is the largest
/// standalone fee of any single held output on that channel.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum ClosingHold {
    FeeOverLimit {
        estimate_sat_per_vb: u64,
        limit_sat_per_vb: u64,
    },
    FeeOverShare {
        fee_msat: MsatString,
        max_share_percent: u8,
    },
    Uneconomic {
        fee_msat: MsatString,
    },
}

/// One part of `pending_msat`, tagged by its `reason` (spec 01, The API; spec 03, The balance).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum PendingPart {
    BelowDust {
        amount_msat: MsatString,
        added_msat: MsatString,
        limit_msat: MsatString,
    },
    BelowFee {
        amount_msat: MsatString,
        fee_rate_sat_per_vb: u64,
    },
    Closing {
        amount_msat: MsatString,
        channel_id: String,
        /// The block that releases the funds, as LDK expects; null once they are.
        unlock_height: Option<u32>,
        /// Present when `unlock_height` is null and the sweeper holds the output under policy or
        /// economics.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        held: Option<ClosingHold>,
    },
    FeeOverLimit {
        amount_msat: MsatString,
        estimate_sat_per_vb: u64,
        limit_sat_per_vb: u64,
    },
    FeeOverShare {
        amount_msat: MsatString,
        fee_msat: MsatString,
        max_share_percent: u8,
    },
    IncomingPayment {
        amount_msat: MsatString,
    },
    NoChannel {
        amount_msat: MsatString,
    },
    Outgoing {
        amount_msat: MsatString,
        payment_hash: String,
        /// The block after which the send can time out, which is no promise that it returns.
        timeout_height: u32,
    },
    Splicing {
        amount_msat: MsatString,
        txid: Option<String>,
        confirmations: Option<u32>,
    },
    Unconfirmed {
        amount_msat: MsatString,
        txid: String,
    },
    Waiting {
        amount_msat: MsatString,
    },
}

/// What the wallet can spend, and what is pending beside it.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Balance {
    /// What the wallet can send now.
    pub spendable_msat: MsatString,
    /// Not spendable and not resolved, and never added to `spendable_msat`.
    pub pending_msat: MsatString,
    /// The parts of `pending_msat`, each with why it waits.
    pub pending: Vec<PendingPart>,
    /// Whether some funds of a closing or closed channel, a send in flight that is not known to
    /// be pending, an unrecorded splice-in, or unaccounted locked coins may be left out.
    pub uncounted: bool,
    /// When the node's chain view last synced, the older of its Lightning and on-chain
    /// wallets', as RFC 3339 in UTC; null until both have. A close or a confirmation since is
    /// not in the balance.
    pub synced_at: Option<String>,
    /// When the node's Lightning wallet last synced, as RFC 3339 in UTC; null until it has.
    pub lightning_synced_at: Option<String>,
    /// When the node's on-chain wallet last synced, as RFC 3339 in UTC; null until it has.
    pub onchain_synced_at: Option<String>,
    /// Present while a force-close or an HTLC claim cannot broadcast for want of confirmed
    /// on-chain coins (spec 03, Closing the channel).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub close_needs_coins: Option<CloseFundingNeeded>,
}

/// The confirmed on-chain coins a waiting close needs before it can broadcast, each a whole
/// number of satoshis.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CloseFundingNeeded {
    /// The least deposit that lets it broadcast.
    pub min_msat: MsatString,
    /// The deposit that broadcasts it at the current target fee rate, at least `min_msat`.
    pub recommended_msat: MsatString,
    /// Unconfirmed coins already arriving that can fund it once confirmed.
    pub unconfirmed_msat: MsatString,
}

/// How to close a channel.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum CloseMode {
    Cooperative,
    Force,
}

/// A channel close to start (spec 01, The API; spec 03, Closing the channel).
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct CloseChannelRequest {
    pub mode: CloseMode,
}

/// A close the node accepted. A cooperative one can still end as a force-close, which
/// `channel_closed` reports.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct CloseChannelResponse {
    pub channel_id: String,
    pub counterparty: String,
    pub requested_mode: CloseMode,
}

/// A sweep of the static `to_remote` outputs of force-closed channels, from the seed (spec 01,
/// The API; spec 02).
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct RecoverRequest {
    /// At least 1 sat/vB; if left out, the node's estimate, held to the on-chain send limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fee_rate_sat_per_vb: Option<u64>,
    /// True to preview: nothing is signed or broadcast.
    #[serde(default)]
    pub dry_run: bool,
}

/// A sweep transaction handed to the chain source.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RecoverSweep {
    pub txid: String,
    /// What it pays the on-chain wallet, after the fee.
    pub swept_msat: MsatString,
    pub fee_msat: MsatString,
}

/// A sweep a dry run would make.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RecoverPreview {
    pub inputs: u32,
    /// What it would pay the on-chain wallet, after the fee.
    pub swept_msat: MsatString,
    pub fee_msat: MsatString,
    /// The pending sweep txid this dry-run sweep would replace under BIP 125, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaces: Option<String>,
}

/// What a recovery found and did.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct RecoverResponse {
    pub scanned_scripts: u32,
    /// Unspent outputs found, confirmed or not.
    pub outputs_found: u32,
    /// Broadcast by this request, replacements of earlier sweeps included.
    pub new_sweeps: Vec<RecoverSweep>,
    /// Sweeps of earlier requests which have not confirmed.
    pub pending_sweeps: Vec<RecoverSweep>,
    /// Empty unless the request was a dry run. With a named fee rate, includes BIP 125
    /// replacements of eligible pending sweeps with `replaces` set.
    pub previewed_sweeps: Vec<RecoverPreview>,
    /// Confirmed outputs worth less than the fee to spend them.
    pub skipped_uneconomic_outputs: u32,
    /// Outputs a later request can sweep, once they have one confirmation.
    pub unconfirmed_outputs_count: u32,
    pub unconfirmed_msat: MsatString,
}

/// The wallet's channels.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Channels {
    pub channels: Vec<Channel>,
}

/// Where a channel is in its life. A channel is no longer listed once its close is signed or
/// forced.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum ChannelState {
    /// A cooperative close begun and not yet signed.
    Closing,
    /// Ready, but not live: its peer is not connected, or the channel not yet reestablished.
    Offline,
    /// Not ready to carry payments: still opening, or waiting on a write of the node's.
    Opening,
    /// Ready, and its peer connected.
    Usable,
}

/// How a channel's commitment transactions pay their fee.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum Commitments {
    /// Anchor outputs, with the commitment paying a fee of its own: either anchor type.
    Anchors,
    /// Neither kind of anchor channel.
    Other,
    /// No fee on the commitment.
    ZeroFee,
}

/// A channel of the wallet's.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Channel {
    /// The channel's ID, as lowercase hex.
    pub channel_id: String,
    /// The node ID of the peer at its other end, as lowercase hex.
    pub counterparty: String,
    pub state: ChannelState,
    /// The channel's value: until a splice locks, the value before it.
    pub capacity_msat: MsatString,
    /// What the wallet can send over it now.
    pub spendable_msat: MsatString,
    /// What the wallet can receive over it now.
    pub receivable_msat: MsatString,
    /// The transaction whose output funds it, after a splice locks the splice's; null until
    /// it is negotiated.
    pub funding_txid: Option<String>,
    pub funding_vout: Option<u32>,
    /// The funding transaction's confirmations; null until it is negotiated, or where the
    /// node does not report them.
    pub confirmations: Option<u32>,
    /// Whether its current funding, the splice's once one locks, locks unconfirmed; null until
    /// the node knows.
    pub zero_conf: Option<bool>,
    /// Null until the node knows the channel's type.
    pub commitments: Option<Commitments>,
}

/// An invoice to make.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct NewInvoice {
    pub amount_msat: MsatString,
    #[serde(default)]
    pub description: String,
    /// How long the invoice stays payable, in seconds; an hour if left out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expiry_secs: Option<u32>,
}

/// Where an invoice is in its life: open, then paid or expired.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum InvoiceState {
    Expired,
    Open,
    Paid,
}

/// An invoice the wallet made.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Invoice {
    /// The invoice's payment hash, as lowercase hex.
    pub payment_hash: String,
    pub bolt11: String,
    /// The text of its QR code: the BIP 321 URI `bitcoin:?lightning=` and `bolt11` in
    /// uppercase.
    pub qr: String,
    pub amount_msat: Option<MsatString>,
    pub description: String,
    /// When a payer's wallet stops paying it, as RFC 3339 in UTC.
    pub expires_at: Option<String>,
    pub state: InvoiceState,
    /// What arrived, once it is paid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub received_msat: Option<MsatString>,
    /// What the LSP kept for the channel it opened, once it is paid.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub withheld_msat: Option<MsatString>,
    /// The most the LSP may withhold from its payment, the bought quote's opening fee or `0` over
    /// a channel (spec 01, The API); only in the response that made the invoice.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lsp_fee_msat: Option<MsatString>,
    /// While it is open, why its latest payment was failed back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<Failure>,
}

/// One entry in a page of invoices: either the invoice or a problem reading it (spec 01, The API).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(untagged)]
pub enum InvoiceEntry {
    Invoice {
        path: String,
        created_at: String,
        invoice: Box<Invoice>,
    },
    Problem {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        created_at: Option<String>,
        problem: Box<ProblemDetails>,
    },
}

/// One page of invoices, newest first by creation order (spec 01, The API).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Invoices {
    pub entries: Vec<InvoiceEntry>,
    pub next: Option<String>,
}

/// A send to make.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct NewPayment {
    /// The BOLT11 invoice to pay, as a payer scanned or pasted it: bare, behind `lightning:`, or
    /// in a BIP 321 `bitcoin:` URI.
    pub bolt11: String,
    /// The amount to send, for an invoice that names none; left out for one that does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub amount_msat: Option<MsatString>,
    /// The most the send pays in routing fees; left out, the daemon's limit applies, else 1%
    /// of the amount plus 50 sat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_routing_fee_msat: Option<MsatString>,
    /// Send everything, to an invoice that names no amount; only `POST /payments` takes it, and
    /// not with `amount_msat`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub all: bool,
}

/// An invoice to ask an LNURL-pay service for, with one of `amount_msat` and `all`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct NewLnurlInvoice {
    /// A Lightning Address or `lnurl1...`, bare or behind `lightning:`.
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub amount_msat: Option<MsatString>,
    /// Size the invoice to everything the wallet can send.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub all: bool,
    /// As in [`NewPayment`]; with `all`, the amount leaves this much of the balance for fees.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_routing_fee_msat: Option<MsatString>,
}

/// An invoice from an LNURL-pay service, checked and not paid. To pay it at most once, give
/// `invoice` as `bolt11` and `max_routing_fee_msat` to `POST /payments`, naming no amount.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct LnurlInvoice {
    pub invoice: String,
    pub payment_hash: String,
    pub amount_msat: MsatString,
    pub max_routing_fee_msat: MsatString,
    /// Whether the service's maximum cut a send of everything short.
    pub clamped: bool,
    /// The service's own description, untrusted text.
    pub description: String,
}

/// Where a send is in its life: pending, then succeeded or failed.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum PaymentState {
    Failed,
    Pending,
    Succeeded,
}

/// The routing fee a send paid: shown once it succeeded, null where LDK does not know it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Fee {
    Known(MsatString),
    #[default]
    NotYet,
    Unknown,
}

impl Fee {
    pub fn is_not_yet(&self) -> bool {
        matches!(self, Self::NotYet)
    }
}

impl Serialize for Fee {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Known(fee) => fee.serialize(serializer),
            Self::NotYet | Self::Unknown => serializer.serialize_none(),
        }
    }
}

impl<'de> Deserialize<'de> for Fee {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Option::<MsatString>::deserialize(deserializer).map(|fee| match fee {
            None => Self::Unknown,
            Some(fee) => Self::Known(fee),
        })
    }
}

/// How soon a send on chain should confirm (spec 03, Fee rate).
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum FeePriority {
    High,
    Low,
    Medium,
}

impl From<FeePriority> for fee_rate::FeePriority {
    fn from(priority: FeePriority) -> Self {
        match priority {
            FeePriority::High => Self::High,
            FeePriority::Low => Self::Low,
            FeePriority::Medium => Self::Medium,
        }
    }
}

impl From<fee_rate::FeePriority> for FeePriority {
    fn from(priority: fee_rate::FeePriority) -> Self {
        match priority {
            fee_rate::FeePriority::High => Self::High,
            fee_rate::FeePriority::Low => Self::Low,
            fee_rate::FeePriority::Medium => Self::Medium,
        }
    }
}

/// The estimated rate of each [`FeePriority`] (spec 01, The API).
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct OnchainFeeEstimates {
    pub low_sat_per_kvb: u64,
    pub medium_sat_per_kvb: u64,
    pub high_sat_per_kvb: u64,
    pub all_tiers_equal: bool,
    /// Whether no tier is above 100 sat/kvB (0.1 sat/vB).
    pub at_minimum: bool,
}

/// A send on chain to price at every [`FeePriority`] without making it (spec 01, The API).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct PreflightOnchainTiers {
    /// The destination Bitcoin address of the wallet's network.
    pub address: String,
    /// What to send, a whole number of satoshis; omit when `all` is true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub amount_msat: Option<MsatString>,
    /// Send everything the wallet can; omit or false when `amount_msat` is set.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub all: bool,
    /// True to pass an earlier send to the same address and amount that may still confirm.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub send_anyway: bool,
}

/// [`OnchainPaymentSource`], with what a direct send leaves out.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum OnchainTierSource {
    Direct {
        /// For a direct send that cannot spend some coins.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        left_out: Option<LeftOutCoins>,
    },
    SpliceOut,
}

/// What a send at one priority would do.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OnchainTierOutcome {
    /// What would arrive and the on-chain fee on top, also for a tier over the limit.
    Available {
        amount_msat: MsatString,
        fee_msat: MsatString,
    },
    /// The problem `POST /onchain-payments/preflight` would answer at this tier's rate.
    Refused { problem: ProblemDetails },
}

/// One priority's quote.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct OnchainTierQuote {
    pub priority: FeePriority,
    pub rate_sat_per_kvb: u64,
    /// Whether a send naming this priority is refused for its rate.
    pub over_limit: bool,
    pub outcome: OnchainTierOutcome,
}

/// What a send on chain would do at each priority, none of it made (spec 01, The API).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct OnchainPaymentTierPreflight {
    #[serde(flatten)]
    pub source: OnchainTierSource,
    /// The most a priority may bid.
    pub limit_sat_per_kvb: u64,
    pub all_tiers_equal: bool,
    /// Whether no tier is above 100 sat/kvB (0.1 sat/vB).
    pub at_minimum: bool,
    /// Low, medium and high, in that order.
    pub tiers: [OnchainTierQuote; 3],
}

/// A fee bump of a confirming on-chain send (spec 01, The API; spec 03, Sends on chain).
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct BumpOnchainPayment {
    /// Replacement fee rate in sat/kvB, at least 100 (0.1 sat/vB).
    pub fee_rate_sat_per_kvb: u64,
}

/// A send on chain to make (spec 01, The API; spec 03, Sends on chain).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct NewOnchainPayment {
    /// The client's id for the send: 32 bytes as lowercase hex.
    pub id: String,
    /// The destination Bitcoin address of the wallet's network.
    pub address: String,
    /// What to send, a whole number of satoshis; omit when `all` is true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub amount_msat: Option<MsatString>,
    /// Send everything the wallet can; omit or false when `amount_msat` is set.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub all: bool,
    /// The priority to bid at, within the limit; `medium` when neither this nor a rate is named.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fee_priority: Option<FeePriority>,
    /// Explicit fee rate in sat/kvB, at least 100 (0.1 sat/vB); not with `fee_priority`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fee_rate_sat_per_kvb: Option<u64>,
    /// True to allow a named `fee_rate_sat_per_kvb` below the `medium` estimate.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub below_estimate: bool,
    /// True to send under a new `id` even when an earlier send to the same address and amount
    /// may still confirm.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub send_anyway: bool,
}

/// A send on chain to check without making it (spec 01, The API; spec 03, Sends on chain):
/// [`NewOnchainPayment`] without its `id`.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(deny_unknown_fields)]
pub struct PreflightOnchainPayment {
    /// The destination Bitcoin address of the wallet's network.
    pub address: String,
    /// What to send, a whole number of satoshis; omit when `all` is true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub amount_msat: Option<MsatString>,
    /// Send everything the wallet can; omit or false when `amount_msat` is set.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub all: bool,
    /// The priority to bid at, within the limit; `medium` when neither this nor a rate is named.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fee_priority: Option<FeePriority>,
    /// Explicit fee rate in sat/kvB, at least 100 (0.1 sat/vB); not with `fee_priority`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fee_rate_sat_per_kvb: Option<u64>,
    /// True to allow a named `fee_rate_sat_per_kvb` below the `medium` estimate.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub below_estimate: bool,
    /// True to pass an earlier send to the same address and amount that may still confirm.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub send_anyway: bool,
}

/// What a send on chain would be paid from.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum OnchainPaymentSource {
    /// The on-chain wallet's confirmed, unlocked coins.
    Direct,
    /// The channel with the LSP.
    SpliceOut,
}

/// What the on-chain coins a direct send cannot spend are worth.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct LeftOutCoins {
    /// Coins reserved for a splice or whose owner is unknown, confirmed or not.
    pub locked_msat: MsatString,
    /// Unconfirmed coins that are not locked.
    pub unconfirmed_msat: MsatString,
}

/// A send on chain that passed its checks, none of it made (spec 01, The API).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct OnchainPaymentPreflight {
    pub source: OnchainPaymentSource,
    /// What would arrive at the address.
    pub amount_msat: MsatString,
    /// The on-chain fee, paid on top of `amount_msat`.
    pub fee_msat: MsatString,
    /// The rate the send would bid, in sat/kvB.
    pub fee_rate_sat_per_kvb: u64,
    /// The estimate the rate is taken against: the priority's, or `medium`'s for a named rate.
    pub estimate_sat_per_kvb: u64,
    /// For a direct send that cannot spend some coins.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub left_out: Option<LeftOutCoins>,
}

/// Where a send on chain is in its life (spec 03, Sends on chain).
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum OnchainPaymentState {
    Confirmed,
    Confirming,
    Conflicted,
    Failed,
    Negotiating,
}

/// A send on chain, every attempt at it one (spec 01, The API).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct OnchainPayment {
    /// The send's id: 32 bytes as lowercase hex.
    pub id: String,
    pub address: String,
    /// What the request asked to send, or for `all` what the send pays once recorded or listed
    /// (null before then, or if lost before signing).
    pub amount_msat: Option<MsatString>,
    /// The fee rate of the shown signed version, else what the latest attempt bid, in sat/kvB.
    pub fee_rate_sat_per_kvb: u64,
    /// The latest attempt's priority estimate, or `medium`'s for a named rate, in sat/kvB.
    pub estimate_sat_per_kvb: u64,
    pub state: OnchainPaymentState,
    /// Once signed: the confirmed version's txid, else the latest signed version's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub txid: Option<String>,
    /// Once signed: the fee of the shown version, or null where LDK did not list it.
    #[serde(default, skip_serializing_if = "Fee::is_not_yet")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>))]
    pub fee_msat: Fee,
    /// Once signed: confirmations of the shown version (`0` while confirming or conflicted).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confirmations: Option<u32>,
    /// Once failed: why the send failed before any version was signed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<Failure>,
    /// The latest splice fee bump recorded at the send: 32 lowercase hex digits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bump_id: Option<String>,
}

/// A send to an invoice, every attempt at it one.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Payment {
    /// The invoice's payment hash, as lowercase hex.
    pub payment_hash: String,
    pub amount_msat: Option<MsatString>,
    pub state: PaymentState,
    /// Once it succeeded: the routing fee, or null where LDK does not know it.
    #[serde(default, skip_serializing_if = "Fee::is_not_yet")]
    #[cfg_attr(feature = "openapi", schema(value_type = Option<String>))]
    pub fee_msat: Fee,
    /// Once it failed, why its latest attempt did, where the wallet recorded it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<Failure>,
}

/// Whether a send would be the first to its invoice or try a failed one again.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum PreflightAttempt {
    Again,
    First,
}

/// How a send's amount fits the most one payment can carry.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum PreflightFit {
    Fits,
    /// The amount fits, but not with its whole routing-fee limit.
    OverWithFee,
}

/// A send that passed its checks, none of it made (spec 01, The API).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct PaymentPreflight {
    /// The invoice's payment hash, as lowercase hex.
    pub payment_hash: String,
    /// Empty where the invoice holds only a description's hash.
    pub description: String,
    /// When the invoice expires, as RFC 3339 in UTC.
    pub expires_at: Option<String>,
    pub attempt: PreflightAttempt,
    /// Null for an invoice that names no amount, when the request named none.
    pub amount_msat: Option<MsatString>,
    /// The most one payment can carry now, routing fees included; null while no channel is
    /// usable.
    pub limit_msat: Option<MsatString>,
    /// Null unless there is an amount and a `limit_msat` to compare it with.
    pub fit: Option<PreflightFit>,
    /// The routing-fee limit the send would have; null without an amount.
    pub max_fee_msat: Option<MsatString>,
}

/// What a dry run of the router found for a send, `max_fee_msat` being the routing-fee limit it
/// ran under (spec 01, The API).
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RoutingFeeEstimate {
    Estimated {
        fee_msat: MsatString,
        max_fee_msat: MsatString,
    },
    /// No route on the invoice's route hints alone, with no snapshot of the network applied.
    NoSnapshot {
        max_fee_msat: MsatString,
    },
    NoUsableChannel {
        max_fee_msat: MsatString,
    },
    RouteNotFound {
        /// The most one payment can carry now; null while no channel is usable.
        limit_msat: Option<MsatString>,
        max_fee_msat: MsatString,
    },
}

/// Why a payment failed: `reason` names it, with what the LSP withheld and quoted where that is
/// why.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Failure {
    pub reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub withheld_msat: Option<MsatString>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quoted_msat: Option<MsatString>,
}

/// An event's data: the resource it is about, by path, why where a payment failed, and the held
/// part a `splice_in_held` reports.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Changed {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure: Option<Failure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held: Option<HeldPart>,
    /// On `onchain_payment_bump_failed`: the bump that failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bump_id: Option<String>,
    /// On `channel_closed`: the channel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<String>,
    /// On `channel_closed`: how it closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closing_type: Option<ActivityClosingType>,
}

/// The `pending` part of coins held over the fee-rate limit or the splice-in fee share as it was
/// when the hold began, tagged by its `reason`; `/balance` holds the live one (spec 03, Events).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum HeldPart {
    FeeOverLimit {
        amount_msat: MsatString,
        estimate_sat_per_vb: u64,
        limit_sat_per_vb: u64,
    },
    FeeOverShare {
        amount_msat: MsatString,
        fee_msat: MsatString,
        max_share_percent: u8,
    },
}

/// A `lagged` event's data.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct Lagged {
    /// How many events the client missed.
    pub missed: u64,
}

/// The Problem Details object an error is written as.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[cfg_attr(feature = "openapi", derive(utoipa::ToSchema))]
pub struct ProblemDetails {
    /// The problem's type: a path under `/problems/`.
    #[serde(rename = "type")]
    pub kind: String,
    pub title: String,
    pub status: u16,
    /// What happened, and what would let the request through.
    pub detail: String,
    /// The error with every cause it carries, outermost first.
    pub causes: Vec<String>,
    /// The problem's own fields, such as the limit that refused the request.
    #[serde(flatten)]
    pub fields: Map<String, Value>,
}

#[cfg(test)]
mod tests {
    use tender_core::activity::SignedMsat;
    use tender_core::amount::Msat;

    use super::*;

    #[test]
    fn every_event_constant_is_in_event_names() {
        let declared: Vec<&str> = include_str!("lib.rs")
            .lines()
            .filter_map(|line| line.strip_prefix("pub const EVENT_"))
            .filter_map(|rest| rest.split_once(": &str = \""))
            .filter_map(|(_, value)| value.strip_suffix("\";"))
            .collect();
        assert_eq!(declared, EVENT_NAMES);
    }

    #[test]
    fn each_networks_daemon_defaults_to_a_socket_in_a_directory_of_its_own() {
        assert_eq!(
            default_socket(Network::Regtest),
            Path::new("tender/regtest/tenderd.sock")
        );
        assert_eq!(
            default_socket(Network::Signet),
            Path::new("tender/signet/tenderd.sock")
        );
    }

    #[test]
    fn an_onchain_payment_omits_signed_and_failed_fields_when_unset() {
        let negotiating = OnchainPayment {
            id: "ab".repeat(32),
            address: "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080".to_string(),
            amount_msat: Some(MsatString(Msat(50_000_000))),
            fee_rate_sat_per_kvb: 2_000,
            estimate_sat_per_kvb: 2_000,
            state: OnchainPaymentState::Negotiating,
            txid: None,
            fee_msat: Fee::NotYet,
            confirmations: None,
            failure: None,
            bump_id: None,
        };
        let value = serde_json::to_value(&negotiating).unwrap();
        assert_eq!(value["state"], "negotiating");
        assert!(value.get("txid").is_none());
        assert!(value.get("fee_msat").is_none());
        assert!(value.get("confirmations").is_none());
        assert!(value.get("failure").is_none());
        assert_eq!(
            serde_json::from_value::<OnchainPayment>(value).unwrap(),
            negotiating
        );

        let unknown_fee = OnchainPayment {
            state: OnchainPaymentState::Confirming,
            txid: Some("cd".repeat(32)),
            fee_msat: Fee::Unknown,
            confirmations: Some(0),
            ..negotiating
        };
        let value = serde_json::to_value(&unknown_fee).unwrap();
        assert_eq!(value.get("fee_msat"), Some(&serde_json::Value::Null));
        assert_eq!(
            serde_json::from_value::<OnchainPayment>(value).unwrap(),
            unknown_fee
        );
    }

    #[test]
    fn a_payment_fee_distinguishes_absent_null_and_known() {
        let parse = |json| serde_json::from_str::<Payment>(json).unwrap().fee_msat;
        assert_eq!(
            parse(r#"{"payment_hash":"07","amount_msat":null,"state":"pending"}"#),
            Fee::NotYet
        );
        assert_eq!(
            parse(
                r#"{"payment_hash":"07","amount_msat":null,"state":"succeeded","fee_msat":null}"#
            ),
            Fee::Unknown
        );
        assert_eq!(
            parse(
                r#"{"payment_hash":"07","amount_msat":null,"state":"succeeded","fee_msat":"1000"}"#
            ),
            Fee::Known(MsatString(Msat(1_000)))
        );
    }

    #[test]
    fn a_new_invoice_omits_an_unset_expiry() {
        let request = NewInvoice {
            amount_msat: MsatString(Msat(1_000)),
            description: String::new(),
            expiry_secs: None,
        };
        let encoded = serde_json::to_value(&request).unwrap();
        assert!(encoded.get("expiry_secs").is_none());
        let decoded: NewInvoice = serde_json::from_value(encoded).unwrap();
        assert_eq!(decoded, request);
    }

    #[test]
    #[expect(clippy::too_many_lines, reason = "one case per kind of part")]
    fn every_pending_part_round_trips_tagged_by_reason() {
        let msat = |v| MsatString(Msat(v));
        let check = |part: PendingPart, expected: serde_json::Value| {
            let encoded = serde_json::to_value(&part).unwrap();
            assert_eq!(encoded, expected);
            let decoded: PendingPart = serde_json::from_value(encoded).unwrap();
            assert_eq!(decoded, part);
        };
        check(
            PendingPart::BelowDust {
                amount_msat: msat(766_000),
                added_msat: msat(545_000),
                limit_msat: msat(546_000),
            },
            serde_json::json!({"reason": "below_dust", "amount_msat": "766000", "added_msat": "545000", "limit_msat": "546000"}),
        );
        check(
            PendingPart::BelowFee {
                amount_msat: msat(69_000),
                fee_rate_sat_per_vb: 2,
            },
            serde_json::json!({"reason": "below_fee", "amount_msat": "69000", "fee_rate_sat_per_vb": 2}),
        );
        check(
            PendingPart::Closing {
                amount_msat: msat(40_000_000),
                channel_id: "cc".repeat(32),
                unlock_height: Some(144),
                held: None,
            },
            serde_json::json!({"reason": "closing", "amount_msat": "40000000", "channel_id": "cc".repeat(32), "unlock_height": 144}),
        );
        check(
            PendingPart::Closing {
                amount_msat: msat(40_000_000),
                channel_id: "cc".repeat(32),
                unlock_height: None,
                held: None,
            },
            serde_json::json!({"reason": "closing", "amount_msat": "40000000", "channel_id": "cc".repeat(32), "unlock_height": null}),
        );
        check(
            PendingPart::Closing {
                amount_msat: msat(40_000_000),
                channel_id: "cc".repeat(32),
                unlock_height: None,
                held: Some(ClosingHold::FeeOverLimit {
                    estimate_sat_per_vb: 50,
                    limit_sat_per_vb: 25,
                }),
            },
            serde_json::json!({
                "reason": "closing",
                "amount_msat": "40000000",
                "channel_id": "cc".repeat(32),
                "unlock_height": null,
                "held": {"reason": "fee_over_limit", "estimate_sat_per_vb": 50, "limit_sat_per_vb": 25}
            }),
        );
        check(
            PendingPart::Closing {
                amount_msat: msat(4_000_000),
                channel_id: "cc".repeat(32),
                unlock_height: None,
                held: Some(ClosingHold::FeeOverShare {
                    fee_msat: msat(3_019_000),
                    max_share_percent: 30,
                }),
            },
            serde_json::json!({
                "reason": "closing",
                "amount_msat": "4000000",
                "channel_id": "cc".repeat(32),
                "unlock_height": null,
                "held": {"reason": "fee_over_share", "fee_msat": "3019000", "max_share_percent": 30}
            }),
        );
        check(
            PendingPart::Closing {
                amount_msat: msat(400_000),
                channel_id: "cc".repeat(32),
                unlock_height: None,
                held: Some(ClosingHold::Uneconomic {
                    fee_msat: msat(111_000),
                }),
            },
            serde_json::json!({
                "reason": "closing",
                "amount_msat": "400000",
                "channel_id": "cc".repeat(32),
                "unlock_height": null,
                "held": {"reason": "uneconomic", "fee_msat": "111000"}
            }),
        );
        check(
            PendingPart::FeeOverLimit {
                amount_msat: msat(100_000_000),
                estimate_sat_per_vb: 26,
                limit_sat_per_vb: 25,
            },
            serde_json::json!({"reason": "fee_over_limit", "amount_msat": "100000000", "estimate_sat_per_vb": 26, "limit_sat_per_vb": 25}),
        );
        check(
            PendingPart::FeeOverShare {
                amount_msat: msat(1_449_000),
                fee_msat: msat(435_000),
                max_share_percent: 30,
            },
            serde_json::json!({"reason": "fee_over_share", "amount_msat": "1449000", "fee_msat": "435000", "max_share_percent": 30}),
        );
        check(
            PendingPart::IncomingPayment {
                amount_msat: msat(5_000),
            },
            serde_json::json!({"reason": "incoming_payment", "amount_msat": "5000"}),
        );
        check(
            PendingPart::NoChannel {
                amount_msat: msat(50_000_000),
            },
            serde_json::json!({"reason": "no_channel", "amount_msat": "50000000"}),
        );
        check(
            PendingPart::Outgoing {
                amount_msat: msat(1_001_000),
                payment_hash: "ee".repeat(32),
                timeout_height: 344,
            },
            serde_json::json!({"reason": "outgoing", "amount_msat": "1001000", "payment_hash": "ee".repeat(32), "timeout_height": 344}),
        );
        check(
            PendingPart::Splicing {
                amount_msat: msat(49_565_000),
                txid: None,
                confirmations: None,
            },
            serde_json::json!({"reason": "splicing", "amount_msat": "49565000", "txid": null, "confirmations": null}),
        );
        check(
            PendingPart::Splicing {
                amount_msat: msat(49_565_000),
                txid: Some("aa".repeat(32)),
                confirmations: Some(1),
            },
            serde_json::json!({"reason": "splicing", "amount_msat": "49565000", "txid": "aa".repeat(32), "confirmations": 1}),
        );
        check(
            PendingPart::Unconfirmed {
                amount_msat: msat(50_000_000),
                txid: "bb".repeat(32),
            },
            serde_json::json!({"reason": "unconfirmed", "amount_msat": "50000000", "txid": "bb".repeat(32)}),
        );
        check(
            PendingPart::Waiting {
                amount_msat: msat(20_000_000),
            },
            serde_json::json!({"reason": "waiting", "amount_msat": "20000000"}),
        );
    }

    #[test]
    fn a_held_part_is_tagged_by_reason_with_its_pending_parts_fields() {
        let check = |held: HeldPart, expected: serde_json::Value| {
            let changed = Changed {
                path: "/balance".to_string(),
                failure: None,
                held: Some(held),
                bump_id: None,
                channel_id: None,
                closing_type: None,
            };
            let encoded = serde_json::to_value(&changed).unwrap();
            assert_eq!(
                encoded,
                serde_json::json!({"path": "/balance", "held": expected})
            );
            let decoded: Changed = serde_json::from_value(encoded).unwrap();
            assert_eq!(decoded, changed);
        };
        check(
            HeldPart::FeeOverLimit {
                amount_msat: MsatString(Msat(50_000_000)),
                estimate_sat_per_vb: 5,
                limit_sat_per_vb: 4,
            },
            serde_json::json!({"reason": "fee_over_limit", "amount_msat": "50000000", "estimate_sat_per_vb": 5, "limit_sat_per_vb": 4}),
        );
        check(
            HeldPart::FeeOverShare {
                amount_msat: MsatString(Msat(600_000)),
                fee_msat: MsatString(Msat(221_000)),
                max_share_percent: 30,
            },
            serde_json::json!({"reason": "fee_over_share", "amount_msat": "600000", "fee_msat": "221000", "max_share_percent": 30}),
        );
        let refused = serde_json::from_value::<Changed>(serde_json::json!({
            "path": "/balance",
            "held": {"reason": "waiting", "amount_msat": "1000"},
        }))
        .unwrap_err();
        assert_eq!(
            refused.to_string(),
            "unknown variant `waiting`, expected `fee_over_limit` or `fee_over_share`"
        );
    }

    #[test]
    fn bump_onchain_payment_round_trips_and_denies_unknown_fields() {
        let req = BumpOnchainPayment {
            fee_rate_sat_per_kvb: 12_000,
        };
        let encoded = serde_json::to_value(req).unwrap();
        assert_eq!(encoded, serde_json::json!({"fee_rate_sat_per_kvb": 12000}));
        assert_eq!(
            serde_json::from_value::<BumpOnchainPayment>(encoded).unwrap(),
            req
        );
        let refused = serde_json::from_value::<BumpOnchainPayment>(serde_json::json!({
            "fee_rate_sat_per_kvb": 12000,
            "extra": true,
        }))
        .unwrap_err();
        assert!(refused.to_string().contains("unknown field `extra`"));
    }

    #[test]
    fn invoices_page_round_trips_invoice_and_problem_entries() {
        let invoice = Invoice {
            payment_hash: "ab".repeat(32),
            bolt11: "lnbcrt1qqq".to_string(),
            qr: "bitcoin:?lightning=LNBCRT1QQQ".to_string(),
            amount_msat: Some(MsatString(Msat(1_000))),
            description: "coffee".to_string(),
            expires_at: Some("2026-12-25T15:00:00Z".to_string()),
            state: InvoiceState::Open,
            received_msat: None,
            withheld_msat: None,
            lsp_fee_msat: None,
            failure: None,
        };
        let problem = ProblemDetails {
            kind: "/problems/invoice-unreadable".to_string(),
            title: "The invoice cannot be read".to_string(),
            status: 500,
            detail: "Check the store.".to_string(),
            causes: vec!["corrupt".to_string()],
            fields: Map::new(),
        };
        let page = Invoices {
            entries: vec![
                InvoiceEntry::Invoice {
                    path: format!("/invoices/{}", "ab".repeat(32)),
                    created_at: "2026-12-25T14:00:00Z".to_string(),
                    invoice: Box::new(invoice),
                },
                InvoiceEntry::Problem {
                    path: Some(format!("/invoices/{}", "cd".repeat(32))),
                    created_at: None,
                    problem: Box::new(problem.clone()),
                },
                InvoiceEntry::Problem {
                    path: None,
                    created_at: None,
                    problem: Box::new(problem),
                },
            ],
            next: Some("invoices.3132".to_string()),
        };
        let encoded = serde_json::to_value(&page).unwrap();
        assert_eq!(encoded["entries"][0]["created_at"], "2026-12-25T14:00:00Z");
        assert!(encoded["entries"][0].get("invoice").is_some());
        assert_eq!(encoded["entries"][1]["created_at"], Value::Null);
        assert_eq!(
            encoded["entries"][1]["path"],
            format!("/invoices/{}", "cd".repeat(32))
        );
        assert!(encoded["entries"][2].get("path").is_none());
        assert_eq!(encoded["entries"][2]["created_at"], Value::Null);
        assert_eq!(encoded["next"], "invoices.3132");
        assert_eq!(serde_json::from_value::<Invoices>(encoded).unwrap(), page);

        let last = Invoices {
            entries: Vec::new(),
            next: None,
        };
        let last_encoded = serde_json::to_value(&last).unwrap();
        assert_eq!(last_encoded["next"], Value::Null);
        assert_eq!(
            serde_json::from_value::<Invoices>(last_encoded).unwrap(),
            last
        );
    }

    fn check_activity_item(item: &ActivityPageItem, expected: &Value) {
        let encoded = serde_json::to_value(item).unwrap();
        assert_eq!(&encoded, expected);
        assert_eq!(
            serde_json::from_value::<ActivityPageItem>(encoded).unwrap(),
            *item
        );
    }

    #[test]
    #[expect(clippy::too_many_lines, reason = "one case per kind of entry")]
    fn every_activity_kind_round_trips_tagged_by_kind() {
        let msat = |v| MsatString(Msat(v));
        let signed = |v| SignedMsatString(SignedMsat(v));
        let check = |kind: ActivityKind, delta: Option<i128>, fields: Value| {
            let mut expected = serde_json::json!({
                "id": "id",
                "created_at": "2026-12-25T14:00:00Z",
                "status": "pending",
                "delta_msat": delta.map(|v| v.to_string()),
                "finalized": false,
            });
            expected
                .as_object_mut()
                .unwrap()
                .extend(fields.as_object().unwrap().clone());
            check_activity_item(
                &ActivityPageItem::Entry(Box::new(ActivityEntry {
                    id: "id".to_string(),
                    created_at: "2026-12-25T14:00:00Z".to_string(),
                    status: ActivityStatus::Pending,
                    delta_msat: delta.map(signed),
                    finalized: false,
                    kind,
                })),
                &expected,
            );
        };
        check(
            ActivityKind::AnchorBump {
                channel_id: None,
                confirmations: 0,
                fee_msat: None,
                state: ActivityTxState::Unconfirmed,
                txid: "aa".to_string(),
            },
            None,
            serde_json::json!({"kind": "anchor_bump", "channel_id": null, "confirmations": 0, "fee_msat": null, "state": "unconfirmed", "txid": "aa"}),
        );
        check(
            ActivityKind::ChannelClose {
                channel_id: "cc".to_string(),
                closing_type: ActivityClosingType::Cooperative,
                channel_balance_msat: Some(msat(5_000)),
                claimed_msat: signed(3_000),
                fee_msat: Some(msat(0)),
                close_loss_msat: Some(signed(2_000)),
                funding_txid: Some("ff".to_string()),
                funding_vout: Some(1),
                state: ActivityCloseState::Settled,
                unlock_height: None,
            },
            Some(-2_000),
            serde_json::json!({"kind": "channel_close", "channel_id": "cc", "closing_type": "cooperative", "channel_balance_msat": "5000", "claimed_msat": "3000", "fee_msat": "0", "close_loss_msat": "2000", "funding_txid": "ff", "funding_vout": 1, "state": "settled", "unlock_height": null}),
        );
        check(
            ActivityKind::LnReceive {
                amount_msat: msat(9_007_199_254_740_993),
                fee_msat: msat(0),
                payment_hash: "ee".to_string(),
            },
            Some(9_007_199_254_740_993),
            serde_json::json!({"kind": "ln_receive", "amount_msat": "9007199254740993", "fee_msat": "0", "payment_hash": "ee"}),
        );
        check(
            ActivityKind::LnSend {
                amount_msat: msat(1_000),
                failure: Some(Failure {
                    reason: "route_not_found".to_string(),
                    withheld_msat: None,
                    quoted_msat: None,
                }),
                fee_msat: None,
                payment_hash: "ee".to_string(),
            },
            Some(0),
            serde_json::json!({"kind": "ln_send", "amount_msat": "1000", "failure": {"reason": "route_not_found"}, "fee_msat": null, "payment_hash": "ee"}),
        );
        check(
            ActivityKind::OnchainDeposit {
                amount_msat: msat(1_000),
                confirmations: 2,
                state: ActivityTxState::Confirmed,
                txid: "aa".to_string(),
            },
            Some(1_000),
            serde_json::json!({"kind": "onchain_deposit", "amount_msat": "1000", "confirmations": 2, "state": "confirmed", "txid": "aa"}),
        );
        check(
            ActivityKind::OnchainSend {
                onchain_payment_id: "0d".to_string(),
                address: "bcrt1q".to_string(),
                amount_msat: Some(msat(2_000)),
                fee_msat: Some(msat(100)),
                returned_msat: msat(0),
                confirmations: 0,
                state: OnchainPaymentState::Confirming,
                txid: Some("aa".to_string()),
            },
            Some(-2_100),
            serde_json::json!({"kind": "onchain_send", "onchain_payment_id": "0d", "address": "bcrt1q", "amount_msat": "2000", "fee_msat": "100", "returned_msat": "0", "confirmations": 0, "state": "confirming", "txid": "aa"}),
        );
        check(
            ActivityKind::SpliceIn {
                added_msat: msat(5_000),
                confirmations: 0,
                fee_msat: msat(300),
                state: ActivitySpliceState::Failed,
                txid: None,
            },
            Some(0),
            serde_json::json!({"kind": "splice_in", "added_msat": "5000", "confirmations": 0, "fee_msat": "300", "state": "failed", "txid": null}),
        );
        check(
            ActivityKind::Unattributed {},
            Some(-1),
            serde_json::json!({"kind": "unattributed"}),
        );
    }

    fn check_round_trip<T>(value: &T, expected: &Value)
    where
        T: Serialize + serde::de::DeserializeOwned + PartialEq + std::fmt::Debug,
    {
        assert_eq!(&serde_json::to_value(value).unwrap(), expected);
        assert_eq!(
            &serde_json::from_value::<T>(expected.clone()).unwrap(),
            value
        );
    }

    #[test]
    fn a_payment_preflight_round_trips_with_and_without_an_amount() {
        let msat = |v| Some(MsatString(Msat(v)));
        check_round_trip(
            &PaymentPreflight {
                payment_hash: "ee".to_string(),
                description: "coffee".to_string(),
                expires_at: Some("2026-12-28T00:00:00Z".to_string()),
                attempt: PreflightAttempt::Again,
                amount_msat: msat(1_000),
                limit_msat: msat(5_000),
                fit: Some(PreflightFit::OverWithFee),
                max_fee_msat: msat(50_010),
            },
            &serde_json::json!({"payment_hash": "ee", "description": "coffee", "expires_at": "2026-12-28T00:00:00Z", "attempt": "again", "amount_msat": "1000", "limit_msat": "5000", "fit": "over_with_fee", "max_fee_msat": "50010"}),
        );
        check_round_trip(
            &PaymentPreflight {
                payment_hash: "ee".to_string(),
                description: String::new(),
                expires_at: None,
                attempt: PreflightAttempt::First,
                amount_msat: None,
                limit_msat: None,
                fit: None,
                max_fee_msat: None,
            },
            &serde_json::json!({"payment_hash": "ee", "description": "", "expires_at": null, "attempt": "first", "amount_msat": null, "limit_msat": null, "fit": null, "max_fee_msat": null}),
        );
    }

    #[test]
    fn an_onchain_preflight_request_round_trips_and_takes_no_unknown_field() {
        check_round_trip(
            &PreflightOnchainPayment {
                address: "bcrt1q".to_string(),
                amount_msat: Some(MsatString(Msat(1_000))),
                all: false,
                fee_priority: None,
                fee_rate_sat_per_kvb: Some(150),
                below_estimate: true,
                send_anyway: true,
            },
            &serde_json::json!({"address": "bcrt1q", "amount_msat": "1000", "fee_rate_sat_per_kvb": 150, "below_estimate": true, "send_anyway": true}),
        );
        check_round_trip(
            &PreflightOnchainPayment {
                address: "bcrt1q".to_string(),
                amount_msat: None,
                all: true,
                fee_priority: Some(FeePriority::Low),
                fee_rate_sat_per_kvb: None,
                below_estimate: false,
                send_anyway: false,
            },
            &serde_json::json!({"address": "bcrt1q", "all": true, "fee_priority": "low"}),
        );
        let refused = serde_json::from_value::<PreflightOnchainPayment>(
            serde_json::json!({"address": "bcrt1q", "all": true, "id": "ab"}),
        );
        assert!(
            refused
                .unwrap_err()
                .to_string()
                .contains("unknown field `id`"),
        );
    }

    #[test]
    fn an_onchain_preflight_round_trips_with_and_without_coins_left_out() {
        let msat = |v| MsatString(Msat(v));
        let splice_out = OnchainPaymentPreflight {
            source: OnchainPaymentSource::SpliceOut,
            amount_msat: msat(50_000_000),
            fee_msat: msat(321_000),
            fee_rate_sat_per_kvb: 500,
            estimate_sat_per_kvb: 500,
            left_out: None,
        };
        check_round_trip(
            &splice_out,
            &serde_json::json!({"source": "splice_out", "amount_msat": "50000000", "fee_msat": "321000", "fee_rate_sat_per_kvb": 500, "estimate_sat_per_kvb": 500}),
        );
        check_round_trip(
            &OnchainPaymentPreflight {
                source: OnchainPaymentSource::Direct,
                left_out: Some(LeftOutCoins {
                    locked_msat: msat(5_000_000),
                    unconfirmed_msat: msat(0),
                }),
                ..splice_out
            },
            &serde_json::json!({"source": "direct", "amount_msat": "50000000", "fee_msat": "321000", "fee_rate_sat_per_kvb": 500, "estimate_sat_per_kvb": 500, "left_out": {"locked_msat": "5000000", "unconfirmed_msat": "0"}}),
        );
    }

    #[test]
    fn an_onchain_tier_preflight_tags_its_source_and_each_outcome() {
        let msat = |v| MsatString(Msat(v));
        let quote = |priority, outcome| OnchainTierQuote {
            priority,
            rate_sat_per_kvb: 100,
            over_limit: false,
            outcome,
        };
        let available = OnchainTierOutcome::Available {
            amount_msat: msat(50_000_000),
            fee_msat: msat(19_000),
        };
        let refused = OnchainTierOutcome::Refused {
            problem: ProblemDetails {
                kind: "/problems/nothing-to-send".to_string(),
                title: "t".to_string(),
                status: 422,
                detail: "d".to_string(),
                causes: Vec::new(),
                fields: Map::new(),
            },
        };
        let tiers = [
            quote(FeePriority::Low, available.clone()),
            quote(FeePriority::Medium, available),
            quote(FeePriority::High, refused),
        ];
        let priced = |priority: &str| {
            serde_json::json!({"priority": priority, "rate_sat_per_kvb": 100, "over_limit": false,
                "outcome": {"kind": "available", "amount_msat": "50000000", "fee_msat": "19000"}})
        };
        let tiers_json = serde_json::json!([priced("low"), priced("medium"), {
            "priority": "high", "rate_sat_per_kvb": 100, "over_limit": false,
            "outcome": {"kind": "refused", "problem": {"type": "/problems/nothing-to-send",
                "title": "t", "status": 422, "detail": "d", "causes": []}}}]);
        let preflight = |source| OnchainPaymentTierPreflight {
            source,
            limit_sat_per_kvb: 15_000,
            all_tiers_equal: true,
            at_minimum: true,
            tiers: tiers.clone(),
        };
        check_round_trip(
            &preflight(OnchainTierSource::SpliceOut),
            &serde_json::json!({"source": "splice_out", "limit_sat_per_kvb": 15000,
                "all_tiers_equal": true, "at_minimum": true, "tiers": tiers_json}),
        );
        check_round_trip(
            &preflight(OnchainTierSource::Direct {
                left_out: Some(LeftOutCoins {
                    locked_msat: msat(7_000),
                    unconfirmed_msat: msat(0),
                }),
            }),
            &serde_json::json!({"source": "direct",
                "left_out": {"locked_msat": "7000", "unconfirmed_msat": "0"},
                "limit_sat_per_kvb": 15000, "all_tiers_equal": true, "at_minimum": true,
                "tiers": tiers_json}),
        );
    }

    #[test]
    fn every_routing_fee_estimate_round_trips_tagged_by_status() {
        let msat = |v| MsatString(Msat(v));
        check_round_trip(
            &RoutingFeeEstimate::Estimated {
                fee_msat: msat(1_000),
                max_fee_msat: msat(50_010),
            },
            &serde_json::json!({"status": "estimated", "fee_msat": "1000", "max_fee_msat": "50010"}),
        );
        check_round_trip(
            &RoutingFeeEstimate::NoSnapshot {
                max_fee_msat: msat(50_010),
            },
            &serde_json::json!({"status": "no_snapshot", "max_fee_msat": "50010"}),
        );
        check_round_trip(
            &RoutingFeeEstimate::NoUsableChannel {
                max_fee_msat: msat(50_010),
            },
            &serde_json::json!({"status": "no_usable_channel", "max_fee_msat": "50010"}),
        );
        check_round_trip(
            &RoutingFeeEstimate::RouteNotFound {
                limit_msat: None,
                max_fee_msat: msat(50_010),
            },
            &serde_json::json!({"status": "route_not_found", "limit_msat": null, "max_fee_msat": "50010"}),
        );
    }

    #[test]
    fn an_activity_page_round_trips_problem_items_checkpoint_and_cursor() {
        let problem = ProblemDetails {
            kind: "/problems/activity-unreadable".to_string(),
            title: "The activity feed cannot be read".to_string(),
            status: 500,
            detail: "Check the store.".to_string(),
            causes: vec!["corrupt".to_string()],
            fields: Map::new(),
        };
        let encoded_problem = serde_json::to_value(&problem).unwrap();
        check_activity_item(
            &ActivityPageItem::Problem {
                id: Some("lr_00".to_string()),
                problem: Box::new(problem.clone()),
            },
            &serde_json::json!({"id": "lr_00", "problem": encoded_problem}),
        );
        check_activity_item(
            &ActivityPageItem::Problem {
                id: None,
                problem: Box::new(problem),
            },
            &serde_json::json!({"problem": encoded_problem}),
        );

        let middle = ActivityPage {
            entries: Vec::new(),
            checkpoint: None,
            next: Some("activity.3132".to_string()),
        };
        let encoded = serde_json::to_value(&middle).unwrap();
        assert_eq!(
            encoded,
            serde_json::json!({"entries": [], "checkpoint": null, "next": "activity.3132"})
        );
        assert_eq!(
            serde_json::from_value::<ActivityPage>(encoded).unwrap(),
            middle
        );

        let last = ActivityPage {
            entries: Vec::new(),
            checkpoint: Some(ActivityCheckpoint {
                opening_balance_msat: None,
                checkpoint_balance_msat: SignedMsatString(SignedMsat(-7)),
                checkpoint_count: 50,
                updated_at: "2026-12-25T14:00:00Z".to_string(),
            }),
            next: None,
        };
        let encoded = serde_json::to_value(&last).unwrap();
        assert_eq!(
            encoded["checkpoint"],
            serde_json::json!({"opening_balance_msat": null, "checkpoint_balance_msat": "-7", "checkpoint_count": 50, "updated_at": "2026-12-25T14:00:00Z"})
        );
        assert_eq!(
            serde_json::from_value::<ActivityPage>(encoded).unwrap(),
            last
        );
    }

    #[test]
    fn recover_preview_omits_absent_replaces_and_round_trips_replacement() {
        let fresh = RecoverPreview {
            inputs: 2,
            swept_msat: MsatString(Msat(7_000)),
            fee_msat: MsatString(Msat(2_000)),
            replaces: None,
        };
        let fresh_json = serde_json::to_value(&fresh).unwrap();
        assert_eq!(
            fresh_json,
            serde_json::json!({"inputs": 2, "swept_msat": "7000", "fee_msat": "2000"})
        );
        assert_eq!(
            serde_json::from_value::<RecoverPreview>(fresh_json).unwrap(),
            fresh
        );

        let txid = "ab".repeat(32);
        let replacement = RecoverPreview {
            inputs: 1,
            swept_msat: MsatString(Msat(48_000)),
            fee_msat: MsatString(Msat(2_000)),
            replaces: Some(txid.clone()),
        };
        let replacement_json = serde_json::to_value(&replacement).unwrap();
        assert_eq!(
            replacement_json,
            serde_json::json!({
                "inputs": 1,
                "swept_msat": "48000",
                "fee_msat": "2000",
                "replaces": txid,
            })
        );
        assert_eq!(
            serde_json::from_value::<RecoverPreview>(replacement_json).unwrap(),
            replacement
        );
    }
}
