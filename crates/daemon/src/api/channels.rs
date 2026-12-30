//! Spec 01, The API: `/channels`, the wallet's channels as its node lists them.

use axum::Json;
use axum::extract::{Path, State};
use tender_api::{
    Channel, ChannelState, Channels, CloseChannelRequest, CloseChannelResponse, CloseMode,
    Commitments, MsatString, ProblemDetails,
};
use tender_node::{
    Channel as NodeChannel, ChannelId, ChannelState as NodeChannelState, CloseAccepted,
    CloseMode as NodeCloseMode, Commitments as NodeCommitments, Funding,
};

use super::Served;
use super::body::Body;
use super::problem::{HttpProblem, Problem};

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

fn accepted_wire(accepted: CloseAccepted) -> CloseChannelResponse {
    CloseChannelResponse {
        channel_id: accepted.channel_id.to_string(),
        counterparty: accepted.counterparty.to_string(),
        requested_mode: match accepted.requested_mode {
            NodeCloseMode::Cooperative => CloseMode::Cooperative,
            NodeCloseMode::Force => CloseMode::Force,
        },
    }
}

#[utoipa::path(
    post,
    path = "/channels/{channel_id}/close",
    params(("channel_id" = String, Path, description = "The channel's ID, 64 lowercase hex digits")),
    request_body = CloseChannelRequest,
    responses(
        (status = OK, body = CloseChannelResponse),
        (status = BAD_REQUEST, body = ProblemDetails, content_type = "application/problem+json"),
        (status = NOT_FOUND, body = ProblemDetails, content_type = "application/problem+json"),
        (status = CONFLICT, body = ProblemDetails, content_type = "application/problem+json"),
        (status = PAYLOAD_TOO_LARGE, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNSUPPORTED_MEDIA_TYPE, body = ProblemDetails, content_type = "application/problem+json"),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json"),
        (status = SERVICE_UNAVAILABLE, body = ProblemDetails, content_type = "application/problem+json"),
    )
)]
pub(super) async fn close(
    State(served): State<Served>,
    Path(channel_id): Path<String>,
    Body(request): Body<CloseChannelRequest>,
) -> Result<Json<CloseChannelResponse>, Problem> {
    let id = tender_api::hex::bytes32(&channel_id)
        .map(ChannelId)
        .ok_or_else(|| Problem::http(HttpProblem::NotFound))?;
    let accepted = match request.mode {
        CloseMode::Cooperative => served.wallet.close_channel(Some(id)).await?,
        CloseMode::Force => served.wallet.force_close_channel(Some(id)).await?,
    };
    Ok(Json(accepted_wire(accepted)))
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

#[cfg(test)]
mod tests {
    use axum::body::{Body as AxumBody, to_bytes};
    use axum::http::{Method, Request};
    use tower::ServiceExt as _;

    use crate::api::test_router::with_router;

    #[test]
    fn the_served_close_refuses_what_it_cannot_name_or_read() {
        with_router("close", async |app| {
            let call = async |uri: String, body: &str| {
                let request = Request::builder()
                    .method(Method::POST)
                    .uri(uri)
                    .header("content-type", "application/json")
                    .body(AxumBody::from(body.to_owned()))
                    .unwrap();
                let response = app.clone().oneshot(request).await.unwrap();
                let status = response.status().as_u16();
                let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
                let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                (status, body["type"].as_str().unwrap().to_owned())
            };
            let close = |id: &str| format!("/channels/{id}/close");
            let is = |status, kind: &str| (status, kind.to_owned());
            let unknown = "cc".repeat(32);

            for mode in ["cooperative", "force"] {
                assert_eq!(
                    call(close(&unknown), &format!(r#"{{"mode":"{mode}"}}"#)).await,
                    is(404, "/problems/not-found"),
                    "{mode}"
                );
            }
            assert_eq!(
                call(close("CC"), r#"{"mode":"cooperative"}"#).await,
                is(404, "/problems/not-found")
            );
            for body in [
                r"{}",
                r#"{"mode":"abandon"}"#,
                r#"{"mode":"force","yes":true}"#,
            ] {
                assert_eq!(
                    call(close(&unknown), body).await,
                    is(400, "/problems/malformed-body"),
                    "{body}"
                );
            }
        });
    }
}
