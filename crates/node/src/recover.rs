//! Spec 02, Recovering force-closed channels from the seed: the sweep of the static `to_remote`
//! outputs.

use std::error::Error;
use std::sync::Arc;
use std::time::Duration;

use tender_core::amount::{Msat, Sat};
use tender_core::error::ErrorKind;
use tender_core::fee_rate::{FeeRate, MaxOnchainSendFeeRate, SatPerVb};
use tender_ldk_engine::bitcoin::{FeeRate as WeightRate, OutPoint, Txid, io};
use tender_ldk_engine::lightning::ln::msgs::DecodeError;
use tender_ldk_engine::{
    ChainQuery, FailStop, NodeError, RequestError, StaticRemoteSweepError, StaticRemoteSweepReport,
};
use tokio::task::JoinError;

use crate::Wallet;
use crate::detached::DetachedTasks;

/// What a recovery found and did. Only channels the counterparty has already closed have
/// anything to find.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StaticRemoteRecoveryReport {
    pub scanned_scripts: u32,
    /// Unspent outputs on those scripts, confirmed or not, that no channel monitor or output
    /// sweeper tracks.
    pub outputs_found: u32,
    /// Broadcast by this call, replacements of earlier sweeps included.
    pub new_sweeps: Vec<RecoveredSweep>,
    /// Sweeps of earlier calls which have not confirmed.
    pub pending_sweeps: Vec<RecoveredSweep>,
    /// What a dry run would broadcast, including BIP 125 replacements of eligible pending sweeps
    /// when a `fee_rate` was requested; empty otherwise.
    pub previewed_sweeps: Vec<PreviewedRecoverySweep>,
    /// Confirmed outputs worth less than the fee to spend them.
    pub skipped_uneconomic_outputs: u32,
    /// Outputs a later call can sweep, once they have one confirmation.
    pub unconfirmed_outputs_count: u32,
    pub unconfirmed: Msat,
}

/// A sweep transaction handed to the chain source.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RecoveredSweep {
    pub txid: Txid,
    /// What it pays the on-chain wallet, after the fee.
    pub swept: Msat,
    pub fee: Msat,
}

/// A sweep a dry run would make.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PreviewedRecoverySweep {
    pub inputs: u32,
    /// What it would pay the on-chain wallet, after the fee.
    pub swept: Msat,
    pub fee: Msat,
    /// The pending sweep this dry-run sweep would replace under BIP 125, if any.
    pub replaces: Option<Txid>,
}

/// Which half of the record of pending sweeps failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordAccess {
    Read,
    Write,
}

/// Why a request to the chain source failed.
#[derive(Debug, thiserror::Error)]
pub enum ChainRequestError {
    #[error("the chain source request failed")]
    Client(#[source] Box<dyn Error + Send + Sync>),
    #[error("no answer from the chain source within {waited:?}")]
    TimedOut { waited: Duration },
}

impl From<RequestError> for ChainRequestError {
    fn from(error: RequestError) -> Self {
        match error {
            RequestError::Client(source) => Self::Client(Box::new(source)),
            RequestError::TimedOut { timeout_secs } => Self::TimedOut {
                waited: Duration::from_secs(timeout_secs),
            },
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RecoverError {
    #[error(
        "broadcasting sweep {txid} has an unknown outcome; it is on record, and another recovery \
         sends it again"
    )]
    BroadcastAmbiguous {
        txid: Txid,
        #[source]
        source: ChainRequestError,
    },
    #[error("the chain source refused sweep {txid}")]
    BroadcastFailed {
        txid: Txid,
        #[source]
        source: ChainRequestError,
    },
    #[error("reading {query:?} failed after {attempts} attempts; nothing was broadcast")]
    ChainQuery {
        query: ChainQuery,
        attempts: u32,
        #[source]
        source: ChainRequestError,
    },
    #[error("recovery needs an Esplora chain source")]
    ChainSourceNotSupported,
    #[error("building the Esplora client failed")]
    Client(#[source] Box<dyn Error + Send + Sync>),
    // `DecodeError` is no `std::error::Error`, so it is in the message.
    #[error("the record of pending sweeps does not decode: {cause:?}")]
    CorruptRecord { cause: DecodeError },
    #[error("getting an address for the sweep failed")]
    Destination(#[source] NodeError),
    #[error("the node has fail-stopped")]
    FailStopped(#[source] Box<FailStop>),
    #[error("a fee rate of {fee_rate_sat_per_kwu} sat/kWu is below {floor_sat_per_kwu} sat/kWu")]
    FeeRateBelowFloor {
        fee_rate_sat_per_kwu: u64,
        floor_sat_per_kwu: u64,
    },
    #[error("the estimate of {estimate} is over the limit of {limit}")]
    FeeRateOverLimit {
        estimate: FeeRate,
        limit: MaxOnchainSendFeeRate,
    },
    #[error("the node refused the recovery")]
    Node(#[source] NodeError),
    #[error("output {outpoint} has an index LDK cannot sign for")]
    OutpointNotSupported { outpoint: OutPoint },
    #[error("scanning the chain did not finish within {waited:?}; nothing was broadcast")]
    ScanTimeout { waited: Duration },
    #[error("recovering: the runtime shut down")]
    Shutdown(#[source] JoinError),
    #[error("signing a sweep of {inputs} inputs at {fee_rate_sat_per_kwu} sat/kWu failed")]
    Signing {
        inputs: usize,
        fee_rate_sat_per_kwu: u64,
    },
    #[error("accessing the record of pending sweeps ({access:?}) failed")]
    Store {
        access: RecordAccess,
        #[source]
        source: io::Error,
    },
    #[error(
        "sweep {txid} was broadcast, but the on-chain wallet could not record it; its next sync \
         finds it"
    )]
    WalletRecord {
        txid: Txid,
        #[source]
        source: NodeError,
    },
}

impl RecoverError {
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::BroadcastAmbiguous { .. }
            | Self::BroadcastFailed { .. }
            | Self::ChainQuery { .. }
            | Self::FailStopped(_)
            | Self::Node(_)
            | Self::ScanTimeout { .. }
            | Self::Shutdown(_)
            | Self::WalletRecord { .. } => ErrorKind::Transient,
            Self::ChainSourceNotSupported
            | Self::Client(_)
            | Self::CorruptRecord { .. }
            | Self::Destination(_)
            | Self::OutpointNotSupported { .. }
            | Self::Signing { .. }
            | Self::Store { .. } => ErrorKind::Internal,
            Self::FeeRateBelowFloor { .. } | Self::FeeRateOverLimit { .. } => ErrorKind::Rule,
        }
    }
}

/// The rate to sweep at and the most it may be, as LDK Node takes them. A rate the caller names
/// is bid as it is; without one LDK Node's estimate is bid, held to `limit` (spec 02).
fn fee_bounds(
    fee_rate: Option<SatPerVb>,
    limit: MaxOnchainSendFeeRate,
) -> (Option<WeightRate>, Option<WeightRate>) {
    let weight_rate = |rate: FeeRate| WeightRate::from_sat_per_kwu(rate.sat_per_kwu());
    match fee_rate {
        None => (None, Some(weight_rate(limit.into()))),
        Some(rate) => (Some(weight_rate(rate.into())), None),
    }
}

fn swept(batch: &tender_ldk_engine::SweptBatch) -> RecoveredSweep {
    RecoveredSweep {
        txid: batch.txid,
        swept: Sat(batch.swept_sats).into(),
        fee: Sat(batch.fee_sats).into(),
    }
}

fn report(found: StaticRemoteSweepReport) -> StaticRemoteRecoveryReport {
    StaticRemoteRecoveryReport {
        scanned_scripts: found.scanned_scripts,
        outputs_found: found.outputs_found,
        new_sweeps: found.new_sweeps.iter().map(swept).collect(),
        pending_sweeps: found.pending_sweeps.iter().map(swept).collect(),
        previewed_sweeps: found
            .previewed_sweeps
            .into_iter()
            .map(|preview| PreviewedRecoverySweep {
                inputs: preview.inputs,
                swept: Sat(preview.swept_sats).into(),
                fee: Sat(preview.fee_sats).into(),
                replaces: preview.replaces,
            })
            .collect(),
        skipped_uneconomic_outputs: found.skipped_uneconomic_outputs,
        unconfirmed_outputs_count: found.unconfirmed_outputs_count,
        unconfirmed: Sat(found.unconfirmed_sats).into(),
    }
}

/// `limit` is the one [`fee_bounds`] passed, the only limit LDK Node can report as exceeded.
/// `fail_stop` replaces only pre-broadcast node/destination errors so a post-broadcast `txid` is
/// never discarded.
fn refusal(
    error: StaticRemoteSweepError,
    limit: MaxOnchainSendFeeRate,
    fail_stop: Option<FailStop>,
) -> RecoverError {
    use StaticRemoteSweepError as Ldk;
    match error {
        Ldk::BroadcastAmbiguous { txid, source } => RecoverError::BroadcastAmbiguous {
            txid,
            source: source.into(),
        },
        Ldk::BroadcastFailed { txid, source } => RecoverError::BroadcastFailed {
            txid,
            source: source.into(),
        },
        Ldk::ChainQuery {
            query,
            attempts,
            source,
        } => RecoverError::ChainQuery {
            query,
            attempts,
            source: source.into(),
        },
        Ldk::ChainSourceNotSupported => RecoverError::ChainSourceNotSupported,
        Ldk::Client { source } => RecoverError::Client(Box::new(source)),
        Ldk::CorruptRecord { source } => RecoverError::CorruptRecord { cause: source },
        Ldk::Destination { source } => match (source, fail_stop) {
            (NodeError::FailStopped, Some(stop)) => RecoverError::FailStopped(Box::new(stop)),
            (source, _) => RecoverError::Destination(source),
        },
        Ldk::FeeRateBelowFloor { fee_rate, floor } => RecoverError::FeeRateBelowFloor {
            fee_rate_sat_per_kwu: fee_rate.to_sat_per_kwu(),
            floor_sat_per_kwu: floor.to_sat_per_kwu(),
        },
        Ldk::FeeRateOverLimit { fee_rate, .. } => RecoverError::FeeRateOverLimit {
            estimate: FeeRate::from_sat_per_kwu(fee_rate.to_sat_per_kwu()),
            limit,
        },
        Ldk::Node { source } => match (source, fail_stop) {
            (NodeError::FailStopped | NodeError::NotRunning, Some(stop)) => {
                RecoverError::FailStopped(Box::new(stop))
            }
            (source, _) => RecoverError::Node(source),
        },
        Ldk::OutpointNotSupported { outpoint } => RecoverError::OutpointNotSupported { outpoint },
        Ldk::ScanTimeout { timeout_secs } => RecoverError::ScanTimeout {
            waited: Duration::from_secs(timeout_secs),
        },
        Ldk::Signing { inputs, fee_rate } => RecoverError::Signing {
            inputs,
            fee_rate_sat_per_kwu: fee_rate.to_sat_per_kwu(),
        },
        Ldk::Store { write, source } => RecoverError::Store {
            access: if write {
                RecordAccess::Write
            } else {
                RecordAccess::Read
            },
            source,
        },
        Ldk::WalletRecord { txid, source } => RecoverError::WalletRecord { txid, source },
    }
}

/// Runs `call` on the blocking pool under `detached`, so a stop waits for it even once its
/// caller has gone.
async fn tracked<T: Send + 'static>(
    detached: &DetachedTasks,
    runtime: &tokio::runtime::Handle,
    call: impl FnOnce() -> T + Send + 'static,
) -> Result<T, JoinError> {
    let blocking = runtime.clone();
    crate::joined(detached.spawn_tracked(runtime, async move {
        crate::joined(blocking.spawn_blocking(call)).await
    }))
    .await?
}

impl Wallet {
    /// Looks up the 2,000 static `to_remote` scripts of the seed and sweeps the confirmed
    /// outputs on them into the on-chain wallet: the funds of channels the counterparty closed
    /// whose state is lost. It can take ten minutes on a rate-limited server. Calls run one after
    /// another, and dropping the future leaves the sweep to finish, which [`Self::stop`] waits
    /// for as long as for any other write it tracks.
    ///
    /// Without `fee_rate` the node's estimate is bid, and refused over the on-chain send limit.
    /// A named `fee_rate` is bid as it is, and replaces a pending sweep if high enough for
    /// BIP 125. With `dry_run` nothing is signed, written or broadcast; with a named `fee_rate`,
    /// eligible pending-sweep replacements are previewed in `previewed_sweeps` with `replaces`
    /// naming the replaced transaction while `pending_sweeps` still lists every unconfirmed sweep.
    ///
    /// # Errors
    ///
    /// The estimate is over the limit, the chain source failed, a broadcast was refused or its
    /// outcome is unknown, the record of pending sweeps failed, the node fail-stopped or is not
    /// running, or the runtime shut down.
    pub async fn recover_static_remote_outputs(
        &self,
        fee_rate: Option<SatPerVb>,
        dry_run: bool,
    ) -> Result<StaticRemoteRecoveryReport, RecoverError> {
        if let Some(stop) = self.node.fail_stop() {
            return Err(RecoverError::FailStopped(Box::new(stop)));
        }
        let limit = self.max_onchain_send_fee_rate;
        let (requested, most) = fee_bounds(fee_rate, limit);
        let result = if dry_run {
            self.blocking(move |node| node.sweep_v2_static_remote_outputs(requested, most, true))
                .await
        } else {
            let node = Arc::clone(&self.node);
            tracked(&self.detached, &self.runtime, move || {
                node.sweep_v2_static_remote_outputs(requested, most, false)
            })
            .await
        };
        result
            .map_err(RecoverError::Shutdown)?
            .map(report)
            .map_err(|error| refusal(error, limit, self.node.fail_stop()))
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use tender_ldk_engine::SweptBatch;

    use super::*;

    fn txid() -> Txid {
        Txid::from_str(&"ab".repeat(32)).unwrap()
    }

    #[test]
    fn an_unnamed_rate_is_held_to_the_send_limit_and_a_named_one_is_not() {
        let limit = MaxOnchainSendFeeRate::default();
        let kwu = WeightRate::from_sat_per_kwu;
        assert_eq!(fee_bounds(None, limit), (None, Some(kwu(3_750))));
        for (sat_per_vb, sat_per_kwu) in [(1, 253), (2, 500), (100, 25_000)] {
            assert_eq!(
                fee_bounds(Some(SatPerVb::new(sat_per_vb).unwrap()), limit),
                (Some(kwu(sat_per_kwu)), None),
                "{sat_per_vb} sat/vB"
            );
        }
    }

    #[test]
    fn a_report_carries_every_count_and_amounts_in_msat() {
        let batch = |swept_sats| SweptBatch {
            txid: txid(),
            swept_sats,
            fee_sats: 2,
        };
        let sweep = |swept| RecoveredSweep {
            txid: txid(),
            swept: Msat(swept),
            fee: Msat(2_000),
        };
        let found = StaticRemoteSweepReport {
            scanned_scripts: 2_000,
            outputs_found: 5,
            new_sweeps: vec![batch(10)],
            pending_sweeps: vec![batch(20)],
            previewed_sweeps: vec![
                tender_ldk_engine::PreviewedSweep {
                    inputs: 3,
                    swept_sats: 30,
                    fee_sats: 4,
                    replaces: None,
                },
                tender_ldk_engine::PreviewedSweep {
                    inputs: 1,
                    swept_sats: 18,
                    fee_sats: 2,
                    replaces: Some(txid()),
                },
            ],
            skipped_uneconomic_outputs: 6,
            unconfirmed_outputs_count: 7,
            unconfirmed_sats: 8,
        };
        assert_eq!(
            report(found),
            StaticRemoteRecoveryReport {
                scanned_scripts: 2_000,
                outputs_found: 5,
                new_sweeps: vec![sweep(10_000)],
                pending_sweeps: vec![sweep(20_000)],
                previewed_sweeps: vec![
                    PreviewedRecoverySweep {
                        inputs: 3,
                        swept: Msat(30_000),
                        fee: Msat(4_000),
                        replaces: None,
                    },
                    PreviewedRecoverySweep {
                        inputs: 1,
                        swept: Msat(18_000),
                        fee: Msat(2_000),
                        replaces: Some(txid()),
                    },
                ],
                skipped_uneconomic_outputs: 6,
                unconfirmed_outputs_count: 7,
                unconfirmed: Msat(8_000),
            }
        );
    }

    #[test]
    fn an_estimate_over_the_limit_names_both_and_is_a_broken_rule() {
        let limit = MaxOnchainSendFeeRate::default();
        let error = refusal(
            StaticRemoteSweepError::FeeRateOverLimit {
                fee_rate: WeightRate::from_sat_per_kwu(5_000),
                limit: WeightRate::from_sat_per_kwu(3_750),
            },
            limit,
            None,
        );
        assert!(
            matches!(
                error,
                RecoverError::FeeRateOverLimit { estimate, limit: named }
                    if estimate.sat_per_kwu() == 5_000 && named == limit
            ),
            "{error:?}"
        );
        assert_eq!(error.kind(), ErrorKind::Rule);
    }

    #[test]
    fn a_broadcast_of_unknown_outcome_keeps_its_txid_and_cause() {
        let error = refusal(
            StaticRemoteSweepError::BroadcastAmbiguous {
                txid: txid(),
                source: RequestError::TimedOut { timeout_secs: 10 },
            },
            MaxOnchainSendFeeRate::default(),
            None,
        );
        assert!(
            matches!(
                &error,
                RecoverError::BroadcastAmbiguous {
                    txid: named,
                    source: ChainRequestError::TimedOut { waited },
                } if *named == txid() && *waited == Duration::from_secs(10)
            ),
            "{error:?}"
        );
        assert_eq!(error.kind(), ErrorKind::Transient);
    }

    #[test]
    fn a_fail_stop_after_broadcast_keeps_the_sweeps_txid() {
        let stop = FailStop {
            operation: tender_ldk_engine::FailStopOperation::InputOwnersWrite,
            record: tender_ldk_engine::FailStopRecord::InputOwners,
            cause: tender_ldk_engine::FailStopCause::Cancelled,
        };
        let limit = MaxOnchainSendFeeRate::default();
        let unrecorded = refusal(
            StaticRemoteSweepError::WalletRecord {
                txid: txid(),
                source: NodeError::FailStopped,
            },
            limit,
            Some(stop.clone()),
        );
        assert!(
            matches!(&unrecorded, RecoverError::WalletRecord { txid: named, .. } if *named == txid()),
            "{unrecorded:?}"
        );
        let pre_broadcast = refusal(
            StaticRemoteSweepError::Node {
                source: NodeError::FailStopped,
            },
            limit,
            Some(stop),
        );
        assert!(
            matches!(&pre_broadcast, RecoverError::FailStopped(_)),
            "{pre_broadcast:?}"
        );
    }

    #[test]
    fn a_failed_record_says_which_half_failed() {
        for (write, expected) in [(false, RecordAccess::Read), (true, RecordAccess::Write)] {
            let error = refusal(
                StaticRemoteSweepError::Store {
                    write,
                    source: io::Error::from(io::ErrorKind::Other),
                },
                MaxOnchainSendFeeRate::default(),
                None,
            );
            assert!(
                matches!(&error, RecoverError::Store { access, .. } if *access == expected),
                "{error:?}"
            );
            assert_eq!(error.kind(), ErrorKind::Internal);
        }
    }

    #[test]
    fn a_tracked_call_is_waited_for_after_its_caller_drops_it() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let detached = DetachedTasks::default();
            let handle = tokio::runtime::Handle::current();
            let (release, held) = std::sync::mpsc::channel::<()>();
            let call = tracked(&detached, &handle, move || held.recv());
            // Polled once, so the task is spawned, then dropped with its caller.
            tokio::time::timeout(Duration::from_millis(10), call)
                .await
                .unwrap_err();
            assert_eq!(
                detached.wait_idle_within(Duration::from_millis(10)).await,
                Err(1)
            );
            release.send(()).unwrap();
            assert_eq!(
                detached.wait_idle_within(Duration::from_secs(10)).await,
                Ok(())
            );
        });
    }
}
