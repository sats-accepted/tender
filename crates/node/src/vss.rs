//! Spec 05: the VSS store a wallet builds, leases and releases.

use std::collections::HashMap;
use std::sync::Arc;

use tender_ldk_engine::io::vss_store::{
    FreshnessCell, FreshnessStartMode, LeasePolicy, VssLeaseLost, VssStartMode, VssStore,
};
use tokio::runtime::Handle;

use crate::{Mnemonic, Network, StartError, VssUrl, ldk_network};

/// The remote store [`crate::Wallet::start_with_vss`] opens. It authenticates with `SigsAuth`, by
/// a key from the mnemonic.
pub struct VssConfig {
    pub url: VssUrl,
    /// Sent with every request, such as an operator's access header.
    pub headers: HashMap<String, String>,
    pub lease_policy: LeasePolicy,
    pub start_mode: VssStartMode,
    /// A record kept on this device, with which a rolled-back store is refused (spec 06).
    pub freshness: Option<(Arc<dyn FreshnessCell>, FreshnessStartMode)>,
    /// The largest response body accepted, in bytes; LDK Node's default if `None`.
    pub max_response_body_size: Option<usize>,
}

impl VssConfig {
    /// Opens the store and takes its lease on `runtime` without occupying a blocking thread.
    pub(crate) async fn open_async(
        self,
        network: Network,
        mnemonic: &Mnemonic,
        runtime: Handle,
        on_lease_lost: Arc<dyn Fn(VssLeaseLost) + Send + Sync>,
    ) -> Result<VssStore, StartError> {
        let store_id = mnemonic
            .vss_store_id(network)
            .map_err(StartError::VssStoreId)?;
        let mut builder = VssStore::builder(
            mnemonic.entropy(),
            self.url.as_str().to_string(),
            store_id.to_string(),
            ldk_network(network),
        );
        builder
            .set_runtime(runtime)
            .set_lease_policy(self.lease_policy)
            .set_start_mode(self.start_mode)
            .set_on_lease_lost(on_lease_lost);
        if let Some((cell, mode)) = self.freshness {
            builder.set_freshness_cell(cell, mode);
        }
        if let Some(limit) = self.max_response_body_size {
            builder.set_max_response_body_size(limit);
        }
        builder
            .build_with_sigs_auth_async(self.headers)
            .await
            .map_err(|source| StartError::OpenVssStore {
                url: self.url,
                source: Box::new(source),
            })
    }
}

/// Releases the lease if `quiescent`; a lease that stays held is logged, as nothing else can act
/// on it here.
pub(crate) async fn release(store: &VssStore, quiescent: bool) {
    if let Err(error) = store.release_if_quiescent(quiescent).await {
        log::warn!("the VSS lease stays held: {error}");
    }
}
