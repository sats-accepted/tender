//! Spec 01, The API: `/recover`, the sweep of force-closed channels' outputs from the seed.

use axum::Json;
use axum::extract::State;
use tender_api::{
    MsatString, ProblemDetails, RecoverPreview, RecoverRequest, RecoverResponse, RecoverSweep,
};
use tender_node::{PreviewedRecoverySweep, RecoveredSweep, SatPerVb, StaticRemoteRecoveryReport};

use super::Served;
use super::body::Body;
use super::problem::{HttpProblem, Problem};

fn sweep_wire(sweep: RecoveredSweep) -> RecoverSweep {
    RecoverSweep {
        txid: sweep.txid.to_string(),
        swept_msat: MsatString(sweep.swept),
        fee_msat: MsatString(sweep.fee),
    }
}

fn preview_wire(preview: PreviewedRecoverySweep) -> RecoverPreview {
    RecoverPreview {
        inputs: preview.inputs,
        swept_msat: MsatString(preview.swept),
        fee_msat: MsatString(preview.fee),
        replaces: preview.replaces.map(|txid| txid.to_string()),
    }
}

fn report_wire(report: StaticRemoteRecoveryReport) -> RecoverResponse {
    RecoverResponse {
        scanned_scripts: report.scanned_scripts,
        outputs_found: report.outputs_found,
        new_sweeps: report.new_sweeps.into_iter().map(sweep_wire).collect(),
        pending_sweeps: report.pending_sweeps.into_iter().map(sweep_wire).collect(),
        previewed_sweeps: report
            .previewed_sweeps
            .into_iter()
            .map(preview_wire)
            .collect(),
        skipped_uneconomic_outputs: report.skipped_uneconomic_outputs,
        unconfirmed_outputs_count: report.unconfirmed_outputs_count,
        unconfirmed_msat: MsatString(report.unconfirmed),
    }
}

#[utoipa::path(
    post,
    path = "/recover",
    request_body = RecoverRequest,
    responses(
        (status = OK, body = RecoverResponse),
        (status = BAD_REQUEST, body = ProblemDetails, content_type = "application/problem+json"),
        (status = PAYLOAD_TOO_LARGE, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNSUPPORTED_MEDIA_TYPE, body = ProblemDetails, content_type = "application/problem+json"),
        (status = UNPROCESSABLE_ENTITY, body = ProblemDetails, content_type = "application/problem+json"),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json"),
        (status = SERVICE_UNAVAILABLE, body = ProblemDetails, content_type = "application/problem+json"),
    )
)]
pub(super) async fn recover(
    State(served): State<Served>,
    Body(request): Body<RecoverRequest>,
) -> Result<Json<RecoverResponse>, Problem> {
    let fee_rate = request
        .fee_rate_sat_per_vb
        .map(SatPerVb::new)
        .transpose()
        .map_err(|error| Problem::http_because(HttpProblem::MalformedBody, &error))?;
    let report = served
        .wallet
        .recover_static_remote_outputs(fee_rate, request.dry_run)
        .await?;
    Ok(Json(report_wire(report)))
}

#[cfg(test)]
mod tests {
    use axum::body::{Body as AxumBody, to_bytes};
    use axum::http::{Method, Request};
    use tender_node::Msat;
    use tender_node::bitcoin::Txid;
    use tower::ServiceExt as _;

    use super::*;
    use crate::api::test_router::with_router;

    #[test]
    fn a_report_is_served_with_amounts_as_msat_strings() {
        let txid: Txid = "ab".repeat(32).parse().unwrap();
        let sweep = |swept| RecoveredSweep {
            txid,
            swept: Msat(swept),
            fee: Msat(1_000),
        };
        let served = report_wire(StaticRemoteRecoveryReport {
            scanned_scripts: 2_000,
            outputs_found: 4,
            new_sweeps: vec![sweep(5_000)],
            pending_sweeps: vec![sweep(6_000)],
            previewed_sweeps: vec![
                PreviewedRecoverySweep {
                    inputs: 2,
                    swept: Msat(7_000),
                    fee: Msat(2_000),
                    replaces: None,
                },
                PreviewedRecoverySweep {
                    inputs: 1,
                    swept: Msat(5_000),
                    fee: Msat(2_000),
                    replaces: Some(txid),
                },
            ],
            skipped_uneconomic_outputs: 1,
            unconfirmed_outputs_count: 3,
            unconfirmed: Msat(8_000),
        });
        let sweep = |swept: &str| serde_json::json!({"txid": "ab".repeat(32), "swept_msat": swept, "fee_msat": "1000"});
        assert_eq!(
            serde_json::to_value(served).unwrap(),
            serde_json::json!({
                "scanned_scripts": 2000,
                "outputs_found": 4,
                "new_sweeps": [sweep("5000")],
                "pending_sweeps": [sweep("6000")],
                "previewed_sweeps": [
                    {"inputs": 2, "swept_msat": "7000", "fee_msat": "2000"},
                    {"inputs": 1, "swept_msat": "5000", "fee_msat": "2000", "replaces": "ab".repeat(32)},
                ],
                "skipped_uneconomic_outputs": 1,
                "unconfirmed_outputs_count": 3,
                "unconfirmed_msat": "8000",
            })
        );
    }

    #[test]
    fn the_served_recovery_refuses_a_body_it_cannot_read() {
        with_router("recover", async |app| {
            for body in [
                r#"{"fee_rate_sat_per_vb":0}"#,
                r#"{"fee_rate_sat_per_vb":-1}"#,
                r#"{"dry_run":"yes"}"#,
                r#"{"dry_run":true,"address":"bcrt1q"}"#,
            ] {
                let request = Request::builder()
                    .method(Method::POST)
                    .uri("/recover")
                    .header("content-type", "application/json")
                    .body(AxumBody::from(body))
                    .unwrap();
                let response = app.clone().oneshot(request).await.unwrap();
                let status = response.status().as_u16();
                let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
                let problem: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(
                    (status, problem["type"].as_str()),
                    (400, Some("/problems/malformed-body")),
                    "{body}"
                );
            }
        });
    }
}
