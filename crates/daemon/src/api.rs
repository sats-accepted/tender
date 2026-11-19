//! Spec 01, The API: the routes the daemon serves, and the `OpenAPI` document generated from
//! them.

use std::sync::Arc;

use axum::body::Bytes;
use axum::extract::State;
use axum::http::header::CONTENT_TYPE;
use axum::routing::get;
use axum::{Json, Router};
use serde::Serialize;
use tokio::sync::mpsc;
use utoipa::openapi::OpenApi as Document;
use utoipa::{OpenApi, ToSchema};
use utoipa_axum::router::OpenApiRouter;
use utoipa_axum::routes;
use wallet_node::Wallet;

/// What every handler shares: the wallet, and a sender whose last copy closes `released`.
#[derive(Clone)]
pub struct Served {
    // Declared first, so it drops before the sender that says it has.
    wallet: Arc<Wallet>,
    _held: mpsc::Sender<()>,
}

impl Served {
    /// The handlers' share of `wallet`; the receiver closes once every copy has been dropped.
    pub fn new(wallet: Arc<Wallet>) -> (Self, mpsc::Receiver<()>) {
        let (held, released) = mpsc::channel(1);
        (
            Self {
                wallet,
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

fn routes() -> OpenApiRouter<Served> {
    OpenApiRouter::with_openapi(Api::openapi()).routes(routes!(node))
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
    Ok(router
        .route("/openapi.json", get(document))
        .with_state(served))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_openapi_document_describes_the_routes() {
        let (_, document) = routes().split_for_parts();
        let paths: Vec<_> = document.paths.paths.keys().collect();
        assert_eq!(paths, ["/node"]);
    }
}
