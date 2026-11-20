//! Spec 00, Fees the user sets: a send whose routing fee is held to the user's limit. Spec 01,
//! Invoices and sends: a send returns once the node has it, is read back by its invoice, and
//! the wallet records why its latest attempt failed.

use std::fmt;
use std::fs;
use std::io::{self, ErrorKind};
use std::str::FromStr;
use std::time::Duration;

use ldk_node::NodeError;
use ldk_node::lightning::events::PaymentFailureReason;
use ldk_node::lightning::ln::channelmanager::PaymentId;
use ldk_node::lightning::routing::router::RouteParametersConfig;
use ldk_node::lightning_invoice::Bolt11Invoice;
use ldk_node::lightning_types::payment::PaymentHash;
use ldk_node::payment::{PaymentDetails, PaymentDirection, PaymentStatus};
use tokio::task::JoinError;
use wallet_core::amount::Msat;
use wallet_core::fee_limit::MaxRoutingFee;
use wallet_core::send::{self, AmountError};

use crate::{Channels, DataDir, Wallet, records};

/// The directory of the wallet's send records, in the data dir.
pub(crate) const DIR: &str = "payments";

/// Why LDK gave up on a payment, as it said, if it said.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Reason(pub(crate) Option<PaymentFailureReason>);

impl Reason {
    /// Every reason [`Reason::code`] names, for reading one back; a reason LDK adds goes in
    /// both.
    const EVERY: [Self; 11] = [
        Self(None),
        Self(Some(PaymentFailureReason::BlindedPathCreationFailed)),
        Self(Some(PaymentFailureReason::InvoiceRequestExpired)),
        Self(Some(PaymentFailureReason::InvoiceRequestRejected)),
        Self(Some(PaymentFailureReason::PaymentExpired)),
        Self(Some(PaymentFailureReason::RecipientRejected)),
        Self(Some(PaymentFailureReason::RetriesExhausted)),
        Self(Some(PaymentFailureReason::RouteNotFound)),
        Self(Some(PaymentFailureReason::UnexpectedError)),
        Self(Some(PaymentFailureReason::UnknownRequiredFeatures)),
        Self(Some(PaymentFailureReason::UserAbandoned)),
    ];

    /// The reason's name, in `snake_case`; `unknown` where LDK gave none.
    pub fn code(&self) -> &'static str {
        match self.0 {
            None => "unknown",
            Some(PaymentFailureReason::BlindedPathCreationFailed) => "blinded_path_creation_failed",
            Some(PaymentFailureReason::InvoiceRequestExpired) => "invoice_request_expired",
            Some(PaymentFailureReason::InvoiceRequestRejected) => "invoice_request_rejected",
            Some(PaymentFailureReason::PaymentExpired) => "payment_expired",
            Some(PaymentFailureReason::RecipientRejected) => "recipient_rejected",
            Some(PaymentFailureReason::RetriesExhausted) => "retries_exhausted",
            Some(PaymentFailureReason::RouteNotFound) => "route_not_found",
            Some(PaymentFailureReason::UnexpectedError) => "unexpected_error",
            Some(PaymentFailureReason::UnknownRequiredFeatures) => "unknown_required_features",
            Some(PaymentFailureReason::UserAbandoned) => "user_abandoned",
        }
    }
}

/// Text that is not the name of a [`Reason`].
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[error("{0:?} is not a reason LDK gives for a failed send")]
pub struct NotReason(pub String);

/// The reason named by its [`Reason::code`], which is its record form.
impl FromStr for Reason {
    type Err = NotReason;

    fn from_str(code: &str) -> Result<Self, NotReason> {
        Self::EVERY
            .into_iter()
            .find(|reason| reason.code() == code)
            .ok_or_else(|| NotReason(code.to_string()))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PayError {
    #[error(
        "the invoice for payment {payment_hash} names {invoice}, so a send to it names no \
         amount; {given} was named"
    )]
    AmountGiven {
        payment_hash: PaymentHash,
        invoice: Msat,
        given: Msat,
    },
    #[error("the invoice for payment {payment_hash} names no amount, and the send named none")]
    AmountMissing { payment_hash: PaymentHash },
    #[error("the invoice for payment {payment_hash} names no amount, and the send named zero")]
    AmountZero { payment_hash: PaymentHash },
    #[error("payment {payment_hash} is already {state}")]
    Duplicate {
        payment_hash: PaymentHash,
        state: SendState,
    },
    #[error("the invoice for payment {payment_hash} has expired")]
    Expired { payment_hash: PaymentHash },
    #[error("reading the record {path} of why payment {payment_hash} failed")]
    Failure {
        payment_hash: PaymentHash,
        path: String,
        #[source]
        source: io::Error,
    },
    #[error("the record {path} of why payment {payment_hash} failed names no reason")]
    FailureCorrupt {
        payment_hash: PaymentHash,
        path: String,
        #[source]
        source: NotReason,
    },
    #[error("forgetting the record {path} of why payment {payment_hash} last failed")]
    Forget {
        payment_hash: PaymentHash,
        path: String,
        #[source]
        source: io::Error,
    },
    #[error("no channel to send payment {payment_hash} over; receive first")]
    NoChannel { payment_hash: PaymentHash },
    #[error("payment {payment_hash} is to an invoice this wallet made")]
    OwnInvoice { payment_hash: PaymentHash },
    #[error("reading payment {payment_hash}")]
    Payment {
        payment_hash: PaymentHash,
        #[source]
        source: NodeError,
    },
    #[error("reading payment {payment_hash}: the runtime shut down")]
    ReadShutdown {
        payment_hash: PaymentHash,
        #[source]
        source: JoinError,
    },
    /// LDK Node reports a send with no route within the fee, among others, as one failure.
    #[error("sending payment {payment_hash} within {max_fee}")]
    Send {
        payment_hash: PaymentHash,
        max_fee: MaxRoutingFee,
        #[source]
        source: NodeError,
    },
    #[error("sending payment {payment_hash}: the runtime shut down")]
    Shutdown {
        payment_hash: PaymentHash,
        #[source]
        source: JoinError,
    },
    #[error(
        "the channel to the LSP was not usable within {waited:?} to send payment {payment_hash}"
    )]
    Unusable {
        payment_hash: PaymentHash,
        waited: Duration,
    },
}

/// Whether a send is the first to its invoice or tries a failed one again.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Attempt {
    Again,
    First,
}

/// Where a send is in its life: pending, then succeeded or failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SendState {
    /// Why its latest attempt failed, as LDK gave it; unknown for a send the node refused as it
    /// began, or whose record is lost.
    Failed {
        reason: Option<Reason>,
    },
    Pending,
    /// Its fee is unknown for a payment LDK abandoned and saw claimed before it tracked the fee.
    Succeeded {
        fee: Option<Msat>,
    },
}

impl fmt::Display for SendState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Failed { .. } => "failed",
            Self::Pending => "pending",
            Self::Succeeded { .. } => "succeeded",
        })
    }
}

/// A send to an invoice, every attempt at it one.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Payment {
    pub payment_hash: PaymentHash,
    pub amount: Option<Msat>,
    pub state: SendState,
}

/// What the node's store holds under an invoice's payment ID.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Record {
    /// A payment received to an invoice this wallet made.
    Inbound,
    Nothing,
    Sent(Payment),
}

fn record(payment_hash: PaymentHash, details: Option<&PaymentDetails>) -> Record {
    match details {
        None => Record::Nothing,
        Some(details) if details.direction == PaymentDirection::Inbound => Record::Inbound,
        Some(details) => Record::Sent(Payment {
            payment_hash,
            amount: details.amount_msat.map(Msat),
            state: match details.status {
                PaymentStatus::Failed => SendState::Failed { reason: None },
                PaymentStatus::Pending => SendState::Pending,
                PaymentStatus::Succeeded => SendState::Succeeded {
                    fee: details.fee_paid_msat.map(Msat),
                },
            },
        }),
    }
}

/// How a send to an invoice holding `record` may begin.
fn attempt(payment_hash: PaymentHash, record: Record) -> Result<Attempt, PayError> {
    match record {
        Record::Inbound => Err(PayError::OwnInvoice { payment_hash }),
        Record::Nothing => Ok(Attempt::First),
        Record::Sent(Payment {
            state: SendState::Failed { .. },
            ..
        }) => Ok(Attempt::Again),
        Record::Sent(Payment { state, .. }) => Err(PayError::Duplicate {
            payment_hash,
            state,
        }),
    }
}

/// Where the record of why the send for `payment_hash` last failed lives.
pub(crate) fn failure_path(data_dir: &DataDir, payment_hash: PaymentHash) -> String {
    data_dir
        .file(DIR)
        .join(payment_hash.to_string())
        .display()
        .to_string()
}

/// Records `reason` as why the latest attempt at the send for `payment_hash` failed; blocking.
pub(crate) fn failed(
    data_dir: &DataDir,
    payment_hash: PaymentHash,
    reason: Reason,
) -> io::Result<()> {
    records::write(data_dir, DIR, &payment_hash.to_string(), reason.code())
}

/// Why the latest attempt at the send for `payment_hash` failed, as recorded; blocking.
fn recorded_failure(
    data_dir: &DataDir,
    payment_hash: PaymentHash,
) -> Result<Option<Reason>, PayError> {
    let path = failure_path(data_dir, payment_hash);
    let code = match fs::read_to_string(&path) {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        read => read.map_err(|source| PayError::Failure {
            payment_hash,
            path: path.clone(),
            source,
        })?,
    };
    code.trim()
        .parse()
        .map(Some)
        .map_err(|source| PayError::FailureCorrupt {
            payment_hash,
            path,
            source,
        })
}

impl Wallet {
    /// What the store holds under the payment ID LDK Node gives a send to the invoice for
    /// `payment_hash`.
    async fn record(&self, payment_hash: PaymentHash) -> Result<Record, PayError> {
        let payment_id = PaymentId(payment_hash.0);
        let details = self
            .blocking(move |node| node.payment(&payment_id))
            .await
            .map_err(|source| PayError::ReadShutdown {
                payment_hash,
                source,
            })?
            .map_err(|source| PayError::Payment {
                payment_hash,
                source,
            })?;
        Ok(record(payment_hash, details.as_ref()))
    }

    /// The send to the invoice for `payment_hash`, as the node's store has it, with why its
    /// latest attempt failed as the wallet recorded it; `None` if the wallet sent none.
    ///
    /// # Errors
    ///
    /// The store cannot be read, the record of why it failed cannot be read or names no
    /// reason, or the runtime shuts down.
    pub async fn payment(&self, payment_hash: PaymentHash) -> Result<Option<Payment>, PayError> {
        let payment_id = PaymentId(payment_hash.0);
        let data_dir = self.data_dir.clone();
        self.blocking(move |node| {
            let details = node
                .payment(&payment_id)
                .map_err(|source| PayError::Payment {
                    payment_hash,
                    source,
                })?;
            Ok(match record(payment_hash, details.as_ref()) {
                Record::Inbound | Record::Nothing => None,
                Record::Sent(Payment {
                    state: SendState::Failed { .. },
                    amount,
                    ..
                }) => Some(Payment {
                    payment_hash,
                    amount,
                    state: SendState::Failed {
                        reason: recorded_failure(&data_dir, payment_hash)?,
                    },
                }),
                Record::Sent(payment) => Some(payment),
            })
        })
        .await
        .map_err(|source| PayError::ReadShutdown {
            payment_hash,
            source,
        })?
    }

    /// Sends to `invoice`, naming `amount` only for an invoice that names none, with routing
    /// fees held to `max_fee`; returns once the node has accepted the send, not once it
    /// settles. A send whose earlier attempt failed is tried again. A send the node refuses at
    /// once, for no route among others, it records as failed.
    ///
    /// # Errors
    ///
    /// A send to the invoice is pending or succeeded, it is the wallet's own, the amount is
    /// named where the invoice names its own or missing or zero where it names none, the
    /// invoice has expired, there is no usable channel, the record of why an earlier attempt
    /// failed cannot be removed, the node refuses the send, the store cannot be read, or the
    /// runtime shuts down.
    pub async fn send(
        &self,
        invoice: &Bolt11Invoice,
        amount: Option<Msat>,
        max_fee: MaxRoutingFee,
    ) -> Result<Attempt, PayError> {
        let payment_hash = invoice.payment_hash();
        // First, so a send repeated after its invoice expired still finds the one it repeats.
        attempt(payment_hash, self.record(payment_hash).await?)?;
        let amount =
            send::amount(invoice.amount_milli_satoshis().map(Msat), amount).map_err(|error| {
                match error {
                    AmountError::Given { invoice, given } => PayError::AmountGiven {
                        payment_hash,
                        invoice,
                        given,
                    },
                    AmountError::Missing => PayError::AmountMissing { payment_hash },
                    AmountError::Zero => PayError::AmountZero { payment_hash },
                }
            })?;
        if invoice.is_expired() {
            return Err(PayError::Expired { payment_hash });
        }
        let shutdown = |source| PayError::Shutdown {
            payment_hash,
            source,
        };
        match self.channels().await.map_err(shutdown)? {
            Channels::None => return Err(PayError::NoChannel { payment_hash }),
            Channels::Unusable { waited } => {
                return Err(PayError::Unusable {
                    payment_hash,
                    waited,
                });
            }
            Channels::Usable(_) => {}
        }
        // Again, after the wait: the invoice can expire, and another send can begin.
        if invoice.is_expired() {
            return Err(PayError::Expired { payment_hash });
        }
        let attempt = attempt(payment_hash, self.record(payment_hash).await?)?;
        if attempt == Attempt::Again {
            // Gone before LDK can fail this attempt, so no reason outlives the attempt it was for.
            let data_dir = self.data_dir.clone();
            self.blocking(move |_| records::remove(&data_dir, DIR, &payment_hash.to_string()))
                .await
                .map_err(shutdown)?
                .map_err(|source| PayError::Forget {
                    payment_hash,
                    path: failure_path(&self.data_dir, payment_hash),
                    source,
                })?;
        }
        let route = RouteParametersConfig {
            max_total_routing_fee_msat: Some(max_fee.0.0),
            ..RouteParametersConfig::default()
        };
        let sending = invoice.clone();
        self.blocking(move |node| match amount {
            None => node.bolt11_payment().send(&sending, Some(route)),
            Some(amount) => {
                node.bolt11_payment()
                    .send_using_amount(&sending, amount.0, Some(route))
            }
        })
        .await
        .map_err(shutdown)?
        .map_err(|source| PayError::Send {
            payment_hash,
            max_fee,
            source,
        })?;
        Ok(attempt)
    }
}

#[cfg(test)]
mod tests {
    use ldk_node::payment::PaymentKind;

    use super::*;

    const HASH: PaymentHash = PaymentHash([1; 32]);

    fn outbound(status: PaymentStatus, amount_msat: Option<u64>) -> PaymentDetails {
        PaymentDetails {
            id: PaymentId([1; 32]),
            kind: PaymentKind::Bolt11 {
                hash: HASH,
                preimage: None,
                secret: None,
                counterparty_skimmed_fee_msat: None,
            },
            amount_msat,
            fee_paid_msat: Some(1_000),
            direction: PaymentDirection::Outbound,
            status,
            latest_update_timestamp: 0,
        }
    }

    fn state(status: PaymentStatus) -> Option<SendState> {
        match record(HASH, Some(&outbound(status, Some(10_000_000)))) {
            Record::Sent(payment) => Some(payment.state),
            _ => None,
        }
    }

    #[test]
    fn a_send_is_read_with_its_state_and_fee() {
        assert_eq!(state(PaymentStatus::Pending), Some(SendState::Pending));
        assert_eq!(
            state(PaymentStatus::Failed),
            Some(SendState::Failed { reason: None })
        );
        assert_eq!(
            state(PaymentStatus::Succeeded),
            Some(SendState::Succeeded {
                fee: Some(Msat(1_000))
            })
        );
    }

    #[test]
    fn a_first_send_is_first_and_one_after_a_failure_is_again() {
        assert!(matches!(attempt(HASH, Record::Nothing), Ok(Attempt::First)));
        let failed = record(HASH, Some(&outbound(PaymentStatus::Failed, Some(1))));
        assert!(matches!(attempt(HASH, failed), Ok(Attempt::Again)));
    }

    #[test]
    fn a_send_pending_or_succeeded_is_not_sent_again() {
        for status in [PaymentStatus::Pending, PaymentStatus::Succeeded] {
            let earlier = record(HASH, Some(&outbound(status, Some(1))));
            assert!(matches!(
                attempt(HASH, earlier),
                Err(PayError::Duplicate { .. })
            ));
        }
    }

    #[test]
    fn a_send_to_an_invoice_the_wallet_made_is_refused() {
        let mut received = outbound(PaymentStatus::Succeeded, Some(1));
        received.direction = PaymentDirection::Inbound;
        assert_eq!(record(HASH, Some(&received)), Record::Inbound);
        assert!(matches!(
            attempt(HASH, Record::Inbound),
            Err(PayError::OwnInvoice { .. })
        ));
    }

    #[test]
    fn a_reason_reads_back_from_its_name() {
        for reason in Reason::EVERY {
            assert_eq!(reason.code().parse(), Ok(reason), "{}", reason.code());
        }
        assert_eq!(
            "no_such_reason".parse::<Reason>(),
            Err(NotReason("no_such_reason".to_string()))
        );
    }

    #[test]
    fn a_send_record_naming_no_reason_is_refused() {
        let dir = crate::temp_data_dir::TempDataDir::new("send-failure-corrupt");
        records::write(&dir.0, DIR, &HASH.to_string(), "no_such_reason").unwrap();
        assert!(matches!(
            recorded_failure(&dir.0, HASH),
            Err(PayError::FailureCorrupt { .. })
        ));
    }

    #[test]
    fn a_failure_recorded_for_a_send_reads_back() {
        let dir = crate::temp_data_dir::TempDataDir::new("send-failure");
        assert_eq!(recorded_failure(&dir.0, HASH).unwrap(), None);
        let reason = Reason(Some(PaymentFailureReason::RouteNotFound));
        failed(&dir.0, HASH, reason).unwrap();
        assert_eq!(recorded_failure(&dir.0, HASH).unwrap(), Some(reason));
    }
}
