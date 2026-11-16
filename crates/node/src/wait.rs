//! Spec 00: following one payment through the node's events until it settles, for a
//! receive (Liquidity) and a send (Fees the user sets).

use ldk_node::lightning_types::payment::PaymentHash;
use ldk_node::{Event, NodeError};

use crate::Wallet;

#[derive(Debug, thiserror::Error)]
pub enum WaitError {
    #[error("handling the node's events while waiting for payment {payment_hash}")]
    EventHandled {
        payment_hash: PaymentHash,
        #[source]
        source: NodeError,
    },
    #[error("stopped waiting for payment {payment_hash} on an interrupt; it may still settle")]
    Interrupted { payment_hash: PaymentHash },
    #[error("starting a runtime to wait for payment {payment_hash}")]
    Runtime {
        payment_hash: PaymentHash,
        #[source]
        source: std::io::Error,
    },
}

impl Wallet {
    /// Hands the node's events to `step` until it returns a result, or until an interrupt.
    /// An event `step` fails on is left queued.
    pub(crate) fn wait<T, E: From<WaitError>>(
        &self,
        payment_hash: PaymentHash,
        mut step: impl FnMut(&Event) -> Option<Result<T, E>>,
    ) -> Result<T, E> {
        // LDK Node's `event_handled` blocks in place, which needs the multi-threaded runtime.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .map_err(|source| WaitError::Runtime {
                payment_hash,
                source,
            })?;
        let settled = async {
            loop {
                let event = self.node.next_event_async().await;
                let done = step(&event).transpose()?;
                let handled = self.node.event_handled();
                // A settled payment stands; its event replays on the next start if unmarked.
                match (done, handled) {
                    (Some(done), _) => return Ok(done),
                    (None, Err(source)) => {
                        return Err(WaitError::EventHandled {
                            payment_hash,
                            source,
                        }
                        .into());
                    }
                    (None, Ok(())) => {}
                }
            }
        };
        runtime.block_on(async {
            tokio::select! {
                settled = settled => settled,
                // Without a handler an interrupt kills the process, so a failed one only waits on.
                () = async {
                    if tokio::signal::ctrl_c().await.is_err() {
                        std::future::pending::<()>().await;
                    }
                } => Err(WaitError::Interrupted { payment_hash }.into()),
            }
        })
    }
}
