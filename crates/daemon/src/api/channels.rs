//! Spec 01, The API: `/channels`, the wallet's channels as its node lists them.

use axum::Json;
use axum::extract::State;
use tender_api::{Channel, ChannelState, Channels, Commitments, MsatString, ProblemDetails};
use tender_node::{
    Channel as NodeChannel, ChannelState as NodeChannelState, Commitments as NodeCommitments,
    Funding,
};

use super::Served;
use super::problem::Problem;

fn state_wire(state: NodeChannelState) -> ChannelState {
    match state {
        NodeChannelState::Closing => ChannelState::Closing,
        NodeChannelState::Offline => ChannelState::Offline,
        NodeChannelState::Opening => ChannelState::Opening,
        NodeChannelState::Usable => ChannelState::Usable,
    }
}

fn commitments_wire(commitments: NodeCommitments) -> Commitments {
    match commitments {
        NodeCommitments::Anchors => Commitments::Anchors,
        NodeCommitments::Other => Commitments::Other,
        NodeCommitments::ZeroFee => Commitments::ZeroFee,
    }
}

fn channel_wire(channel: NodeChannel) -> Channel {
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
    Channel {
        channel_id: channel.id.to_string(),
        counterparty: channel.counterparty.to_string(),
        state: state_wire(channel.state),
        capacity_msat: MsatString(channel.capacity),
        spendable_msat: MsatString(channel.spendable),
        receivable_msat: MsatString(channel.receivable),
        funding_txid,
        funding_vout,
        confirmations,
        zero_conf: channel.zero_conf,
        commitments: channel.commitments.map(commitments_wire),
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
pub(super) async fn list(State(served): State<Served>) -> Result<Json<Channels>, Problem> {
    let channels = served.wallet.list_channels().await?;
    Ok(Json(Channels {
        channels: channels.into_iter().map(channel_wire).collect(),
    }))
}
