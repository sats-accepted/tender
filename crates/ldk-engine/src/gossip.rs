// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use lightning_rapid_gossip_sync::{GraphSyncBoundError, GraphSyncBounds, GraphSyncError};

use crate::chain::ChainSource;
use crate::config::RGS_SNAPSHOT_MAX_SIZE;
use crate::logger::{log_error, log_trace, log_warn, LdkLogger, Logger};
use crate::runtime::Runtime;
use crate::types::{GossipSync, Graph, P2PGossipSync, RapidGossipSync, UtxoLookup};
use crate::Error;

/// Outcome of the most recent Rapid Gossip Sync attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RgsSyncStatus {
    /// The last RGS sync failed transiently (HTTP error, timeout, task join failure, or malformed
    /// data).
    Failed,
    /// No RGS snapshot has been applied or failed yet (or P2P gossip is used).
    NotSynced,
    /// The last RGS sync rejected a snapshot that exceeded a bound.
    ///
    /// The previous valid graph (if any) and its timestamp were kept unchanged.
    Rejected(GraphSyncBoundError),
    /// The last RGS sync applied a snapshot with this server timestamp.
    Synced {
        /// The snapshot generation timestamp recorded on the network graph.
        timestamp: u32,
    },
}

#[derive(Clone, Copy, Debug)]
enum DownloadOutcome {
    Applied {
        next_query_timestamp: u32,
        graph_timestamp: u32,
    },
    Empty {
        next_query_timestamp: u32,
    },
}

impl DownloadOutcome {
    fn from_graph(network_graph: &Graph, next_query_timestamp: u32) -> Self {
        match network_graph.get_last_rapid_gossip_sync_timestamp() {
            Some(graph_timestamp) => Self::Applied {
                next_query_timestamp,
                graph_timestamp,
            },
            None => Self::Empty {
                next_query_timestamp,
            },
        }
    }

    fn next_query_timestamp(self) -> u32 {
        match self {
            Self::Applied {
                next_query_timestamp,
                ..
            }
            | Self::Empty {
                next_query_timestamp,
            } => next_query_timestamp,
        }
    }
}

async fn fetch_rgs_bytes(
    server_url: &str,
    timestamp: u32,
    timeout_secs: u64,
    max_body_bytes: usize,
    logger: &Arc<Logger>,
) -> Result<bitreq::Response, Error> {
    let query_url = format!("{}/{}", server_url, timestamp);
    let query = bitreq::get(query_url)
        .with_max_body_size(Some(max_body_bytes))
        .with_timeout(timeout_secs);
    let response = query.send_async().await.map_err(|e| match e {
        bitreq::Error::BodyOverflow => {
            log_error!(
                logger,
                "RGS snapshot response exceeded max_body_bytes {}: {}",
                max_body_bytes,
                e
            );
            Error::GossipUpdateBoundExceeded(GraphSyncBoundError::SnapshotTooLarge {
                actual: None,
                max: u32::try_from(max_body_bytes).unwrap_or(u32::MAX),
            })
        }
        other => {
            log_error!(logger, "Failed to retrieve RGS gossip update: {other}");
            Error::GossipUpdateTimeout
        }
    })?;

    match response.status_code {
        200 => Ok(response),
        code => {
            log_trace!(
                logger,
                "Failed to retrieve RGS gossip update: HTTP {}",
                code
            );
            Err(Error::GossipUpdateFailed)
        }
    }
}

pub(crate) enum GossipSource {
    P2PNetwork {
        gossip_sync: Arc<P2PGossipSync>,
    },
    RapidGossipSync {
        gossip_sync: Arc<RapidGossipSync>,
        server_url: String,
        timeout_secs: u64,
        bounds: GraphSyncBounds,
        latest_sync_timestamp: AtomicU32,
        // Separate from `last_sync` so `Node::status()` reads sync state without awaiting an
        // in-flight download.
        rgs_sync_status: Mutex<RgsSyncStatus>,
        // Held for a whole sync, with the last sync's outcome, so a manual sync waits out one in
        // flight and takes its outcome.
        last_sync: tokio::sync::Mutex<Option<Result<u32, Error>>>,
        // 32 bits, as some targets lack 64-bit atomics; only compared for a change, so it may wrap.
        syncs_completed: AtomicU32,
        logger: Arc<Logger>,
    },
}

impl GossipSource {
    pub fn new_p2p(
        network_graph: Arc<Graph>,
        chain_source: Arc<ChainSource>,
        runtime: Arc<Runtime>,
        logger: Arc<Logger>,
    ) -> Self {
        let verifier: Option<Arc<UtxoLookup>> = {
            let _ = (chain_source, runtime);
            None
        };

        let gossip_sync = Arc::new(P2PGossipSync::new(network_graph, verifier, logger));
        Self::P2PNetwork { gossip_sync }
    }

    pub fn new_rgs(
        server_url: String,
        timeout_secs: u64,
        bounds: GraphSyncBounds,
        latest_sync_timestamp: u32,
        network_graph: Arc<Graph>,
        logger: Arc<Logger>,
    ) -> Self {
        let initial_status = if latest_sync_timestamp != 0 {
            RgsSyncStatus::Synced {
                timestamp: latest_sync_timestamp,
            }
        } else {
            RgsSyncStatus::NotSynced
        };
        let gossip_sync = Arc::new(RapidGossipSync::new(network_graph, Arc::clone(&logger)));
        let latest_sync_timestamp = AtomicU32::new(latest_sync_timestamp);
        Self::RapidGossipSync {
            gossip_sync,
            server_url,
            timeout_secs,
            bounds,
            latest_sync_timestamp,
            rgs_sync_status: Mutex::new(initial_status),
            last_sync: tokio::sync::Mutex::new(None),
            syncs_completed: AtomicU32::new(0),
            logger,
        }
    }

    pub fn is_rgs(&self) -> bool {
        matches!(self, Self::RapidGossipSync { .. })
    }

    pub fn rgs_sync_status(&self) -> RgsSyncStatus {
        match self {
            Self::P2PNetwork { .. } => RgsSyncStatus::NotSynced,
            Self::RapidGossipSync {
                rgs_sync_status, ..
            } => *rgs_sync_status.lock().unwrap_or_else(|e| e.into_inner()),
        }
    }

    pub fn as_gossip_sync(&self) -> GossipSync {
        match self {
            Self::RapidGossipSync { gossip_sync, .. } => GossipSync::Rapid(Arc::clone(gossip_sync)),
            Self::P2PNetwork { gossip_sync, .. } => GossipSync::P2P(Arc::clone(gossip_sync)),
        }
    }

    pub async fn update_rgs_snapshot(&self) -> Result<u32, Error> {
        self.sync(false).await
    }

    /// Like [`Self::update_rgs_snapshot`], but if another sync completes while this one waits for
    /// it, returns that sync's outcome instead of syncing again.
    pub async fn sync_or_join_rgs_snapshot(&self) -> Result<u32, Error> {
        self.sync(true).await
    }

    async fn sync(&self, join: bool) -> Result<u32, Error> {
        match self {
            Self::P2PNetwork { .. } => Ok(0),
            Self::RapidGossipSync {
                rgs_sync_status,
                last_sync,
                syncs_completed,
                ..
            } => {
                let seen = syncs_completed.load(Ordering::Acquire);
                let mut last = last_sync.lock().await;
                if let (true, Some(outcome)) = (
                    join && syncs_completed.load(Ordering::Acquire) != seen,
                    *last,
                ) {
                    return outcome;
                }
                let download_outcome = self.download().await;
                let next_status = match download_outcome {
                    Ok(DownloadOutcome::Applied {
                        graph_timestamp, ..
                    }) => RgsSyncStatus::Synced {
                        timestamp: graph_timestamp,
                    },
                    Ok(DownloadOutcome::Empty { .. }) => RgsSyncStatus::NotSynced,
                    Err(Error::GossipUpdateBoundExceeded(bound_err)) => {
                        RgsSyncStatus::Rejected(bound_err)
                    }
                    Err(_) => RgsSyncStatus::Failed,
                };
                *rgs_sync_status.lock().unwrap_or_else(|e| e.into_inner()) = next_status;
                let outcome = download_outcome.map(DownloadOutcome::next_query_timestamp);
                *last = Some(outcome);
                syncs_completed.fetch_add(1, Ordering::AcqRel);
                outcome
            }
        }
    }

    async fn download(&self) -> Result<DownloadOutcome, Error> {
        match self {
            Self::P2PNetwork { .. } => Ok(DownloadOutcome::Empty {
                next_query_timestamp: 0,
            }),
            Self::RapidGossipSync {
                gossip_sync,
                server_url,
                timeout_secs,
                bounds,
                latest_sync_timestamp,
                logger,
                ..
            } => {
                let max_body_bytes = bounds
                    .max_snapshot_bytes
                    .map_or(RGS_SNAPSHOT_MAX_SIZE, |m| m as usize);
                let query_timestamp = latest_sync_timestamp.load(Ordering::Acquire);
                let response = fetch_rgs_bytes(
                    server_url,
                    query_timestamp,
                    *timeout_secs,
                    max_body_bytes,
                    logger,
                )
                .await?;

                let gossip_sync_clone = Arc::clone(gossip_sync);
                let bounds_copy = *bounds;
                // Keeps running if this future is dropped, so it must only touch memory; moves
                // `response` in so its body is dropped before any fallback download allocates.
                let update_res = tokio::task::spawn_blocking(move || {
                    let res = gossip_sync_clone
                        .update_network_graph_with_bounds(response.as_bytes(), bounds_copy);
                    if query_timestamp == 0
                        && matches!(
                            res,
                            Err(GraphSyncError::BoundExceeded(
                                GraphSyncBoundError::TooManyChannels { .. }
                                    | GraphSyncBoundError::TooManyNodes { .. }
                            ))
                        )
                        && {
                            let ro = gossip_sync_clone.network_graph().read_only();
                            !ro.channels().is_empty() || !ro.nodes().is_empty()
                        }
                    {
                        // Concurrent pruning and payment-failure removals only drop or disable
                        // entries; any partial graph persisted mid-replace recovers here on boot.
                        gossip_sync_clone
                            .replace_network_graph_with_bounds(response.as_bytes(), bounds_copy)
                    } else {
                        res
                    }
                })
                .await
                .map_err(|e| match e.try_into_panic() {
                    Ok(panic) => std::panic::resume_unwind(panic),
                    Err(e) => {
                        log_error!(logger, "The RGS graph update did not run: {e}");
                        Error::GossipUpdateFailed
                    }
                })?;

                match update_res {
                    Ok(new_latest_sync_timestamp) => {
                        latest_sync_timestamp.store(new_latest_sync_timestamp, Ordering::Release);
                        Ok(DownloadOutcome::from_graph(
                            gossip_sync.network_graph(),
                            new_latest_sync_timestamp,
                        ))
                    }
                    Err(GraphSyncError::BoundExceeded(
                        err @ (GraphSyncBoundError::TooManyChannels { .. }
                        | GraphSyncBoundError::TooManyNodes { .. }),
                    )) if query_timestamp > 0 => {
                        log_warn!(
                            logger,
                            "RGS delta exceeded bounds ({}); falling back to full snapshot.",
                            err
                        );
                        let full_response =
                            fetch_rgs_bytes(server_url, 0, *timeout_secs, max_body_bytes, logger)
                                .await?;

                        let gossip_sync_clone = Arc::clone(gossip_sync);
                        // Concurrent pruning and payment-failure removals only drop or disable
                        // entries; any partial graph persisted mid-replace recovers on next `/0`.
                        let replace_res = tokio::task::spawn_blocking(move || {
                            gossip_sync_clone.replace_network_graph_with_bounds(
                                full_response.as_bytes(),
                                bounds_copy,
                            )
                        })
                        .await
                        .map_err(|e| match e.try_into_panic() {
                            Ok(panic) => std::panic::resume_unwind(panic),
                            Err(e) => {
                                log_error!(
                                    logger,
                                    "The RGS full snapshot replace did not run: {e}"
                                );
                                Error::GossipUpdateFailed
                            }
                        })?;

                        match replace_res {
                            Ok(new_latest_sync_timestamp) => {
                                latest_sync_timestamp
                                    .store(new_latest_sync_timestamp, Ordering::Release);
                                Ok(DownloadOutcome::from_graph(
                                    gossip_sync.network_graph(),
                                    new_latest_sync_timestamp,
                                ))
                            }
                            Err(GraphSyncError::BoundExceeded(bound_err)) => {
                                log_error!(
                                    logger,
                                    "Full RGS snapshot exceeded bounds: {}",
                                    bound_err
                                );
                                Err(Error::GossipUpdateBoundExceeded(bound_err))
                            }
                            Err(e) => {
                                log_trace!(
                                    logger,
                                    "Failed to replace network graph with full RGS snapshot: {:?}",
                                    e
                                );
                                Err(Error::GossipUpdateFailed)
                            }
                        }
                    }
                    Err(GraphSyncError::BoundExceeded(bound_err)) => {
                        log_error!(logger, "RGS snapshot exceeded bounds: {}", bound_err);
                        Err(Error::GossipUpdateBoundExceeded(bound_err))
                    }
                    Err(e) => {
                        log_trace!(
                            logger,
                            "Failed to update network graph with RGS data: {:?}",
                            e
                        );
                        Err(Error::GossipUpdateFailed)
                    }
                }
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod test_utils {
    use std::collections::{HashMap, VecDeque};
    use std::sync::{Arc, Mutex};
    use std::time::{SystemTime, UNIX_EPOCH};

    use bitcoin::constants::ChainHash;
    use bitcoin::secp256k1::{Secp256k1, SecretKey};
    use bitcoin::Network;
    use lightning::util::ser::{BigSize, CollectionLength, Writeable};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    pub(crate) fn now_unix_u32() -> u32 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as u32
    }

    fn make_pubkey_bytes(id: u32) -> [u8; 33] {
        let mut sk_bytes = [0u8; 32];
        sk_bytes[28..32].copy_from_slice(&(id + 1).to_be_bytes());
        let sk = SecretKey::from_slice(&sk_bytes).unwrap();
        let secp = Secp256k1::new();
        sk.public_key(&secp).serialize()
    }

    /// Builds a valid v1 RGS snapshot for `network`.
    pub(crate) fn build_v1_snapshot(
        network: Network,
        timestamp: u32,
        node_ids: &[u32],
        channels: &[(u64, u64, u64)],
        updates: &[(u64, u8)],
    ) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&[76, 68, 75, 1]);
        ChainHash::using_genesis_block(network)
            .write(&mut out)
            .unwrap();
        timestamp.write(&mut out).unwrap();

        (node_ids.len() as u32).write(&mut out).unwrap();
        for &id in node_ids {
            out.extend_from_slice(&make_pubkey_bytes(id));
        }

        (channels.len() as u32).write(&mut out).unwrap();
        let mut prev_scid = 0u64;
        for &(scid, node1_idx, node2_idx) in channels {
            CollectionLength(0).write(&mut out).unwrap();
            BigSize(scid - prev_scid).write(&mut out).unwrap();
            prev_scid = scid;
            BigSize(node1_idx).write(&mut out).unwrap();
            BigSize(node2_idx).write(&mut out).unwrap();
        }

        (updates.len() as u32).write(&mut out).unwrap();
        if !updates.is_empty() {
            40u16.write(&mut out).unwrap();
            1000u64.write(&mut out).unwrap();
            1000u32.write(&mut out).unwrap();
            1u32.write(&mut out).unwrap();
            100_000_000u64.write(&mut out).unwrap();

            let mut prev_scid = 0u64;
            for &(scid, direction) in updates {
                BigSize(scid - prev_scid).write(&mut out).unwrap();
                prev_scid = scid;
                (direction & 1).write(&mut out).unwrap();
            }
        }
        out
    }

    pub(crate) struct MockRgsServer {
        url: String,
        routes: Arc<Mutex<HashMap<u32, VecDeque<(u16, Vec<u8>)>>>>,
        requests: Arc<Mutex<Vec<u32>>>,
        handle: tokio::task::JoinHandle<()>,
    }

    impl MockRgsServer {
        pub(crate) async fn start() -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let routes: Arc<Mutex<HashMap<u32, VecDeque<(u16, Vec<u8>)>>>> =
                Arc::new(Mutex::new(HashMap::new()));
            let requests: Arc<Mutex<Vec<u32>>> = Arc::new(Mutex::new(Vec::new()));

            let routes_clone = Arc::clone(&routes);
            let requests_clone = Arc::clone(&requests);
            let handle = tokio::spawn(async move {
                while let Ok((mut stream, _)) = listener.accept().await {
                    let routes = Arc::clone(&routes_clone);
                    let requests = Arc::clone(&requests_clone);
                    tokio::spawn(async move {
                        let mut buf = [0u8; 2048];
                        let mut read = 0;
                        loop {
                            match stream.read(&mut buf[read..]).await {
                                Ok(0) | Err(_) => return,
                                Ok(n) => {
                                    read += n;
                                    if buf[..read].windows(4).any(|w| w == b"\r\n\r\n")
                                        || read == buf.len()
                                    {
                                        break;
                                    }
                                }
                            }
                        }
                        let req_str = String::from_utf8_lossy(&buf[..read]);
                        let path = req_str
                            .lines()
                            .next()
                            .and_then(|line| line.split_whitespace().nth(1))
                            .unwrap_or("/");
                        let ts = path
                            .trim_start_matches('/')
                            .parse::<u32>()
                            .unwrap_or(u32::MAX);
                        requests.lock().unwrap().push(ts);

                        let (status, body) = routes
                            .lock()
                            .unwrap()
                            .get_mut(&ts)
                            .and_then(|queue| queue.pop_front())
                            .unwrap_or((404, Vec::new()));

                        let reason = match status {
                            200 => "OK",
                            500 => "Internal Server Error",
                            _ => "Not Found",
                        };
                        let header = format!(
                            "HTTP/1.1 {status} {reason}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        );
                        let _ = stream.write_all(header.as_bytes()).await;
                        let _ = stream.write_all(&body).await;
                        let _ = stream.shutdown().await;
                    });
                }
            });

            Self {
                url: format!("http://{addr}"),
                routes,
                requests,
                handle,
            }
        }

        pub(crate) fn url(&self) -> String {
            self.url.clone()
        }

        pub(crate) fn push_response(&self, timestamp: u32, status: u16, body: Vec<u8>) {
            self.routes
                .lock()
                .unwrap()
                .entry(timestamp)
                .or_default()
                .push_back((status, body));
        }

        pub(crate) fn requests(&self) -> Vec<u32> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl Drop for MockRgsServer {
        fn drop(&mut self) {
            self.handle.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use bitcoin::Network;
    use lightning_rapid_gossip_sync::{GraphSyncBoundError, GraphSyncBounds};

    use super::test_utils::{build_v1_snapshot, now_unix_u32, MockRgsServer};
    use super::{GossipSource, RgsSyncStatus};
    use crate::logger::Logger;
    use crate::types::Graph;
    use crate::Error;

    #[tokio::test]
    async fn delta_over_channel_cap_falls_back_to_full_snapshot_and_replaces_in_place() {
        let server = MockRgsServer::start().await;
        let now = now_unix_u32();
        let ts1 = now - 600;
        let ts2 = now - 300;

        let initial = build_v1_snapshot(
            Network::Regtest,
            ts1,
            &[1, 2, 3, 4],
            &[(100, 0, 1), (200, 2, 3)],
            &[(100, 0), (200, 0)],
        );
        let over_cap_delta =
            build_v1_snapshot(Network::Regtest, ts2, &[5, 6], &[(300, 0, 1)], &[(300, 0)]);
        let fitting_full = build_v1_snapshot(
            Network::Regtest,
            ts2,
            &[1, 2, 3, 4],
            &[(400, 0, 1), (500, 2, 3)],
            &[(400, 0), (500, 0)],
        );

        server.push_response(0, 200, initial);
        server.push_response(ts1, 200, over_cap_delta);
        server.push_response(0, 200, fitting_full);

        let logger = Arc::new(Logger::new_log_facade());
        let graph = Arc::new(Graph::new(Network::Regtest, Arc::clone(&logger)));
        let bounds = GraphSyncBounds {
            max_channels: Some(2),
            max_nodes: Some(6),
            ..GraphSyncBounds::default()
        };
        let source = GossipSource::new_rgs(server.url(), 5, bounds, 0, Arc::clone(&graph), logger);
        assert_eq!(source.rgs_sync_status(), RgsSyncStatus::NotSynced);

        assert_eq!(source.update_rgs_snapshot().await, Ok(ts1));
        assert_eq!(graph.read_only().channels().len(), 2);
        assert_eq!(
            source.rgs_sync_status(),
            RgsSyncStatus::Synced { timestamp: ts1 }
        );

        assert_eq!(source.update_rgs_snapshot().await, Ok(ts2));
        assert_eq!(server.requests(), vec![0, ts1, 0]);
        {
            let ro = graph.read_only();
            assert_eq!(ro.channels().len(), 2);
            assert!(ro.channels().contains_key(&400));
            assert!(ro.channels().contains_key(&500));
            assert!(!ro.channels().contains_key(&100));
            assert!(!ro.channels().contains_key(&200));
        }
        assert_eq!(graph.get_last_rapid_gossip_sync_timestamp(), Some(ts2));
        assert_eq!(
            source.rgs_sync_status(),
            RgsSyncStatus::Synced { timestamp: ts2 }
        );
    }

    #[tokio::test]
    async fn delta_over_node_cap_falls_back_to_full_snapshot_and_replaces_in_place() {
        let server = MockRgsServer::start().await;
        let now = now_unix_u32();
        let ts1 = now - 600;
        let ts2 = now - 300;

        let initial =
            build_v1_snapshot(Network::Regtest, ts1, &[1, 2], &[(100, 0, 1)], &[(100, 0)]);
        let over_cap_delta =
            build_v1_snapshot(Network::Regtest, ts2, &[3, 4], &[(200, 0, 1)], &[(200, 0)]);
        let fitting_full = build_v1_snapshot(
            Network::Regtest,
            ts2,
            &[1, 2, 3],
            &[(300, 0, 1), (400, 1, 2)],
            &[(300, 0), (400, 0)],
        );

        server.push_response(0, 200, initial);
        server.push_response(ts1, 200, over_cap_delta);
        server.push_response(0, 200, fitting_full);

        let logger = Arc::new(Logger::new_log_facade());
        let graph = Arc::new(Graph::new(Network::Regtest, Arc::clone(&logger)));
        let bounds = GraphSyncBounds {
            max_channels: Some(5),
            max_nodes: Some(3),
            ..GraphSyncBounds::default()
        };
        let source = GossipSource::new_rgs(server.url(), 5, bounds, 0, Arc::clone(&graph), logger);

        assert_eq!(source.update_rgs_snapshot().await, Ok(ts1));
        assert_eq!(source.update_rgs_snapshot().await, Ok(ts2));
        assert_eq!(server.requests(), vec![0, ts1, 0]);
        assert_eq!(graph.read_only().nodes().len(), 3);
        assert_eq!(graph.read_only().channels().len(), 2);
        assert!(graph.read_only().channels().contains_key(&300));
        assert!(graph.read_only().channels().contains_key(&400));
        assert_eq!(
            source.rgs_sync_status(),
            RgsSyncStatus::Synced { timestamp: ts2 }
        );
    }

    #[tokio::test]
    async fn delta_over_cap_with_over_cap_full_snapshot_keeps_prior_graph_and_sets_rejected() {
        let server = MockRgsServer::start().await;
        let now = now_unix_u32();
        let ts1 = now - 600;
        let ts2 = now - 300;

        let initial = build_v1_snapshot(
            Network::Regtest,
            ts1,
            &[1, 2, 3, 4],
            &[(100, 0, 1), (200, 2, 3)],
            &[(100, 0), (200, 0)],
        );
        let over_cap_delta =
            build_v1_snapshot(Network::Regtest, ts2, &[5, 6], &[(300, 0, 1)], &[(300, 0)]);
        let over_cap_full = build_v1_snapshot(
            Network::Regtest,
            ts2,
            &[1, 2, 3, 4],
            &[(400, 0, 1), (500, 1, 2), (600, 2, 3)],
            &[(400, 0), (500, 0), (600, 0)],
        );

        let empty_delta = build_v1_snapshot(Network::Regtest, ts2 + 60, &[], &[], &[]);
        server.push_response(0, 200, initial);
        server.push_response(ts1, 200, over_cap_delta);
        server.push_response(0, 200, over_cap_full);
        server.push_response(ts1, 200, empty_delta);

        let logger = Arc::new(Logger::new_log_facade());
        let graph = Arc::new(Graph::new(Network::Regtest, Arc::clone(&logger)));
        let bounds = GraphSyncBounds {
            max_channels: Some(2),
            ..GraphSyncBounds::default()
        };
        let source = GossipSource::new_rgs(server.url(), 5, bounds, 0, Arc::clone(&graph), logger);

        assert_eq!(source.update_rgs_snapshot().await, Ok(ts1));

        let expected_bound_err = GraphSyncBoundError::TooManyChannels { count: 3, max: 2 };
        assert_eq!(
            source.update_rgs_snapshot().await,
            Err(Error::GossipUpdateBoundExceeded(expected_bound_err))
        );
        assert_eq!(server.requests(), vec![0, ts1, 0]);
        {
            let ro = graph.read_only();
            assert_eq!(ro.channels().len(), 2);
            assert!(ro.channels().contains_key(&100));
            assert!(ro.channels().contains_key(&200));
        }
        assert_eq!(graph.get_last_rapid_gossip_sync_timestamp(), Some(ts1));
        assert_eq!(
            source.rgs_sync_status(),
            RgsSyncStatus::Rejected(expected_bound_err)
        );
        assert_eq!(source.update_rgs_snapshot().await, Ok(ts2 + 60));
        assert_eq!(server.requests(), vec![0, ts1, 0, ts1]);
    }

    #[tokio::test]
    async fn delta_over_cap_with_http_500_full_snapshot_keeps_prior_graph_and_sets_failed() {
        let server = MockRgsServer::start().await;
        let now = now_unix_u32();
        let ts1 = now - 600;
        let ts2 = now - 300;

        let initial = build_v1_snapshot(
            Network::Regtest,
            ts1,
            &[1, 2, 3, 4],
            &[(100, 0, 1), (200, 2, 3)],
            &[(100, 0), (200, 0)],
        );
        let over_cap_delta =
            build_v1_snapshot(Network::Regtest, ts2, &[5, 6], &[(300, 0, 1)], &[(300, 0)]);
        let empty_delta = build_v1_snapshot(Network::Regtest, ts2 + 60, &[], &[], &[]);

        server.push_response(0, 200, initial);
        server.push_response(ts1, 200, over_cap_delta);
        server.push_response(0, 500, Vec::new());
        server.push_response(ts1, 200, empty_delta);

        let logger = Arc::new(Logger::new_log_facade());
        let graph = Arc::new(Graph::new(Network::Regtest, Arc::clone(&logger)));
        let bounds = GraphSyncBounds {
            max_channels: Some(2),
            ..GraphSyncBounds::default()
        };
        let source = GossipSource::new_rgs(server.url(), 5, bounds, 0, Arc::clone(&graph), logger);

        assert_eq!(source.update_rgs_snapshot().await, Ok(ts1));
        assert_eq!(
            source.update_rgs_snapshot().await,
            Err(Error::GossipUpdateFailed)
        );
        assert_eq!(server.requests(), vec![0, ts1, 0]);
        {
            let ro = graph.read_only();
            assert_eq!(ro.channels().len(), 2);
            assert!(ro.channels().contains_key(&100));
            assert!(ro.channels().contains_key(&200));
        }
        assert_eq!(graph.get_last_rapid_gossip_sync_timestamp(), Some(ts1));
        assert_eq!(source.rgs_sync_status(), RgsSyncStatus::Failed);
        assert_eq!(source.update_rgs_snapshot().await, Ok(ts2 + 60));
        assert_eq!(server.requests(), vec![0, ts1, 0, ts1]);
    }

    #[tokio::test]
    async fn rgs_sync_status_recovers_after_failure_on_empty_delta_and_after_rejection() {
        let server = MockRgsServer::start().await;
        let now = now_unix_u32();
        let ts1 = now - 600;
        let ts2 = now - 300;

        let initial =
            build_v1_snapshot(Network::Regtest, ts1, &[1, 2], &[(100, 0, 1)], &[(100, 0)]);
        let empty_delta = build_v1_snapshot(Network::Regtest, ts2, &[], &[], &[]);

        server.push_response(0, 200, initial.clone());
        server.push_response(ts1, 500, Vec::new());
        server.push_response(ts1, 200, empty_delta);

        let logger = Arc::new(Logger::new_log_facade());
        let graph = Arc::new(Graph::new(Network::Regtest, Arc::clone(&logger)));
        let source = GossipSource::new_rgs(
            server.url(),
            5,
            GraphSyncBounds::default(),
            0,
            Arc::clone(&graph),
            Arc::clone(&logger),
        );

        assert_eq!(source.update_rgs_snapshot().await, Ok(ts1));
        assert_eq!(
            source.rgs_sync_status(),
            RgsSyncStatus::Synced { timestamp: ts1 }
        );

        assert_eq!(
            source.update_rgs_snapshot().await,
            Err(Error::GossipUpdateFailed)
        );
        assert_eq!(source.rgs_sync_status(), RgsSyncStatus::Failed);

        assert_eq!(source.update_rgs_snapshot().await, Ok(ts2));
        assert_eq!(
            source.rgs_sync_status(),
            RgsSyncStatus::Synced { timestamp: ts1 }
        );

        let over_cap = build_v1_snapshot(
            Network::Regtest,
            ts1,
            &[1, 2, 3, 4],
            &[(100, 0, 1), (200, 2, 3)],
            &[(100, 0), (200, 0)],
        );
        server.push_response(0, 200, over_cap);
        server.push_response(0, 200, initial);

        let graph2 = Arc::new(Graph::new(Network::Regtest, Arc::clone(&logger)));
        let bounds = GraphSyncBounds {
            max_channels: Some(1),
            ..GraphSyncBounds::default()
        };
        let source2 =
            GossipSource::new_rgs(server.url(), 5, bounds, 0, Arc::clone(&graph2), logger);

        let expected_err = GraphSyncBoundError::TooManyChannels { count: 2, max: 1 };
        assert_eq!(
            source2.update_rgs_snapshot().await,
            Err(Error::GossipUpdateBoundExceeded(expected_err))
        );
        assert_eq!(
            source2.rgs_sync_status(),
            RgsSyncStatus::Rejected(expected_err)
        );

        assert_eq!(source2.update_rgs_snapshot().await, Ok(ts1));
        assert_eq!(
            source2.rgs_sync_status(),
            RgsSyncStatus::Synced { timestamp: ts1 }
        );
    }

    #[tokio::test]
    async fn http_body_overflow_returns_snapshot_too_large_and_sets_rejected() {
        let server = MockRgsServer::start().await;
        server.push_response(0, 200, vec![0u8; 256]);

        let logger = Arc::new(Logger::new_log_facade());
        let graph = Arc::new(Graph::new(Network::Regtest, Arc::clone(&logger)));
        let bounds = GraphSyncBounds {
            max_snapshot_bytes: Some(128),
            ..GraphSyncBounds::default()
        };
        let source = GossipSource::new_rgs(server.url(), 5, bounds, 0, graph, logger);

        let expected_err = GraphSyncBoundError::SnapshotTooLarge {
            actual: None,
            max: 128,
        };
        assert_eq!(
            source.update_rgs_snapshot().await,
            Err(Error::GossipUpdateBoundExceeded(expected_err))
        );
        assert_eq!(
            source.rgs_sync_status(),
            RgsSyncStatus::Rejected(expected_err)
        );
    }

    #[tokio::test]
    async fn cold_sync_replaces_partial_persisted_graph_without_timestamp_in_place() {
        use bitcoin::secp256k1::{PublicKey, Secp256k1, SecretKey};
        use lightning::routing::gossip::NodeId;
        use lightning::util::ser::{ReadableArgs, Writeable};
        use lightning_types::features::ChannelFeatures;

        let server = MockRgsServer::start().await;
        let now = now_unix_u32();
        let ts1 = now - 300;

        let logger = Arc::new(Logger::new_log_facade());
        let partial = Graph::new(Network::Regtest, Arc::clone(&logger));
        let secp = Secp256k1::new();
        let sk1 = SecretKey::from_slice(&[9; 32]).unwrap();
        let sk2 = SecretKey::from_slice(&[10; 32]).unwrap();
        let a = NodeId::from_pubkey(&PublicKey::from_secret_key(&secp, &sk1));
        let b = NodeId::from_pubkey(&PublicKey::from_secret_key(&secp, &sk2));
        let (n1, n2) = if a.as_slice() < b.as_slice() {
            (a, b)
        } else {
            (b, a)
        };
        partial
            .add_channel_from_partial_announcement(900, None, 0, ChannelFeatures::empty(), n1, n2)
            .unwrap();
        assert_eq!(partial.get_last_rapid_gossip_sync_timestamp(), None);

        let mut encoded = Vec::new();
        partial.write(&mut encoded).unwrap();
        let reloaded = Arc::new(
            Graph::read(&mut std::io::Cursor::new(&encoded), Arc::clone(&logger)).unwrap(),
        );
        assert_eq!(reloaded.read_only().channels().len(), 1);
        assert_eq!(reloaded.get_last_rapid_gossip_sync_timestamp(), None);

        let full = build_v1_snapshot(
            Network::Regtest,
            ts1,
            &[1, 2, 3],
            &[(100, 0, 1), (200, 1, 2)],
            &[(100, 0), (200, 0)],
        );
        server.push_response(0, 200, full);

        let bounds = GraphSyncBounds {
            max_channels: Some(2),
            ..GraphSyncBounds::default()
        };
        let source =
            GossipSource::new_rgs(server.url(), 5, bounds, 0, Arc::clone(&reloaded), logger);

        assert_eq!(source.update_rgs_snapshot().await, Ok(ts1));
        assert_eq!(server.requests(), vec![0]);
        {
            let ro = reloaded.read_only();
            assert_eq!(ro.channels().len(), 2);
            assert!(!ro.channels().contains_key(&900));
            assert!(ro.channels().contains_key(&100));
            assert!(ro.channels().contains_key(&200));
        }
        assert_eq!(reloaded.get_last_rapid_gossip_sync_timestamp(), Some(ts1));
        assert_eq!(
            source.rgs_sync_status(),
            RgsSyncStatus::Synced { timestamp: ts1 }
        );
    }
}
