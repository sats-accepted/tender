//! Spec 01, The API; spec 03, Addresses and deposits: `/addresses`, new on-chain addresses.

use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use tender_api::{Address, ProblemDetails};
use tender_core::invoice::address_qr;

use super::Served;
use super::problem::Problem;

#[utoipa::path(
    post,
    path = "/addresses",
    responses(
        (status = CREATED, body = Address),
        (status = INTERNAL_SERVER_ERROR, body = ProblemDetails, content_type = "application/problem+json"),
        (status = SERVICE_UNAVAILABLE, body = ProblemDetails, content_type = "application/problem+json"),
    )
)]
pub(super) async fn create(
    State(served): State<Served>,
) -> Result<(StatusCode, Json<Address>), Problem> {
    let address = served.wallet.new_address().await?;
    Ok((
        StatusCode::CREATED,
        Json(Address {
            address: address.to_string(),
            qr: address_qr(&address),
        }),
    ))
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use axum::body::{Body, to_bytes};
    use axum::http::{Method, Request, StatusCode};
    use tender_node::bitcoin;
    use tender_node::bitcoin::address::NetworkUnchecked;
    use tower::ServiceExt;

    use super::*;
    use crate::api::test_router::with_router;

    async fn post_address(app: &axum::Router) -> Address {
        let request = Request::builder()
            .method(Method::POST)
            .uri("/addresses")
            .body(Body::empty())
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        assert!(response.headers().get("location").is_none());
        let bytes = to_bytes(response.into_body(), 64 * 1024).await.unwrap();
        serde_json::from_slice(&bytes).unwrap()
    }

    #[test]
    fn post_addresses_returns_distinct_addresses_of_the_wallets_network() {
        with_router("addresses", async |app| {
            let first = post_address(app).await;
            let second = post_address(app).await;
            assert_ne!(first.address, second.address);
            for Address { address, qr } in [&first, &second] {
                assert_eq!(*qr, format!("bitcoin:{}", address.to_ascii_uppercase()));
                let parsed = bitcoin::Address::<NetworkUnchecked>::from_str(address).unwrap();
                assert!(
                    parsed.require_network(bitcoin::Network::Regtest).is_ok(),
                    "{address}"
                );
            }

            let get = Request::builder()
                .method(Method::GET)
                .uri("/addresses")
                .body(Body::empty())
                .unwrap();
            let response = app.clone().oneshot(get).await.unwrap();
            assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
            assert_eq!(response.headers()["allow"], "POST");
        });
    }
}
