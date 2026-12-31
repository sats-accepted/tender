// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

//! Objects for querying the network graph.

use std::sync::Arc;

use lightning::routing::gossip::{ChannelInfo, NodeId, NodeInfo};

use crate::types::Graph;

/// Represents the network as nodes and channels between them.
pub struct NetworkGraph {
    inner: Arc<Graph>,
}

impl NetworkGraph {
    pub(crate) fn new(inner: Arc<Graph>) -> Self {
        Self { inner }
    }
}

impl NetworkGraph {
    /// Returns the list of channels in the graph
    pub fn list_channels(&self) -> Vec<u64> {
        self.inner
            .read_only()
            .channels()
            .unordered_keys()
            .map(|c| *c)
            .collect()
    }

    /// Returns the number of channels in the graph.
    pub fn channel_count(&self) -> u64 {
        self.inner.read_only().channels().len() as u64
    }

    /// Returns information on a channel with the given id.
    pub fn channel(&self, short_channel_id: u64) -> Option<ChannelInfo> {
        self.inner
            .read_only()
            .channels()
            .get(&short_channel_id)
            .cloned()
            .map(|c| c.into())
    }

    /// Returns the list of nodes in the graph
    pub fn list_nodes(&self) -> Vec<NodeId> {
        self.inner
            .read_only()
            .nodes()
            .unordered_keys()
            .map(|n| *n)
            .collect()
    }

    /// Returns the number of nodes in the graph.
    pub fn node_count(&self) -> u64 {
        self.inner.read_only().nodes().len() as u64
    }

    /// Returns information on a node with the given id.
    pub fn node(&self, node_id: &NodeId) -> Option<NodeInfo> {
        self.inner
            .read_only()
            .nodes()
            .get(node_id)
            .cloned()
            .map(|n| n.into())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use bitcoin::Network;
    use lightning::routing::gossip::NodeId;
    use lightning_types::features::ChannelFeatures as LdkChannelFeatures;

    use super::NetworkGraph;
    use crate::logger::Logger;
    use crate::types::Graph;

    #[test]
    fn node_and_channel_counts_match_listed_entries() {
        let graph = Arc::new(Graph::new(
            Network::Regtest,
            Arc::new(Logger::new_log_facade()),
        ));
        let network_graph = NetworkGraph::new(Arc::clone(&graph));
        assert_eq!(network_graph.node_count(), 0);
        assert_eq!(network_graph.channel_count(), 0);

        let n1 = NodeId::from_slice(&[2; 33]).unwrap();
        let n2 = NodeId::from_slice(&[3; 33]).unwrap();
        let n3 = NodeId::from_slice(&[4; 33]).unwrap();
        let features = LdkChannelFeatures::empty();
        graph
            .add_channel_from_partial_announcement(1, None, 0, features.clone(), n1, n2)
            .unwrap();
        graph
            .add_channel_from_partial_announcement(2, None, 0, features, n2, n3)
            .unwrap();

        assert_eq!(network_graph.node_count(), 3);
        assert_eq!(network_graph.channel_count(), 2);
        assert_eq!(
            network_graph.node_count(),
            network_graph.list_nodes().len() as u64
        );
        assert_eq!(
            network_graph.channel_count(),
            network_graph.list_channels().len() as u64
        );
    }
}
