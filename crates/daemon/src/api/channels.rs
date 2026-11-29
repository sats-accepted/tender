//! Spec 01, The API: `/channels`, the wallet's channels as its node lists them.

use axum::Json;
use axum::extract::State;
use serde::Serialize;
use utoipa::ToSchema;
use wallet_node::{Channel, ChannelState, Commitments, Funding};

use super::Served;
use super::amount::MsatString;
use super::problem::{Problem, ProblemDetails};

/// The wallet's channels.
#[derive(Serialize, ToSchema)]
pub struct Channels {
    channels: Vec<ChannelResource>,
}

/// Where a channel is in its life. A channel is no longer listed once its close is signed or
/// forced.
#[derive(Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = ChannelState)]
enum Status {
    /// A cooperative close begun and not yet signed.
    Closing,
    /// Ready, but not live: its peer is not connected, or the channel not yet reestablished.
    Offline,
    /// Not ready to carry payments: still opening, or waiting on a write of the node's.
    Opening,
    /// Ready, and its peer connected.
    Usable,
}

impl From<ChannelState> for Status {
    fn from(state: ChannelState) -> Self {
        match state {
            ChannelState::Closing => Self::Closing,
            ChannelState::Offline => Self::Offline,
            ChannelState::Opening => Self::Opening,
            ChannelState::Usable => Self::Usable,
        }
    }
}

/// How a channel's commitment transactions pay their fee.
#[derive(Serialize, ToSchema)]
#[serde(rename_all = "snake_case")]
#[schema(as = Commitments)]
enum Fees {
    /// Anchor outputs, with the commitment paying a fee of its own: either anchor type.
    Anchors,
    /// Neither kind of anchor channel.
    Other,
    /// No fee on the commitment.
    ZeroFee,
}

impl From<Commitments> for Fees {
    fn from(commitments: Commitments) -> Self {
        match commitments {
            Commitments::Anchors => Self::Anchors,
            Commitments::Other => Self::Other,
            Commitments::ZeroFee => Self::ZeroFee,
        }
    }
}

/// A channel of the wallet's.
#[derive(Serialize, ToSchema)]
#[schema(as = Channel)]
struct ChannelResource {
    /// The channel's ID, as lowercase hex.
    channel_id: String,
    /// The node ID of the peer at its other end, as lowercase hex.
    counterparty: String,
    state: Status,
    /// The channel's value: until a splice locks, the value before it.
    capacity_msat: MsatString,
    /// What the wallet can send over it now.
    spendable_msat: MsatString,
    /// What the wallet can receive over it now.
    receivable_msat: MsatString,
    /// The transaction whose output funds it, after a splice locks the splice's; null until
    /// it is negotiated.
    funding_txid: Option<String>,
    funding_vout: Option<u32>,
    /// The funding transaction's confirmations; null until it is negotiated, or where the
    /// node does not report them.
    confirmations: Option<u32>,
    /// Whether its current funding, the splice's once one locks, locks unconfirmed; null until
    /// the node knows.
    zero_conf: Option<bool>,
    /// Null until the node knows the channel's type.
    commitments: Option<Fees>,
}

impl From<Channel> for ChannelResource {
    fn from(channel: Channel) -> Self {
        let (funding_txid, funding_vout, confirmations) = match channel.funding {
            Some(Funding {
                outpoint,
                confirmations,
            }) => (
                Some(outpoint.txid.to_string()),
                Some(outpoint.vout),
                confirmations,
            ),
            None => (None, None, None),
        };
        Self {
            channel_id: channel.id.to_string(),
            counterparty: channel.counterparty.to_string(),
            state: channel.state.into(),
            capacity_msat: MsatString(channel.capacity),
            spendable_msat: MsatString(channel.spendable),
            receivable_msat: MsatString(channel.receivable),
            funding_txid,
            funding_vout,
            confirmations,
            zero_conf: channel.zero_conf,
            commitments: channel.commitments.map(Fees::from),
        }
    }
}

#[utoipa::path(
    get,
    path = "/channels",
    responses(
        (status = OK, body = Channels),
        (status = SERVICE_UNAVAILABLE, body = ProblemDetails, content_type = "application/problem+json"),
    )
)]
pub async fn list(State(served): State<Served>) -> Result<Json<Channels>, Problem> {
    let channels = served.wallet.list_channels().await?;
    Ok(Json(Channels {
        channels: channels.into_iter().map(ChannelResource::from).collect(),
    }))
}
