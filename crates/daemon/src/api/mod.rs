//! Spec 01, The API: the routes the daemon serves, and the `OpenAPI` document generated from
//! them.

mod activity;
mod addresses;
mod body;
mod channels;
mod events;
mod invoices;
mod lnurl_invoices;
mod onchain_payments;
mod payments;
mod problem;
mod query;
mod recover;
#[cfg(test)]
mod test_router;

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::header::CONTENT_TYPE;
use axum::routing::get;
use axum::{Json, Router};
use tender_api::time::rfc3339;
use tender_api::{
    Balance, CloseFundingNeeded, ClosingHold as WireClosingHold, MsatString, Node,
    PendingPart as WirePendingPart, ProblemDetails,
};
use tender_node::bitcoin::Txid;
use tender_node::{
    BalanceReport, ChannelId, ClosingHold, PaymentHash, PendingPart, SignedSplice, Unlocks, Wallet,
};
use tokio::sync::{mpsc, watch};
use utoipa::OpenApi;
use utoipa::openapi::OpenApi as Document;
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;

use self::problem::{HttpProblem, Problem};

/// What every handler shares: the wallet, and a sender whose last copy closes `released`.
#[derive(Clone)]
pub struct Served {
    // Declared first, so it drops before the sender that says it has.
    wallet: Arc<Wallet>,
    /// Turns true as the daemon begins to stop, which ends every event stream.
    stopping: watch::Receiver<bool>,
    _held: mpsc::Sender<()>,
}

impl Served {
    /// The handlers' share of `wallet` and of whether it is stopping; the receiver closes once
    /// every copy has been dropped.
    pub fn new(wallet: Arc<Wallet>, stopping: watch::Receiver<bool>) -> (Self, mpsc::Receiver<()>) {
        let (held, released) = mpsc::channel(1);
        (
            Self {
                wallet,
                stopping,
                _held: held,
            },
            released,
        )
    }
}

#[derive(OpenApi)]
#[openapi(
    info(
        title = "tenderd",
        description = "The wallet daemon's API, on its Unix socket"
    ),
    components(schemas(tender_api::Changed, tender_api::Lagged))
)]
struct Api;

#[utoipa::path(get, path = "/node", responses((status = OK, body = Node)))]
async fn node(State(served): State<Served>) -> Json<Node> {
    Json(Node {
        id: served.wallet.node_id().to_string(),
    })
}

fn closing_hold_wire(hold: ClosingHold) -> WireClosingHold {
    match hold {
        ClosingHold::FeeOverLimit { estimate, limit } => WireClosingHold::FeeOverLimit {
            estimate_sat_per_vb: estimate.get(),
            limit_sat_per_vb: limit.0.get(),
        },
        ClosingHold::FeeOverShare { fee, max_share } => WireClosingHold::FeeOverShare {
            fee_msat: MsatString(fee),
            max_share_percent: max_share.percent(),
        },
        ClosingHold::Uneconomic { fee } => WireClosingHold::Uneconomic {
            fee_msat: MsatString(fee),
        },
    }
}

fn pending_part_wire(part: &PendingPart<Txid, ChannelId, PaymentHash>) -> WirePendingPart {
    match *part {
        PendingPart::BelowDust {
            amount,
            added,
            limit,
        } => WirePendingPart::BelowDust {
            amount_msat: MsatString(amount),
            added_msat: MsatString(added),
            limit_msat: MsatString(limit),
        },
        PendingPart::BelowFee { amount, rate } => WirePendingPart::BelowFee {
            amount_msat: MsatString(amount),
            fee_rate_sat_per_vb: rate.get(),
        },
        PendingPart::Closing {
            amount,
            channel,
            unlocks,
        } => {
            let (unlock_height, held) = match unlocks {
                Unlocks::AtHeight(height) => (Some(height), None),
                Unlocks::Released { held } => (None, held.map(closing_hold_wire)),
            };
            WirePendingPart::Closing {
                amount_msat: MsatString(amount),
                channel_id: channel.to_string(),
                unlock_height,
                held,
            }
        }
        PendingPart::FeeOverLimit {
            amount,
            estimate,
            limit,
        } => WirePendingPart::FeeOverLimit {
            amount_msat: MsatString(amount),
            estimate_sat_per_vb: estimate.get(),
            limit_sat_per_vb: limit.0.get(),
        },
        PendingPart::FeeOverShare {
            amount,
            fee,
            max_share,
        } => WirePendingPart::FeeOverShare {
            amount_msat: MsatString(amount),
            fee_msat: MsatString(fee),
            max_share_percent: max_share.percent(),
        },
        PendingPart::IncomingPayment { amount } => WirePendingPart::IncomingPayment {
            amount_msat: MsatString(amount),
        },
        PendingPart::NoChannel { amount } => WirePendingPart::NoChannel {
            amount_msat: MsatString(amount),
        },
        PendingPart::Outgoing {
            amount,
            payment_hash,
            timeout_height,
        } => WirePendingPart::Outgoing {
            amount_msat: MsatString(amount),
            payment_hash: payment_hash.to_string(),
            timeout_height,
        },
        PendingPart::Splicing { amount, signed } => {
            let (txid, confirmations) = match signed {
                None => (None, None),
                Some(SignedSplice {
                    txid,
                    confirmations,
                }) => (Some(txid.to_string()), Some(confirmations)),
            };
            WirePendingPart::Splicing {
                amount_msat: MsatString(amount),
                txid,
                confirmations,
            }
        }
        PendingPart::Unconfirmed { amount, txid } => WirePendingPart::Unconfirmed {
            amount_msat: MsatString(amount),
            txid: txid.to_string(),
        },
        PendingPart::Waiting { amount } => WirePendingPart::Waiting {
            amount_msat: MsatString(amount),
        },
    }
}

fn balance_wire(report: &BalanceReport) -> Balance {
    Balance {
        spendable_msat: MsatString(report.balance.spendable),
        pending_msat: MsatString(report.balance.pending),
        pending: report.pending.iter().map(pending_part_wire).collect(),
        uncounted: report.uncounted,
        synced_at: report.synced.synced_at().map(rfc3339),
        lightning_synced_at: report.synced.lightning.map(rfc3339),
        onchain_synced_at: report.synced.onchain.map(rfc3339),
        close_needs_coins: report.close_needs_coins.map(|need| CloseFundingNeeded {
            min_msat: MsatString(need.min.into()),
            recommended_msat: MsatString(need.recommended.into()),
            unconfirmed_msat: MsatString(need.unconfirmed.into()),
        }),
    }
}

#[utoipa::path(
    get,
    path = "/balance",
    responses(
        (status = OK, body = Balance),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json"),
        (status = SERVICE_UNAVAILABLE, body = ProblemDetails, content_type = "application/problem+json"),
    )
)]
async fn balance(State(served): State<Served>) -> Result<Json<Balance>, Problem> {
    Ok(Json(balance_wire(&served.wallet.balance().await?)))
}

fn routes() -> OpenApiRouter<Served> {
    OpenApiRouter::with_openapi(Api::openapi())
        .routes(routes!(activity::list))
        .routes(routes!(addresses::create))
        .routes(routes!(balance))
        .routes(routes!(channels::close))
        .routes(routes!(channels::list))
        .routes(routes!(events::subscribe))
        .routes(routes!(invoices::create, invoices::list))
        .routes(routes!(invoices::read))
        .routes(routes!(lnurl_invoices::create))
        .routes(routes!(node))
        .routes(routes!(onchain_payments::bump))
        .routes(routes!(onchain_payments::create))
        .routes(routes!(onchain_payments::fee_estimates))
        .routes(routes!(onchain_payments::preflight))
        .routes(routes!(onchain_payments::preflight_tiers))
        .routes(routes!(onchain_payments::read))
        .routes(routes!(payments::create))
        .routes(routes!(payments::estimate_fee))
        .routes(routes!(payments::preflight))
        .routes(routes!(payments::read))
        .routes(routes!(recover::recover))
}

/// The API's routes on `served`, and `/openapi.json` describing them.
///
/// # Errors
///
/// The document does not serialize.
pub fn router(served: Served) -> Result<Router, serde_json::Error> {
    let (router, document): (_, Document) = routes().split_for_parts();
    let document = Bytes::from(document.to_json()?);
    let document = move || {
        let document = document.clone();
        async move { ([(CONTENT_TYPE, "application/json")], document) }
    };
    let router = router.route("/openapi.json", get(document));
    #[cfg(feature = "fault-injection")]
    let router = router.route("/faults/block", axum::routing::post(block_worker));
    Ok(with_refusals(router).with_state(served))
}

/// Holds the worker it runs on, never yielding, from writing `block.parked` in the fault
/// directory until the test writes `block.release` there.
#[cfg(feature = "fault-injection")]
async fn block_worker() -> axum::http::StatusCode {
    use std::path::PathBuf;

    let Some(dir) = std::env::var_os(tender_node::faults::DIR_VAR).map(PathBuf::from) else {
        return axum::http::StatusCode::PRECONDITION_FAILED;
    };
    if std::fs::write(dir.join("block.parked"), b"").is_err() {
        return axum::http::StatusCode::INTERNAL_SERVER_ERROR;
    }
    while !dir.join("block.release").exists() {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    axum::http::StatusCode::NO_CONTENT
}

/// Answers a path with no resource, or a method its resource does not take, as a problem.
/// Last: the method fallback covers only the routes added before it.
fn with_refusals<S: Clone + Send + Sync + 'static>(router: Router<S>) -> Router<S> {
    router
        .fallback(async || Problem::http(HttpProblem::NotFound))
        .method_not_allowed_fallback(async || Problem::http(HttpProblem::MethodNotAllowed))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn answer(method: &str, uri: &str) -> axum::response::Response {
        use tower::ServiceExt;
        let router = with_refusals(Router::new().route("/thing", get(async || "thing")));
        let request = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .body(axum::body::Body::empty())
            .unwrap();
        router.oneshot(request).await.unwrap()
    }

    #[tokio::test]
    async fn a_path_with_no_resource_is_a_problem() {
        let answer = answer("GET", "/nothing").await;
        assert_eq!(answer.status(), 404);
        assert_eq!(answer.headers()[CONTENT_TYPE], "application/problem+json");
    }

    #[tokio::test]
    async fn a_method_the_resource_does_not_take_is_a_problem_naming_those_it_does() {
        let answer = answer("POST", "/thing").await;
        assert_eq!(answer.status(), 405);
        assert_eq!(answer.headers()[CONTENT_TYPE], "application/problem+json");
        assert_eq!(answer.headers()["allow"], "GET,HEAD");
    }

    #[cfg(not(feature = "fault-injection"))]
    #[test]
    fn a_default_tenderd_serves_no_fault_route() {
        use tower::ServiceExt;
        test_router::with_router("no-fault-route", async |app| {
            let request = axum::http::Request::post("/faults/block")
                .header(CONTENT_TYPE, "application/json")
                .body(axum::body::Body::from("{}"))
                .unwrap();
            let answer = app.clone().oneshot(request).await.unwrap();
            let status = answer.status().as_u16();
            let bytes = axum::body::to_bytes(answer.into_body(), 64 * 1024)
                .await
                .unwrap();
            let problem: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(
                (status, problem["type"].as_str()),
                (404, Some("/problems/not-found")),
                "{problem}"
            );
        });
    }

    #[test]
    fn fault_injection_is_not_a_default_feature() {
        let defaults: Vec<_> = include_str!("../../Cargo.toml")
            .lines()
            .skip_while(|line| line.trim() != "[features]")
            .skip(1)
            .take_while(|line| !line.starts_with('['))
            .filter(|line| {
                line.split_once('=')
                    .is_some_and(|(key, _)| key.trim() == "default")
            })
            .collect();
        assert_eq!(defaults, Vec::<&str>::new());
    }

    #[test]
    fn the_openapi_document_describes_the_routes() {
        let (_, document) = routes().split_for_parts();
        let paths: Vec<_> = document.paths.paths.keys().collect();
        assert_eq!(
            paths,
            [
                "/activity",
                "/addresses",
                "/balance",
                "/channels",
                "/channels/{channel_id}/close",
                "/events",
                "/invoices",
                "/invoices/{payment_hash}",
                "/lnurl-invoices",
                "/node",
                "/onchain-fee-estimates",
                "/onchain-payments",
                "/onchain-payments/preflight",
                "/onchain-payments/preflight-tiers",
                "/onchain-payments/{id}",
                "/onchain-payments/{id}/bump",
                "/payments",
                "/payments/estimate-fee",
                "/payments/preflight",
                "/payments/{payment_hash}",
                "/recover"
            ]
        );
    }

    #[test]
    fn a_send_its_preflight_and_its_estimate_take_one_request_schema() {
        let (_, document) = routes().split_for_parts();
        let document: serde_json::Value =
            serde_json::from_str(&document.to_json().unwrap()).unwrap();
        for path in ["/payments", "/payments/estimate-fee", "/payments/preflight"] {
            assert_eq!(
                document["paths"][path]["post"]["requestBody"]["content"]["application/json"]["schema"]
                    ["$ref"],
                "#/components/schemas/NewPayment",
                "{path}"
            );
        }
        assert!(document["components"]["schemas"]["PaymentPreflight"].is_object());
        assert!(document["components"]["schemas"]["RoutingFeeEstimate"].is_object());
        assert_eq!(
            document["paths"]["/onchain-payments/preflight"]["post"]["requestBody"]["content"]["application/json"]
                ["schema"]["$ref"],
            "#/components/schemas/PreflightOnchainPayment"
        );
        assert!(document["components"]["schemas"]["OnchainPaymentPreflight"].is_object());
        assert_eq!(
            document["paths"]["/onchain-payments/preflight-tiers"]["post"]["requestBody"]["content"]
                ["application/json"]["schema"]["$ref"],
            "#/components/schemas/PreflightOnchainTiers"
        );
        for name in [
            "OnchainPaymentTierPreflight",
            "OnchainTierOutcome",
            "OnchainTierQuote",
            "OnchainTierSource",
        ] {
            assert!(
                document["components"]["schemas"][name].is_object(),
                "{name}"
            );
        }
        assert!(document["components"]["schemas"]["OnchainFeeEstimates"].is_object());
    }

    #[test]
    fn the_openapi_document_describes_the_event_data() {
        let (_, document) = routes().split_for_parts();
        let document: serde_json::Value =
            serde_json::from_str(&document.to_json().unwrap()).unwrap();
        let schemas = &document["components"]["schemas"];
        assert_eq!(
            schemas["Changed"]["properties"]["held"]["oneOf"][0]["$ref"],
            "#/components/schemas/HeldPart"
        );
        let reasons: Vec<_> = schemas["HeldPart"]["oneOf"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|part| &part["properties"]["reason"]["enum"])
            .collect();
        assert_eq!(
            reasons,
            [
                &serde_json::json!(["fee_over_limit"]),
                &serde_json::json!(["fee_over_share"])
            ]
        );
        assert_eq!(schemas["Lagged"]["required"], serde_json::json!(["missed"]));
        assert_eq!(
            schemas["BumpOnchainPayment"]["required"],
            serde_json::json!(["fee_rate_sat_per_kvb"])
        );
        let invoices_get = &document["paths"]["/invoices"]["get"];
        assert!(document["paths"]["/invoices"]["post"].is_object());
        assert_eq!(
            invoices_get["parameters"][0]["name"],
            serde_json::json!("cursor")
        );
        assert_eq!(
            invoices_get["parameters"][0]["in"],
            serde_json::json!("query")
        );
        for name in [
            "CloseChannelRequest",
            "CloseChannelResponse",
            "ClosingHold",
            "CloseFundingNeeded",
            "CloseMode",
        ] {
            assert!(schemas[name].is_object(), "{name}");
        }
        for name in ["channel_id", "closing_type"] {
            assert!(schemas["Changed"]["properties"][name].is_object(), "{name}");
        }
        assert!(schemas["Invoices"].is_object());
        assert!(schemas["InvoiceEntry"].is_object());
        let activity_get = &document["paths"]["/activity"]["get"];
        assert_eq!(
            activity_get["parameters"][0]["name"],
            serde_json::json!("cursor")
        );
        assert_eq!(
            activity_get["parameters"][0]["in"],
            serde_json::json!("query")
        );
        for name in [
            "ActivityCheckpoint",
            "ActivityEntry",
            "ActivityKind",
            "ActivityPage",
            "ActivityPageItem",
            "SignedMsat",
        ] {
            assert!(schemas[name].is_object(), "{name}");
        }
        assert_eq!(schemas["SignedMsat"]["pattern"], "^(0|-?[1-9][0-9]*)$");
        let kinds: Vec<_> = schemas["ActivityKind"]["oneOf"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|kind| &kind["properties"]["kind"]["enum"][0])
            .collect();
        assert_eq!(
            kinds,
            [
                "anchor_bump",
                "channel_close",
                "ln_receive",
                "ln_send",
                "onchain_deposit",
                "onchain_send",
                "splice_in",
                "unattributed"
            ]
        );
    }

    fn check_pending_part_wire(
        part: PendingPart<Txid, ChannelId, PaymentHash>,
        expected: WirePendingPart,
    ) {
        let report = BalanceReport {
            balance: tender_node::Balance {
                spendable: tender_node::Msat(10_000),
                pending: part.amount(),
            },
            close_needs_coins: None,
            pending: vec![part],
            uncounted: false,
            synced: tender_node::WalletSyncTimes::default(),
        };
        assert_eq!(balance_wire(&report).pending, [expected]);
    }

    #[test]
    fn balance_wire_gives_each_wallets_sync_time_and_the_older_as_synced_at() {
        let report = |lightning: Option<u64>, onchain: Option<u64>| BalanceReport {
            balance: tender_node::Balance {
                spendable: tender_node::Msat(0),
                pending: tender_node::Msat(0),
            },
            close_needs_coins: None,
            pending: Vec::new(),
            uncounted: false,
            synced: tender_node::WalletSyncTimes {
                lightning: lightning.map(std::time::Duration::from_secs),
                onchain: onchain.map(std::time::Duration::from_secs),
            },
        };
        let times = |balance: Balance| {
            (
                balance.synced_at,
                balance.lightning_synced_at,
                balance.onchain_synced_at,
            )
        };
        let at = |secs: &str| Some(format!("1970-01-01T00:0{secs}Z"));
        assert_eq!(
            times(balance_wire(&report(Some(90), Some(30)))),
            (at("0:30"), at("1:30"), at("0:30"))
        );
        assert_eq!(
            times(balance_wire(&report(None, Some(30)))),
            (None, None, at("0:30"))
        );
        assert_eq!(
            times(balance_wire(&report(Some(30), None))),
            (None, at("0:30"), None)
        );
    }

    #[test]
    fn balance_wire_gives_the_close_deposit_in_msat_and_omits_it_when_none_is_needed() {
        use tender_node::{CloseFundingNeeded as Need, Msat, Sat};

        let report = |close_needs_coins| BalanceReport {
            balance: tender_node::Balance {
                spendable: Msat(0),
                pending: Msat(0),
            },
            close_needs_coins,
            pending: Vec::new(),
            uncounted: false,
            synced: tender_node::WalletSyncTimes::default(),
        };
        let need = Need {
            min: Sat(546),
            recommended: Sat(1_200),
            unconfirmed: Sat(0),
        };
        assert_eq!(
            serde_json::to_value(balance_wire(&report(Some(need)))).unwrap()["close_needs_coins"],
            serde_json::json!({
                "min_msat": "546000",
                "recommended_msat": "1200000",
                "unconfirmed_msat": "0"
            })
        );
        assert!(
            serde_json::to_value(balance_wire(&report(None)))
                .unwrap()
                .get("close_needs_coins")
                .is_none()
        );
    }

    #[test]
    fn balance_wire_maps_held_pending_parts() {
        use tender_node::{MaxSpliceInFeeRate, MaxSpliceInFeeShare, Msat, SatPerVb};

        let msat = |v| MsatString(Msat(v));
        check_pending_part_wire(
            PendingPart::BelowDust {
                amount: Msat(10_000),
                added: Msat(545_000),
                limit: Msat(546_000),
            },
            WirePendingPart::BelowDust {
                amount_msat: msat(10_000),
                added_msat: msat(545_000),
                limit_msat: msat(546_000),
            },
        );
        check_pending_part_wire(
            PendingPart::BelowFee {
                amount: Msat(10_000),
                rate: SatPerVb::new(2).unwrap(),
            },
            WirePendingPart::BelowFee {
                amount_msat: msat(10_000),
                fee_rate_sat_per_vb: 2,
            },
        );
        check_pending_part_wire(
            PendingPart::FeeOverLimit {
                amount: Msat(10_000),
                estimate: SatPerVb::new(26).unwrap(),
                limit: MaxSpliceInFeeRate::default(),
            },
            WirePendingPart::FeeOverLimit {
                amount_msat: msat(10_000),
                estimate_sat_per_vb: 26,
                limit_sat_per_vb: 25,
            },
        );
        check_pending_part_wire(
            PendingPart::FeeOverShare {
                amount: Msat(10_000),
                fee: Msat(435_000),
                max_share: MaxSpliceInFeeShare::default(),
            },
            WirePendingPart::FeeOverShare {
                amount_msat: msat(10_000),
                fee_msat: msat(435_000),
                max_share_percent: 30,
            },
        );
    }

    #[test]
    fn balance_wire_maps_closing_holds() {
        use tender_node::{MaxSweepFeeRate, MaxSweepFeeShare, Msat, SatPerVb};

        let msat = |v| MsatString(Msat(v));
        for (unlocks, unlock_height, held) in [
            (Unlocks::AtHeight(144), Some(144), None),
            (Unlocks::Released { held: None }, None, None),
            (
                Unlocks::Released {
                    held: Some(ClosingHold::FeeOverLimit {
                        estimate: SatPerVb::new(50).unwrap(),
                        limit: MaxSweepFeeRate::default(),
                    }),
                },
                None,
                Some(WireClosingHold::FeeOverLimit {
                    estimate_sat_per_vb: 50,
                    limit_sat_per_vb: 25,
                }),
            ),
            (
                Unlocks::Released {
                    held: Some(ClosingHold::FeeOverShare {
                        fee: Msat(3_019_000),
                        max_share: MaxSweepFeeShare::default(),
                    }),
                },
                None,
                Some(WireClosingHold::FeeOverShare {
                    fee_msat: msat(3_019_000),
                    max_share_percent: 30,
                }),
            ),
            (
                Unlocks::Released {
                    held: Some(ClosingHold::Uneconomic { fee: Msat(111_000) }),
                },
                None,
                Some(WireClosingHold::Uneconomic {
                    fee_msat: msat(111_000),
                }),
            ),
        ] {
            check_pending_part_wire(
                PendingPart::Closing {
                    amount: Msat(10_000),
                    channel: ChannelId([0xcc; 32]),
                    unlocks,
                },
                WirePendingPart::Closing {
                    amount_msat: msat(10_000),
                    channel_id: "cc".repeat(32),
                    unlock_height,
                    held,
                },
            );
        }
    }

    #[test]
    fn balance_wire_maps_active_pending_parts() {
        use tender_node::Msat;
        use tender_node::bitcoin::hashes::Hash as _;

        let txid = Txid::from_byte_array([0x12; 32]);
        let tx = txid.to_string();
        let msat = |v| MsatString(Msat(v));
        check_pending_part_wire(
            PendingPart::IncomingPayment {
                amount: Msat(10_000),
            },
            WirePendingPart::IncomingPayment {
                amount_msat: msat(10_000),
            },
        );
        check_pending_part_wire(
            PendingPart::NoChannel {
                amount: Msat(10_000),
            },
            WirePendingPart::NoChannel {
                amount_msat: msat(10_000),
            },
        );
        check_pending_part_wire(
            PendingPart::Outgoing {
                amount: Msat(10_000),
                payment_hash: PaymentHash([0xee; 32]),
                timeout_height: 344,
            },
            WirePendingPart::Outgoing {
                amount_msat: msat(10_000),
                payment_hash: "ee".repeat(32),
                timeout_height: 344,
            },
        );
        check_pending_part_wire(
            PendingPart::Splicing {
                amount: Msat(10_000),
                signed: None,
            },
            WirePendingPart::Splicing {
                amount_msat: msat(10_000),
                txid: None,
                confirmations: None,
            },
        );
        check_pending_part_wire(
            PendingPart::Splicing {
                amount: Msat(10_000),
                signed: Some(SignedSplice {
                    txid,
                    confirmations: 1,
                }),
            },
            WirePendingPart::Splicing {
                amount_msat: msat(10_000),
                txid: Some(tx.clone()),
                confirmations: Some(1),
            },
        );
        check_pending_part_wire(
            PendingPart::Unconfirmed {
                amount: Msat(5_000),
                txid,
            },
            WirePendingPart::Unconfirmed {
                amount_msat: msat(5_000),
                txid: tx,
            },
        );
        check_pending_part_wire(
            PendingPart::Waiting {
                amount: Msat(5_000),
            },
            WirePendingPart::Waiting {
                amount_msat: msat(5_000),
            },
        );
    }
}
