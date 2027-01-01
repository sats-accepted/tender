//! Spec 01, Invoices and sends: following an invoice, a Lightning send, an on-chain send, or an
//! on-chain fee bump until a read says it ended or the wallet's event says it expired or failed.

use std::convert::Infallible;
use std::pin::Pin;
use std::time::Duration;

use tender_core::activity::UserSpliceId as BumpId;
use tender_core::amount::Msat;
use tender_core::error::ErrorKind;
use tender_core::invoice::Paid;
use tender_core::onchain_send::{
    BumpCheck, SignedSend, SignedState, bump_baseline_txid, check_confirming_bump,
};
use tender_ldk_engine::bitcoin::Txid;
use tokio::runtime::Handle;

use crate::invoices::InvoiceState;
use crate::onchain_sends::{OnchainPayment, OnchainSendFailure, OnchainSendId, OnchainSendState};
use crate::pay::{PayError, Reason, SendState};
use crate::splice_out::OnchainSendError;
use crate::wait::{EventsEnded, FailedBack, Next, Subscription, WalletEvent};
use crate::{InvoiceError, PaymentHash, Wallet};

/// What an event means to a follower of one payment hash.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Seen<A, T> {
    /// About it, and ends nothing.
    Aside(A),
    /// About it, and may have ended it.
    Ending,
    /// About it, and ends it as this unless a read finds another end.
    Final(T),
    Other,
}

fn seen_invoice(event: WalletEvent, payment_hash: PaymentHash) -> Seen<FailedBack, InvoiceEnd> {
    match event {
        WalletEvent::FailedBack {
            payment_hash: hash,
            reason,
        } if hash == payment_hash => Seen::Aside(reason),
        WalletEvent::InvoiceExpired { payment_hash: hash } if hash == payment_hash => {
            Seen::Final(InvoiceEnd::Expired)
        }
        WalletEvent::PaymentReceived { payment_hash: hash } if hash == payment_hash => Seen::Ending,
        WalletEvent::ChannelClosed { .. }
        | WalletEvent::FailedBack { .. }
        | WalletEvent::InvoiceExpired { .. }
        | WalletEvent::OnchainPaymentBumpFailed { .. }
        | WalletEvent::OnchainPaymentConfirmed { .. }
        | WalletEvent::OnchainPaymentConfirming { .. }
        | WalletEvent::OnchainPaymentConflicted { .. }
        | WalletEvent::OnchainPaymentFailed { .. }
        | WalletEvent::OnchainReceived { .. }
        | WalletEvent::PaymentFailed { .. }
        | WalletEvent::PaymentReceived { .. }
        | WalletEvent::PaymentSucceeded { .. }
        | WalletEvent::SpliceInConfirmed { .. }
        | WalletEvent::SpliceInFailed { .. }
        | WalletEvent::SpliceInHeld { .. }
        | WalletEvent::SpliceInStarted { .. } => Seen::Other,
    }
}

fn seen_send(event: WalletEvent, payment_hash: PaymentHash) -> Seen<Infallible, SendEnd> {
    match event {
        WalletEvent::PaymentFailed {
            payment_hash: hash, ..
        }
        | WalletEvent::PaymentSucceeded { payment_hash: hash }
            if hash == payment_hash =>
        {
            Seen::Ending
        }
        WalletEvent::ChannelClosed { .. }
        | WalletEvent::FailedBack { .. }
        | WalletEvent::InvoiceExpired { .. }
        | WalletEvent::OnchainPaymentBumpFailed { .. }
        | WalletEvent::OnchainPaymentConfirmed { .. }
        | WalletEvent::OnchainPaymentConfirming { .. }
        | WalletEvent::OnchainPaymentConflicted { .. }
        | WalletEvent::OnchainPaymentFailed { .. }
        | WalletEvent::OnchainReceived { .. }
        | WalletEvent::PaymentFailed { .. }
        | WalletEvent::PaymentReceived { .. }
        | WalletEvent::PaymentSucceeded { .. }
        | WalletEvent::SpliceInConfirmed { .. }
        | WalletEvent::SpliceInFailed { .. }
        | WalletEvent::SpliceInHeld { .. }
        | WalletEvent::SpliceInStarted { .. } => Seen::Other,
    }
}

/// How an invoice ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum InvoiceEnd {
    Expired,
    Paid(Paid),
}

fn invoice_end(state: InvoiceState) -> Option<InvoiceEnd> {
    match state {
        InvoiceState::Expired => Some(InvoiceEnd::Expired),
        InvoiceState::Open { .. } => None,
        InvoiceState::Paid(paid) => Some(InvoiceEnd::Paid(paid)),
    }
}

/// How a send ended; one tried again after a failure reads as pending, and is followed on.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SendEnd {
    Failed { reason: Option<Reason> },
    Succeeded { fee: Option<Msat> },
}

fn send_end(state: SendState) -> Option<SendEnd> {
    match state {
        SendState::Failed { reason } => Some(SendEnd::Failed { reason }),
        SendState::Pending => None,
        SendState::Succeeded { fee } => Some(SendEnd::Succeeded { fee }),
    }
}

#[derive(Debug, thiserror::Error)]
pub enum FollowError {
    #[error("following payment {payment_hash}")]
    Ended {
        payment_hash: PaymentHash,
        #[source]
        source: EventsEnded,
    },
    #[error(transparent)]
    Invoice(InvoiceError),
    #[error("the wallet made no invoice for payment {payment_hash}")]
    NoInvoice { payment_hash: PaymentHash },
    #[error("the wallet made no send for payment {payment_hash}")]
    NoSend { payment_hash: PaymentHash },
    #[error(transparent)]
    Payment(PayError),
}

impl FollowError {
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::Ended { source, .. } => source.kind(),
            Self::Invoice(error) => error.kind(),
            Self::NoInvoice { .. } | Self::NoSend { .. } => ErrorKind::Rule,
            Self::Payment(error) => error.kind(),
        }
    }
}

/// How an on-chain send settled past negotiation.
///
/// Returned by [`Wallet::follow_onchain`] once the send has signed or failed (never while
/// negotiating).
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum OnchainSendEnd {
    Failed {
        payment: Box<OnchainPayment>,
        reason: OnchainSendFailure,
    },
    Signed {
        payment: Box<OnchainPayment>,
        signed: SignedSend<Txid>,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum FollowOnchainError {
    #[error("following on-chain send {id}")]
    Ended {
        id: OnchainSendId,
        #[source]
        source: EventsEnded,
    },
    #[error("the wallet made no on-chain send with id {id}")]
    NoSend { id: OnchainSendId },
    #[error(transparent)]
    Send(#[from] Box<OnchainSendError>),
}

impl FollowOnchainError {
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::Ended { source, .. } => source.kind(),
            Self::NoSend { .. } => ErrorKind::Rule,
            Self::Send(error) => error.kind(),
        }
    }
}

/// How following a fee bump ended.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BumpEnd {
    Bumped(Box<OnchainPayment>),
    BumpFailed {
        payment: Box<OnchainPayment>,
        reason: OnchainSendFailure,
    },
    Confirmed(Box<OnchainPayment>),
    Conflicted(Box<OnchainPayment>),
    Failed(Box<OnchainPayment>),
    Negotiating(Box<OnchainPayment>),
}

#[derive(Debug, thiserror::Error)]
pub enum FollowBumpError {
    #[error("following fee bump on send {id}")]
    Ended {
        id: OnchainSendId,
        #[source]
        source: EventsEnded,
    },
    #[error(
        "events lagged while following fee bump on send {id} (txid {baseline_txid} still confirming)"
    )]
    Lagged {
        id: OnchainSendId,
        baseline_txid: Txid,
    },
    #[error(
        "the wallet made no on-chain send with id {id} after fee bump failed ({})",
        .reason.code()
    )]
    MissingAfterBumpFailed {
        id: OnchainSendId,
        reason: OnchainSendFailure,
    },
    #[error("no splice fee bump is in progress on send {id} (txid {txid} still confirming)")]
    NoBumpInProgress { id: OnchainSendId, txid: Txid },
    #[error("the wallet made no on-chain send with id {id}")]
    NoSend { id: OnchainSendId },
    #[error("reading on-chain send {id} after fee bump failed ({})", .reason.code())]
    ReadAfterBumpFailed {
        id: OnchainSendId,
        reason: OnchainSendFailure,
        #[source]
        source: Box<OnchainSendError>,
    },
    #[error(transparent)]
    Send(#[from] Box<OnchainSendError>),
}

impl FollowBumpError {
    pub fn kind(&self) -> ErrorKind {
        match self {
            Self::Ended { source, .. } => source.kind(),
            Self::Lagged { .. } => ErrorKind::Transient,
            Self::MissingAfterBumpFailed { .. } | Self::NoSend { .. } => ErrorKind::Rule,
            Self::NoBumpInProgress { .. } => ErrorKind::State,
            Self::ReadAfterBumpFailed { source, .. } => source.kind(),
            Self::Send(error) => error.kind(),
        }
    }
}

type BoxedOnchainRead = Result<Option<Box<OnchainPayment>>, Box<OnchainSendError>>;

#[inline(never)]
fn read_onchain_boxed(
    wallet: &Wallet,
    id: OnchainSendId,
) -> Pin<Box<dyn Future<Output = BoxedOnchainRead> + Send + '_>> {
    // Keep `onchain_payment`'s future state and large result values off the follower's frame.
    let fut = Box::pin(wallet.onchain_payment(id));
    Box::pin(async move { fut.await.map(|opt| opt.map(Box::new)).map_err(Box::new) })
}

impl Wallet {
    /// Follows the invoice for `payment_hash` until it is paid or expires, passing each payment
    /// to it failed back while following to `aside`; the invoice stays open after one. One
    /// failed back among missed events is not passed on; the invoice's read names the latest.
    /// Dropping the future stops following.
    ///
    /// # Errors
    ///
    /// The wallet made no such invoice, it cannot be read, or the event loop ends first.
    pub async fn follow_invoice(
        &self,
        payment_hash: PaymentHash,
        aside: impl FnMut(FailedBack),
    ) -> Result<InvoiceEnd, FollowError> {
        // Subscribed before the read, so a change between the two is not missed.
        let events = self.subscribe();
        let read = move || async move {
            self.invoice(payment_hash)
                .await
                .map_err(FollowError::Invoice)?
                .ok_or(FollowError::NoInvoice { payment_hash })
                .map(|invoice| invoice_end(invoice.state()))
        };
        let ended = || self.events.ended();
        follow(events, payment_hash, read, seen_invoice, aside, ended).await
    }

    /// Follows the send for `payment_hash` until it succeeds or fails. A send the node refused
    /// as it began has no reason, and so does one first read between LDK Node marking it failed
    /// and the wallet recording why. Dropping the future stops following.
    ///
    /// # Errors
    ///
    /// The wallet made no such send, it cannot be read, or the event loop ends first.
    pub async fn follow_send(&self, payment_hash: PaymentHash) -> Result<SendEnd, FollowError> {
        let events = self.subscribe();
        let read = move || async move {
            self.payment(payment_hash)
                .await
                .map_err(FollowError::Payment)?
                .ok_or(FollowError::NoSend { payment_hash })
                .map(|payment| send_end(payment.state))
        };
        let ended = || self.events.ended();
        let aside = |never: Infallible| match never {};
        follow(events, payment_hash, read, seen_send, aside, ended).await
    }

    /// Follows on-chain send `id` until it signs or fails. Subscribes before the first read so no
    /// transition between the read and waiting is missed. Dropping the future stops following.
    ///
    /// When `repoll` is `Some(interval)`, wakes periodically to re-read while keeping the same
    /// event subscription alive.
    ///
    /// Fail-stop leaves a negotiating direct send unsettled and does not end the event loop; hosts
    /// installing a fail-stop handler must race followers against fail-stop. If a direct send
    /// signs but its record write fails (`SignedUnrecorded`), no `OnchainPaymentConfirming` event
    /// fires immediately; hosts that need bounded convergence pass `repoll: Some(...)`.
    ///
    /// # Errors
    ///
    /// The wallet made no send with `id`, reading it fails, or the event loop ends while it is
    /// still negotiating.
    pub fn follow_onchain(
        &self,
        id: OnchainSendId,
        repoll: Option<Duration>,
    ) -> Pin<Box<dyn Future<Output = Result<OnchainSendEnd, FollowOnchainError>> + Send + '_>> {
        // Subscribed before the read, so a change between the two is not missed.
        let events = self.subscribe();
        let read = move || read_onchain_boxed(self, id);
        let ended = || self.events.ended();
        Box::pin(follow_onchain_with(
            &self.runtime,
            events,
            id,
            repoll,
            read,
            ended,
        ))
    }

    /// Follows a fee bump after [`Wallet::bump_onchain`] returned `returned`.
    ///
    /// Precondition: the caller subscribed via [`Wallet::subscribe`] before calling
    /// [`Wallet::bump_onchain`] and passes that `events` subscription alongside the handover
    /// response `returned` and `prior_txid` (the confirming txid observed before calling
    /// `bump_onchain`).
    ///
    /// When `repoll` is `Some(interval)`, wakes periodically to re-read while keeping `events`
    /// alive to avoid a resubscription gap for live-only `OnchainPaymentBumpFailed` events
    /// (broadcast lag can still drop an event and is reported as [`FollowBumpError::Lagged`]).
    ///
    /// Fail-stop does not end the event loop; hosts installing a fail-stop handler must race
    /// followers against fail-stop.
    ///
    /// # Errors
    ///
    /// The send is missing (preserving any matching `BumpFailed` reason in
    /// [`FollowBumpError::MissingAfterBumpFailed`]), reading it fails (preserving any matching
    /// `BumpFailed` reason in [`FollowBumpError::ReadAfterBumpFailed`]), no splice bump is in
    /// progress after one read, events lagged without resolving the bump, or the event loop ended
    /// before resolution.
    pub fn follow_bump(
        &self,
        events: Subscription,
        returned: Box<OnchainPayment>,
        prior_txid: Txid,
        repoll: Option<Duration>,
    ) -> Pin<Box<dyn Future<Output = Result<BumpEnd, FollowBumpError>> + Send + '_>> {
        let id = returned.id;
        let read = move || read_onchain_boxed(self, id);
        let ended = || self.events.ended();
        Box::pin(follow_bump_with(
            &self.runtime,
            events,
            returned,
            prior_txid,
            repoll,
            read,
            ended,
        ))
    }
}

fn onchain_send_end(payment: Box<OnchainPayment>) -> Option<OnchainSendEnd> {
    match payment.state {
        OnchainSendState::Failed(reason) => Some(OnchainSendEnd::Failed { payment, reason }),
        OnchainSendState::Negotiating => None,
        OnchainSendState::Signed(signed) => Some(OnchainSendEnd::Signed { payment, signed }),
    }
}

fn is_onchain_send_event(event: WalletEvent, id: OnchainSendId) -> bool {
    match event {
        WalletEvent::OnchainPaymentBumpFailed { id: ev_id, .. }
        | WalletEvent::OnchainPaymentConfirmed { id: ev_id, .. }
        | WalletEvent::OnchainPaymentConfirming { id: ev_id, .. }
        | WalletEvent::OnchainPaymentConflicted { id: ev_id, .. }
        | WalletEvent::OnchainPaymentFailed { id: ev_id, .. } => ev_id == id,
        WalletEvent::ChannelClosed { .. }
        | WalletEvent::FailedBack { .. }
        | WalletEvent::InvoiceExpired { .. }
        | WalletEvent::OnchainReceived { .. }
        | WalletEvent::PaymentFailed { .. }
        | WalletEvent::PaymentReceived { .. }
        | WalletEvent::PaymentSucceeded { .. }
        | WalletEvent::SpliceInConfirmed { .. }
        | WalletEvent::SpliceInFailed { .. }
        | WalletEvent::SpliceInHeld { .. }
        | WalletEvent::SpliceInStarted { .. } => false,
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OnchainWake {
    Closed,
    Read,
}

async fn next_onchain_wake(
    runtime: &Handle,
    events: &mut Subscription,
    id: OnchainSendId,
    repoll: Option<Duration>,
) -> OnchainWake {
    let wait = async {
        loop {
            match events.next().await {
                Next::Ended => return OnchainWake::Closed,
                Next::Event(event) if is_onchain_send_event(event, id) => {
                    return OnchainWake::Read;
                }
                Next::Event(_) => {}
                Next::Lagged(_) => return OnchainWake::Read,
            }
        }
    };
    match repoll {
        None => wait.await,
        Some(interval) => {
            let waiting = {
                // The caller's task may be on no runtime, and a timer takes the current one's.
                let _entered = runtime.enter();
                tokio::time::timeout(interval, wait)
            };
            waiting.await.unwrap_or(OnchainWake::Read)
        }
    }
}

async fn read_onchain_end<R>(
    id: OnchainSendId,
    read: &impl Fn() -> R,
) -> Result<Option<OnchainSendEnd>, FollowOnchainError>
where
    R: Future<Output = BoxedOnchainRead>,
{
    let payment = read()
        .await
        .map_err(FollowOnchainError::Send)?
        .ok_or(FollowOnchainError::NoSend { id })?;
    Ok(onchain_send_end(payment))
}

async fn follow_onchain_with<R>(
    runtime: &Handle,
    mut events: Subscription,
    id: OnchainSendId,
    repoll: Option<Duration>,
    read: impl Fn() -> R,
    ended: impl Fn() -> Option<EventsEnded>,
) -> Result<OnchainSendEnd, FollowOnchainError>
where
    R: Future<Output = BoxedOnchainRead>,
{
    loop {
        if let Some(end) = read_onchain_end(id, &read).await? {
            return Ok(end);
        }
        if let Some(source) = ended() {
            loop {
                match next_onchain_wake(runtime, &mut events, id, None).await {
                    OnchainWake::Closed => break,
                    OnchainWake::Read => {
                        if let Some(end) = read_onchain_end(id, &read).await? {
                            return Ok(end);
                        }
                    }
                }
            }
            return read_onchain_end(id, &read)
                .await?
                .ok_or(FollowOnchainError::Ended { id, source });
        }
        if next_onchain_wake(runtime, &mut events, id, repoll).await == OnchainWake::Closed {
            if let Some(end) = read_onchain_end(id, &read).await? {
                return Ok(end);
            }
            if let Some(source) = ended() {
                return Err(FollowOnchainError::Ended { id, source });
            }
        }
    }
}

fn bump_end(
    payment: Box<OnchainPayment>,
    baseline_txid: Txid,
) -> Result<BumpEnd, (Box<OnchainPayment>, Txid)> {
    match payment.state {
        OnchainSendState::Failed(_) => Ok(BumpEnd::Failed(payment)),
        OnchainSendState::Negotiating => Ok(BumpEnd::Negotiating(payment)),
        OnchainSendState::Signed(SignedSend { state, version }) => match state {
            SignedState::Confirmed { .. } => Ok(BumpEnd::Confirmed(payment)),
            SignedState::Confirming => match check_confirming_bump(&baseline_txid, &version.txid) {
                BumpCheck::Bumped => Ok(BumpEnd::Bumped(payment)),
                BumpCheck::Wait => Err((payment, version.txid)),
            },
            SignedState::Conflicted => Ok(BumpEnd::Conflicted(payment)),
        },
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BumpWake {
    BumpFailed(OnchainSendFailure),
    Closed,
    Lagged,
    Read,
}

async fn next_bump_wake(
    runtime: &Handle,
    events: &mut Subscription,
    id: OnchainSendId,
    bump_id: BumpId,
    repoll: Option<Duration>,
) -> BumpWake {
    let wait = async {
        loop {
            match events.next().await {
                Next::Ended => return BumpWake::Closed,
                Next::Event(event) => match event {
                    WalletEvent::OnchainPaymentBumpFailed {
                        id: ev_id,
                        bump_id: ev_bump,
                        reason,
                    } if ev_id == id && ev_bump == bump_id => {
                        return BumpWake::BumpFailed(reason);
                    }
                    WalletEvent::OnchainPaymentConfirmed { id: ev_id, .. }
                    | WalletEvent::OnchainPaymentConfirming { id: ev_id, .. }
                    | WalletEvent::OnchainPaymentConflicted { id: ev_id, .. }
                    | WalletEvent::OnchainPaymentFailed { id: ev_id, .. }
                        if ev_id == id =>
                    {
                        return BumpWake::Read;
                    }
                    WalletEvent::ChannelClosed { .. }
                    | WalletEvent::FailedBack { .. }
                    | WalletEvent::InvoiceExpired { .. }
                    | WalletEvent::OnchainPaymentBumpFailed { .. }
                    | WalletEvent::OnchainPaymentConfirmed { .. }
                    | WalletEvent::OnchainPaymentConfirming { .. }
                    | WalletEvent::OnchainPaymentConflicted { .. }
                    | WalletEvent::OnchainPaymentFailed { .. }
                    | WalletEvent::OnchainReceived { .. }
                    | WalletEvent::PaymentFailed { .. }
                    | WalletEvent::PaymentReceived { .. }
                    | WalletEvent::PaymentSucceeded { .. }
                    | WalletEvent::SpliceInConfirmed { .. }
                    | WalletEvent::SpliceInFailed { .. }
                    | WalletEvent::SpliceInHeld { .. }
                    | WalletEvent::SpliceInStarted { .. } => {}
                },
                Next::Lagged(_) => return BumpWake::Lagged,
            }
        }
    };
    match repoll {
        None => wait.await,
        Some(interval) => {
            let waiting = {
                // The caller's task may be on no runtime, and a timer takes the current one's.
                let _entered = runtime.enter();
                tokio::time::timeout(interval, wait)
            };
            waiting.await.unwrap_or(BumpWake::Read)
        }
    }
}

async fn read_bump_end<R>(
    id: OnchainSendId,
    baseline_txid: Txid,
    read: &impl Fn() -> R,
) -> Result<Option<BumpEnd>, FollowBumpError>
where
    R: Future<Output = BoxedOnchainRead>,
{
    let payment = read()
        .await
        .map_err(FollowBumpError::Send)?
        .ok_or(FollowBumpError::NoSend { id })?;
    Ok(bump_end(payment, baseline_txid).ok())
}

async fn handle_bump_failed<R>(
    id: OnchainSendId,
    baseline_txid: Txid,
    reason: OnchainSendFailure,
    read: &impl Fn() -> R,
) -> Result<BumpEnd, FollowBumpError>
where
    R: Future<Output = BoxedOnchainRead>,
{
    let payment = read()
        .await
        .map_err(|source| FollowBumpError::ReadAfterBumpFailed { id, reason, source })?
        .ok_or(FollowBumpError::MissingAfterBumpFailed { id, reason })?;
    Ok(match bump_end(payment, baseline_txid) {
        Ok(end) => end,
        Err((payment, _)) => BumpEnd::BumpFailed { payment, reason },
    })
}

async fn follow_bump_with<R>(
    runtime: &Handle,
    mut events: Subscription,
    returned: Box<OnchainPayment>,
    prior_txid: Txid,
    repoll: Option<Duration>,
    read: impl Fn() -> R,
    ended: impl Fn() -> Option<EventsEnded>,
) -> Result<BumpEnd, FollowBumpError>
where
    R: Future<Output = BoxedOnchainRead>,
{
    let id = returned.id;
    let bump_id = returned.bump_id;
    let returned_confirming = match returned.state {
        OnchainSendState::Signed(SignedSend {
            state: SignedState::Confirming,
            version,
        }) => Some(version.txid),
        OnchainSendState::Failed(_)
        | OnchainSendState::Negotiating
        | OnchainSendState::Signed(SignedSend {
            state: SignedState::Confirmed { .. } | SignedState::Conflicted,
            ..
        }) => None,
    };
    let baseline_txid = bump_baseline_txid(
        returned_confirming.as_ref(),
        bump_id.is_some(),
        Some(&prior_txid),
    )
    .copied()
    .unwrap_or(prior_txid);
    if let Ok(end) = bump_end(returned, baseline_txid) {
        return Ok(end);
    }
    let Some(bump_id) = bump_id else {
        let payment = read()
            .await
            .map_err(FollowBumpError::Send)?
            .ok_or(FollowBumpError::NoSend { id })?;
        return match bump_end(payment, baseline_txid) {
            Ok(end) => Ok(end),
            Err((_, txid)) => Err(FollowBumpError::NoBumpInProgress { id, txid }),
        };
    };
    loop {
        if let Some(end) = read_bump_end(id, baseline_txid, &read).await? {
            return Ok(end);
        }
        if let Some(source) = ended() {
            loop {
                match next_bump_wake(runtime, &mut events, id, bump_id, None).await {
                    BumpWake::BumpFailed(reason) => {
                        return handle_bump_failed(id, baseline_txid, reason, &read).await;
                    }
                    BumpWake::Closed => break,
                    BumpWake::Lagged => {
                        return read_bump_end(id, baseline_txid, &read)
                            .await?
                            .ok_or(FollowBumpError::Lagged { id, baseline_txid });
                    }
                    BumpWake::Read => {
                        if let Some(end) = read_bump_end(id, baseline_txid, &read).await? {
                            return Ok(end);
                        }
                    }
                }
            }
            return read_bump_end(id, baseline_txid, &read)
                .await?
                .ok_or(FollowBumpError::Ended { id, source });
        }
        match next_bump_wake(runtime, &mut events, id, bump_id, repoll).await {
            BumpWake::BumpFailed(reason) => {
                return handle_bump_failed(id, baseline_txid, reason, &read).await;
            }
            BumpWake::Closed => {
                if let Some(end) = read_bump_end(id, baseline_txid, &read).await? {
                    return Ok(end);
                }
                if let Some(source) = ended() {
                    return Err(FollowBumpError::Ended { id, source });
                }
            }
            BumpWake::Lagged => {
                return read_bump_end(id, baseline_txid, &read)
                    .await?
                    .ok_or(FollowBumpError::Lagged { id, baseline_txid });
            }
            BumpWake::Read => {}
        }
    }
}

/// Once `ended` names why the loop ended, reads after each event that may have ended the
/// payment and after missed events, failing if it is open once no event follows. An event
/// that names the end gives it to a payment that read still finds open.
async fn follow<A, T: Copy, R>(
    mut events: Subscription,
    payment_hash: PaymentHash,
    read: impl Fn() -> R,
    seen: impl Fn(WalletEvent, PaymentHash) -> Seen<A, T>,
    mut aside: impl FnMut(A),
    ended: impl Fn() -> Option<EventsEnded>,
) -> Result<T, FollowError>
where
    R: Future<Output = Result<Option<T>, FollowError>>,
{
    loop {
        if let Some(end) = read().await? {
            return Ok(end);
        }
        if let Some(source) = ended() {
            loop {
                match until_read(&mut events, payment_hash, &seen, &mut aside).await {
                    Woke::Closed => break,
                    Woke::Final(end) => return Ok(read().await?.unwrap_or(end)),
                    Woke::MayHaveEnded => {
                        if let Some(end) = read().await? {
                            return Ok(end);
                        }
                    }
                }
            }
            return read().await?.ok_or(FollowError::Ended {
                payment_hash,
                source,
            });
        }
        match until_read(&mut events, payment_hash, &seen, &mut aside).await {
            Woke::Closed | Woke::MayHaveEnded => {}
            Woke::Final(end) => return Ok(read().await?.unwrap_or(end)),
        }
    }
}

/// Why a follower stopped waiting on its events.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Woke<T> {
    Closed,
    /// An event ended the payment as this, unless a read finds another end.
    Final(T),
    /// An event may have ended the payment, or some were missed.
    MayHaveEnded,
}

/// Waits on `events` until one may have ended `payment_hash`, some were missed, or none follow.
async fn until_read<A, T>(
    events: &mut Subscription,
    payment_hash: PaymentHash,
    seen: impl Fn(WalletEvent, PaymentHash) -> Seen<A, T>,
    mut aside: impl FnMut(A),
) -> Woke<T> {
    loop {
        match events.next().await {
            Next::Ended => return Woke::Closed,
            Next::Event(event) => match seen(event, payment_hash) {
                Seen::Aside(found) => aside(found),
                Seen::Ending => return Woke::MayHaveEnded,
                Seen::Final(end) => return Woke::Final(end),
                Seen::Other => {}
            },
            Next::Lagged(_) => return Woke::MayHaveEnded,
        }
    }
}

#[cfg(test)]
mod tests {
    use tender_ldk_engine::lightning::events::PaymentFailureReason;
    use tokio::sync::broadcast;

    use super::*;
    use crate::wait::Refusal;

    const HASH: PaymentHash = PaymentHash([1; 32]);
    const OTHER: PaymentHash = PaymentHash([2; 32]);

    fn every_event(payment_hash: PaymentHash) -> [WalletEvent; 15] {
        use tender_ldk_engine::bitcoin::Txid;
        use tender_ldk_engine::bitcoin::hashes::Hash as _;

        let txid = Txid::from_byte_array([0x11; 32]);
        let id = crate::OnchainSendId(payment_hash.0);
        [
            WalletEvent::ChannelClosed {
                channel_id: crate::ChannelId([0x22; 32]),
                closing_type: crate::ClosingType::LocalForce,
            },
            WalletEvent::FailedBack {
                payment_hash,
                reason: FailedBack::Refused(Refusal::Duplicate),
            },
            WalletEvent::InvoiceExpired { payment_hash },
            WalletEvent::OnchainPaymentConfirmed { id, txid },
            WalletEvent::OnchainPaymentConfirming { id, txid },
            WalletEvent::OnchainPaymentConflicted { id, txid },
            WalletEvent::OnchainPaymentFailed {
                id,
                reason: crate::OnchainSendFailure::PeerDisconnected,
            },
            WalletEvent::OnchainReceived {
                txid,
                status: crate::DepositConfirmation::Confirmed,
            },
            WalletEvent::PaymentFailed {
                payment_hash,
                reason: Reason::from_ldk(Some(PaymentFailureReason::RouteNotFound)),
            },
            WalletEvent::PaymentReceived { payment_hash },
            WalletEvent::PaymentSucceeded { payment_hash },
            WalletEvent::SpliceInConfirmed { txid },
            WalletEvent::SpliceInFailed {
                reason: crate::SpliceInFailure::Conflicted,
            },
            WalletEvent::SpliceInHeld {
                held: crate::HeldPart::FeeOverShare {
                    amount: Msat(600_000),
                    fee: Msat(221_000),
                    max_share: crate::MaxSpliceInFeeShare::default(),
                },
            },
            WalletEvent::SpliceInStarted { txid },
        ]
    }

    #[test]
    fn an_invoice_is_read_again_only_on_its_own_end_events() {
        let [
            channel_closed,
            failed_back,
            expired,
            onchain_confirmed,
            onchain_confirming,
            onchain_conflicted,
            onchain_failed,
            onchain_received,
            failed,
            received,
            succeeded,
            splice_confirmed,
            splice_failed,
            splice_held,
            splice_started,
        ] = every_event(HASH);
        assert_eq!(seen_invoice(channel_closed, HASH), Seen::Other);
        assert_eq!(
            seen_invoice(expired, HASH),
            Seen::Final(InvoiceEnd::Expired)
        );
        assert_eq!(seen_invoice(received, HASH), Seen::Ending);
        assert_eq!(seen_invoice(onchain_confirmed, HASH), Seen::Other);
        assert_eq!(seen_invoice(onchain_confirming, HASH), Seen::Other);
        assert_eq!(seen_invoice(onchain_conflicted, HASH), Seen::Other);
        assert_eq!(seen_invoice(onchain_failed, HASH), Seen::Other);
        assert_eq!(seen_invoice(onchain_received, HASH), Seen::Other);
        assert_eq!(seen_invoice(failed, HASH), Seen::Other);
        assert_eq!(seen_invoice(succeeded, HASH), Seen::Other);
        assert_eq!(seen_invoice(splice_confirmed, HASH), Seen::Other);
        assert_eq!(seen_invoice(splice_failed, HASH), Seen::Other);
        assert_eq!(seen_invoice(splice_held, HASH), Seen::Other);
        assert_eq!(seen_invoice(splice_started, HASH), Seen::Other);
        assert_eq!(
            seen_invoice(failed_back, HASH),
            Seen::Aside(FailedBack::Refused(Refusal::Duplicate))
        );
        assert!(
            every_event(OTHER)
                .into_iter()
                .all(|event| seen_invoice(event, HASH) == Seen::Other)
        );
    }

    #[test]
    fn a_send_is_read_again_only_on_its_own_end_events() {
        let [
            channel_closed,
            failed_back,
            expired,
            onchain_confirmed,
            onchain_confirming,
            onchain_conflicted,
            onchain_failed,
            onchain_received,
            failed,
            received,
            succeeded,
            splice_confirmed,
            splice_failed,
            splice_held,
            splice_started,
        ] = every_event(HASH);
        assert_eq!(seen_send(channel_closed, HASH), Seen::Other);
        assert_eq!(seen_send(failed, HASH), Seen::Ending);
        assert_eq!(seen_send(succeeded, HASH), Seen::Ending);
        assert_eq!(seen_send(failed_back, HASH), Seen::Other);
        assert_eq!(seen_send(expired, HASH), Seen::Other);
        assert_eq!(seen_send(onchain_confirmed, HASH), Seen::Other);
        assert_eq!(seen_send(onchain_confirming, HASH), Seen::Other);
        assert_eq!(seen_send(onchain_conflicted, HASH), Seen::Other);
        assert_eq!(seen_send(onchain_failed, HASH), Seen::Other);
        assert_eq!(seen_send(onchain_received, HASH), Seen::Other);
        assert_eq!(seen_send(received, HASH), Seen::Other);
        assert_eq!(seen_send(splice_confirmed, HASH), Seen::Other);
        assert_eq!(seen_send(splice_failed, HASH), Seen::Other);
        assert_eq!(seen_send(splice_held, HASH), Seen::Other);
        assert_eq!(seen_send(splice_started, HASH), Seen::Other);
        assert!(
            every_event(OTHER)
                .into_iter()
                .all(|event| seen_send(event, HASH) == Seen::Other)
        );
    }

    #[test]
    fn only_a_read_that_is_not_open_or_pending_ends_a_follow() {
        let paid = Paid {
            received: Msat(1_000),
            withheld: Msat(0),
        };
        assert_eq!(invoice_end(InvoiceState::Open { failure: None }), None);
        assert_eq!(
            invoice_end(InvoiceState::Expired),
            Some(InvoiceEnd::Expired)
        );
        assert_eq!(
            invoice_end(InvoiceState::Paid(paid)),
            Some(InvoiceEnd::Paid(paid))
        );
        assert_eq!(send_end(SendState::Pending), None);
        let reason = Some(Reason::from_ldk(Some(PaymentFailureReason::RouteNotFound)));
        assert_eq!(
            send_end(SendState::Failed { reason }),
            Some(SendEnd::Failed { reason })
        );
        assert_eq!(
            send_end(SendState::Succeeded { fee: Some(Msat(1)) }),
            Some(SendEnd::Succeeded { fee: Some(Msat(1)) })
        );
    }

    /// Never run: it compiles only while a follow's future is Send.
    #[expect(dead_code, reason = "a check at compile time")]
    fn a_follow_is_send(
        wallet: &Wallet,
        events: Subscription,
        returned: Box<OnchainPayment>,
        txid: Txid,
    ) {
        fn send<F: Send>(_: F) {}
        send(wallet.follow_invoice(HASH, |_| {}));
        send(wallet.follow_send(HASH));
        send(wallet.follow_onchain(OnchainSendId(HASH.0), Some(Duration::from_secs(3))));
        send(wallet.follow_bump(events, returned, txid, Some(Duration::from_secs(3))));
    }

    const PAID: Paid = Paid {
        received: Msat(1_000),
        withheld: Msat(0),
    };

    /// Follows `HASH` over `sent`, on a channel of `capacity`, and the loop's end, reads giving
    /// `reads` then open; with the number of reads and what it passed aside.
    fn follow_to_loop_end(
        capacity: usize,
        sent: &[WalletEvent],
        reads: &[Option<InvoiceEnd>],
    ) -> (Result<InvoiceEnd, FollowError>, usize, Vec<FailedBack>) {
        follow_past(0, capacity, sent, reads)
    }

    /// As `follow_to_loop_end`, with the loop still running the first `running` times asked.
    fn follow_past(
        running: usize,
        capacity: usize,
        sent: &[WalletEvent],
        reads: &[Option<InvoiceEnd>],
    ) -> (Result<InvoiceEnd, FollowError>, usize, Vec<FailedBack>) {
        let (sender, template) = broadcast::channel(capacity);
        for &event in sent {
            sender.send(event).unwrap();
        }
        drop(sender);
        let count = std::cell::Cell::new(0);
        let read = || {
            let read = reads.get(count.get()).copied().flatten();
            count.set(count.get() + 1);
            std::future::ready(Ok(read))
        };
        let mut asides = Vec::new();
        let asked = std::cell::Cell::new(0);
        let ended = || {
            let before = asked.replace(asked.get() + 1);
            (before >= running).then_some(EventsEnded::STOPPED)
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let followed = runtime.block_on(follow(
            Subscription::to(template),
            HASH,
            read,
            seen_invoice,
            |aside| asides.push(aside),
            ended,
        ));
        (followed, count.get(), asides)
    }

    #[test]
    fn a_payment_that_ends_as_the_loop_does_is_read_as_ended() {
        let received = WalletEvent::PaymentReceived { payment_hash: HASH };
        let (followed, reads, _) =
            follow_to_loop_end(16, &[received], &[None, Some(InvoiceEnd::Paid(PAID))]);
        assert_eq!(followed.unwrap(), InvoiceEnd::Paid(PAID));
        assert_eq!(reads, 2);
        let other = WalletEvent::PaymentReceived {
            payment_hash: OTHER,
        };
        let (followed, reads, _) =
            follow_to_loop_end(16, &[other], &[None, Some(InvoiceEnd::Expired)]);
        assert_eq!(followed.unwrap(), InvoiceEnd::Expired);
        assert_eq!(reads, 2);
    }

    #[test]
    fn an_invoice_read_open_after_its_expired_event_ends_as_expired() {
        let expired = WalletEvent::InvoiceExpired { payment_hash: HASH };
        for running in [0, 1] {
            let (followed, reads, _) = follow_past(running, 16, &[expired], &[]);
            assert_eq!(followed.unwrap(), InvoiceEnd::Expired);
            assert_eq!(reads, 2);
        }
    }

    #[test]
    fn an_invoice_read_paid_after_its_expired_event_ends_as_paid() {
        let expired = WalletEvent::InvoiceExpired { payment_hash: HASH };
        for running in [0, 1] {
            let (followed, reads, _) = follow_past(
                running,
                16,
                &[expired],
                &[None, Some(InvoiceEnd::Paid(PAID))],
            );
            assert_eq!(followed.unwrap(), InvoiceEnd::Paid(PAID));
            assert_eq!(reads, 2);
        }
    }

    #[test]
    fn another_invoices_expired_event_does_not_end_a_follow() {
        let expired = WalletEvent::InvoiceExpired {
            payment_hash: OTHER,
        };
        let (followed, reads, _) = follow_to_loop_end(16, &[expired], &[]);
        assert!(
            matches!(
                followed,
                Err(FollowError::Ended {
                    payment_hash: HASH,
                    ..
                })
            ),
            "{followed:?}"
        );
        assert_eq!(reads, 2);
    }

    #[test]
    fn a_payment_failed_back_after_one_that_ended_it_is_not_passed_aside() {
        let received = WalletEvent::PaymentReceived { payment_hash: HASH };
        let failed_back = WalletEvent::FailedBack {
            payment_hash: HASH,
            reason: FailedBack::Refused(Refusal::Duplicate),
        };
        let (followed, reads, asides) = follow_to_loop_end(
            16,
            &[received, failed_back],
            &[None, Some(InvoiceEnd::Paid(PAID))],
        );
        assert_eq!(followed.unwrap(), InvoiceEnd::Paid(PAID));
        assert_eq!(reads, 2);
        assert_eq!(asides, []);
    }

    #[test]
    fn a_payment_failed_back_after_missed_events_is_not_passed_aside_once_paid() {
        let received = WalletEvent::PaymentReceived { payment_hash: HASH };
        let failed_back = WalletEvent::FailedBack {
            payment_hash: HASH,
            reason: FailedBack::Refused(Refusal::Duplicate),
        };
        let (followed, reads, asides) = follow_to_loop_end(
            1,
            &[received, failed_back],
            &[None, Some(InvoiceEnd::Paid(PAID))],
        );
        assert_eq!(followed.unwrap(), InvoiceEnd::Paid(PAID));
        assert_eq!(reads, 2);
        assert_eq!(asides, []);
    }

    #[test]
    fn a_payment_still_open_once_the_loop_ends_fails_after_one_more_read() {
        let refused = FailedBack::Refused(Refusal::Duplicate);
        let failed_back = WalletEvent::FailedBack {
            payment_hash: HASH,
            reason: refused,
        };
        let (followed, reads, asides) = follow_to_loop_end(16, &[failed_back], &[]);
        let Err(FollowError::Ended {
            payment_hash: HASH,
            source,
        }) = followed
        else {
            panic!("{followed:?}");
        };
        assert!(std::error::Error::source(&source).is_none(), "{source:?}");
        assert_eq!(reads, 2);
        assert_eq!(asides, [refused]);
    }

    const SEND_ID: OnchainSendId = OnchainSendId([0xaa; 32]);
    const OTHER_SEND_ID: OnchainSendId = OnchainSendId([0xbb; 32]);

    fn test_txid(byte: u8) -> Txid {
        use tender_ldk_engine::bitcoin::hashes::Hash as _;
        Txid::from_byte_array([byte; 32])
    }

    fn test_payment(state: OnchainSendState, bump_id: Option<BumpId>) -> Box<OnchainPayment> {
        use tender_core::fee_rate::{FeeRate, ResolvedRate};
        use tender_core::onchain_send::Amount;
        use tender_ldk_engine::bitcoin::Address;
        use tender_ldk_engine::bitcoin::address::NetworkUnchecked;

        let address = "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080"
            .parse::<Address<NetworkUnchecked>>()
            .unwrap()
            .assume_checked();
        Box::new(OnchainPayment {
            id: SEND_ID,
            address,
            amount: Amount::All,
            built_amount: None,
            estimate: FeeRate::from_sat_per_kwu(500),
            rate: ResolvedRate::Estimate(FeeRate::from_sat_per_kwu(500)),
            state,
            bump_id,
        })
    }

    fn confirming_payment(txid: Txid, bump_id: Option<BumpId>) -> Box<OnchainPayment> {
        use tender_core::onchain_send::Version;
        test_payment(
            OnchainSendState::Signed(SignedSend {
                state: SignedState::Confirming,
                version: Version { txid, cost: None },
            }),
            bump_id,
        )
    }

    fn confirmed_payment(txid: Txid, bump_id: Option<BumpId>) -> Box<OnchainPayment> {
        use std::num::NonZeroU32;
        use tender_core::onchain_send::Version;
        test_payment(
            OnchainSendState::Signed(SignedSend {
                state: SignedState::Confirmed {
                    confirmations: NonZeroU32::MIN,
                },
                version: Version { txid, cost: None },
            }),
            bump_id,
        )
    }

    fn store_read_error() -> OnchainSendError {
        use crate::kv::{KvError, KvOperation};
        use crate::onchain_sends::SettleError;
        use crate::splice_out::OnchainSendReason;
        OnchainSendError::new(
            SEND_ID,
            OnchainSendReason::Unread(SettleError::Kv(KvError::Io {
                operation: Box::new(KvOperation::Read {
                    primary: "tender".to_string(),
                    secondary: "onchain_payments".to_string(),
                    key: SEND_ID.to_string(),
                }),
                source: std::io::Error::other("disk"),
            })),
        )
    }

    #[test]
    fn follow_onchain_performs_unconditional_final_read_when_closed_without_events() {
        let t1 = test_txid(1);
        for running in [0, 1] {
            let (sender, template) = broadcast::channel(16);
            drop(sender);
            let count = std::cell::Cell::new(0);
            let read = || {
                let n = count.replace(count.get() + 1);
                let res: BoxedOnchainRead = Ok(Some(if n == 0 {
                    test_payment(OnchainSendState::Negotiating, None)
                } else {
                    confirmed_payment(t1, None)
                }));
                std::future::ready(res)
            };
            let asked = std::cell::Cell::new(0);
            let ended = || {
                let before = asked.replace(asked.get() + 1);
                (before >= running).then_some(EventsEnded::STOPPED)
            };
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            let end = runtime
                .block_on(follow_onchain_with(
                    runtime.handle(),
                    Subscription::to(template),
                    SEND_ID,
                    None,
                    read,
                    ended,
                ))
                .unwrap();
            assert!(matches!(
                end,
                OnchainSendEnd::Signed { signed, .. }
                    if signed.version.txid == t1
                        && matches!(signed.state, SignedState::Confirmed { .. })
            ));
            assert_eq!(count.get(), 2);
        }
    }

    #[test]
    fn follow_onchain_repoll_rereads_and_preserves_subscription() {
        let t1 = test_txid(1);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (sender, rx) = broadcast::channel(16);
            let count = std::cell::Cell::new(0);
            let read = || {
                let n = count.replace(count.get() + 1);
                if n == 1 {
                    sender
                        .send(WalletEvent::OnchainPaymentFailed {
                            id: SEND_ID,
                            reason: OnchainSendFailure::PeerDisconnected,
                        })
                        .unwrap();
                }
                let payment = match n {
                    0 | 1 => test_payment(OnchainSendState::Negotiating, None),
                    _ => test_payment(
                        OnchainSendState::Failed(OnchainSendFailure::PeerDisconnected),
                        None,
                    ),
                };
                std::future::ready(Ok(Some(payment)))
            };
            let end = follow_onchain_with(
                runtime.handle(),
                Subscription::to(rx),
                SEND_ID,
                Some(Duration::from_millis(5)),
                read,
                || None,
            )
            .await
            .unwrap();
            assert!(matches!(
                end,
                OnchainSendEnd::Failed {
                    reason: OnchainSendFailure::PeerDisconnected,
                    ..
                }
            ));
            assert_eq!(count.get(), 3);

            let (_tx2, rx2) = broadcast::channel(16);
            let count2 = std::cell::Cell::new(0);
            let end2 = follow_onchain_with(
                runtime.handle(),
                Subscription::to(rx2),
                SEND_ID,
                Some(Duration::from_millis(5)),
                || {
                    let n = count2.replace(count2.get() + 1);
                    let payment = if n == 0 {
                        test_payment(OnchainSendState::Negotiating, None)
                    } else {
                        confirming_payment(t1, None)
                    };
                    std::future::ready(Ok(Some(payment)))
                },
                || None,
            )
            .await
            .unwrap();
            assert!(matches!(
                end2,
                OnchainSendEnd::Signed { signed, .. } if signed.version.txid == t1
            ));
            assert_eq!(count2.get(), 2);
        });
    }

    #[test]
    fn follow_bump_b2_baseline_prevents_earlier_round_from_masking_b2() {
        let t0 = test_txid(0);
        let t1 = test_txid(1);
        let t2 = test_txid(2);
        let b2 = BumpId(2);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();

        runtime.block_on(async {
            let (sender, rx) = broadcast::channel(16);
            sender
                .send(WalletEvent::OnchainPaymentBumpFailed {
                    id: SEND_ID,
                    bump_id: b2,
                    reason: OnchainSendFailure::CounterpartyAborted,
                })
                .unwrap();
            let returned = confirming_payment(t1, Some(b2));
            let reads = std::cell::Cell::new(0);
            let end = follow_bump_with(
                runtime.handle(),
                Subscription::to(rx),
                returned,
                t0,
                None,
                || {
                    reads.set(reads.get() + 1);
                    std::future::ready(Ok(Some(confirming_payment(t1, Some(b2)))))
                },
                || None,
            )
            .await
            .unwrap();
            assert!(matches!(
                end,
                BumpEnd::BumpFailed {
                    reason: OnchainSendFailure::CounterpartyAborted,
                    ..
                }
            ));
            assert_eq!(reads.get(), 2);
        });

        runtime.block_on(async {
            let (sender, rx) = broadcast::channel(16);
            sender
                .send(WalletEvent::OnchainPaymentConfirming {
                    id: SEND_ID,
                    txid: t2,
                })
                .unwrap();
            let returned = confirming_payment(t1, Some(b2));
            let reads = std::cell::Cell::new(0);
            let end = follow_bump_with(
                runtime.handle(),
                Subscription::to(rx),
                returned,
                t0,
                None,
                || {
                    let n = reads.replace(reads.get() + 1);
                    let payment = if n == 0 {
                        confirming_payment(t1, Some(b2))
                    } else {
                        confirming_payment(t2, Some(b2))
                    };
                    std::future::ready(Ok(Some(payment)))
                },
                || None,
            )
            .await
            .unwrap();
            assert!(matches!(
                end,
                BumpEnd::Bumped(payment)
                    if matches!(
                        payment.state,
                        OnchainSendState::Signed(SignedSend { version, .. }) if version.txid == t2
                    )
            ));
            assert_eq!(reads.get(), 2);
        });
    }

    #[test]
    fn follow_bump_performs_unconditional_final_read_when_closed_without_events() {
        let t1 = test_txid(1);
        let t2 = test_txid(2);
        let b2 = BumpId(2);
        for running in [0, 1] {
            let (sender, rx) = broadcast::channel(16);
            drop(sender);
            let reads = std::cell::Cell::new(0);
            let asked = std::cell::Cell::new(0);
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            let end = runtime
                .block_on(follow_bump_with(
                    runtime.handle(),
                    Subscription::to(rx),
                    confirming_payment(t1, Some(b2)),
                    t1,
                    None,
                    || {
                        let n = reads.replace(reads.get() + 1);
                        let payment = if n == 0 {
                            confirming_payment(t1, Some(b2))
                        } else {
                            confirming_payment(t2, Some(b2))
                        };
                        std::future::ready(Ok(Some(payment)))
                    },
                    || {
                        let before = asked.replace(asked.get() + 1);
                        (before >= running).then_some(EventsEnded::STOPPED)
                    },
                ))
                .unwrap();
            assert!(matches!(
                end,
                BumpEnd::Bumped(payment)
                    if matches!(
                        payment.state,
                        OnchainSendState::Signed(SignedSend { version, .. }) if version.txid == t2
                    )
            ));
            assert_eq!(reads.get(), 2);
        }
    }

    #[test]
    fn follow_bump_repoll_preserves_subscription_and_catches_live_bump_failed() {
        let t1 = test_txid(1);
        let b2 = BumpId(2);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (sender, rx) = broadcast::channel(16);
            let reads = std::cell::Cell::new(0);
            let end = follow_bump_with(
                runtime.handle(),
                Subscription::to(rx),
                confirming_payment(t1, Some(b2)),
                t1,
                Some(Duration::from_millis(5)),
                || {
                    let n = reads.replace(reads.get() + 1);
                    if n == 1 {
                        sender
                            .send(WalletEvent::OnchainPaymentBumpFailed {
                                id: SEND_ID,
                                bump_id: b2,
                                reason: OnchainSendFailure::FeeRateTooLow,
                            })
                            .unwrap();
                    }
                    std::future::ready(Ok(Some(confirming_payment(t1, Some(b2)))))
                },
                || None,
            )
            .await
            .unwrap();
            assert!(matches!(
                end,
                BumpEnd::BumpFailed {
                    reason: OnchainSendFailure::FeeRateTooLow,
                    ..
                }
            ));
            assert_eq!(reads.get(), 3);
        });
    }

    #[test]
    fn follow_bump_preserves_reason_and_source_on_read_error_after_bump_failed() {
        let t1 = test_txid(1);
        let b2 = BumpId(2);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        runtime.block_on(async {
            let (sender, rx) = broadcast::channel(16);
            sender
                .send(WalletEvent::OnchainPaymentBumpFailed {
                    id: SEND_ID,
                    bump_id: b2,
                    reason: OnchainSendFailure::PeerDisconnected,
                })
                .unwrap();
            let reads = std::cell::Cell::new(0);
            let err = follow_bump_with(
                runtime.handle(),
                Subscription::to(rx),
                confirming_payment(t1, Some(b2)),
                t1,
                None,
                || {
                    let n = reads.replace(reads.get() + 1);
                    std::future::ready(if n == 0 {
                        Ok(Some(confirming_payment(t1, Some(b2))))
                    } else {
                        Err(Box::new(store_read_error()))
                    })
                },
                || None,
            )
            .await
            .unwrap_err();
            assert!(matches!(
                err,
                FollowBumpError::ReadAfterBumpFailed {
                    id: SEND_ID,
                    reason: OnchainSendFailure::PeerDisconnected,
                    ..
                }
            ));
            assert_eq!(err.kind(), ErrorKind::Internal);
            assert!(std::error::Error::source(&err).is_some());
        });
    }

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "covers every follow_bump outcome branch"
    )]
    fn follow_bump_handles_wrong_id_superseded_lag_direct_and_immediate_states() {
        let t0 = test_txid(0);
        let t1 = test_txid(1);
        let t2 = test_txid(2);
        let b1 = BumpId(1);
        let b2 = BumpId(2);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();

        runtime.block_on(async {
            let (_tx, rx) = broadcast::channel(16);
            let reads = std::cell::Cell::new(0);
            let immediate = follow_bump_with(
                runtime.handle(),
                Subscription::to(rx),
                confirming_payment(t1, None),
                t0,
                None,
                || {
                    reads.set(reads.get() + 1);
                    std::future::ready(Ok(None))
                },
                || None,
            )
            .await
            .unwrap();
            assert!(matches!(immediate, BumpEnd::Bumped(_)));
            assert_eq!(reads.get(), 0);

            for (payment, label) in [
                (confirmed_payment(t0, Some(b2)), "confirmed"),
                (
                    test_payment(
                        OnchainSendState::Signed(SignedSend {
                            state: SignedState::Conflicted,
                            version: tender_core::onchain_send::Version {
                                txid: t0,
                                cost: None,
                            },
                        }),
                        Some(b2),
                    ),
                    "conflicted",
                ),
                (
                    test_payment(
                        OnchainSendState::Failed(OnchainSendFailure::Interrupted),
                        None,
                    ),
                    "failed",
                ),
                (
                    test_payment(OnchainSendState::Negotiating, None),
                    "negotiating",
                ),
            ] {
                let (_tx, rx) = broadcast::channel(16);
                let reads = std::cell::Cell::new(0);
                let end = follow_bump_with(
                    runtime.handle(),
                    Subscription::to(rx),
                    payment,
                    t0,
                    None,
                    || {
                        reads.set(reads.get() + 1);
                        std::future::ready(Ok(None))
                    },
                    || None,
                )
                .await
                .unwrap();
                assert_eq!(reads.get(), 0, "{label}");
                match label {
                    "confirmed" => assert!(matches!(end, BumpEnd::Confirmed(_))),
                    "conflicted" => assert!(matches!(end, BumpEnd::Conflicted(_))),
                    "failed" => assert!(matches!(end, BumpEnd::Failed(_))),
                    _ => assert!(matches!(end, BumpEnd::Negotiating(_))),
                }
            }

            let (_tx, rx) = broadcast::channel(16);
            let reads = std::cell::Cell::new(0);
            let err = follow_bump_with(
                runtime.handle(),
                Subscription::to(rx),
                confirming_payment(t0, None),
                t0,
                None,
                || {
                    reads.set(reads.get() + 1);
                    std::future::ready(Ok(Some(confirming_payment(t0, None))))
                },
                || None,
            )
            .await
            .unwrap_err();
            assert!(matches!(
                err,
                FollowBumpError::NoBumpInProgress {
                    id: SEND_ID,
                    txid,
                } if txid == t0
            ));
            assert_eq!(err.kind(), ErrorKind::State);
            assert_eq!(reads.get(), 1);

            let (sender, rx) = broadcast::channel(16);
            sender
                .send(WalletEvent::OnchainPaymentBumpFailed {
                    id: SEND_ID,
                    bump_id: b1,
                    reason: OnchainSendFailure::FeeRateTooLow,
                })
                .unwrap();
            sender
                .send(WalletEvent::OnchainPaymentBumpFailed {
                    id: OTHER_SEND_ID,
                    bump_id: b2,
                    reason: OnchainSendFailure::FeeRateTooLow,
                })
                .unwrap();
            sender
                .send(WalletEvent::OnchainPaymentBumpFailed {
                    id: SEND_ID,
                    bump_id: b2,
                    reason: OnchainSendFailure::ChannelClosing,
                })
                .unwrap();
            let end = follow_bump_with(
                runtime.handle(),
                Subscription::to(rx),
                confirming_payment(t1, Some(b2)),
                t1,
                None,
                || std::future::ready(Ok(Some(confirming_payment(t1, Some(b2))))),
                || None,
            )
            .await
            .unwrap();
            assert!(matches!(
                end,
                BumpEnd::BumpFailed {
                    reason: OnchainSendFailure::ChannelClosing,
                    ..
                }
            ));

            for (resolved, expect_bumped) in [
                (confirming_payment(t2, Some(b2)), true),
                (confirmed_payment(t1, Some(b2)), false),
            ] {
                let (sender, rx) = broadcast::channel(16);
                sender
                    .send(WalletEvent::OnchainPaymentBumpFailed {
                        id: SEND_ID,
                        bump_id: b2,
                        reason: OnchainSendFailure::PeerDisconnected,
                    })
                    .unwrap();
                let reads = std::cell::Cell::new(0);
                let end = follow_bump_with(
                    runtime.handle(),
                    Subscription::to(rx),
                    confirming_payment(t1, Some(b2)),
                    t1,
                    None,
                    || {
                        let n = reads.replace(reads.get() + 1);
                        std::future::ready(Ok(Some(if n == 0 {
                            confirming_payment(t1, Some(b2))
                        } else {
                            resolved.clone()
                        })))
                    },
                    || None,
                )
                .await
                .unwrap();
                if expect_bumped {
                    assert!(matches!(end, BumpEnd::Bumped(_)));
                } else {
                    assert!(matches!(end, BumpEnd::Confirmed(_)));
                }
            }

            let (sender, rx) = broadcast::channel(1);
            sender
                .send(WalletEvent::OnchainPaymentConfirming {
                    id: OTHER_SEND_ID,
                    txid: t0,
                })
                .unwrap();
            sender
                .send(WalletEvent::OnchainPaymentConfirming {
                    id: OTHER_SEND_ID,
                    txid: t1,
                })
                .unwrap();
            let reads = std::cell::Cell::new(0);
            let lagged_ok = follow_bump_with(
                runtime.handle(),
                Subscription::to(rx),
                confirming_payment(t1, Some(b2)),
                t1,
                None,
                || {
                    let n = reads.replace(reads.get() + 1);
                    std::future::ready(Ok(Some(if n == 0 {
                        confirming_payment(t1, Some(b2))
                    } else {
                        confirming_payment(t2, Some(b2))
                    })))
                },
                || None,
            )
            .await
            .unwrap();
            assert!(matches!(lagged_ok, BumpEnd::Bumped(_)));

            let (sender, rx) = broadcast::channel(1);
            sender
                .send(WalletEvent::OnchainPaymentConfirming {
                    id: OTHER_SEND_ID,
                    txid: t0,
                })
                .unwrap();
            sender
                .send(WalletEvent::OnchainPaymentConfirming {
                    id: OTHER_SEND_ID,
                    txid: t1,
                })
                .unwrap();
            let lagged_err = follow_bump_with(
                runtime.handle(),
                Subscription::to(rx),
                confirming_payment(t1, Some(b2)),
                t1,
                None,
                || std::future::ready(Ok(Some(confirming_payment(t1, Some(b2))))),
                || None,
            )
            .await
            .unwrap_err();
            assert!(matches!(
                lagged_err,
                FollowBumpError::Lagged {
                    id: SEND_ID,
                    baseline_txid,
                } if baseline_txid == t1
            ));
            assert_eq!(lagged_err.kind(), ErrorKind::Transient);
        });
    }

    fn block_on_off_runtime<F: Future>(future: F) -> F::Output {
        use std::sync::Arc;
        use std::task::{Context, Poll, Wake, Waker};
        use std::thread::{self, Thread};

        struct ThreadWake(Thread);
        impl Wake for ThreadWake {
            fn wake(self: Arc<Self>) {
                self.0.unpark();
            }
        }

        let waker = Waker::from(Arc::new(ThreadWake(thread::current())));
        let mut cx = Context::from_waker(&waker);
        let mut future = std::pin::pin!(future);
        loop {
            match future.as_mut().poll(&mut cx) {
                Poll::Ready(out) => return out,
                Poll::Pending => thread::park(),
            }
        }
    }

    #[test]
    fn follow_onchain_and_bump_repoll_work_when_polled_off_tokio_runtime() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_time()
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        let t1 = test_txid(1);
        let t2 = test_txid(2);
        let b2 = BumpId(2);

        std::thread::spawn(move || {
            assert!(tokio::runtime::Handle::try_current().is_err());

            let (_tx1, rx1) = broadcast::channel(16);
            let reads1 = std::cell::Cell::new(0);
            let onchain_end = block_on_off_runtime(follow_onchain_with(
                &handle,
                Subscription::to(rx1),
                SEND_ID,
                Some(Duration::from_millis(5)),
                || {
                    let n = reads1.replace(reads1.get() + 1);
                    let payment = if n == 0 {
                        test_payment(OnchainSendState::Negotiating, None)
                    } else {
                        confirming_payment(t1, None)
                    };
                    std::future::ready(Ok(Some(payment)))
                },
                || None,
            ))
            .unwrap();
            assert!(matches!(
                onchain_end,
                OnchainSendEnd::Signed { signed, .. } if signed.version.txid == t1
            ));
            assert_eq!(reads1.get(), 2);

            let (_tx2, rx2) = broadcast::channel(16);
            let reads2 = std::cell::Cell::new(0);
            let bump_end_out = block_on_off_runtime(follow_bump_with(
                &handle,
                Subscription::to(rx2),
                confirming_payment(t1, Some(b2)),
                t1,
                Some(Duration::from_millis(5)),
                || {
                    let n = reads2.replace(reads2.get() + 1);
                    let payment = if n == 0 {
                        confirming_payment(t1, Some(b2))
                    } else {
                        confirming_payment(t2, Some(b2))
                    };
                    std::future::ready(Ok(Some(payment)))
                },
                || None,
            ))
            .unwrap();
            assert!(matches!(
                bump_end_out,
                BumpEnd::Bumped(payment)
                    if matches!(
                        payment.state,
                        OnchainSendState::Signed(SignedSend { version, .. }) if version.txid == t2
                    )
            ));
            assert_eq!(reads2.get(), 2);
        })
        .join()
        .unwrap();
    }

    #[test]
    fn follow_onchain_reports_ended_no_send_send_error_and_wakes_on_lag() {
        let t1 = test_txid(1);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();

        for running in [0, 1] {
            let (sender, rx) = broadcast::channel(16);
            drop(sender);
            let reads = std::cell::Cell::new(0);
            let asked = std::cell::Cell::new(0);
            let err = runtime
                .block_on(follow_onchain_with(
                    runtime.handle(),
                    Subscription::to(rx),
                    SEND_ID,
                    None,
                    || {
                        reads.set(reads.get() + 1);
                        std::future::ready(Ok(Some(test_payment(
                            OnchainSendState::Negotiating,
                            None,
                        ))))
                    },
                    || {
                        let before = asked.replace(asked.get() + 1);
                        (before >= running).then_some(EventsEnded::STOPPED)
                    },
                ))
                .unwrap_err();
            assert!(matches!(err, FollowOnchainError::Ended { id: SEND_ID, .. }));
            assert_eq!(err.kind(), ErrorKind::Transient);
            assert_eq!(reads.get(), 2);
        }

        runtime.block_on(async {
            let (_tx, rx) = broadcast::channel(16);
            let no_send = follow_onchain_with(
                runtime.handle(),
                Subscription::to(rx),
                SEND_ID,
                None,
                || std::future::ready(Ok(None)),
                || None,
            )
            .await
            .unwrap_err();
            assert!(matches!(
                no_send,
                FollowOnchainError::NoSend { id: SEND_ID }
            ));
            assert_eq!(no_send.kind(), ErrorKind::Rule);

            let (_tx, rx) = broadcast::channel(16);
            let read_err = follow_onchain_with(
                runtime.handle(),
                Subscription::to(rx),
                SEND_ID,
                None,
                || std::future::ready(Err(Box::new(store_read_error()))),
                || None,
            )
            .await
            .unwrap_err();
            assert!(matches!(read_err, FollowOnchainError::Send(_)));
            assert_eq!(read_err.kind(), ErrorKind::Internal);

            let (sender, rx) = broadcast::channel(1);
            sender
                .send(WalletEvent::OnchainPaymentConfirming {
                    id: OTHER_SEND_ID,
                    txid: t1,
                })
                .unwrap();
            sender
                .send(WalletEvent::OnchainPaymentConfirming {
                    id: OTHER_SEND_ID,
                    txid: t1,
                })
                .unwrap();
            let reads = std::cell::Cell::new(0);
            let lagged = follow_onchain_with(
                runtime.handle(),
                Subscription::to(rx),
                SEND_ID,
                None,
                || {
                    let n = reads.replace(reads.get() + 1);
                    let payment = if n == 0 {
                        test_payment(OnchainSendState::Negotiating, None)
                    } else {
                        confirming_payment(t1, None)
                    };
                    std::future::ready(Ok(Some(payment)))
                },
                || None,
            )
            .await
            .unwrap();
            assert!(matches!(
                lagged,
                OnchainSendEnd::Signed { signed, .. } if signed.version.txid == t1
            ));
            assert_eq!(reads.get(), 2);
        });
    }

    #[test]
    fn follow_bump_reports_ended_no_send_missing_after_failure_and_send_error() {
        let t1 = test_txid(1);
        let b2 = BumpId(2);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();

        for running in [0, 1] {
            let (sender, rx) = broadcast::channel(16);
            drop(sender);
            let reads = std::cell::Cell::new(0);
            let asked = std::cell::Cell::new(0);
            let err = runtime
                .block_on(follow_bump_with(
                    runtime.handle(),
                    Subscription::to(rx),
                    confirming_payment(t1, Some(b2)),
                    t1,
                    None,
                    || {
                        reads.set(reads.get() + 1);
                        std::future::ready(Ok(Some(confirming_payment(t1, Some(b2)))))
                    },
                    || {
                        let before = asked.replace(asked.get() + 1);
                        (before >= running).then_some(EventsEnded::STOPPED)
                    },
                ))
                .unwrap_err();
            assert!(matches!(err, FollowBumpError::Ended { id: SEND_ID, .. }));
            assert_eq!(err.kind(), ErrorKind::Transient);
            assert_eq!(reads.get(), 2);
        }

        runtime.block_on(async {
            for bump_id in [None, Some(b2)] {
                let (_tx, rx) = broadcast::channel(16);
                let no_send = follow_bump_with(
                    runtime.handle(),
                    Subscription::to(rx),
                    confirming_payment(t1, bump_id),
                    t1,
                    None,
                    || std::future::ready(Ok(None)),
                    || None,
                )
                .await
                .unwrap_err();
                assert!(matches!(no_send, FollowBumpError::NoSend { id: SEND_ID }));
                assert_eq!(no_send.kind(), ErrorKind::Rule);
            }

            let (_tx, rx) = broadcast::channel(16);
            let send_err = follow_bump_with(
                runtime.handle(),
                Subscription::to(rx),
                confirming_payment(t1, Some(b2)),
                t1,
                None,
                || std::future::ready(Err(Box::new(store_read_error()))),
                || None,
            )
            .await
            .unwrap_err();
            assert!(matches!(send_err, FollowBumpError::Send(_)));
            assert_eq!(send_err.kind(), ErrorKind::Internal);

            let (sender, rx) = broadcast::channel(16);
            sender
                .send(WalletEvent::OnchainPaymentBumpFailed {
                    id: SEND_ID,
                    bump_id: b2,
                    reason: OnchainSendFailure::PeerDisconnected,
                })
                .unwrap();
            let reads = std::cell::Cell::new(0);
            let missing = follow_bump_with(
                runtime.handle(),
                Subscription::to(rx),
                confirming_payment(t1, Some(b2)),
                t1,
                None,
                || {
                    let n = reads.replace(reads.get() + 1);
                    std::future::ready(if n == 0 {
                        Ok(Some(confirming_payment(t1, Some(b2))))
                    } else {
                        Ok(None)
                    })
                },
                || None,
            )
            .await
            .unwrap_err();
            assert!(matches!(
                missing,
                FollowBumpError::MissingAfterBumpFailed {
                    id: SEND_ID,
                    reason: OnchainSendFailure::PeerDisconnected,
                }
            ));
            assert!(missing.to_string().contains("peer_disconnected"));
            assert_eq!(missing.kind(), ErrorKind::Rule);
        });
    }
}
