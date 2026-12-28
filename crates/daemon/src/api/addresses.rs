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
    use std::path::PathBuf;
    use std::str::FromStr;
    use std::sync::Arc;

    use axum::body::{Body, to_bytes};
    use axum::http::{Method, Request, StatusCode};
    use tender_core::fee_limit::MaxLiquidityFee;
    use tender_core::network::Network;
    use tender_node::bitcoin::address::NetworkUnchecked;
    use tender_node::{
        DataDir, EsploraLimits, LogSink, Lsp, Mnemonic, Settings, ToSelfDelay, Wallet, bitcoin,
    };
    use tokio::sync::watch;
    use tower::ServiceExt;

    use super::*;
    use crate::api::router;
    use crate::bench::StubEsplora;

    struct TempDir(PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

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
        // Declared before the runtime so it finishes draining blocking tasks before they drop.
        let esplora = StubEsplora::start();
        let dir =
            TempDir(std::env::temp_dir().join(format!("tenderd-addresses-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(&dir.0);
        let data_dir: DataDir = dir.0.display().to_string().parse().unwrap();
        let settings = Settings {
            network: Network::Regtest,
            esplora_url: esplora.url().parse().unwrap(),
            esplora_limits: EsploraLimits::default(),
            onchain_sync_interval: None,
            log: LogSink::default(),
            lsp: Lsp {
                address: "127.0.0.1:9735".parse().unwrap(),
                node_id: "02eec7245d6b7d2ccb30380bfbe2a3648cd7a942653f5aa340edcea1f283686619"
                    .parse()
                    .unwrap(),
            },
            rgs_url: "http://127.0.0.1:1".parse().unwrap(),
            rgs_timeout: None,
            network_graph_capacity: None,
            our_to_self_delay: ToSelfDelay::default(),
            max_liquidity_fee: MaxLiquidityFee::default(),
            max_routing_fee: None,
            max_splice_in_fee_rate: tender_node::MaxSpliceInFeeRate::default(),
            max_onchain_send_fee_rate: tender_node::MaxOnchainSendFeeRate::default(),
            max_splice_in_fee_share: tender_node::MaxSpliceInFeeShare::default(),
            max_activity_entries: tender_node::MaxActivityEntries::default(),
            stuck_send_after: tender_node::StuckSendAfter::default(),
        };
        let mnemonic = Mnemonic::create(&data_dir.network_dir(settings.network)).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        runtime.block_on(async move {
            let wallet = Arc::new(
                Wallet::start(
                    &settings,
                    &data_dir,
                    mnemonic,
                    handle,
                    crate::unexpected_fail_stop,
                )
                .await
                .unwrap(),
            );
            let (_stop_tx, stop_rx) = watch::channel(false);
            let (served, mut released) = Served::new(Arc::clone(&wallet), stop_rx);
            let app = router(served).unwrap();

            let first = post_address(&app).await;
            let second = post_address(&app).await;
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
            let response = app.oneshot(get).await.unwrap();
            assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
            assert_eq!(response.headers()["allow"], "POST");
            drop(response);
            released.recv().await;

            Arc::into_inner(wallet).unwrap().stop().await.unwrap();
        });
    }
}
