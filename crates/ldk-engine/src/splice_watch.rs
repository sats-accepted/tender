// This file is Copyright its original authors, visible in version control history.
//
// This file is licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license <LICENSE-MIT or
// http://opensource.org/licenses/MIT>, at your option. You may not use this file except in
// accordance with one or both of these licenses.

//! Follows this node's splice-outs on chain: which of a splice's transactions confirmed and how
//! deep, or which other transaction spent the funding it replaces, across reorgs and later
//! splices of the channel.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use bitcoin::block::Header;
use bitcoin::{BlockHash, OutPoint, ScriptBuf, Transaction, Txid};
use lightning::chain::channelmonitor::ANTI_REORG_DELAY;
use lightning::chain::transaction::TransactionData;
use lightning::chain::{BlockLocator, Confirm, Filter, Listen, WatchedOutput};
use lightning::impl_writeable_tlv_based;
use lightning::io;
use lightning::ln::channel_state::{SpliceCandidateStatus, SpliceDetails};
use lightning::ln::types::ChannelId;
use lightning::util::persist::KVStore;
use lightning::util::ser::{Readable, Writeable};

use crate::chain::ChainSource;
use crate::event::{EventSink, SpliceParameters};
use crate::io::{
    SPLICE_WATCH_LIVE_KEY, SPLICE_WATCH_LIVE_SECONDARY_NAMESPACE,
    SPLICE_WATCH_PERSISTENCE_PRIMARY_NAMESPACE, SPLICE_WATCH_SETTLED_SECONDARY_NAMESPACE,
};
use crate::logger::{log_error, LdkLogger, Logger};
use crate::runtime::Runtime;
use crate::types::{DynStore, UserSpliceId};
use crate::wallet::input_owners::{LdkChannel, LdkMonitor, LdkView};

/// Where a transaction of one of this node's splice-outs stands on chain, as returned by
/// [`Node::splice_tx_status`].
///
/// [`Node::splice_tx_status`]: crate::Node::splice_tx_status
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SpliceTxStatus {
    /// Neither this transaction nor any other spending the funding it replaces has confirmed.
    Unconfirmed,
    /// This transaction confirmed.
    Confirmed {
        /// The height of the block that confirmed it.
        height: u32,
        /// The hash of the block that confirmed it.
        block_hash: BlockHash,
        /// The number of confirmations it has at the node's best block.
        confirmations: u32,
    },
    /// Another transaction spending the funding this one replaces confirmed: another version of
    /// the same splice, a close of the channel on that funding, or, if this one never reached the
    /// chain, a later splice.
    Conflicted {
        /// The transaction that confirmed.
        by: Txid,
        /// The height of the block that confirmed it.
        height: u32,
    },
}

/// One transaction of a splice-out of this node, as returned by [`Node::splice_out_rounds`].
///
/// [`Node::splice_out_rounds`]: crate::Node::splice_out_rounds
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpliceOutRound {
    /// The transaction.
    pub txid: Txid,
    /// Where the transaction stands on chain.
    pub status: SpliceTxStatus,
    /// Whether the transaction can still confirm.
    pub state: SpliceOutRoundState,
}

/// Whether a transaction of a splice-out can still confirm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpliceOutRoundState {
    /// It can no longer confirm: our signatures never left the node, or another transaction spending
    /// the same funding is `ANTI_REORG_DELAY` deep. See [`Node::splice_out_rounds`] for how a crash
    /// right after a close or an abort can undo the first.
    ///
    /// [`Node::splice_out_rounds`]: crate::Node::splice_out_rounds
    Dead,
    /// Our signatures may have left the node, or it has confirmed.
    Signed,
    /// Nothing shows that our signatures left, and nothing rules it out.
    Undecided,
}

/// A round the watch follows and what it saw of it on chain.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct WatchedRound {
    txid: Txid,
    spent: OutPoint,
    status: SpliceTxStatus,
    /// Whether the spend `status` rests on is treated as final.
    settled: bool,
}

impl WatchedRound {
    /// The round with the state that what the chain showed and then LDK's view tell.
    fn with_ldk_view(self, ldk: &LdkView) -> SpliceOutRound {
        let state = self.state(ldk);
        SpliceOutRound {
            txid: self.txid,
            status: self.status,
            state,
        }
    }

    fn state(&self, ldk: &LdkView) -> SpliceOutRoundState {
        match self.status {
            SpliceTxStatus::Confirmed { .. } => return SpliceOutRoundState::Signed,
            SpliceTxStatus::Conflicted { .. } if self.settled => return SpliceOutRoundState::Dead,
            SpliceTxStatus::Conflicted { .. } | SpliceTxStatus::Unconfirmed => {}
        }
        // LDK sends our `tx_signatures` only once the monitor watches the round, and the monitor
        // stops only on a promotion or a matured close (channelmonitor.rs, `outputs_to_watch`).
        if ldk
            .monitors
            .values()
            .any(|monitor| monitor.watched.contains(&self.txid))
        {
            return SpliceOutRoundState::Signed;
        }
        if ldk
            .channels
            .iter()
            .any(|channel| channel.tracked_rounds.contains(&self.txid))
        {
            return SpliceOutRoundState::Undecided;
        }
        if ldk
            .monitors
            .values()
            .any(|monitor| monitor.funding == self.spent)
        {
            return SpliceOutRoundState::Dead;
        }
        SpliceOutRoundState::Undecided
    }
}

/// Reads the rounds the watch follows, then LDK's channels, then its monitors, and tells each
/// round's state. In any other order a round recorded, or signed and closed, between two reads
/// would look dead.
///
/// The watch is read once more at the end, and decides which rounds are returned: one that moved to
/// another splice-out meanwhile can be signed for that one by now. LDK's view tells the state only
/// of the rounds the first read had too, as it may be older than the others.
pub(crate) fn read_rounds(
    watched: impl Fn() -> Vec<WatchedRound>,
    channels: impl FnOnce() -> Vec<LdkChannel>,
    monitors: impl FnOnce() -> HashMap<ChannelId, LdkMonitor>,
) -> Vec<SpliceOutRound> {
    let mut before: HashMap<Txid, WatchedRound> = watched()
        .into_iter()
        .map(|round| (round.txid, round))
        .collect();
    let channels = channels();
    let ldk = LdkView {
        channels,
        monitors: monitors(),
    };
    let nothing_known = LdkView::default();
    watched()
        .into_iter()
        .map(|round| match before.remove(&round.txid) {
            Some(before) => before.with_ldk_view(&ldk),
            None => round.with_ldk_view(&nothing_known),
        })
        .collect()
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Spend {
    txid: Txid,
    height: u32,
    block_hash: BlockHash,
}

impl_writeable_tlv_based!(Spend, {
    (0, txid, required),
    (2, height, required),
    (4, block_hash, required),
});

/// One splice, by the funding output its versions spend.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Watch {
    spent: OutPoint,
    spent_script_pubkey: ScriptBuf,
    versions: Vec<Txid>,
    spend: Option<Spend>,
    /// The id of the splice request each version was last built for, or none. A record from before a
    /// version had only one id can hold more, of which the last counts.
    user_splice_ids: Vec<(Txid, UserSpliceId)>,
}

impl_writeable_tlv_based!(Watch, {
    (0, spent, required),
    (2, spent_script_pubkey, required),
    (4, versions, required_vec),
    (6, spend, option),
    (1_000_001, user_splice_ids, optional_vec), // Fork type; renumber when upstreamed
});

impl Watch {
    /// The id of the splice request `version` belongs to, if it has one.
    fn owner(&self, version: &Txid) -> Option<UserSpliceId> {
        let mut newest_first = self.user_splice_ids.iter().rev();
        newest_first
            .find(|(txid, _)| txid == version)
            .map(|(_, id)| *id)
    }

    /// The versions that belong to any of `user_splice_ids`, with confirmations counted at
    /// `best_height`.
    fn rounds<'a>(
        &'a self,
        user_splice_ids: &'a [UserSpliceId],
        best_height: u32,
        settled: bool,
    ) -> impl Iterator<Item = WatchedRound> + 'a {
        self.versions
            .iter()
            .filter(|version| {
                self.owner(version)
                    .is_some_and(|id| user_splice_ids.contains(&id))
            })
            .map(move |txid| WatchedRound {
                txid: *txid,
                spent: self.spent,
                status: self.status(txid, best_height),
                settled,
            })
    }

    fn status(&self, txid: &Txid, tip_height: u32) -> SpliceTxStatus {
        match &self.spend {
            None => SpliceTxStatus::Unconfirmed,
            Some(spend) if spend.txid == *txid => SpliceTxStatus::Confirmed {
                height: spend.height,
                block_hash: spend.block_hash,
                confirmations: confirmations(spend.height, tip_height),
            },
            Some(spend) => SpliceTxStatus::Conflicted {
                by: spend.txid,
                height: spend.height,
            },
        }
    }
}

fn confirmations(height: u32, tip_height: u32) -> u32 {
    (tip_height + 1).saturating_sub(height)
}

/// The watches whose spend is not yet treated as final, and the chain tip they are measured
/// against.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct Live {
    watches: Vec<Watch>,
    tip_height: u32,
    tip_hash: Option<BlockHash>,
}

impl_writeable_tlv_based!(Live, {
    (0, watches, required_vec),
    (2, tip_height, required),
    (4, tip_hash, option),
});

/// What a caller sees of one version.
#[derive(Debug, PartialEq, Eq)]
struct Seen {
    /// With confirmations counted only up to [`ANTI_REORG_DELAY`].
    status: SpliceTxStatus,
    /// Whether the spend the status rests on is treated as final.
    settled: bool,
}

impl Live {
    /// Whether a spend is treated as final, at LDK's [`ANTI_REORG_DELAY`].
    fn is_settled(&self, spend: &Spend) -> bool {
        confirmations(spend.height, self.tip_height) >= ANTI_REORG_DELAY
    }

    /// Whether a spend of the funding `watch` follows is treated as final.
    fn has_settled(&self, watch: &Watch) -> bool {
        watch
            .spend
            .as_ref()
            .is_some_and(|spend| self.is_settled(spend))
    }

    /// What a caller sees of each version, so that comparing two of these shows what changed.
    fn changes_seen(&self) -> Vec<(Txid, Seen)> {
        self.watches
            .iter()
            .flat_map(|watch| {
                let settled = self.has_settled(watch);
                watch.versions.iter().map(move |txid| {
                    let status = match watch.status(txid, self.tip_height) {
                        SpliceTxStatus::Confirmed {
                            height,
                            block_hash,
                            confirmations,
                        } => SpliceTxStatus::Confirmed {
                            height,
                            block_hash,
                            confirmations: confirmations.min(ANTI_REORG_DELAY),
                        },
                        status => status,
                    };
                    (*txid, Seen { status, settled })
                })
            })
            .collect()
    }

    /// Adds `round` to the watch of the splice spending the same funding, or starts one. Returns
    /// whether the version is new. A known version belongs to the id of `round` from then on, and to
    /// no other.
    fn add(&mut self, round: FollowedRound) -> bool {
        let FollowedRound {
            txid,
            spent,
            spent_script_pubkey,
            user_splice_id,
        } = round;
        let id = (txid, user_splice_id);
        match self.watches.iter_mut().find(|watch| watch.spent == spent) {
            Some(watch) => {
                watch
                    .user_splice_ids
                    .retain(|(version, _)| *version != txid);
                watch.user_splice_ids.push(id);
                let is_new = !watch.versions.contains(&txid);
                if is_new {
                    watch.versions.push(txid);
                }
                is_new
            }
            None => {
                self.watches.push(Watch {
                    spent,
                    spent_script_pubkey,
                    versions: vec![txid],
                    spend: None,
                    user_splice_ids: vec![id],
                });
                true
            }
        }
    }

    /// Records the first confirmed transaction among `txdata` that spends each watched funding.
    fn confirmed<'a>(
        &mut self,
        txdata: impl Iterator<Item = &'a Transaction> + Clone,
        height: u32,
        block_hash: BlockHash,
    ) {
        for watch in self
            .watches
            .iter_mut()
            .filter(|watch| watch.spend.is_none())
        {
            let spender = txdata.clone().find(|tx| {
                tx.input
                    .iter()
                    .any(|input| input.previous_output == watch.spent)
            });
            if let Some(tx) = spender {
                watch.spend = Some(Spend {
                    txid: tx.compute_txid(),
                    height,
                    block_hash,
                });
            }
        }
    }

    fn unconfirmed(&mut self, txid: &Txid) {
        for watch in &mut self.watches {
            if watch
                .spend
                .as_ref()
                .is_some_and(|spend| spend.txid == *txid)
            {
                watch.spend = None;
            }
        }
    }

    fn tip(&mut self, block_hash: BlockHash, height: u32) {
        self.tip_hash = Some(block_hash);
        self.tip_height = height;
    }

    /// Forgets every spend confirmed above the fork point, which becomes the tip.
    fn disconnected_above(&mut self, fork_hash: BlockHash, fork_height: u32) {
        for watch in &mut self.watches {
            if watch
                .spend
                .as_ref()
                .is_some_and(|spend| spend.height > fork_height)
            {
                watch.spend = None;
            }
        }
        self.tip(fork_hash, fork_height);
    }

    /// The spends to check for reorgs.
    fn relevant_txids(&self) -> Vec<(Txid, u32, Option<BlockHash>)> {
        self.watches
            .iter()
            .filter_map(|watch| watch.spend.as_ref())
            .map(|spend| (spend.txid, spend.height, Some(spend.block_hash)))
            .collect()
    }

    /// The watches whose spend is now treated as final, and the rest.
    fn split_settled(mut self) -> (Vec<Watch>, Self) {
        let (settled, live) = std::mem::take(&mut self.watches)
            .into_iter()
            .partition(|watch| self.has_settled(watch));
        self.watches = live;
        (settled, self)
    }
}

/// The txids whose status, or whether it is final, differs between `before` and `after`.
fn changed(before: &[(Txid, Seen)], after: &[(Txid, Seen)]) -> Vec<Txid> {
    after
        .iter()
        .filter(|(txid, seen)| {
            before
                .iter()
                .find(|(known, _)| known == txid)
                .map(|(_, old)| old)
                != Some(seen)
        })
        .map(|(txid, _)| *txid)
        .collect()
}

/// A splice round to follow on chain, by the funding output it spends.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct FollowedRound {
    pub txid: Txid,
    pub spent: OutPoint,
    pub spent_script_pubkey: ScriptBuf,
    /// The id of the splice request our contribution to the round belongs to.
    pub user_splice_id: UserSpliceId,
}

/// Why this node may not sign a splice round.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Unsignable {
    /// LDK no longer has the round waiting for our signatures.
    Dropped,
    /// The round is to be followed, but our contribution to it carries no id to find it by.
    NoId,
    /// The round is to be followed, but does not spend the funding LDK reports for its channel.
    UnknownFunding,
}

/// How to follow `tx`, a splice round LDK asked this node to sign, or `None` if it is neither a
/// splice-out of ours nor a later round of a followed splice. `funding` is the channel's funding
/// output and its script, `details` its pending splice, both from one listing, `is_mine` tells
/// whether a script is the on-chain wallet's, and `follows_any` whether any of the given rounds is
/// followed.
pub(crate) fn round_to_follow(
    tx: &Transaction,
    funding: Option<(OutPoint, ScriptBuf)>,
    details: Option<&SpliceDetails>,
    is_mine: impl Fn(&ScriptBuf) -> bool,
    follows_any: impl FnOnce(&[Txid]) -> bool,
) -> Result<Option<FollowedRound>, Unsignable> {
    let txid = tx.compute_txid();
    let candidates = || details.iter().flat_map(|details| details.candidates.iter());
    let contribution = candidates()
        .find(|candidate| {
            matches!(
                &candidate.status,
                SpliceCandidateStatus::AwaitingSignatures { txid: round, .. } if *round == txid
            )
        })
        .ok_or(Unsignable::Dropped)?
        .contribution
        .as_ref();
    // A bump funded from the wallet can read as a splice-in of its surplus. It is told by the
    // output it still pays, as a splice-in pays only the anchor reserve back to the wallet.
    let is_splice_out = contribution.is_some_and(|contribution| {
        matches!(
            SpliceParameters::from(contribution),
            SpliceParameters::Out { .. }
        ) || contribution
            .outputs()
            .iter()
            .any(|output| !is_mine(&output.script_pubkey))
    });
    // Such a bump of a splice-out to the wallet itself is told only by the version it replaces.
    let pending: Vec<Txid> = candidates()
        .filter_map(|candidate| match &candidate.status {
            SpliceCandidateStatus::Negotiated { txid, .. } => Some(*txid),
            _ => None,
        })
        .collect();
    if !is_splice_out && !follows_any(&pending) {
        return Ok(None);
    }
    let (spent, spent_script_pubkey) = funding
        .filter(|(funding, _)| {
            tx.input
                .iter()
                .any(|input| input.previous_output == *funding)
        })
        .ok_or(Unsignable::UnknownFunding)?;
    let user_splice_id = contribution
        .and_then(|contribution| contribution.user_splice_id())
        .map(UserSpliceId)
        .ok_or(Unsignable::NoId)?;
    Ok(Some(FollowedRound {
        txid,
        spent,
        spent_script_pubkey,
        user_splice_id,
    }))
}

fn settled_key(spent: &OutPoint) -> String {
    format!("{}_{}", spent.txid, spent.vout)
}

struct State {
    live: Live,
    settled: Vec<Watch>,
}

impl State {
    fn rounds_for(
        live: &Live,
        settled: &[Watch],
        user_splice_ids: &[UserSpliceId],
        best_height: u32,
    ) -> Vec<WatchedRound> {
        let best_height = best_height.max(live.tip_height);
        let live_watches = live
            .watches
            .iter()
            .map(|watch| (watch, live.has_settled(watch)));
        live_watches
            .chain(settled.iter().map(|watch| (watch, true)))
            .flat_map(|(watch, settled)| watch.rounds(user_splice_ids, best_height, settled))
            .collect()
    }

    #[cfg(test)]
    fn rounds(&self, user_splice_ids: &[UserSpliceId], best_height: u32) -> Vec<WatchedRound> {
        Self::rounds_for(&self.live, &self.settled, user_splice_ids, best_height)
    }

    /// Moves `watch` from the live watches to the settled ones.
    fn settle(&mut self, watch: Watch) {
        self.live.watches.retain(|live| live.spent != watch.spent);
        self.settled.push(watch);
    }
}

/// What only an update needs.
struct Writer {
    // Clear during an update, and after one that did not get to its end, so the next writes the live
    // watches even if it changes nothing itself.
    live_persisted: bool,
    // Set when a status visible to callers changed and events are enabled; coalesced into one wakeup.
    needs_wakeup: bool,
}

impl Writer {
    fn new(live_persisted: bool) -> Self {
        Self {
            live_persisted,
            needs_wakeup: false,
        }
    }
}

pub(crate) struct SpliceWatch {
    // Held only for as long as it takes to read or change: a query takes it, possibly on the worker
    // that has to finish the write an update waits for.
    state: Mutex<State>,
    // Synchronous `Confirm` callbacks buffer here so an aborted sync never drops a confirmation
    // after `tx_sync` has already unregistered the watched output.
    pending_confirm_ops: Mutex<Vec<ConfirmOp>>,
    // Held by one update at a time, across its writes. Taken before `state`.
    writer: tokio::sync::Mutex<Writer>,
    // True whenever `live_persisted` is false or a wakeup remains; lets quiet-chain
    // syncs retry persistence even when `pending_confirm_ops` is empty.
    dirty: AtomicBool,
    kv_store: Arc<DynStore>,
    chain_source: Arc<ChainSource>,
    emit_splice_events: bool,
    event_sink: Arc<OnceLock<Arc<dyn EventSink>>>,
    runtime: Arc<Runtime>,
    logger: Arc<Logger>,
}

impl SpliceWatch {
    /// Reads the persisted watches, if any, and asks `chain_source` to follow the live ones.
    pub(crate) async fn read(
        kv_store: Arc<DynStore>,
        chain_source: Arc<ChainSource>,
        emit_splice_events: bool,
        event_sink: Arc<OnceLock<Arc<dyn EventSink>>>,
        runtime: Arc<Runtime>,
        logger: Arc<Logger>,
    ) -> Result<Self, io::Error> {
        let invalid = |e| {
            log_error!(logger, "Failed to deserialize the splice watches: {:?}", e);
            io::Error::from(io::ErrorKind::InvalidData)
        };
        let mut live = match KVStore::read(
            &*kv_store,
            SPLICE_WATCH_PERSISTENCE_PRIMARY_NAMESPACE,
            SPLICE_WATCH_LIVE_SECONDARY_NAMESPACE,
            SPLICE_WATCH_LIVE_KEY,
        )
        .await
        {
            Ok(bytes) => Live::read(&mut &bytes[..]).map_err(invalid)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Live::default(),
            Err(e) => return Err(e),
        };
        let mut settled = Vec::new();
        for key in KVStore::list(
            &*kv_store,
            SPLICE_WATCH_PERSISTENCE_PRIMARY_NAMESPACE,
            SPLICE_WATCH_SETTLED_SECONDARY_NAMESPACE,
        )
        .await?
        {
            let bytes = KVStore::read(
                &*kv_store,
                SPLICE_WATCH_PERSISTENCE_PRIMARY_NAMESPACE,
                SPLICE_WATCH_SETTLED_SECONDARY_NAMESPACE,
                &key,
            )
            .await?;
            settled.push(Watch::read(&mut &bytes[..]).map_err(invalid)?);
        }
        // A watch is written as settled before the live watches without it, so a crash in between
        // leaves it in both.
        let live_count = live.watches.len();
        live.watches
            .retain(|watch| !settled.iter().any(|done| done.spent == watch.spent));
        let live_persisted = live.watches.len() == live_count;
        for watch in &live.watches {
            register(&*chain_source, watch);
        }
        Ok(Self {
            state: Mutex::new(State { live, settled }),
            pending_confirm_ops: Mutex::new(Vec::new()),
            writer: tokio::sync::Mutex::new(Writer::new(live_persisted)),
            dirty: AtomicBool::new(!live_persisted),
            kv_store,
            chain_source,
            emit_splice_events,
            event_sink,
            runtime,
            logger,
        })
    }

    /// Follows `round`, a version of a splice-out, from now on. `best_block` is the node's, which
    /// the watch is measured from if it has seen no block yet.
    pub(crate) async fn watch_async(
        &self,
        round: FollowedRound,
        best_block: BlockLocator,
    ) -> Result<(), io::Error> {
        let spent = round.spent;
        self.update_async(|live| {
            if live.tip_hash.is_none() {
                live.tip(best_block.block_hash, best_block.height);
            }
            if live.add(round) {
                if let Some(watch) = live.watches.iter().find(|watch| watch.spent == spent) {
                    register(&*self.chain_source, watch);
                }
            }
        })
        .await
    }

    /// Drains and applies any buffered [`Confirm`] callbacks under the writer lock.
    pub(crate) async fn apply_confirm_ops(&self) -> Result<(), io::Error> {
        if self.pending_confirm_ops.lock().expect("lock").is_empty()
            && !self.dirty.load(Ordering::Acquire)
        {
            return Ok(());
        }
        self.update_async(|_| {}).await
    }

    // Lock order across `SpliceWatch`: `writer` -> `state` -> `pending_confirm_ops`.
    fn with_effective_state<T>(&self, f: impl FnOnce(&Live, &[Watch]) -> T) -> T {
        let state = self.state.lock().expect("lock");
        let pending = self.pending_confirm_ops.lock().expect("lock");
        if pending.is_empty() {
            f(&state.live, &state.settled)
        } else {
            let mut live = state.live.clone();
            apply_ops(&mut live, &pending);
            f(&live, &state.settled)
        }
    }

    pub(crate) fn get_relevant_txids(&self) -> Vec<(Txid, u32, Option<BlockHash>)> {
        self.with_effective_state(|live, _| live.relevant_txids())
    }

    /// The status of `txid` with confirmations counted at `best_height`, the node's best block, or
    /// at the last block the watch saw if that is higher.
    pub(crate) fn status(&self, txid: &Txid, best_height: u32) -> Option<SpliceTxStatus> {
        self.with_effective_state(|live, settled| {
            let best_height = best_height.max(live.tip_height);
            live.watches
                .iter()
                .chain(settled.iter())
                .find(|watch| watch.versions.contains(txid))
                .map(|watch| watch.status(txid, best_height))
        })
    }

    /// Every version that belongs to any of `user_splice_ids`, read under one lock. Confirmations are
    /// counted as in [`Self::status`]; whether a spend is final goes by the last block the watch
    /// saw.
    pub(crate) fn rounds(
        &self,
        user_splice_ids: &[UserSpliceId],
        best_height: u32,
    ) -> Vec<WatchedRound> {
        self.with_effective_state(|live, settled| {
            State::rounds_for(live, settled, user_splice_ids, best_height)
        })
    }

    /// Whether a live watch follows any of `txids`.
    pub(crate) fn follows_any(&self, txids: &[Txid]) -> bool {
        let state = self.state.lock().expect("lock");
        state
            .live
            .watches
            .iter()
            .any(|watch| watch.versions.iter().any(|version| txids.contains(version)))
    }

    /// Applies `update`, persists the result, and wakes the event sink once `writer` is dropped if
    /// any caller-visible status changed and events are enabled. Live `state` reflects the update
    /// even when persistence fails, so the wakeup still runs while `dirty` stays set for the next
    /// sync to retry persistence.
    async fn update_async(&self, update: impl FnOnce(&mut Live)) -> Result<(), io::Error> {
        let mut writer = self.writer.lock().await;
        // Cleared before the state changes, so that a panic or cancellation leaves it clear.
        let live_persisted = std::mem::replace(&mut writer.live_persisted, false);
        self.dirty.store(true, Ordering::Release);
        let (previous, live) = {
            let mut state = self.state.lock().expect("lock");
            let pending = std::mem::take(&mut *self.pending_confirm_ops.lock().expect("lock"));
            let previous = state.live.clone();
            apply_ops(&mut state.live, &pending);
            update(&mut state.live);
            (previous, state.live.clone())
        };

        if self.emit_splice_events
            && !changed(&previous.changes_seen(), &live.changes_seen()).is_empty()
        {
            writer.needs_wakeup = true;
        }

        let (settled, live) = live.split_settled();
        let tip_moved =
            (live.tip_hash, live.tip_height) != (previous.tip_hash, previous.tip_height);
        let write_live = !live_persisted
            || live.watches != previous.watches
            || (tip_moved && !live.watches.is_empty());

        let persist_res: Result<(), io::Error> = async {
            let max_settled_per_batch = if write_live {
                crate::io::MAX_BATCH_OPS - 1
            } else {
                crate::io::MAX_BATCH_OPS
            };
            let mut settled_iter = settled.into_iter().peekable();
            let mut wrote_live = !write_live;
            while settled_iter.peek().is_some() || !wrote_live {
                let mut chunk_watches = Vec::new();
                let mut ops = Vec::new();
                while chunk_watches.len() < max_settled_per_batch {
                    let Some(watch) = settled_iter.next() else {
                        break;
                    };
                    ops.push(crate::io::BatchOp::Put {
                        primary_namespace: SPLICE_WATCH_PERSISTENCE_PRIMARY_NAMESPACE.to_string(),
                        secondary_namespace: SPLICE_WATCH_SETTLED_SECONDARY_NAMESPACE.to_string(),
                        key: settled_key(&watch.spent),
                        buf: watch.encode(),
                    });
                    chunk_watches.push(watch);
                }
                let include_live = !wrote_live && settled_iter.peek().is_none();
                if include_live {
                    ops.push(crate::io::BatchOp::Put {
                        primary_namespace: SPLICE_WATCH_PERSISTENCE_PRIMARY_NAMESPACE.to_string(),
                        secondary_namespace: SPLICE_WATCH_LIVE_SECONDARY_NAMESPACE.to_string(),
                        key: SPLICE_WATCH_LIVE_KEY.to_string(),
                        buf: live.encode(),
                    });
                }
                if !ops.is_empty() {
                    crate::io::BatchKVStore::write_batch(&*self.kv_store, ops).await?;
                }
                if !chunk_watches.is_empty() {
                    let mut state = self.state.lock().expect("lock");
                    for watch in chunk_watches {
                        state.settle(watch);
                    }
                }
                if include_live {
                    wrote_live = true;
                }
            }
            writer.live_persisted = true;
            Ok(())
        }
        .await;

        let sink = self.event_sink.get().cloned();
        let wake = if sink.is_some() {
            std::mem::take(&mut writer.needs_wakeup)
        } else {
            false
        };
        if writer.live_persisted && !writer.needs_wakeup {
            self.dirty.store(false, Ordering::Release);
        }
        drop(writer);
        if wake {
            if let Some(sink) = sink {
                sink.on_splice_watch_changed();
            }
        }
        persist_res
    }

    /// Applies `update` from a synchronous chain callback, which has no caller to report a failed
    /// write to.
    fn update_logged(&self, update: impl FnOnce(&mut Live)) {
        if let Err(e) = self.runtime.block_on(self.update_async(update)) {
            log_error!(self.logger, "Failed to persist the splice watches: {}", e);
        }
    }
}

pub(crate) enum ConfirmOp {
    BestBlockUpdated {
        block_hash: BlockHash,
        height: u32,
    },
    TransactionUnconfirmed {
        txid: Txid,
    },
    TransactionsConfirmed {
        block_hash: BlockHash,
        height: u32,
        txs: Vec<Transaction>,
    },
}

fn apply_ops(live: &mut Live, ops: &[ConfirmOp]) {
    for op in ops {
        match op {
            ConfirmOp::BestBlockUpdated { block_hash, height } => {
                live.tip(*block_hash, *height);
            }
            ConfirmOp::TransactionUnconfirmed { txid } => {
                live.unconfirmed(txid);
            }
            ConfirmOp::TransactionsConfirmed {
                block_hash,
                height,
                txs,
            } => {
                live.confirmed(txs.iter(), *height, *block_hash);
            }
        }
    }
}

/// Buffers synchronous [`Confirm`] callbacks from `tx_sync.sync` onto [`SpliceWatch`] without
/// mutating state or calling `block_on`; drained under `writer.lock().await` by
/// [`SpliceWatch::apply_confirm_ops`] or the next [`SpliceWatch::update_async`].
pub(crate) struct DeferredConfirm {
    watch: Arc<SpliceWatch>,
}

impl DeferredConfirm {
    pub(crate) fn new(watch: Arc<SpliceWatch>) -> Self {
        Self { watch }
    }
}

impl Confirm for DeferredConfirm {
    fn transactions_confirmed(&self, header: &Header, txdata: &TransactionData, height: u32) {
        let block_hash = header.block_hash();
        let txs = txdata.iter().map(|(_, tx)| (*tx).clone()).collect();
        self.watch.pending_confirm_ops.lock().expect("lock").push(
            ConfirmOp::TransactionsConfirmed {
                block_hash,
                height,
                txs,
            },
        );
    }

    fn transaction_unconfirmed(&self, txid: &Txid) {
        self.watch
            .pending_confirm_ops
            .lock()
            .expect("lock")
            .push(ConfirmOp::TransactionUnconfirmed { txid: *txid });
    }

    fn best_block_updated(&self, header: &Header, height: u32) {
        self.watch
            .pending_confirm_ops
            .lock()
            .expect("lock")
            .push(ConfirmOp::BestBlockUpdated {
                block_hash: header.block_hash(),
                height,
            });
    }

    fn get_relevant_txids(&self) -> Vec<(Txid, u32, Option<BlockHash>)> {
        self.watch.get_relevant_txids()
    }
}

/// Asks `filter` to report the transaction that spends the watched funding, which every version
/// of the splice and any conflicting transaction does.
fn register(filter: &impl Filter, watch: &Watch) {
    filter.register_output(WatchedOutput {
        block_hash: None,
        outpoint: lightning::chain::transaction::OutPoint {
            txid: watch.spent.txid,
            index: watch.spent.vout as u16,
        },
        script_pubkey: watch.spent_script_pubkey.clone(),
    });
}

impl Listen for SpliceWatch {
    fn filtered_block_connected(&self, header: &Header, txdata: &TransactionData, height: u32) {
        let block_hash = header.block_hash();
        self.update_logged(|live| {
            live.confirmed(txdata.iter().map(|(_, tx)| *tx), height, block_hash);
            live.tip(block_hash, height);
        });
    }

    fn blocks_disconnected(&self, fork_point: BlockLocator) {
        self.update_logged(|live| {
            live.disconnected_above(fork_point.block_hash, fork_point.height)
        });
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::time::Duration;

    use bitcoin::hashes::Hash;
    use bitcoin::{absolute, transaction, Amount, TxIn, TxOut};
    use lightning::ln::channel_state::SpliceCandidateDetails;
    use lightning::ln::funding::FundingContribution;

    use super::*;
    use crate::entropy::NodeEntropy;
    use crate::event::tests::{Fault, KvCall, SharedBarrierTestStore};
    use crate::wallet::test_utils::{
        test_funding_contribution_with_outputs, test_funding_contribution_with_parts,
    };

    type TestNode = Arc<crate::Node>;

    fn spending(outpoint: OutPoint, sats: u64) -> Transaction {
        Transaction {
            version: transaction::Version::TWO,
            lock_time: absolute::LockTime::ZERO,
            input: vec![TxIn {
                previous_output: outpoint,
                ..Default::default()
            }],
            output: vec![TxOut {
                value: Amount::from_sat(sats),
                script_pubkey: ScriptBuf::new(),
            }],
        }
    }

    fn funding() -> OutPoint {
        OutPoint {
            txid: Txid::from_byte_array([1; 32]),
            vout: 0,
        }
    }

    fn hash(n: u8) -> BlockHash {
        BlockHash::from_byte_array([n; 32])
    }

    fn round(tx: &Transaction, user_splice_id: u128) -> FollowedRound {
        FollowedRound {
            txid: tx.compute_txid(),
            spent: funding(),
            spent_script_pubkey: ScriptBuf::new(),
            user_splice_id: UserSpliceId(user_splice_id),
        }
    }

    fn watching(versions: &[&Transaction]) -> Live {
        let mut live = Live::default();
        for tx in versions {
            live.add(round(tx, 0));
        }
        live
    }

    fn status(live: &Live, txid: &Txid) -> Option<SpliceTxStatus> {
        live.watches
            .iter()
            .find(|watch| watch.versions.contains(txid))
            .map(|watch| watch.status(txid, live.tip_height))
    }

    #[test]
    fn a_watched_splice_out_is_unconfirmed_until_a_spend_of_its_funding_confirms() {
        let splice = spending(funding(), 1);
        let mut live = watching(&[&splice]);
        live.tip_height = 100;
        assert_eq!(
            status(&live, &splice.compute_txid()),
            Some(SpliceTxStatus::Unconfirmed)
        );
        assert_eq!(status(&live, &Txid::from_byte_array([9; 32])), None);

        let unrelated = spending(
            OutPoint {
                txid: Txid::from_byte_array([2; 32]),
                vout: 0,
            },
            1,
        );
        live.confirmed([&unrelated].into_iter(), 101, hash(1));
        assert_eq!(
            status(&live, &splice.compute_txid()),
            Some(SpliceTxStatus::Unconfirmed)
        );

        live.confirmed([&unrelated, &splice].into_iter(), 101, hash(1));
        live.tip_height = 102;
        assert_eq!(
            status(&live, &splice.compute_txid()),
            Some(SpliceTxStatus::Confirmed {
                height: 101,
                block_hash: hash(1),
                confirmations: 2
            })
        );
    }

    #[test]
    fn a_version_is_conflicted_by_a_sibling_or_a_close_that_confirms_instead() {
        let (first, bump) = (spending(funding(), 1), spending(funding(), 2));
        let mut live = watching(&[&first, &bump]);
        live.confirmed([&bump].into_iter(), 101, hash(1));
        assert_eq!(
            status(&live, &first.compute_txid()),
            Some(SpliceTxStatus::Conflicted {
                by: bump.compute_txid(),
                height: 101
            })
        );

        let close = spending(funding(), 3);
        let mut live = watching(&[&first]);
        live.confirmed([&close].into_iter(), 101, hash(1));
        assert_eq!(
            status(&live, &first.compute_txid()),
            Some(SpliceTxStatus::Conflicted {
                by: close.compute_txid(),
                height: 101
            })
        );
    }

    #[test]
    fn a_reorged_spend_leaves_the_splice_unconfirmed() {
        let splice = spending(funding(), 1);
        let mut live = watching(&[&splice]);
        live.confirmed([&splice].into_iter(), 101, hash(1));
        live.unconfirmed(&splice.compute_txid());
        assert_eq!(
            status(&live, &splice.compute_txid()),
            Some(SpliceTxStatus::Unconfirmed)
        );

        live.confirmed([&splice].into_iter(), 101, hash(1));
        live.tip(hash(3), 103);
        live.disconnected_above(hash(0), 100);
        assert_eq!(
            status(&live, &splice.compute_txid()),
            Some(SpliceTxStatus::Unconfirmed)
        );
        assert_eq!((live.tip_hash, live.tip_height), (Some(hash(0)), 100));
    }

    fn awaiting_signatures(
        tx: &Transaction,
        contribution: FundingContribution,
    ) -> SpliceCandidateDetails {
        SpliceCandidateDetails {
            contribution: Some(contribution),
            status: SpliceCandidateStatus::AwaitingSignatures {
                is_initiator: true,
                funding_feerate_sat_per_1000_weight: 253,
                new_channel_value_satoshis: 90_000,
                txid: tx.compute_txid(),
            },
        }
    }

    fn details(candidates: Vec<SpliceCandidateDetails>) -> SpliceDetails {
        SpliceDetails {
            candidates,
            confirmed_candidate: None,
            received_splice_locked_txid: None,
        }
    }

    fn splice_out_contribution() -> FundingContribution {
        let output = TxOut {
            value: Amount::from_sat(1_000),
            script_pubkey: ScriptBuf::new(),
        };
        test_funding_contribution_with_outputs(200, 253, &[output])
    }

    fn own_script() -> ScriptBuf {
        ScriptBuf::new_p2wpkh(&bitcoin::WPubkeyHash::all_zeros())
    }

    fn is_mine(script: &ScriptBuf) -> bool {
        *script == own_script()
    }

    /// A contribution that adds to the channel from the wallet, besides paying `script_pubkey`.
    fn splice_in_paying(script_pubkey: ScriptBuf) -> FundingContribution {
        let coin = Transaction {
            output: vec![TxOut {
                value: Amount::from_sat(50_000),
                script_pubkey: own_script(),
            }],
            ..spending(OutPoint::null(), 1)
        };
        let output = TxOut {
            value: Amount::from_sat(1_000),
            script_pubkey,
        };
        let contribution =
            test_funding_contribution_with_parts(200, 253, 253, &[coin], &[output], None);
        assert!(contribution.value_added() > Amount::ZERO);
        contribution
    }

    /// A splice-in that keeps the anchor reserve back.
    fn splice_in_contribution() -> FundingContribution {
        splice_in_paying(own_script())
    }

    #[test]
    fn a_splice_out_is_followed_by_the_channel_funding_it_spends() {
        let splice = spending(funding(), 1);
        let script_pubkey = ScriptBuf::from_bytes(vec![7]);
        let followed = |contribution| {
            round_to_follow(
                &splice,
                Some((funding(), script_pubkey.clone())),
                Some(&details(vec![awaiting_signatures(&splice, contribution)])),
                is_mine,
                |_| false,
            )
        };
        let expected = FollowedRound {
            txid: splice.compute_txid(),
            spent: funding(),
            spent_script_pubkey: script_pubkey.clone(),
            user_splice_id: UserSpliceId(5),
        };
        let splice_out = splice_out_contribution().with_user_splice_id(5);
        assert_eq!(followed(splice_out).as_ref(), Ok(&Some(expected)));
        assert_eq!(followed(splice_in_contribution()), Ok(None));

        // A bump funded from the wallet, with no version it replaces left to tell it by.
        let external = splice_in_paying(ScriptBuf::from_bytes(vec![9])).with_user_splice_id(5);
        assert_eq!(
            followed(external),
            followed(splice_out_contribution().with_user_splice_id(5)),
            "a wallet-funded splice-out"
        );
    }

    #[test]
    fn a_round_is_signed_only_while_listed_and_followed_only_under_an_id() {
        let splice = spending(funding(), 1);
        let replacement = spending(funding(), 2);
        let negotiated = SpliceCandidateDetails {
            contribution: Some(splice_out_contribution().with_user_splice_id(5)),
            status: SpliceCandidateStatus::Negotiated {
                txid: splice.compute_txid(),
                new_channel_value_satoshis: 90_000,
            },
        };
        let follow = |candidates: Vec<SpliceCandidateDetails>| {
            let follows_splice = |txids: &[Txid]| txids.contains(&splice.compute_txid());
            let known = Some((funding(), ScriptBuf::new()));
            let details = Some(details(candidates));
            round_to_follow(
                &replacement,
                known,
                details.as_ref(),
                is_mine,
                follows_splice,
            )
            .map(|round| round.map(|round| round.user_splice_id))
        };

        // The counterparty replaces the splice-out, and LDK reuses our contribution to it.
        let reused = splice_out_contribution().with_user_splice_id(5);
        assert_eq!(
            follow(vec![
                negotiated.clone(),
                awaiting_signatures(&replacement, reused)
            ]),
            Ok(Some(UserSpliceId(5)))
        );
        // Dropped again, it still replaces a followed splice, but nothing shows whose it is. The
        // counterparty can build the same transaction once more and have LDK take our signatures.
        assert_eq!(follow(vec![negotiated.clone()]), Err(Unsignable::Dropped));
        assert_eq!(follow(vec![]), Err(Unsignable::Dropped));

        for contribution in [splice_out_contribution(), splice_in_contribution()] {
            let replacement = awaiting_signatures(&replacement, contribution);
            assert_eq!(
                follow(vec![negotiated.clone(), replacement]),
                Err(Unsignable::NoId)
            );
        }
    }

    #[test]
    fn a_splice_out_that_spends_no_known_funding_is_refused() {
        let splice = spending(funding(), 1);
        let other = OutPoint {
            vout: 1,
            ..funding()
        };
        for known in [None, Some((other, ScriptBuf::new()))] {
            let round = details(vec![awaiting_signatures(
                &splice,
                splice_out_contribution(),
            )]);
            assert_eq!(
                round_to_follow(&splice, known.clone(), Some(&round), is_mine, |_| false),
                Err(Unsignable::UnknownFunding)
            );

            // A bump of a splice-out to the wallet itself can read as a splice-in.
            let first = Txid::from_byte_array([8; 32]);
            let negotiated = SpliceCandidateDetails {
                contribution: Some(splice_out_contribution()),
                status: SpliceCandidateStatus::Negotiated {
                    txid: first,
                    new_channel_value_satoshis: 90_000,
                },
            };
            let bump = details(vec![
                negotiated,
                awaiting_signatures(&splice, splice_in_contribution()),
            ]);
            let follows_first = |txids: &[Txid]| txids.contains(&first);
            assert_eq!(
                round_to_follow(&splice, known.clone(), Some(&bump), is_mine, follows_first),
                Err(Unsignable::UnknownFunding)
            );

            let round = details(vec![awaiting_signatures(&splice, splice_in_contribution())]);
            assert_eq!(
                round_to_follow(&splice, known, Some(&round), is_mine, |_| false),
                Ok(None)
            );
        }
    }

    #[test]
    fn a_spend_settles_at_anti_reorg_delay_and_leaves_the_live_watches() {
        let splice = spending(funding(), 1);
        let mut live = watching(&[&splice]);
        live.confirmed([&splice].into_iter(), 101, hash(1));
        live.tip_height = 101 + ANTI_REORG_DELAY - 2;
        assert_eq!(
            live.relevant_txids(),
            vec![(splice.compute_txid(), 101, Some(hash(1)))]
        );
        assert!(live.clone().split_settled().0.is_empty());

        live.tip_height = 101 + ANTI_REORG_DELAY - 1;
        let (settled, live) = live.split_settled();
        assert!(live.watches.is_empty());
        assert!(live.relevant_txids().is_empty());
        assert_eq!(
            settled[0].status(&splice.compute_txid(), 101 + ANTI_REORG_DELAY + 9),
            SpliceTxStatus::Confirmed {
                height: 101,
                block_hash: hash(1),
                confirmations: ANTI_REORG_DELAY + 10
            }
        );
    }

    #[test]
    fn a_change_is_seen_for_each_new_confirmation_until_the_spend_settles() {
        let (splice, bump) = (spending(funding(), 1), spending(funding(), 2));
        let mut live = watching(&[&splice, &bump]);
        let before = live.changes_seen();
        live.confirmed([&splice].into_iter(), 101, hash(1));
        live.tip_height = 101;
        assert_eq!(
            changed(&before, &live.changes_seen()),
            vec![splice.compute_txid(), bump.compute_txid()]
        );

        let before = live.changes_seen();
        live.tip_height = 102;
        assert_eq!(
            changed(&before, &live.changes_seen()),
            vec![splice.compute_txid()]
        );

        live.tip_height = 101 + ANTI_REORG_DELAY - 1;
        let before = live.changes_seen();
        live.tip_height += 1;
        assert!(changed(&before, &live.changes_seen()).is_empty());
    }

    #[test]
    fn a_competing_spend_is_a_change_again_when_it_settles() {
        let (splice, bump) = (spending(funding(), 1), spending(funding(), 2));
        let mut live = watching(&[&splice, &bump]);
        live.confirmed([&spending(funding(), 3)].into_iter(), 101, hash(1));
        live.tip_height = 101;
        let changes: Vec<Vec<Txid>> = (102..=101 + ANTI_REORG_DELAY)
            .map(|height| {
                let before = live.changes_seen();
                live.tip_height = height;
                changed(&before, &live.changes_seen())
            })
            .collect();
        let both = vec![splice.compute_txid(), bump.compute_txid()];
        assert_eq!(changes, vec![vec![], vec![], vec![], vec![], both, vec![]]);
    }

    #[test]
    fn the_confirmation_that_settles_a_version_is_one_change() {
        let (splice, bump) = (spending(funding(), 1), spending(funding(), 2));
        let mut live = watching(&[&splice, &bump]);
        live.confirmed([&splice].into_iter(), 101, hash(1));
        live.tip_height = 101 + ANTI_REORG_DELAY - 2;
        let before = live.changes_seen();
        live.tip_height += 1;
        assert_eq!(
            changed(&before, &live.changes_seen()),
            vec![splice.compute_txid(), bump.compute_txid()]
        );
    }

    #[test]
    fn a_version_starting_to_be_watched_is_a_change() {
        let splice = spending(funding(), 1);
        let mut live = Live::default();
        let before = live.changes_seen();
        assert!(live.add(round(&splice, 0)));
        assert_eq!(
            changed(&before, &live.changes_seen()),
            vec![splice.compute_txid()]
        );
    }

    #[test]
    fn adding_a_known_version_changes_nothing() {
        let splice = spending(funding(), 1);
        let mut live = watching(&[&splice]);
        assert!(!live.add(round(&splice, 0)));
        assert_eq!(live.watches.len(), 1);
    }

    #[test]
    fn watches_round_trip_through_their_encoding() {
        let splice = spending(funding(), 1);
        let mut live = watching(&[&splice]);
        live.confirmed([&splice].into_iter(), 101, hash(1));
        live.tip(hash(3), 103);
        assert_eq!(Live::read(&mut &live.encode()[..]).unwrap(), live);
        let watch = &live.watches[0];
        assert_eq!(&Watch::read(&mut &watch.encode()[..]).unwrap(), watch);
    }

    fn watching_ids(rounds: &[(&Transaction, u128)]) -> Live {
        let mut live = Live::default();
        for (tx, id) in rounds {
            live.add(round(tx, *id));
        }
        live
    }

    /// The txids and states of the rounds under `ids`, with a view of LDK that holds nothing.
    fn found(state: &State, ids: &[u128]) -> Vec<(Txid, SpliceOutRoundState)> {
        let ids: Vec<UserSpliceId> = ids.iter().copied().map(UserSpliceId).collect();
        state
            .rounds(&ids, state.live.tip_height)
            .into_iter()
            .map(|round| round.with_ldk_view(&LdkView::default()))
            .map(|round| (round.txid, round.state))
            .collect()
    }

    fn state(live: Live) -> State {
        State {
            live,
            settled: Vec::new(),
        }
    }

    #[test]
    fn a_round_takes_the_state_of_the_first_rule_that_holds() {
        use SpliceOutRoundState::{Dead, Signed, Undecided};

        let round = Txid::from_byte_array([7; 32]);
        let other = OutPoint {
            txid: Txid::from_byte_array([8; 32]),
            vout: 0,
        };
        let unconfirmed = (SpliceTxStatus::Unconfirmed, false);
        let confirmed = (
            SpliceTxStatus::Confirmed {
                height: 101,
                block_hash: hash(1),
                confirmations: 1,
            },
            false,
        );
        let conflicted = SpliceTxStatus::Conflicted {
            by: other.txid,
            height: 101,
        };
        let monitor = |funding: OutPoint, watches_round: bool| LdkMonitor {
            funding,
            watched: std::iter::once(funding.txid)
                .chain(watches_round.then_some(round))
                .collect(),
        };
        // What the chain showed, whether the manager tracks the round, the monitor, if any.
        let cases = [
            // 1: the round confirmed.
            (
                confirmed.clone(),
                true,
                Some(monitor(funding(), false)),
                Signed,
            ),
            (
                confirmed.clone(),
                false,
                Some(monitor(funding(), false)),
                Signed,
            ),
            (confirmed, false, None, Signed),
            // 2: a competing spend is final.
            (
                (conflicted.clone(), true),
                true,
                Some(monitor(funding(), true)),
                Dead,
            ),
            ((conflicted.clone(), true), false, None, Dead),
            (
                (conflicted.clone(), false),
                false,
                Some(monitor(funding(), true)),
                Signed,
            ),
            ((conflicted.clone(), false), false, None, Undecided),
            // 3: a monitor watches the round.
            (
                unconfirmed.clone(),
                true,
                Some(monitor(funding(), true)),
                Signed,
            ),
            (
                unconfirmed.clone(),
                false,
                Some(monitor(funding(), true)),
                Signed,
            ),
            (
                unconfirmed.clone(),
                false,
                Some(monitor(other, true)),
                Signed,
            ),
            // 4: only the manager tracks it.
            (
                unconfirmed.clone(),
                true,
                Some(monitor(funding(), false)),
                Undecided,
            ),
            // 5: the monitor is still on the funding the round spends.
            (
                unconfirmed.clone(),
                false,
                Some(monitor(funding(), false)),
                Dead,
            ),
            (
                (conflicted, false),
                false,
                Some(monitor(funding(), false)),
                Dead,
            ),
            // 6: no monitor, or one whose funding moved on.
            (unconfirmed.clone(), false, None, Undecided),
            (unconfirmed, false, Some(monitor(other, false)), Undecided),
        ];
        for (i, ((status, settled), tracked, monitor, expected)) in cases.into_iter().enumerate() {
            let channel_id = ChannelId([1; 32]);
            let ldk = LdkView {
                channels: vec![LdkChannel {
                    channel_id,
                    user_channel_id: 1,
                    is_outbound: true,
                    funding: Some(funding()),
                    funding_confirmations: 6,
                    candidates: Vec::new(),
                    tracked_rounds: tracked.then_some(round).into_iter().collect(),
                }],
                monitors: monitor
                    .map(|monitor| (channel_id, monitor))
                    .into_iter()
                    .collect(),
            };
            let watched = WatchedRound {
                txid: round,
                spent: funding(),
                status: status.clone(),
                settled,
            };
            assert_eq!(
                watched.with_ldk_view(&ldk),
                SpliceOutRound {
                    txid: round,
                    status,
                    state: expected
                },
                "case {i}"
            );
        }
    }

    #[test]
    fn a_round_is_found_by_the_last_id_it_was_made_under() {
        use SpliceOutRoundState::Undecided;

        let (first, bump) = (spending(funding(), 1), spending(funding(), 2));
        let (first_txid, bump_txid) = (first.compute_txid(), bump.compute_txid());
        let mut state = state(watching_ids(&[(&first, 1), (&bump, 2)]));
        state.live.add(round(&spending(funding(), 3), 9));
        assert_eq!(found(&state, &[1]), vec![(first_txid, Undecided)]);
        assert_eq!(found(&state, &[2]), vec![(bump_txid, Undecided)]);
        assert_eq!(
            found(&state, &[2, 1]),
            vec![(first_txid, Undecided), (bump_txid, Undecided)]
        );
        assert_eq!(found(&state, &[3]), vec![]);
        assert_eq!(found(&state, &[]), vec![]);

        // A later request can build the transaction of an earlier one, which then has it no more.
        assert!(!state.live.add(round(&first, 3)));
        assert!(!state.live.add(round(&first, 3)));
        assert_eq!(found(&state, &[3]), vec![(first_txid, Undecided)]);
        assert_eq!(found(&state, &[1]), vec![]);
        assert_eq!(found(&state, &[1, 3]), vec![(first_txid, Undecided)]);
        assert_eq!(found(&state, &[2]), vec![(bump_txid, Undecided)]);

        // A crash can take LDK back to the earlier request.
        assert!(!state.live.add(round(&first, 1)));
        assert_eq!(found(&state, &[1]), vec![(first_txid, Undecided)]);
        assert_eq!(found(&state, &[3]), vec![]);
        assert_eq!(state.live.watches[0].user_splice_ids.len(), 3);
    }

    #[test]
    fn a_record_with_two_ids_for_a_round_reads_as_the_last() {
        use SpliceOutRoundState::Undecided;

        let splice = spending(funding(), 1);
        let txid = splice.compute_txid();
        let mut watch = watching_ids(&[(&splice, 1)]).watches.remove(0);
        watch.user_splice_ids.push((txid, UserSpliceId(2)));
        let watch = Watch::read(&mut &watch.encode()[..]).unwrap();
        let state = state(Live {
            watches: vec![watch],
            ..Default::default()
        });
        assert_eq!(found(&state, &[2]), vec![(txid, Undecided)]);
        assert_eq!(found(&state, &[1]), vec![]);
    }

    #[test]
    fn a_round_that_moves_during_a_read_is_not_reported_for_the_id_it_left() {
        let splice = spending(funding(), 1);
        let txid = splice.compute_txid();
        let state = RefCell::new(state(watching_ids(&[(&splice, 1)])));
        // The round is built for another request and signed after the watch was read.
        let signed_for_another = || {
            state.borrow_mut().live.add(round(&splice, 2));
            let watched = [funding().txid, txid].into_iter().collect();
            [(
                ChannelId([1; 32]),
                LdkMonitor {
                    funding: funding(),
                    watched,
                },
            )]
            .into_iter()
            .collect()
        };
        let read = |id| {
            let watched = || state.borrow().rounds(&[UserSpliceId(id)], 0);
            read_rounds(watched, Vec::new, signed_for_another)
        };
        assert_eq!(read(1), vec![]);
        let found = |state| SpliceOutRound {
            txid,
            status: SpliceTxStatus::Unconfirmed,
            state,
        };
        assert_eq!(read(2), vec![found(SpliceOutRoundState::Signed)]);

        // Read for the id it moves to, it is there, and undecided until a read that saw it from the
        // start. That holds however often it moves, as nothing is read a third time.
        state.borrow_mut().live.add(round(&splice, 1));
        assert_eq!(read(2), vec![found(SpliceOutRoundState::Undecided)]);
        assert_eq!(read(2), vec![found(SpliceOutRoundState::Signed)]);
    }

    #[test]
    fn a_competing_spend_is_final_by_the_last_block_the_watch_saw() {
        use SpliceOutRoundState::{Dead, Undecided};

        let splice = spending(funding(), 1);
        let mut state = state(watching_ids(&[(&splice, 1)]));
        state
            .live
            .confirmed([&spending(funding(), 2)].into_iter(), 101, hash(1));
        state.live.tip_height = 101 + ANTI_REORG_DELAY - 2;
        let ahead = state.rounds(&[UserSpliceId(1)], state.live.tip_height + 100);
        assert_eq!(
            ahead.iter().map(|round| round.settled).collect::<Vec<_>>(),
            vec![false]
        );
        assert_eq!(
            found(&state, &[1]),
            vec![(splice.compute_txid(), Undecided)]
        );

        state.live.tip_height += 1;
        assert_eq!(found(&state, &[1]), vec![(splice.compute_txid(), Dead)]);
    }

    #[test]
    fn ids_survive_settling_and_the_store() {
        let splice = spending(funding(), 1);
        let mut live = watching_ids(&[(&splice, 1)]);
        live.confirmed([&spending(funding(), 2)].into_iter(), 101, hash(1));
        live.tip_height = 101 + ANTI_REORG_DELAY - 1;
        let (settled, live) = live.split_settled();
        let settled = settled
            .iter()
            .map(|watch| Watch::read(&mut &watch.encode()[..]).unwrap())
            .collect();
        let state = State { live, settled };
        assert_eq!(
            found(&state, &[1]),
            vec![(splice.compute_txid(), SpliceOutRoundState::Dead)]
        );
    }

    /// The records as written before versions had ids.
    mod without_ids {
        use super::*;

        #[derive(Debug, PartialEq, Eq)]
        pub(super) struct Watch {
            pub spent: OutPoint,
            pub spent_script_pubkey: ScriptBuf,
            pub versions: Vec<Txid>,
            pub spend: Option<Spend>,
        }

        impl_writeable_tlv_based!(Watch, {
            (0, spent, required),
            (2, spent_script_pubkey, required),
            (4, versions, required_vec),
            (6, spend, option),
        });

        #[derive(Debug, PartialEq, Eq)]
        pub(super) struct Live {
            pub watches: Vec<Watch>,
            pub tip_height: u32,
            pub tip_hash: Option<BlockHash>,
        }

        impl_writeable_tlv_based!(Live, {
            (0, watches, required_vec),
            (2, tip_height, required),
            (4, tip_hash, option),
        });
    }

    #[test]
    fn records_without_ids_are_read_and_readers_without_ids_read_new_records() {
        let splice = spending(funding(), 1);
        let mut live = watching(&[&splice]);
        live.watches[0].user_splice_ids.clear();
        live.confirmed([&splice].into_iter(), 101, hash(1));
        live.tip(hash(3), 103);
        let old_watch = || without_ids::Watch {
            spent: funding(),
            spent_script_pubkey: ScriptBuf::new(),
            versions: vec![splice.compute_txid()],
            spend: Some(Spend {
                txid: splice.compute_txid(),
                height: 101,
                block_hash: hash(1),
            }),
        };
        let old_live = without_ids::Live {
            watches: vec![old_watch()],
            tip_height: 103,
            tip_hash: Some(hash(3)),
        };
        assert_eq!(Live::read(&mut &old_live.encode()[..]).unwrap(), live);
        assert_eq!(
            Watch::read(&mut &old_watch().encode()[..]).unwrap(),
            live.watches[0]
        );

        live.add(round(&splice, 1));
        assert_eq!(live.watches[0].user_splice_ids.len(), 1);
        assert_eq!(
            without_ids::Live::read(&mut &live.encode()[..]).unwrap(),
            old_live
        );
        let watch = without_ids::Watch::read(&mut &live.watches[0].encode()[..]).unwrap();
        assert_eq!(watch, old_watch());
    }

    /// A node over `store` that emits splice-watch wakeups to the returned sink.
    fn node_over_with_sink(
        store: SharedBarrierTestStore,
    ) -> (TestNode, Arc<crate::event::tests::RecordingEventSink>) {
        let mut config = crate::Config::default();
        config.emit_splice_tx_status_changed_events = true;
        let mut builder = crate::Builder::from_config(config);
        builder.set_log_facade_logger();
        let entropy = NodeEntropy::from_seed_bytes([42; 64]);
        let node = builder.build_with_store(entropy, store).unwrap();
        let sink = crate::event::tests::RecordingEventSink::new();
        node.set_event_sink(Arc::clone(&sink) as Arc<dyn EventSink>)
            .unwrap();
        let node = Arc::new(node);
        (node, sink)
    }

    fn node_over(store: SharedBarrierTestStore) -> TestNode {
        node_over_with_sink(store).0
    }

    fn follow(node: &TestNode, tx: &Transaction, id: u128) -> Result<(), io::Error> {
        let best_block = node.channel_manager.current_best_block();
        node.runtime
            .block_on(node.splice_watch.watch_async(round(tx, id), best_block))
    }

    fn stored_live(store: &SharedBarrierTestStore, node: &TestNode) -> Option<Live> {
        let bytes = node.runtime.block_on(store.read_present(
            SPLICE_WATCH_PERSISTENCE_PRIMARY_NAMESPACE,
            SPLICE_WATCH_LIVE_SECONDARY_NAMESPACE,
            SPLICE_WATCH_LIVE_KEY,
        ));
        bytes.map(|bytes| Live::read(&mut &bytes[..]).unwrap())
    }

    #[test]
    fn a_round_whose_update_is_cancelled_is_written_when_it_is_followed_again() {
        let store = SharedBarrierTestStore::new();
        let node = node_over(store.clone());
        let splice = spending(funding(), 1);
        let best_block = node.channel_manager.current_best_block();
        let (entered, release) =
            store.gate(SPLICE_WATCH_PERSISTENCE_PRIMARY_NAMESPACE, KvCall::Write);
        // Cancel `watch_async` after `state.live` was updated and while its KV write is gated.
        node.runtime.block_on(async {
            tokio::select! {
                _ = node.splice_watch.watch_async(round(&splice, 1), best_block) => {
                    panic!("watch_async finished before the gated write was released");
                }
                _ = entered.notified() => {}
            }
        });
        release.notify_one();
        assert_eq!(
            node.splice_tx_status(&splice.compute_txid()),
            Some(SpliceTxStatus::Unconfirmed)
        );
        assert_eq!(stored_live(&store, &node), None);

        follow(&node, &splice, 1).unwrap();
        let stored = stored_live(&store, &node).expect("the round is stored");
        assert_eq!(stored.watches[0].versions, vec![splice.compute_txid()]);
    }

    #[test]
    fn an_update_waits_for_the_write_of_the_one_before_it() {
        let store = SharedBarrierTestStore::new();
        let node = node_over(store.clone());
        let (splice, bump) = (spending(funding(), 1), spending(funding(), 2));
        follow(&node, &splice, 1).unwrap();

        let (entered, release) =
            store.gate(SPLICE_WATCH_PERSISTENCE_PRIMARY_NAMESPACE, KvCall::Write);
        let syncing = {
            let (node, splice) = (Arc::clone(&node), splice.clone());
            std::thread::spawn(move || {
                let header = bitcoin::constants::genesis_block(bitcoin::Network::Regtest).header;
                let deferred = DeferredConfirm::new(Arc::clone(&node.splice_watch));
                deferred.transactions_confirmed(&header, &[(1, &splice)], 1);
                let _ = node.runtime.block_on(node.splice_watch.apply_confirm_ops());
            })
        };
        node.runtime.block_on(entered.notified());
        let (followed, follows) = std::sync::mpsc::channel();
        let following = {
            let (node, bump) = (Arc::clone(&node), bump.clone());
            std::thread::spawn(move || followed.send(follow(&node, &bump, 2).is_ok()).unwrap())
        };
        let early = follows.recv_timeout(Duration::from_millis(200));
        release.notify_one();
        syncing.join().unwrap();
        following.join().unwrap();
        assert!(
            early.is_err(),
            "the second update did not wait for the first one's write"
        );
        assert_eq!(follows.recv(), Ok(true));

        let stored = stored_live(&store, &node).expect("the watch is stored");
        assert_eq!(
            stored.watches[0].versions,
            vec![splice.compute_txid(), bump.compute_txid()]
        );
        assert_eq!(
            stored.watches[0].spend.as_ref().map(|s| s.txid),
            Some(splice.compute_txid())
        );
    }

    fn header() -> Header {
        bitcoin::constants::genesis_block(bitcoin::Network::Regtest).header
    }

    fn live_watches(node: &TestNode) -> usize {
        node.splice_watch.state.lock().unwrap().live.watches.len()
    }

    /// A node with two versions that a third transaction, spending `funding()` with value 3, has
    /// just beaten for good while splice-watch persistence failed.
    fn node_with_unpersisted_settle() -> (
        TestNode,
        SharedBarrierTestStore,
        Arc<crate::event::tests::RecordingEventSink>,
        Vec<Txid>,
    ) {
        let store = SharedBarrierTestStore::new();
        let (node, sink) = node_over_with_sink(store.clone());
        let (splice, bump) = (spending(funding(), 1), spending(funding(), 2));
        let both = vec![splice.compute_txid(), bump.compute_txid()];
        follow(&node, &splice, 1).unwrap();
        follow(&node, &bump, 2).unwrap();
        assert!(sink.take_splice_watch_wakeups() >= 1);
        let deferred = DeferredConfirm::new(Arc::clone(&node.splice_watch));
        deferred.transactions_confirmed(&header(), &[(1, &spending(funding(), 3))], 1);
        deferred.best_block_updated(&header(), ANTI_REORG_DELAY - 1);
        node.runtime
            .block_on(node.splice_watch.apply_confirm_ops())
            .unwrap();
        assert_eq!(sink.take_splice_watch_wakeups(), 1);

        store.fail(
            SPLICE_WATCH_PERSISTENCE_PRIMARY_NAMESPACE,
            KvCall::Write,
            Fault::BeforeCommit,
        );
        deferred.best_block_updated(&header(), ANTI_REORG_DELAY);
        assert!(node
            .runtime
            .block_on(node.splice_watch.apply_confirm_ops())
            .is_err());
        store.reset_faults();
        assert_eq!(sink.take_splice_watch_wakeups(), 1);
        assert_eq!(
            live_watches(&node),
            1,
            "the watch was retired before its settled state persisted"
        );
        (node, store, sink, both)
    }

    #[test]
    fn a_reorg_after_failed_settle_persist_recovers_and_wakes() {
        let (node, _store, sink, both) = node_with_unpersisted_settle();
        let deferred = DeferredConfirm::new(Arc::clone(&node.splice_watch));
        deferred.transaction_unconfirmed(&spending(funding(), 3).compute_txid());
        node.runtime
            .block_on(node.splice_watch.apply_confirm_ops())
            .unwrap();
        assert_eq!(sink.take_splice_watch_wakeups(), 1);
        assert_eq!(
            node.splice_tx_status(&both[0]),
            Some(SpliceTxStatus::Unconfirmed)
        );
        deferred.best_block_updated(&header(), ANTI_REORG_DELAY + 1);
        node.runtime
            .block_on(node.splice_watch.apply_confirm_ops())
            .unwrap();
        assert_eq!(sink.take_splice_watch_wakeups(), 0);
        assert_eq!(live_watches(&node), 1);
    }

    #[test]
    fn an_unpersisted_settle_is_retried_on_a_quiet_chain() {
        let (node, store, sink, both) = node_with_unpersisted_settle();
        // Zero new confirm ops: `dirty` makes `apply_confirm_ops` retry persistence anyway.
        node.runtime
            .block_on(node.splice_watch.apply_confirm_ops())
            .unwrap();
        assert_eq!(sink.take_splice_watch_wakeups(), 0);
        assert_eq!(live_watches(&node), 0);
        assert!(matches!(
            node.splice_tx_status(&both[0]),
            Some(SpliceTxStatus::Conflicted { .. })
        ));
        let reloaded = node_over(store);
        assert_eq!(live_watches(&reloaded), 0);
        assert!(matches!(
            reloaded.splice_tx_status(&both[0]),
            Some(SpliceTxStatus::Conflicted { .. })
        ));
    }

    #[test]
    fn disabled_splice_watch_config_suppresses_wakeup() {
        let store = SharedBarrierTestStore::new();
        let mut config = crate::Config::default();
        config.emit_splice_tx_status_changed_events = false;
        let mut builder = crate::Builder::from_config(config);
        builder.set_log_facade_logger();
        let entropy = NodeEntropy::from_seed_bytes([42; 64]);
        let node = Arc::new(builder.build_with_store(entropy, store).unwrap());
        let sink = crate::event::tests::RecordingEventSink::new();
        node.set_event_sink(Arc::clone(&sink) as Arc<dyn EventSink>)
            .unwrap();

        let splice = spending(funding(), 1);
        follow(&node, &splice, 1).unwrap();
        let deferred = DeferredConfirm::new(Arc::clone(&node.splice_watch));
        deferred.transactions_confirmed(&header(), &[(1, &splice)], 1);
        node.runtime
            .block_on(node.splice_watch.apply_confirm_ops())
            .unwrap();
        assert_eq!(sink.take_splice_watch_wakeups(), 0);
    }

    /// While a sync persists a splice-watch update, `splice_tx_status` must not block behind the
    /// KV write or starve the only runtime worker.
    #[test]
    fn a_status_is_answered_while_a_sync_persists_splice_watch() {
        const DEADLINE: Duration = Duration::from_secs(10);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let store = SharedBarrierTestStore::new();
        let node = {
            let _context = runtime.enter();
            node_over(store.clone())
        };
        let (splice, bump) = (spending(funding(), 1), spending(funding(), 2));
        follow(&node, &splice, 1).unwrap();

        let (entered, release) =
            store.gate(SPLICE_WATCH_PERSISTENCE_PRIMARY_NAMESPACE, KvCall::Write);
        let syncing = {
            let (node, splice) = (Arc::clone(&node), splice.clone());
            std::thread::spawn(move || {
                let header = bitcoin::constants::genesis_block(bitcoin::Network::Regtest).header;
                let deferred = DeferredConfirm::new(Arc::clone(&node.splice_watch));
                deferred.transactions_confirmed(&header, &[(1, &splice)], 1);
                let _ = node.runtime.block_on(node.splice_watch.apply_confirm_ops());
            })
        };
        runtime.block_on(entered.notified());

        let (answered, answer) = std::sync::mpsc::channel();
        {
            let (node, txid) = (Arc::clone(&node), splice.compute_txid());
            runtime.spawn(async move { answered.send(node.splice_tx_status(&txid)).unwrap() });
        }
        let status = answer.recv_timeout(DEADLINE);
        let (followed, follows) = std::sync::mpsc::channel();
        {
            let node = Arc::clone(&node);
            runtime.spawn(async move { followed.send(follow(&node, &bump, 2).is_ok()).unwrap() });
        }
        std::thread::sleep(Duration::from_millis(100));
        release.notify_one();
        let followed = follows.recv_timeout(DEADLINE);
        // A stuck worker would keep the runtime's drop, and the node's stop, waiting for ever.
        if status.is_err() || followed.is_err() {
            std::mem::forget((runtime, node));
            panic!("stuck: status {status:?}, followed {followed:?}");
        }
        assert!(matches!(
            status,
            Ok(Some(SpliceTxStatus::Confirmed { height: 1, .. }))
        ));
        assert_eq!(followed, Ok(true));
        syncing.join().unwrap();
    }

    #[test]
    fn each_id_of_a_round_is_stored_and_answered_before_the_node_starts() {
        let store = SharedBarrierTestStore::new();
        let node = node_over(store.clone());
        let splice = spending(funding(), 1);
        let expected = SpliceOutRound {
            txid: splice.compute_txid(),
            status: SpliceTxStatus::Unconfirmed,
            state: SpliceOutRoundState::Undecided,
        };
        let stored = |id: u128| {
            let live = stored_live(&store, &node).expect("the watch is stored");
            found(&state(live), &[id]).len()
        };
        for id in [1, 2] {
            assert_eq!(node.splice_out_rounds(vec![UserSpliceId(id)]), vec![]);
            follow(&node, &splice, id).unwrap();
            assert_eq!(
                node.splice_out_rounds(vec![UserSpliceId(id)]),
                vec![expected.clone()]
            );
            assert_eq!(stored(id), 1);
        }

        // An id whose write fails is reported, so that the round is not handed to LDK, and is
        // written when the round is followed again.
        let namespace = SPLICE_WATCH_PERSISTENCE_PRIMARY_NAMESPACE;
        store.fail(namespace, KvCall::Write, Fault::BeforeCommit);
        follow(&node, &splice, 3).unwrap_err();
        store.reset_faults();
        assert_eq!(stored(3), 0);
        follow(&node, &splice, 3).unwrap();
        assert_eq!(stored(3), 1);
    }

    /// A round is recorded, then signed while the manager tracks it, then the monitor watches it,
    /// and then the channel closes and the manager forgets it. Whatever happens between two reads,
    /// the round never looks dead.
    #[test]
    fn a_round_that_moves_on_between_two_reads_never_looks_dead() {
        const STEPS: usize = 5;
        let round = Txid::from_byte_array([7; 32]);
        let channel_id = ChannelId([1; 32]);
        for (start, first, second) in (0..STEPS)
            .flat_map(|start| (0..STEPS).map(move |first| (start, first)))
            .flat_map(|(start, first)| (0..STEPS).map(move |second| (start, first, second)))
        {
            let step = Cell::new(start);
            let gaps = RefCell::new(vec![second, first]);
            // The step a read sees, after which the given number of steps pass.
            let read = || {
                let gap = gaps.borrow_mut().pop().unwrap_or(0);
                step.replace(step.get() + gap)
            };
            let watched = || {
                let watched = WatchedRound {
                    txid: round,
                    spent: funding(),
                    status: SpliceTxStatus::Unconfirmed,
                    settled: false,
                };
                (read() >= 1).then_some(watched).into_iter().collect()
            };
            let channels = || {
                let tracked = (1..4).contains(&read());
                vec![LdkChannel {
                    channel_id,
                    user_channel_id: 1,
                    is_outbound: true,
                    funding: Some(funding()),
                    funding_confirmations: 6,
                    candidates: Vec::new(),
                    tracked_rounds: tracked.then_some(round).into_iter().collect(),
                }]
            };
            let monitors = || {
                let watches = read() >= 3;
                let watched = watches.then_some(round).into_iter().collect();
                HashMap::from([(
                    channel_id,
                    LdkMonitor {
                        funding: funding(),
                        watched,
                    },
                )])
            };
            for found in read_rounds(watched, channels, monitors) {
                assert_ne!(
                    found.state,
                    SpliceOutRoundState::Dead,
                    "{start} {first} {second}"
                );
            }
        }
    }

    #[test]
    fn a_settled_watch_has_a_valid_store_key() {
        let key = settled_key(&funding());
        assert!(key.len() <= lightning::util::persist::KVSTORE_NAMESPACE_KEY_MAX_LEN);
        assert!(key
            .chars()
            .all(|c| lightning::util::persist::KVSTORE_NAMESPACE_KEY_ALPHABET.contains(c)));
    }

    #[test]
    fn deferred_confirm_empty_tip_restart_and_concurrent_watch_on_one_worker() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let store = SharedBarrierTestStore::new();
        let (node, sink) = {
            let _guard = runtime.enter();
            node_over_with_sink(store.clone())
        };

        runtime.block_on(async {
            let deferred = DeferredConfirm::new(Arc::clone(&node.splice_watch));
            deferred.best_block_updated(&header(), 10);
            node.splice_watch.apply_confirm_ops().await.unwrap();
        });
        assert_eq!(stored_live(&store, &node), None);

        let (splice, bump) = (spending(funding(), 1), spending(funding(), 2));
        let both = vec![splice.compute_txid(), bump.compute_txid()];
        runtime.block_on(async {
            node.splice_watch
                .watch_async(round(&splice, 1), node.channel_manager.current_best_block())
                .await
                .unwrap();
        });
        assert_eq!(sink.take_splice_watch_wakeups(), 1);

        let (restarted, restarted_sink) = {
            let _guard = runtime.enter();
            node_over_with_sink(store.clone())
        };
        assert_eq!(restarted_sink.take_splice_watch_wakeups(), 0);
        assert_eq!(
            restarted.splice_tx_status(&splice.compute_txid()),
            Some(SpliceTxStatus::Unconfirmed)
        );
        drop(restarted);

        runtime.block_on(async {
            let (entered, release) =
                store.gate(SPLICE_WATCH_PERSISTENCE_PRIMARY_NAMESPACE, KvCall::Write);
            let deferred = DeferredConfirm::new(Arc::clone(&node.splice_watch));
            deferred.transactions_confirmed(&header(), &[(1, &splice)], 11);
            deferred.best_block_updated(&header(), 11);

            let sw_confirm = Arc::clone(&node.splice_watch);
            let confirm_task = tokio::spawn(async move { sw_confirm.apply_confirm_ops().await });
            entered.notified().await;

            let sw_watch = Arc::clone(&node.splice_watch);
            let best_block = node.channel_manager.current_best_block();
            let bump_round = round(&bump, 2);
            let watch_task =
                tokio::spawn(async move { sw_watch.watch_async(bump_round, best_block).await });
            tokio::task::yield_now().await;
            release.notify_one();

            confirm_task.await.unwrap().unwrap();
            watch_task.await.unwrap().unwrap();
        });
        assert!(sink.take_splice_watch_wakeups() >= 1);
        let live_after_concurrent = stored_live(&store, &node).expect("live watch stored");
        assert_eq!(live_after_concurrent.watches[0].versions, both);
        assert_eq!(
            live_after_concurrent.watches[0]
                .spend
                .as_ref()
                .map(|s| s.txid),
            Some(splice.compute_txid())
        );

        store.fail(
            SPLICE_WATCH_PERSISTENCE_PRIMARY_NAMESPACE,
            KvCall::Write,
            Fault::BeforeCommit,
        );
        runtime.block_on(async {
            let deferred = DeferredConfirm::new(Arc::clone(&node.splice_watch));
            deferred.best_block_updated(&header(), 11 + ANTI_REORG_DELAY - 1);
            assert!(node.splice_watch.apply_confirm_ops().await.is_err());
        });
        store.reset_faults();
        assert_eq!(sink.take_splice_watch_wakeups(), 1);
        assert_eq!(live_watches(&node), 1);

        runtime.block_on(async {
            let deferred = DeferredConfirm::new(Arc::clone(&node.splice_watch));
            deferred.transaction_unconfirmed(&splice.compute_txid());
            node.splice_watch.apply_confirm_ops().await.unwrap();
        });
        assert_eq!(sink.take_splice_watch_wakeups(), 1);
        assert_eq!(
            node.splice_tx_status(&splice.compute_txid()),
            Some(SpliceTxStatus::Unconfirmed)
        );

        runtime.block_on(async {
            let deferred = DeferredConfirm::new(Arc::clone(&node.splice_watch));
            deferred.transactions_confirmed(&header(), &[(1, &splice)], 20);
            deferred.best_block_updated(&header(), 20 + ANTI_REORG_DELAY - 1);
            node.splice_watch.apply_confirm_ops().await.unwrap();
        });
        assert_eq!(sink.take_splice_watch_wakeups(), 1);
        assert_eq!(live_watches(&node), 0);

        let after_settle = {
            let _guard = runtime.enter();
            node_over(store.clone())
        };
        assert_eq!(live_watches(&after_settle), 0);
        assert_eq!(
            after_settle.splice_tx_status(&splice.compute_txid()),
            Some(SpliceTxStatus::Confirmed {
                block_hash: header().block_hash(),
                height: 20,
                confirmations: ANTI_REORG_DELAY,
            })
        );
    }

    #[test]
    fn confirm_op_survives_aborted_sync_and_applies_on_next_update() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let store = SharedBarrierTestStore::new();
        let (node, sink) = {
            let _guard = runtime.enter();
            node_over_with_sink(store.clone())
        };
        let splice = spending(funding(), 1);
        runtime.block_on(async {
            node.splice_watch
                .watch_async(round(&splice, 1), node.channel_manager.current_best_block())
                .await
                .unwrap();
        });
        assert_eq!(sink.take_splice_watch_wakeups(), 1);

        // Simulate a sync aborted after `transactions_confirmed` fired, before `apply_confirm_ops`.
        {
            let deferred = DeferredConfirm::new(Arc::clone(&node.splice_watch));
            deferred.transactions_confirmed(&header(), &[(1, &splice)], 12);
        }
        assert_eq!(
            stored_live(&store, &node)
                .expect("live watch stored")
                .watches[0]
                .spend,
            None
        );
        assert_eq!(sink.take_splice_watch_wakeups(), 0);
        assert_eq!(
            node.splice_tx_status(&splice.compute_txid()),
            Some(SpliceTxStatus::Confirmed {
                block_hash: header().block_hash(),
                height: 12,
                confirmations: 0,
            })
        );
        assert_eq!(
            node.splice_watch.get_relevant_txids(),
            vec![(splice.compute_txid(), 12, Some(header().block_hash()))]
        );

        runtime
            .block_on(node.splice_watch.update_async(|_| {}))
            .unwrap();
        assert_eq!(
            stored_live(&store, &node)
                .expect("live watch stored")
                .watches[0]
                .spend
                .as_ref()
                .map(|s| s.txid),
            Some(splice.compute_txid())
        );
        assert_eq!(
            node.splice_tx_status(&splice.compute_txid()),
            Some(SpliceTxStatus::Confirmed {
                block_hash: header().block_hash(),
                height: 12,
                confirmations: 0,
            })
        );
        assert_eq!(sink.take_splice_watch_wakeups(), 1);
    }

    #[test]
    fn deferred_reorg_unconfirmation_hides_stale_finality_before_apply() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let store = SharedBarrierTestStore::new();
        let (node, sink) = {
            let _guard = runtime.enter();
            node_over_with_sink(store.clone())
        };
        let splice = spending(funding(), 1);
        let splice_txid = splice.compute_txid();
        let splice_id = UserSpliceId(1);
        runtime.block_on(async {
            node.splice_watch
                .watch_async(round(&splice, 1), node.channel_manager.current_best_block())
                .await
                .unwrap();
        });
        assert_eq!(sink.take_splice_watch_wakeups(), 1);
        runtime.block_on(async {
            let deferred = DeferredConfirm::new(Arc::clone(&node.splice_watch));
            deferred.transactions_confirmed(&header(), &[(1, &splice)], 11);
            deferred.best_block_updated(&header(), 11);
            node.splice_watch.apply_confirm_ops().await.unwrap();
        });
        assert_eq!(sink.take_splice_watch_wakeups(), 1);
        assert_eq!(
            node.splice_watch.get_relevant_txids(),
            vec![(splice_txid, 11, Some(header().block_hash()))]
        );

        let deep_height = 11 + ANTI_REORG_DELAY - 1;
        let deferred = DeferredConfirm::new(Arc::clone(&node.splice_watch));
        deferred.transaction_unconfirmed(&splice_txid);
        node.channel_manager
            .best_block_updated(&header(), deep_height);

        let rounds_before_tip = node.splice_watch.rounds(&[splice_id], deep_height);
        assert_eq!(rounds_before_tip.len(), 1);
        assert_eq!(rounds_before_tip[0].status, SpliceTxStatus::Unconfirmed);
        assert!(!rounds_before_tip[0].settled);
        assert_eq!(
            node.splice_watch.status(&splice_txid, deep_height),
            Some(SpliceTxStatus::Unconfirmed)
        );
        assert!(deferred.get_relevant_txids().is_empty());

        deferred.best_block_updated(&header(), deep_height);
        let out_rounds = node.splice_out_rounds(vec![splice_id]);
        assert_eq!(out_rounds.len(), 1);
        assert_eq!(out_rounds[0].status, SpliceTxStatus::Unconfirmed);
        assert_eq!(
            node.splice_tx_status(&splice_txid),
            Some(SpliceTxStatus::Unconfirmed)
        );
        assert!(deferred.get_relevant_txids().is_empty());

        runtime
            .block_on(node.splice_watch.apply_confirm_ops())
            .unwrap();
        assert_eq!(sink.take_splice_watch_wakeups(), 1);
        assert_eq!(live_watches(&node), 1);
        assert_eq!(
            node.splice_tx_status(&splice_txid),
            Some(SpliceTxStatus::Unconfirmed)
        );
    }

    #[test]
    fn settled_and_live_commit_in_one_atomic_batch() {
        let store = SharedBarrierTestStore::new();
        let (node, _sink) = node_over_with_sink(store.clone());
        let both = [spending(funding(), 1), spending(funding(), 2)];
        node.runtime
            .block_on(node.splice_watch.watch_async(
                round(&both[0], 1),
                node.channel_manager.current_best_block(),
            ))
            .unwrap();
        let deferred = DeferredConfirm::new(Arc::clone(&node.splice_watch));
        deferred.transactions_confirmed(&header(), &[(0, &both[1])], 1);
        deferred.best_block_updated(&header(), 1);
        node.runtime
            .block_on(node.splice_watch.apply_confirm_ops())
            .unwrap();

        // Failing the settle batch leaves neither settled record nor updated live record persisted.
        store.fail(
            SPLICE_WATCH_PERSISTENCE_PRIMARY_NAMESPACE,
            KvCall::Write,
            Fault::BeforeCommit,
        );
        deferred.best_block_updated(&header(), ANTI_REORG_DELAY);
        assert!(node
            .runtime
            .block_on(node.splice_watch.apply_confirm_ops())
            .is_err());
        store.reset_faults();
        let settled_keys = node
            .runtime
            .block_on(KVStore::list(
                &store,
                SPLICE_WATCH_PERSISTENCE_PRIMARY_NAMESPACE,
                SPLICE_WATCH_SETTLED_SECONDARY_NAMESPACE,
            ))
            .unwrap();
        assert!(settled_keys.is_empty());
        assert_eq!(
            stored_live(&store, &node)
                .expect("live watch stored")
                .watches
                .len(),
            1
        );
        assert_eq!(live_watches(&node), 1);

        // Retry commits settled + live together and clears live watches.
        node.runtime
            .block_on(node.splice_watch.apply_confirm_ops())
            .unwrap();
        let settled_keys = node
            .runtime
            .block_on(KVStore::list(
                &store,
                SPLICE_WATCH_PERSISTENCE_PRIMARY_NAMESPACE,
                SPLICE_WATCH_SETTLED_SECONDARY_NAMESPACE,
            ))
            .unwrap();
        assert_eq!(settled_keys, vec![settled_key(&funding())]);
        assert!(stored_live(&store, &node)
            .expect("live watch stored")
            .watches
            .is_empty());
        assert_eq!(live_watches(&node), 0);
    }
}
