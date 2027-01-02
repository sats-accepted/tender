//! Spec 01, The API: the router served over a regtest wallet with no channel and no coins, for
//! tests of what only a served request shows.

use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use tender_core::fee_limit::MaxLiquidityFee;
use tender_core::network::Network;
use tender_node::{DataDir, EsploraLimits, LogSink, Lsp, Mnemonic, Settings, ToSelfDelay, Wallet};
use tokio::sync::watch;

use super::{Served, router};
use crate::bench::StubEsplora;

struct TempDir(PathBuf);

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Runs `test` against the router, then stops the wallet. `name` tells apart the data
/// directories of tests running at once.
pub(super) fn with_router(name: &str, test: impl AsyncFnOnce(&Router)) {
    // Declared before the runtime so it finishes draining blocking tasks before they drop.
    let esplora = StubEsplora::start();
    let dir = TempDir(std::env::temp_dir().join(format!("tenderd-{name}-{}", std::process::id())));
    let _ = std::fs::remove_dir_all(&dir.0);
    let data_dir: DataDir = dir.0.display().to_string().parse().unwrap();
    let settings = Settings {
        network: Network::Regtest,
        esplora_url: esplora.url().parse().unwrap(),
        esplora_limits: EsploraLimits::default(),
        lightning_sync_interval: None,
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
        rgs_limits: tender_node::RgsLimits::default(),
        network_graph_capacity: None,
        persist_network_graph: true,
        our_to_self_delay: ToSelfDelay::default(),
        max_liquidity_fee: MaxLiquidityFee::default(),
        max_routing_fee: None,
        max_splice_in_fee_rate: tender_node::MaxSpliceInFeeRate::default(),
        max_onchain_send_fee_rate: tender_node::MaxOnchainSendFeeRate::default(),
        max_splice_in_fee_share: tender_node::MaxSpliceInFeeShare::default(),
        max_sweep_fee_rate: tender_node::MaxSweepFeeRate::default(),
        max_sweep_fee_share: tender_node::MaxSweepFeeShare::default(),
        max_close_fee_rate: tender_node::MaxCloseFeeRate::default(),
        allow_close_fee_above_limit: true,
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

        test(&app).await;

        drop(app);
        released.recv().await;
        Arc::into_inner(wallet).unwrap().stop().await.unwrap();
    });
}
