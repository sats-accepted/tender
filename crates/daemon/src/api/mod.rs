//! Spec 01, The API: the routes the daemon serves, and the `OpenAPI` document generated from
//! them.

mod amount;
mod body;
mod channels;
mod events;
mod invoices;
mod payments;
mod problem;

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::header::CONTENT_TYPE;
use axum::routing::get;
use axum::{Json, Router};
use serde::Serialize;
use tokio::sync::{mpsc, watch};
use utoipa::openapi::OpenApi as Document;
use utoipa::{OpenApi, ToSchema};
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use wallet_node::{BalanceReport, Wallet};

use self::amount::MsatString;
use self::problem::{HttpProblem, Problem, ProblemDetails};
use wallet_core::fee_limit::MaxRoutingFee;
use wallet_core::time::rfc3339;

/// What every handler shares: the wallet, and a sender whose last copy closes `released`.
#[derive(Clone)]
pub struct Served {
    // Declared first, so it drops before the sender that says it has.
    wallet: Arc<Wallet>,
    defaults: Defaults,
    /// Turns true as the daemon begins to stop, which ends every event stream.
    stopping: watch::Receiver<bool>,
    _held: mpsc::Sender<()>,
}

/// The fee limits the daemon is configured with, for a request that leaves one out.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Defaults {
    pub routing: Option<MaxRoutingFee>,
}

impl Served {
    /// The handlers' share of `wallet`, of the daemon's default limits and of whether it is
    /// stopping; the receiver closes once every copy has been dropped.
    pub fn new(
        wallet: Arc<Wallet>,
        defaults: Defaults,
        stopping: watch::Receiver<bool>,
    ) -> (Self, mpsc::Receiver<()>) {
        let (held, released) = mpsc::channel(1);
        (
            Self {
                wallet,
                defaults,
                stopping,
                _held: held,
            },
            released,
        )
    }
}

#[derive(OpenApi)]
#[openapi(info(
    title = "walletd",
    description = "The wallet daemon's API, on its Unix socket"
))]
struct Api;

/// The wallet's Lightning node.
#[derive(Serialize, ToSchema)]
struct Node {
    /// The node's ID: its public key, as hex.
    id: String,
}

#[utoipa::path(get, path = "/node", responses((status = OK, body = Node)))]
async fn node(State(served): State<Served>) -> Json<Node> {
    Json(Node {
        id: served.wallet.node_id().to_string(),
    })
}

/// What the wallet can spend, and what is on its way beside it.
#[derive(Serialize, ToSchema)]
struct Balance {
    /// What the wallet can send now.
    spendable_msat: MsatString,
    /// On its way but not yet spendable, and never added to `spendable_msat`.
    pending_msat: MsatString,
    /// Whether funds of a closing or closed channel, or on chain, are left out.
    uncounted: bool,
    /// When the node's chain view last synced, the older of its Lightning and on-chain
    /// wallets', as RFC 3339 in UTC; null until both have. A close or a confirmation since is
    /// not in the balance.
    synced_at: Option<String>,
}

impl From<BalanceReport> for Balance {
    fn from(report: BalanceReport) -> Self {
        Self {
            spendable_msat: MsatString(report.balance.spendable),
            pending_msat: MsatString(report.balance.pending),
            uncounted: report.uncounted,
            synced_at: report.synced_at.map(rfc3339),
        }
    }
}

#[utoipa::path(
    get,
    path = "/balance",
    responses(
        (status = OK, body = Balance),
        (status = SERVICE_UNAVAILABLE, body = ProblemDetails, content_type = "application/problem+json"),
    )
)]
async fn balance(State(served): State<Served>) -> Result<Json<Balance>, Problem> {
    Ok(Json(served.wallet.balance().await?.into()))
}

fn routes() -> OpenApiRouter<Served> {
    OpenApiRouter::with_openapi(Api::openapi())
        .routes(routes!(balance))
        .routes(routes!(channels::list))
        .routes(routes!(events::subscribe))
        .routes(routes!(invoices::create))
        .routes(routes!(invoices::read))
        .routes(routes!(node))
        .routes(routes!(payments::create))
        .routes(routes!(payments::read))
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
    Ok(with_refusals(router.route("/openapi.json", get(document))).with_state(served))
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

    #[test]
    fn the_openapi_document_describes_the_routes() {
        let (_, document) = routes().split_for_parts();
        let paths: Vec<_> = document.paths.paths.keys().collect();
        assert_eq!(
            paths,
            [
                "/balance",
                "/channels",
                "/events",
                "/invoices",
                "/invoices/{payment_hash}",
                "/node",
                "/payments",
                "/payments/{payment_hash}"
            ]
        );
    }
}
