//! Spec 01, Surfaces: the desktop CLI, a client of the daemon's API. It parses input, calls the
//! API and renders what comes back, and decides nothing.

mod client;
mod domain;

use std::borrow::Cow;
use std::convert::Infallible;
use std::error::Error;
use std::fmt::Display;
use std::io::{self, Write};
use std::num::NonZeroU32;
use std::path::PathBuf;
use std::process::ExitCode;
use std::str::FromStr;
use std::time::{Duration, SystemTime, SystemTimeError, UNIX_EPOCH};

use clap::{Parser, Subcommand};
use client::{Answer, Client, ClientError, EarlierOnchainSend, EarlierSend, Events};
use domain::{
    ActivityEntry, ActivityItem, ActivityKind, ActivityPage, BumpId, Channel, ChannelState,
    Checkpoint, Close, CloseAccepted, CloseMode, ClosingType, Commitments, CooperativeStage,
    Cursor, Failure, Forced, Funding, Hex32, Invoice, InvoiceItem, InvoicePage, InvoiceRequest,
    InvoiceState, ListedInvoice, LnurlInvoiceRequest, OnchainPayment, OnchainPaymentRequest,
    OnchainPaymentState, OnchainSendId, Payment, PaymentHash, PaymentRequest, PaymentState,
    Recovery, SendAmount, StreamEvent,
};
use tender_api::default_socket;
use tender_api::time::rfc3339;
use tender_core::amount::{Msat, Sat};
use tender_core::balance::{
    CloseFundingNeeded, DEFAULT_MAX_AGE_SECS, Freshness, MaxAge, PendingPart, SignedSplice,
    freshness,
};
use tender_core::closing::{ClosingHold, Unlocks};
use tender_core::fee_limit::MaxRoutingFee;
use tender_core::fee_rate::{FeePriority, SatPerKvb, SatPerVb};
use tender_core::invoice::Paid;
use tender_core::lnurl::LnurlTarget;
use tender_core::network::Network;
use tender_core::onchain_send::{
    BumpCheck, FeeSelection, NamedRate, bump_baseline_txid, check_confirming_bump,
};
use tender_core::report::causes;
use tender_core::scan::{Destination, Found, ScanError, destination as scan_destination};
use tender_web::admit::Port;
use tender_web::bridge::{self, Options, Terminal};
use tokio::signal::unix::{Signal, SignalKind, signal};

/// How often a follower tries a daemon that stopped.
const RETRY: Duration = Duration::from_secs(1);

/// The daemon's socket: `socket` if given, else `network`'s default under `runtime_dir`, the
/// value of `XDG_RUNTIME_DIR`.
fn socket_path(
    socket: Option<PathBuf>,
    network: Option<Network>,
    runtime_dir: Option<PathBuf>,
) -> Result<PathBuf, CliError> {
    match (socket, network, runtime_dir) {
        (Some(socket), _, _) => Ok(socket),
        (None, None, _) => Err(CliError::NoNetwork),
        (None, Some(_), None) => Err(CliError::NoSocket),
        (None, Some(network), Some(dir)) => Ok(dir.join(default_socket(network))),
    }
}

#[derive(Parser)]
#[command(about = "Tender: self-custodial Lightning, a client of one LSP, through tenderd")]
struct Cli {
    /// The daemon's API socket [default: `$XDG_RUNTIME_DIR/tender/<network>/tenderd.sock`]
    #[arg(long, env = "TENDER_SOCKET")]
    socket: Option<PathBuf>,
    /// The network of the daemon's wallet, regtest or signet, for the socket's default
    #[arg(long, env = "TENDER_NETWORK")]
    network: Option<Network>,
    #[command(subcommand)]
    command: Command,
}

/// Positional amount for `tender pay`: a millisatoshi integer or `all`.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PayAmount {
    All,
    Msat(Msat),
}

#[derive(Debug, Eq, PartialEq, thiserror::Error)]
#[error("invalid amount {text:?}: expected a millisatoshi integer or `all`")]
struct InvalidPayAmount {
    text: String,
}

impl FromStr for PayAmount {
    type Err = InvalidPayAmount;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text == "all" {
            return Ok(Self::All);
        }
        text.parse::<u64>()
            .map(|msat| Self::Msat(Msat(msat)))
            .map_err(|_| InvalidPayAmount {
                text: text.to_string(),
            })
    }
}

#[derive(Subcommand)]
enum Command {
    /// Print one page of the activity feed, every change to the balance, newest first
    Activity {
        /// The `next cursor` of the page before the one to print
        #[arg(long, value_name = "TOKEN")]
        cursor: Option<Cursor>,
    },
    /// Print a new on-chain address
    Address,
    /// Print what the wallet can spend, and what is pending beside it
    Balance {
        /// The most age, in seconds, of the chain view behind the balance before it is warned of
        #[arg(
            long,
            env = "TENDER_MAX_BALANCE_AGE_SECS",
            default_value_t = DEFAULT_MAX_AGE_SECS
        )]
        max_age_secs: u64,
    },
    /// Fee-bump a confirming on-chain send to a higher fee rate
    Bump {
        /// The send's 64-character lowercase hex id
        id: OnchainSendId,
        /// Replacement fee rate, in sat/vB, such as 0.5 or 15
        #[arg(value_name = "SAT_PER_VB")]
        fee_rate: SatPerKvb,
    },
    /// Print the node's channels, one per line
    Channels,
    /// Close a channel, then follow it until it is closed
    ///
    /// A cooperative close needs the LSP online and returns the funds at once. A force-close
    /// does not, but timelocks them and needs confirmed on-chain coins to pay its fee.
    Close {
        /// The channel's ID [default: the only channel]
        #[arg(long, value_name = "ID")]
        channel: Option<Hex32>,
        /// Force-close without the LSP; needs --yes
        #[arg(long)]
        force: bool,
        /// Confirm a force-close
        #[arg(long)]
        yes: bool,
    },
    /// Print the node's ID
    Info,
    /// Print one page of invoices, newest first
    Invoices {
        /// The `next cursor` of the page before the one to print
        #[arg(long, value_name = "TOKEN")]
        cursor: Option<Cursor>,
    },
    /// Pay a BOLT11 invoice, a Lightning Address or LNURL, or an on-chain address, then follow
    /// the payment until it settles
    Pay {
        /// The invoice, address or LNURL as scanned or pasted: bare, behind `lightning:`, or (an
        /// invoice or on-chain address) in a BIP 321 `bitcoin:` URI, in lowercase or uppercase
        destination: String,
        /// The amount in millisatoshis, or `all` to send everything
        amount: Option<PayAmount>,
        /// The amount, in millisatoshis, for an invoice that names none (or an LNURL or on-chain
        /// address)
        #[arg(long)]
        amount_msat: Option<u64>,
        /// Send everything, over Lightning or on chain
        #[arg(long)]
        all: bool,
        /// The most to pay in routing fees, in millisatoshis [default: the daemon's, else 1% of
        /// the amount plus 50 sat]
        #[arg(long, env = "TENDER_MAX_ROUTING_FEE_MSAT")]
        max_routing_fee_msat: Option<u64>,
        /// How soon an on-chain send should confirm: low (about a day), medium (about an hour)
        /// or high (about 10 minutes), within the daemon's limit [default: medium]
        #[arg(long, value_name = "low|medium|high", conflicts_with = "fee_rate")]
        fee_priority: Option<FeePriority>,
        /// The on-chain fee rate, in sat/vB, such as 0.5 or 15
        #[arg(long, value_name = "SAT_PER_VB")]
        fee_rate: Option<SatPerKvb>,
        /// Allow a named `--fee-rate` below the medium estimate
        #[arg(long)]
        below_estimate: bool,
        /// Retry or follow an earlier on-chain send under this 64-character lowercase hex id
        #[arg(long)]
        id: Option<OnchainSendId>,
        /// Send under a new id even if another open send to the same address and amount may still
        /// confirm
        #[arg(long)]
        send_anyway: bool,
    },
    /// Print an invoice for an amount, then follow it until it is paid or expires
    Receive {
        /// The amount, in millisatoshis
        amount_msat: u64,
        #[arg(long, default_value = "")]
        description: String,
        /// How long the invoice stays payable, in seconds [default: the daemon's]
        #[arg(long)]
        expiry_secs: Option<u32>,
    },
    /// Sweep the funds of channels the LSP force-closed, from the seed alone
    ///
    /// For a wallet restored from its seed. It can take several minutes.
    Recover {
        /// The fee rate to sweep at, over any limit; also replaces a pending sweep
        /// [default: the node's estimate, within the on-chain send limit]
        #[arg(long, value_name = "SAT_PER_VB")]
        fee_rate: Option<SatPerVb>,
        /// Print what a sweep would do, and broadcast nothing
        #[arg(long)]
        dry_run: bool,
    },
    /// Serve a web page of the wallet on 127.0.0.1, printing its address and a code to enter there
    ///
    /// It serves until SIGINT or SIGTERM. Each code opens one session, once, within 60 s;
    /// Enter prints a new one. Run it in the foreground, or with stdin from /dev/null: in the
    /// background of an interactive shell it stops on its first read of the terminal.
    Web {
        /// The port to listen on; 0 lets the system pick one, and 80 is refused
        #[arg(long, default_value = "0")]
        port: Port,
        /// Let a session send from the wallet or close its channel; without it the bridge only
        /// reads and receives
        #[arg(long)]
        allow_send: bool,
    },
}

#[derive(Debug, thiserror::Error)]
enum CliError {
    #[error("give one of a positional amount, --amount-msat and --all")]
    AmountGivenTwice,
    #[error("--below-estimate requires --fee-rate")]
    BelowEstimateWithoutRate,
    #[error("fee bump of {path} failed: {failure}")]
    BumpFailed { path: String, failure: Failure },
    #[error("fee bump of {path} failed ({failure}), and reading the send then failed")]
    BumpFailedUnread {
        path: String,
        failure: Failure,
        #[source]
        source: Box<ClientError>,
    },
    #[error(
        "daemon connection lost while bumping {path} (still confirming {txid}); outcome unknown \
         — check the send or retry"
    )]
    BumpOutcomeUnknown {
        path: String,
        txid: String,
        #[source]
        source: Box<ClientError>,
    },
    #[error(
        "daemon connection lost while bumping {path} ({}), and reading the send then failed",
        causes(.post_error.as_ref())
    )]
    BumpOutcomeUnread {
        path: String,
        post_error: Box<ClientError>,
        #[source]
        source: Box<ClientError>,
    },
    #[error(
        "event stream failed while waiting for bump of {path}; outcome unknown — check the send \
         or retry"
    )]
    BumpStreamEnded {
        path: String,
        #[source]
        source: Box<ClientError>,
    },
    #[error(
        "event stream interrupted while waiting for bump of {path}; outcome unknown — check the \
         send or retry"
    )]
    BumpStreamInterrupted { path: String },
    #[error(
        "event stream failed while waiting for bump of {path} ({}), and reading the send then \
         failed",
        causes(.stream_error.as_ref())
    )]
    BumpStreamUnread {
        path: String,
        stream_error: Box<ClientError>,
        #[source]
        source: Box<ClientError>,
    },
    #[error("Ctrl-C before posting to {path}; nothing was asked of the daemon")]
    Cancelled { path: Cow<'static, str> },
    #[error("reading the clock to age the balance: it is before the Unix epoch")]
    ClockBeforeEpoch(#[source] SystemTimeError),
    #[error(
        "stopped following the close of channel {channel}; it goes on in tenderd. If the LSP \
         stays offline, run `tender close --force --yes`. `tender channels` may still list the \
         channel while the closing transaction confirms"
    )]
    CloseStopped { channel: Hex32 },
    #[error(
        "another open on-chain send {existing_id} to the same address and amount may still confirm \
         at {path}; pass --send-anyway to pay again"
    )]
    DuplicateOnchainSend {
        existing_id: OnchainSendId,
        path: String,
        #[source]
        refusal: Box<ClientError>,
    },
    #[error("reading OS entropy for the on-chain payment id")]
    Entropy(#[source] getrandom::Error),
    #[error("invoice {path} expired unpaid")]
    Expired { path: String },
    #[error("--force needs --yes: a force-close timelocks the funds")]
    ForceWithoutYes,
    #[error("Ctrl-C while posting {request} to {path}; whatever the daemon began goes on there")]
    Interrupted {
        path: Cow<'static, str>,
        request: String,
    },
    #[error("a Lightning Address or LNURL needs an amount in millisatoshis, or --all")]
    LnurlAmountMissing,
    #[error(
        "paying the service's invoice did not complete; to try again run `tender pay {invoice}`, \
         which pays it at most once, and not the address or LNURL, which asks for a new invoice"
    )]
    LnurlPayment {
        invoice: String,
        #[source]
        source: Box<dyn Error>,
    },
    #[error(
        "the service returned an invoice the wallet already sent to ({path}); nothing new was paid"
    )]
    LnurlReusedInvoice { path: String },
    #[error("the wallet has {count} channels; name one with --channel")]
    MultipleChannels { count: usize },
    #[error("there is no channel to close")]
    NoChannelToClose,
    #[error("the daemon gave no Location for the {what} it made")]
    NoLocation { what: &'static str },
    #[error("no --socket is given, nor the --network whose socket it defaults to")]
    NoNetwork,
    #[error("no --socket is given and XDG_RUNTIME_DIR, under which it defaults, is unset")]
    NoSocket,
    #[error("on-chain sends require an amount in millisatoshis, `all`, or a BIP 321 URI amount")]
    OnchainAmountMissing,
    #[error("on-chain payment {path} ({txid}) was conflicted by another confirmed transaction")]
    OnchainConflicted { path: String, txid: String },
    #[error("this id belongs to a different on-chain send at {path}; omit --id for a new send")]
    OnchainIdConflict {
        path: String,
        #[source]
        refusal: Box<ClientError>,
    },
    #[error(
        "on-chain options (--fee-rate, --fee-priority, --below-estimate, --id, --send-anyway) apply only to on-chain addresses"
    )]
    OnchainOptionForLightning,
    #[error("on-chain payment {path} failed: {failure}")]
    OnchainPaymentFailed { path: String, failure: Failure },
    #[error("printing {what}")]
    Output {
        what: String,
        #[source]
        source: io::Error,
    },
    #[error("payment {path} failed: {}", domain::because(.failure.as_ref()))]
    PaymentFailed {
        path: String,
        failure: Option<Failure>,
    },
    #[error("--max-routing-fee-msat applies only to Lightning payments")]
    RoutingFeeOnChain,
    #[error(
        "the text pays payment {pays} and also names payment {sent}, which the wallet already \
         sent to at {path}; nothing was sent"
    )]
    SentToAnother {
        pays: PaymentHash,
        sent: PaymentHash,
        path: String,
        #[source]
        refusal: Box<ClientError>,
    },
    #[error("stopped following {path}; it goes on in the daemon")]
    Stopped { path: String },
    #[error("the URI asks for {asked} ({asked_msat}), which differs from the given amount {given}")]
    UriAmountMismatch {
        asked: Sat,
        asked_msat: Msat,
        given: Msat,
    },
    #[error("the URI asks for {asked}, which conflicts with `all`")]
    UriAmountWithAll { asked: Sat },
    #[error("--yes confirms only a force-close; pass it with --force")]
    YesWithoutForce,
}

fn print(what: impl Into<String>, line: impl Display) -> Result<(), CliError> {
    let mut stdout = io::stdout();
    writeln!(stdout, "{line}")
        .and_then(|()| stdout.flush())
        .map_err(|source| CliError::Output {
            what: what.into(),
            source,
        })
}

/// Ctrl-C from now on, so none between two steps is missed; without it, Ctrl-C ends the CLI
/// at once.
fn interrupts() -> Option<Signal> {
    signal(SignalKind::interrupt())
        .inspect_err(|error| eprintln!("warning: Ctrl-C ends the CLI at once: {error}"))
        .ok()
}

/// SIGINT or SIGTERM, listened for from now on; one that cannot be listened for keeps its
/// default, which ends the CLI at once.
fn stops() -> impl Future<Output = ()> {
    let listen = |kind, name: &'static str| {
        signal(kind)
            .inspect_err(|error| eprintln!("warning: {name} ends tender web at once: {error}"))
            .ok()
    };
    let next = |signal: Option<Signal>| async move {
        if let Some(mut signal) = signal
            && signal.recv().await.is_some()
        {
            return;
        }
        std::future::pending::<()>().await;
    };
    let (interrupt, terminate) = (
        next(listen(SignalKind::interrupt(), "SIGINT")),
        next(listen(SignalKind::terminate(), "SIGTERM")),
    );
    async move {
        tokio::select! {
            () = interrupt => {}
            () = terminate => {}
        }
    }
}

/// Runs `work` unless Ctrl-C comes first, which ends only the CLI's part.
async fn unless_interrupted<T>(
    interrupts: &mut Option<Signal>,
    interrupted: CliError,
    work: impl Future<Output = Result<T, Box<dyn Error>>>,
) -> Result<T, Box<dyn Error>> {
    let interrupt = async {
        if let Some(interrupts) = interrupts
            && interrupts.recv().await.is_some()
        {
            return;
        }
        // No signal can come any more, so none ever interrupts.
        std::future::pending::<()>().await;
    };
    tokio::select! {
        () = interrupt => Err(interrupted.into()),
        done = work => done,
    }
}

/// Makes `call` until the daemon answers it, waiting out a daemon that is away.
async fn waiting_out<T, F>(call: impl Fn() -> F) -> Result<T, ClientError>
where
    F: Future<Output = Result<T, ClientError>>,
{
    let mut told = false;
    loop {
        match call().await {
            Err(error) if error.unavailable() => {
                if !told {
                    eprintln!(
                        "tenderd is away ({}); waiting for it to serve again",
                        causes(&error)
                    );
                    told = true;
                }
                tokio::time::sleep(RETRY).await;
            }
            answered => {
                if told {
                    eprintln!("tenderd serves again");
                }
                return answered;
            }
        }
    }
}

/// What a validated stream event means to a follower of a resource.
#[derive(Debug, Eq, PartialEq)]
enum Seen<A, End> {
    /// About it, and ends nothing.
    Aside(A),
    /// About it, and may have ended it.
    Ending,
    /// About it, and ends it as this unless a read finds another end.
    Final(End),
    /// The stream fell behind, so events about it may be gone.
    Lagged,
    Other,
}

fn seen_invoice(event: StreamEvent, path: &str) -> Seen<Failure, InvoiceEnd> {
    match event {
        StreamEvent::InvoiceExpired { path: event_path } if event_path == path => {
            Seen::Final(InvoiceEnd::Expired)
        }
        StreamEvent::InvoicePaid { path: event_path } if event_path == path => Seen::Ending,
        StreamEvent::InvoicePaymentFailed {
            path: event_path,
            failure,
        } if event_path == path => Seen::Aside(failure),
        StreamEvent::Lagged => Seen::Lagged,
        StreamEvent::ChannelClosed { .. }
        | StreamEvent::InvoiceExpired { .. }
        | StreamEvent::InvoicePaid { .. }
        | StreamEvent::InvoicePaymentFailed { .. }
        | StreamEvent::OnchainPaymentBumpFailed { .. }
        | StreamEvent::OnchainPaymentConfirmed { .. }
        | StreamEvent::OnchainPaymentConfirming { .. }
        | StreamEvent::OnchainPaymentConflicted { .. }
        | StreamEvent::OnchainPaymentFailed { .. }
        | StreamEvent::Other
        | StreamEvent::PaymentFailed { .. }
        | StreamEvent::PaymentSucceeded { .. } => Seen::Other,
    }
}

fn seen_payment(event: StreamEvent, path: &str) -> Seen<Infallible, PaymentEnd> {
    match event {
        StreamEvent::Lagged => Seen::Lagged,
        StreamEvent::PaymentFailed {
            path: event_path, ..
        }
        | StreamEvent::PaymentSucceeded { path: event_path }
            if event_path == path =>
        {
            Seen::Ending
        }
        StreamEvent::ChannelClosed { .. }
        | StreamEvent::InvoiceExpired { .. }
        | StreamEvent::InvoicePaid { .. }
        | StreamEvent::InvoicePaymentFailed { .. }
        | StreamEvent::OnchainPaymentBumpFailed { .. }
        | StreamEvent::OnchainPaymentConfirmed { .. }
        | StreamEvent::OnchainPaymentConfirming { .. }
        | StreamEvent::OnchainPaymentConflicted { .. }
        | StreamEvent::OnchainPaymentFailed { .. }
        | StreamEvent::Other
        | StreamEvent::PaymentFailed { .. }
        | StreamEvent::PaymentSucceeded { .. } => Seen::Other,
    }
}

fn seen_onchain_payment(event: StreamEvent, path: &str) -> Seen<Infallible, OnchainPaymentEnd> {
    match event {
        StreamEvent::Lagged => Seen::Lagged,
        StreamEvent::OnchainPaymentConfirmed { path: event_path }
        | StreamEvent::OnchainPaymentConfirming { path: event_path }
        | StreamEvent::OnchainPaymentConflicted { path: event_path }
        | StreamEvent::OnchainPaymentFailed {
            path: event_path, ..
        } if event_path == path => Seen::Ending,
        StreamEvent::ChannelClosed { .. }
        | StreamEvent::InvoiceExpired { .. }
        | StreamEvent::InvoicePaid { .. }
        | StreamEvent::InvoicePaymentFailed { .. }
        | StreamEvent::OnchainPaymentBumpFailed { .. }
        | StreamEvent::OnchainPaymentConfirmed { .. }
        | StreamEvent::OnchainPaymentConfirming { .. }
        | StreamEvent::OnchainPaymentConflicted { .. }
        | StreamEvent::OnchainPaymentFailed { .. }
        | StreamEvent::Other
        | StreamEvent::PaymentFailed { .. }
        | StreamEvent::PaymentSucceeded { .. } => Seen::Other,
    }
}

/// What a follower got from the event stream.
#[derive(Debug, Eq, PartialEq)]
enum Received<A, End> {
    /// The stream ended or broke unlagged, as it does when the daemon stops.
    Ended,
    Seen(Seen<A, End>),
}

/// What `next` from the stream is to a follower reading with `classify`; a daemon away is `Ended`.
fn received<A, End>(
    next: Result<Option<StreamEvent>, ClientError>,
    classify: impl Fn(StreamEvent) -> Seen<A, End>,
) -> Result<Received<A, End>, ClientError> {
    match next {
        Err(error) if error.unavailable() => Ok(Received::Ended),
        Err(error) => Err(error),
        Ok(None) => Ok(Received::Ended),
        Ok(Some(event)) => Ok(Received::Seen(classify(event))),
    }
}

/// What a follower does next.
#[derive(Debug, Eq, PartialEq)]
enum Step<A, End> {
    /// Pass it to the caller, then read the stream on.
    Aside(A),
    /// Read the resource again, which ends as this unless the read finds another end.
    Final(End),
    /// Read the resource again.
    Read,
    /// Subscribe again, once `after` has passed if it is given, then read the resource.
    Resubscribe { after: Option<Duration> },
    /// Read the stream on.
    Wait,
}

fn step<A, End>(received: Received<A, End>) -> Step<A, End> {
    match received {
        // A stopping daemon ends each new stream at once; pausing keeps that from spinning.
        Received::Ended => Step::Resubscribe { after: Some(RETRY) },
        Received::Seen(Seen::Aside(found)) => Step::Aside(found),
        // A send failed and tried again reads as pending, and its next event wakes the follower.
        Received::Seen(Seen::Ending) => Step::Read,
        Received::Seen(Seen::Final(end)) => Step::Final(end),
        Received::Seen(Seen::Lagged) => Step::Resubscribe { after: None },
        Received::Seen(Seen::Other) => Step::Wait,
    }
}

/// The daemon's events as a follower takes them.
trait Stream {
    async fn next(&mut self) -> Result<Option<StreamEvent>, ClientError>;
    /// Subscribes again, waiting out a daemon that is away.
    async fn resubscribe(&mut self) -> Result<(), ClientError>;
}

struct Subscribed<'a> {
    client: &'a Client,
    events: Events,
}

impl Stream for Subscribed<'_> {
    async fn next(&mut self) -> Result<Option<StreamEvent>, ClientError> {
        self.events.next().await
    }

    async fn resubscribe(&mut self) -> Result<(), ClientError> {
        self.events = waiting_out(|| self.client.events()).await?;
        Ok(())
    }
}

/// Follows a resource on `events` until a read via `read`, judged by `ended`, finishes it or
/// an event names its end, returning that outcome; a read's outcome wins over the event's.
async fn follow<A, T, End, F>(
    mut events: impl Stream,
    classify: impl Fn(StreamEvent) -> Seen<A, End>,
    read: impl Fn() -> F,
    ended: impl Fn(T) -> Option<End>,
    mut aside: impl FnMut(A),
) -> Result<End, Box<dyn Error>>
where
    F: Future<Output = Result<T, ClientError>>,
{
    loop {
        let named = match step(received(events.next().await, &classify)?) {
            Step::Aside(found) => {
                aside(found);
                continue;
            }
            Step::Final(end) => Some(end),
            Step::Read => None,
            Step::Resubscribe { after } => {
                if let Some(pause) = after {
                    tokio::time::sleep(pause).await;
                }
                // Subscribed before the read, so a change between the two is not missed.
                events.resubscribe().await?;
                None
            }
            Step::Wait => continue,
        };
        let resource = waiting_out(&read).await?;
        if let Some(done) = ended(resource).or(named) {
            return Ok(done);
        }
    }
}

fn close_mode(force: bool, yes: bool) -> Result<CloseMode, CliError> {
    match (force, yes) {
        (false, false) => Ok(CloseMode::Cooperative),
        (false, true) => Err(CliError::YesWithoutForce),
        (true, false) => Err(CliError::ForceWithoutYes),
        (true, true) => Ok(CloseMode::Force),
    }
}

/// The channel `tender close` means when none is named.
fn sole_channel(channels: &[Channel]) -> Result<Hex32, Box<dyn Error>> {
    match channels {
        [] => Err(CliError::NoChannelToClose.into()),
        [only] => Ok(Hex32::read("channel_id", only.id.clone())?),
        many => Err(CliError::MultipleChannels { count: many.len() }.into()),
    }
}

#[derive(Debug, Eq, PartialEq)]
enum PostedClose {
    Accepted(CloseAccepted),
    AlreadyClosing,
}

/// An earlier run's cooperative close is followed rather than reported as a failure.
fn posted_close(
    mode: CloseMode,
    answer: Result<CloseAccepted, ClientError>,
) -> Result<PostedClose, ClientError> {
    match answer {
        Ok(accepted) => Ok(PostedClose::Accepted(accepted)),
        Err(error) if mode == CloseMode::Cooperative && error.already_closing() => {
            Ok(PostedClose::AlreadyClosing)
        }
        Err(error) => Err(error),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CloseEnd {
    Closed(ClosingType),
    /// The channel is gone and the activity feed's first page does not say how.
    Gone,
}

fn seen_close(event: StreamEvent, channel: &Hex32) -> Seen<Infallible, CloseEnd> {
    match event {
        StreamEvent::ChannelClosed {
            channel_id,
            closing_type,
        } if channel_id == *channel => Seen::Final(CloseEnd::Closed(closing_type)),
        StreamEvent::Lagged => Seen::Lagged,
        StreamEvent::ChannelClosed { .. }
        | StreamEvent::InvoiceExpired { .. }
        | StreamEvent::InvoicePaid { .. }
        | StreamEvent::InvoicePaymentFailed { .. }
        | StreamEvent::OnchainPaymentBumpFailed { .. }
        | StreamEvent::OnchainPaymentConfirmed { .. }
        | StreamEvent::OnchainPaymentConfirming { .. }
        | StreamEvent::OnchainPaymentConflicted { .. }
        | StreamEvent::OnchainPaymentFailed { .. }
        | StreamEvent::Other
        | StreamEvent::PaymentFailed { .. }
        | StreamEvent::PaymentSucceeded { .. } => Seen::Other,
    }
}

/// How the feed says `channel` closed.
fn recorded_closing(items: &[ActivityItem], channel: &Hex32) -> Option<ClosingType> {
    items.iter().find_map(|item| match item {
        ActivityItem::Entry(entry) => match &entry.kind {
            ActivityKind::ChannelClose {
                channel_id, close, ..
            } if channel_id == channel => Some(close.closing_type()),
            _ => None,
        },
        ActivityItem::Problem { .. } => None,
    })
}

/// `None` while the daemon still lists the channel.
async fn closed_end(client: &Client, channel: &Hex32) -> Result<Option<CloseEnd>, ClientError> {
    let id = channel.to_string();
    if client
        .channels()
        .await?
        .iter()
        .any(|listed| listed.id == id)
    {
        return Ok(None);
    }
    let page = client.activity(None).await?;
    Ok(Some(
        recorded_closing(&page.entries, channel).map_or(CloseEnd::Gone, CloseEnd::Closed),
    ))
}

/// Unlike [`follow`], the event's closing type ends it without a read, since a close that moved
/// no money leaves the feed nothing to read.
async fn follow_close<F>(
    mut events: impl Stream,
    channel: &Hex32,
    read: impl Fn() -> F,
) -> Result<CloseEnd, Box<dyn Error>>
where
    F: Future<Output = Result<Option<CloseEnd>, ClientError>>,
{
    loop {
        match step(received(events.next().await, |event| {
            seen_close(event, channel)
        })?) {
            Step::Aside(never) => match never {},
            Step::Final(end) => return Ok(end),
            Step::Read => {}
            Step::Resubscribe { after } => {
                if let Some(pause) = after {
                    tokio::time::sleep(pause).await;
                }
                events.resubscribe().await?;
            }
            Step::Wait => continue,
        }
        if let Some(end) = waiting_out(&read).await? {
            return Ok(end);
        }
    }
}

fn described_close_end(channel: &Hex32, end: CloseEnd) -> String {
    match end {
        CloseEnd::Closed(ClosingType::Cooperative) => {
            format!("channel {channel} closed cooperatively")
        }
        CloseEnd::Closed(ClosingType::LocalForce) => {
            format!("channel {channel} force-closed (funds are timelocked)")
        }
        CloseEnd::Closed(
            how @ (ClosingType::Other | ClosingType::RemoteForce | ClosingType::Revoked),
        ) => format!("channel {channel} closed: {how}"),
        CloseEnd::Gone => format!("channel {channel} is closed; `tender activity` says how"),
    }
}

async fn close(
    client: &Client,
    channel: Option<Hex32>,
    mode: CloseMode,
) -> Result<(), Box<dyn Error>> {
    let mut interrupts = interrupts();
    let cancelled = CliError::Cancelled {
        path: Cow::Borrowed("/channels"),
    };
    // Subscribed before the close is asked for, so `channel_closed` is not missed.
    let (events, channel) = unless_interrupted(&mut interrupts, cancelled, async {
        let events = client.events().await?;
        let channel = match channel {
            Some(channel) => channel,
            None => sole_channel(&client.channels().await?)?,
        };
        Ok((events, channel))
    })
    .await?;
    let path = format!("/channels/{channel}/close");
    let interrupted = CliError::Interrupted {
        path: Cow::Owned(path),
        request: match mode {
            CloseMode::Cooperative => "a cooperative close".to_string(),
            CloseMode::Force => "a force-close".to_string(),
        },
    };
    let posted = unless_interrupted(&mut interrupts, interrupted, async {
        Ok(posted_close(
            mode,
            client.close_channel(&channel, mode).await,
        )?)
    })
    .await?;
    match posted {
        PostedClose::Accepted(CloseAccepted {
            channel_id,
            counterparty,
            requested_mode: CloseMode::Cooperative,
        }) => eprintln!(
            "closing channel {channel_id} with {counterparty} cooperatively; Ctrl-C stops \
             waiting, not the close"
        ),
        PostedClose::Accepted(CloseAccepted {
            channel_id,
            counterparty,
            requested_mode: CloseMode::Force,
        }) => eprintln!(
            "force-closing channel {channel_id} with {counterparty}; its funds stay timelocked \
             until the delay passes"
        ),
        PostedClose::AlreadyClosing => eprintln!(
            "channel {channel} is already closing; following until closed (if the LSP does not \
             return, run `tender close --force --yes`)"
        ),
    }
    let stopped = CliError::CloseStopped {
        channel: channel.clone(),
    };
    let end = unless_interrupted(
        &mut interrupts,
        stopped,
        follow_close(Subscribed { client, events }, &channel, || {
            closed_end(client, &channel)
        }),
    )
    .await?;
    print("the close", described_close_end(&channel, end))?;
    balance(client, MaxAge(Duration::from_secs(DEFAULT_MAX_AGE_SECS))).await
}

#[derive(Debug, Eq, PartialEq)]
enum InvoiceEnd {
    Expired,
    Paid(Paid),
}

async fn receive(client: &Client, request: &InvoiceRequest) -> Result<Paid, Box<dyn Error>> {
    let mut interrupts = interrupts();
    let cancelled = CliError::Cancelled {
        path: Cow::Borrowed("/invoices"),
    };
    // Subscribed before it exists, so nothing about it goes unseen.
    let events = unless_interrupted(&mut interrupts, cancelled, async {
        Ok(client.events().await?)
    })
    .await?;
    let interrupted = CliError::Interrupted {
        path: Cow::Borrowed("/invoices"),
        request: request.to_string(),
    };
    let path = unless_interrupted(&mut interrupts, interrupted, async {
        let made = client.create_invoice(request).await?;
        let path = made
            .location
            .ok_or(CliError::NoLocation { what: "invoice" })?;
        print("the invoice", &made.resource.bolt11)?;
        print(
            "the LSP's fee",
            format!(
                "the LSP withholds at most {} from its payment",
                made.resource.lsp_fee
            ),
        )?;
        Ok(path)
    })
    .await?;
    eprintln!("waiting for the payment; Ctrl-C stops waiting");
    let stopped = CliError::Stopped { path: path.clone() };
    let end = unless_interrupted(
        &mut interrupts,
        stopped,
        follow(
            Subscribed { client, events },
            |event| seen_invoice(event, &path),
            || client.invoice(&path),
            |invoice: Invoice| match invoice.state {
                InvoiceState::Expired => Some(InvoiceEnd::Expired),
                InvoiceState::Open { .. } => None,
                InvoiceState::Paid(paid) => Some(InvoiceEnd::Paid(paid)),
            },
            |failure| {
                eprintln!("a payment was failed back, the invoice stays open: {failure}");
            },
        ),
    )
    .await?;
    match end {
        InvoiceEnd::Expired => Err(CliError::Expired { path }.into()),
        InvoiceEnd::Paid(paid) => Ok(paid),
    }
}

#[derive(Debug, Eq, PartialEq)]
struct SucceededPayment {
    amount: Option<Msat>,
    fee: Option<Msat>,
}

#[derive(Debug, Eq, PartialEq)]
enum PaymentEnd {
    Failed(Option<Failure>),
    Succeeded(SucceededPayment),
}

/// How `payment` ended, or `None` while it is pending.
fn payment_end(payment: Payment) -> Option<PaymentEnd> {
    match payment.state {
        PaymentState::Failed { failure } => Some(PaymentEnd::Failed(failure)),
        PaymentState::Pending => None,
        PaymentState::Succeeded { fee } => Some(PaymentEnd::Succeeded(SucceededPayment {
            amount: payment.amount,
            fee,
        })),
    }
}

/// The send a `POST /payments` leaves `pay` to follow.
#[derive(Debug, Eq, PartialEq)]
enum Posted {
    /// One the wallet made before, at this path.
    Earlier(String),
    /// The one this request made, at this path.
    New(String),
}

/// The send to follow after `answer` to a `POST /payments`, or why there is none.
fn posted(answer: Result<Answer<Payment>, ClientError>) -> Result<Posted, Box<dyn Error>> {
    match answer {
        Err(error) => match error.earlier_send()? {
            EarlierSend::Exists(path) => Ok(Posted::Earlier(path)),
            EarlierSend::Other {
                pays,
                sent,
                path,
                refusal,
            } => Err(CliError::SentToAnother {
                pays,
                sent,
                path,
                refusal: Box::new(refusal),
            }
            .into()),
        },
        Ok(sent) => sent
            .location
            .map(Posted::New)
            .ok_or_else(|| CliError::NoLocation { what: "payment" }.into()),
    }
}

fn paid(path: String, end: PaymentEnd) -> Result<SucceededPayment, Box<dyn Error>> {
    match end {
        PaymentEnd::Failed(failure) => Err(CliError::PaymentFailed { path, failure }.into()),
        PaymentEnd::Succeeded(paid) => Ok(paid),
    }
}

async fn pay(
    client: &Client,
    request: &PaymentRequest,
) -> Result<SucceededPayment, Box<dyn Error>> {
    pay_with(client, request, true).await
}

async fn pay_with(
    client: &Client,
    request: &PaymentRequest,
    allow_earlier: bool,
) -> Result<SucceededPayment, Box<dyn Error>> {
    let mut interrupts = interrupts();
    let cancelled = CliError::Cancelled {
        path: Cow::Borrowed("/payments"),
    };
    // Subscribed before it exists, so nothing about it goes unseen.
    let events = unless_interrupted(&mut interrupts, cancelled, async {
        Ok(client.events().await?)
    })
    .await?;
    let interrupted = CliError::Interrupted {
        path: Cow::Borrowed("/payments"),
        request: request.to_string(),
    };
    let posted = unless_interrupted(&mut interrupts, interrupted, async {
        posted(client.create_payment(request).await)
    })
    .await?;
    let path = match posted {
        Posted::Earlier(path) => {
            if !allow_earlier {
                return Err(CliError::LnurlReusedInvoice { path }.into());
            }
            eprintln!("a send to this invoice already exists at {path}");
            // Events are not replayed, so a send that already ended is learnt only by reading it.
            let stopped = CliError::Stopped { path: path.clone() };
            let payment = unless_interrupted(&mut interrupts, stopped, async {
                Ok(waiting_out(|| client.payment(&path)).await?)
            })
            .await?;
            if let Some(end) = payment_end(payment) {
                return paid(path, end);
            }
            eprintln!("waiting for the send at {path} to settle; Ctrl-C stops waiting");
            path
        }
        Posted::New(path) => path,
    };
    let stopped = CliError::Stopped { path: path.clone() };
    let end = unless_interrupted(
        &mut interrupts,
        stopped,
        follow(
            Subscribed { client, events },
            |event| seen_payment(event, &path),
            || client.payment(&path),
            payment_end,
            |never| match never {},
        ),
    )
    .await?;
    paid(path, end)
}

#[derive(Debug, Eq, PartialEq)]
struct SentOnchain {
    txid: String,
    fee: Option<Msat>,
    fee_rate: SatPerKvb,
    estimate: SatPerKvb,
    confirmations: Option<NonZeroU32>,
}

#[derive(Debug, Eq, PartialEq)]
enum OnchainPaymentEnd {
    Conflicted {
        txid: String,
    },
    Failed {
        failure: Failure,
        fee_rate: SatPerKvb,
    },
    Sent(SentOnchain),
}

fn onchain_payment_end(payment: OnchainPayment) -> Option<OnchainPaymentEnd> {
    let fee_rate = payment.fee_rate;
    let estimate = payment.estimate;
    match payment.state {
        OnchainPaymentState::Confirmed {
            txid,
            fee,
            confirmations,
        } => Some(OnchainPaymentEnd::Sent(SentOnchain {
            txid,
            fee,
            fee_rate,
            estimate,
            confirmations: Some(confirmations),
        })),
        OnchainPaymentState::Confirming { txid, fee } => {
            Some(OnchainPaymentEnd::Sent(SentOnchain {
                txid,
                fee,
                fee_rate,
                estimate,
                confirmations: None,
            }))
        }
        OnchainPaymentState::Conflicted { txid, .. } => {
            Some(OnchainPaymentEnd::Conflicted { txid })
        }
        OnchainPaymentState::Failed { failure } => {
            Some(OnchainPaymentEnd::Failed { failure, fee_rate })
        }
        OnchainPaymentState::Negotiating => None,
    }
}

#[derive(Debug, Eq, PartialEq)]
enum PostedOnchain {
    Earlier(String),
    New {
        path: String,
        payment: OnchainPayment,
    },
}

fn posted_onchain(
    answer: Result<Answer<OnchainPayment>, ClientError>,
) -> Result<PostedOnchain, Box<dyn Error>> {
    match answer {
        Err(error) => match error.earlier_onchain_send()? {
            EarlierOnchainSend::Duplicate {
                existing_id,
                path,
                refusal,
            } => Err(CliError::DuplicateOnchainSend {
                existing_id,
                path,
                refusal: Box::new(refusal),
            }
            .into()),
            EarlierOnchainSend::Exists(path) => Ok(PostedOnchain::Earlier(path)),
            EarlierOnchainSend::IdConflict { path, refusal } => Err(CliError::OnchainIdConflict {
                path,
                refusal: Box::new(refusal),
            }
            .into()),
        },
        Ok(sent) => {
            let path = sent.location.ok_or(CliError::NoLocation {
                what: "on-chain payment",
            })?;
            Ok(PostedOnchain::New {
                path,
                payment: sent.resource,
            })
        }
    }
}

fn sent_onchain(path: String, end: OnchainPaymentEnd) -> Result<SentOnchain, Box<dyn Error>> {
    match end {
        OnchainPaymentEnd::Conflicted { txid } => {
            Err(CliError::OnchainConflicted { path, txid }.into())
        }
        OnchainPaymentEnd::Failed { failure, fee_rate } => {
            if let Some(hint) = aborted_hint(&failure, fee_rate) {
                eprintln!("{hint}");
            }
            Err(CliError::OnchainPaymentFailed { path, failure }.into())
        }
        OnchainPaymentEnd::Sent(sent) => Ok(sent),
    }
}

fn described_onchain_sent(sent: &SentOnchain) -> String {
    let fee = match sent.fee {
        Some(msat) if msat.0 % 1_000 == 0 => Sat(msat.0 / 1_000).to_string(),
        other => domain::shown(other),
    };
    let confirmations = match sent.confirmations.map(NonZeroU32::get) {
        None => String::new(),
        Some(1) => " (1 confirmation)".to_string(),
        Some(confirmations) => format!(" ({confirmations} confirmations)"),
    };
    format!(
        "sent {}{confirmations}, fee {fee} ({}), estimate {}",
        sent.txid, sent.fee_rate, sent.estimate
    )
}

fn confirming_hint(sent: &SentOnchain) -> Option<&'static str> {
    (sent.confirmations.is_none() && sent.fee_rate.is_sub_one()).then_some(
        "Sub-1 sat/vB sends may not relay on all nodes. If this does not confirm, bump the fee \
         above 1 sat/vB.",
    )
}

fn aborted_hint(failure: &Failure, fee_rate: SatPerKvb) -> Option<&'static str> {
    (failure.aborted_by_counterparty() && fee_rate.is_sub_one()).then_some(
        "The LSP aborted this splice. If it does not accept sub-1 sat/vB rates, retry at 1 \
         sat/vB or higher.",
    )
}

fn print_sent_onchain(
    what: &'static str,
    sent: &SentOnchain,
    line: String,
) -> Result<(), CliError> {
    print(what, line)?;
    if let Some(hint) = confirming_hint(sent) {
        eprintln!("{hint}");
    }
    Ok(())
}

async fn pay_onchain(
    client: &Client,
    request: &OnchainPaymentRequest,
) -> Result<SentOnchain, Box<dyn Error>> {
    let mut interrupts = interrupts();
    let cancelled = CliError::Cancelled {
        path: Cow::Borrowed("/onchain-payments"),
    };
    // Subscribed before it exists, so nothing about it goes unseen.
    let events = unless_interrupted(&mut interrupts, cancelled, async {
        Ok(client.events().await?)
    })
    .await?;
    // Printed before POST so a caller interrupted mid-request still has the id to retry or read.
    print("the on-chain payment id", format!("id {}", request.id))?;
    let interrupted = CliError::Interrupted {
        path: Cow::Borrowed("/onchain-payments"),
        request: request.to_string(),
    };
    let posted = unless_interrupted(&mut interrupts, interrupted, async {
        posted_onchain(client.create_onchain_payment(request).await)
    })
    .await?;
    let path = match posted {
        PostedOnchain::Earlier(path) => {
            eprintln!("an on-chain send under this id already exists at {path}");
            let stopped = CliError::Stopped { path: path.clone() };
            let payment = unless_interrupted(&mut interrupts, stopped, async {
                Ok(waiting_out(|| client.onchain_payment(&path)).await?)
            })
            .await?;
            if let Some(end) = onchain_payment_end(payment) {
                return sent_onchain(path, end);
            }
            eprintln!("waiting for the on-chain send at {path} to settle; Ctrl-C stops waiting");
            path
        }
        PostedOnchain::New { path, payment } => {
            if let Some(end) = onchain_payment_end(payment) {
                return sent_onchain(path, end);
            }
            path
        }
    };
    let stopped = CliError::Stopped { path: path.clone() };
    let end = unless_interrupted(
        &mut interrupts,
        stopped,
        follow(
            Subscribed { client, events },
            |event| seen_onchain_payment(event, &path),
            || client.onchain_payment(&path),
            onchain_payment_end,
            |never| match never {},
        ),
    )
    .await?;
    sent_onchain(path, end)
}

#[derive(Debug, Eq, PartialEq)]
enum BumpOutcome {
    Bumped(SentOnchain),
    Confirmed(SentOnchain),
    Conflicted { txid: String },
    Failed(Failure),
    Negotiating,
}

#[derive(Debug, Eq, PartialEq)]
enum BumpDecision {
    Done(BumpOutcome),
    Wait { old_txid: String },
}

#[derive(Debug)]
enum BumpEvent {
    BumpFailed(Failure),
    Changed,
    Ended(Option<ClientError>),
    Lagged,
    Other,
}

fn confirming_txid(payment: &OnchainPayment) -> Option<String> {
    match &payment.state {
        OnchainPaymentState::Confirming { txid, .. } => Some(txid.clone()),
        OnchainPaymentState::Confirmed { .. }
        | OnchainPaymentState::Conflicted { .. }
        | OnchainPaymentState::Failed { .. }
        | OnchainPaymentState::Negotiating => None,
    }
}

fn non_confirming_outcome(payment: OnchainPayment) -> Option<BumpOutcome> {
    let fee_rate = payment.fee_rate;
    let estimate = payment.estimate;
    match payment.state {
        OnchainPaymentState::Confirmed {
            txid,
            fee,
            confirmations,
        } => Some(BumpOutcome::Confirmed(SentOnchain {
            txid,
            fee,
            fee_rate,
            estimate,
            confirmations: Some(confirmations),
        })),
        OnchainPaymentState::Confirming { .. } => None,
        OnchainPaymentState::Conflicted { txid, .. } => Some(BumpOutcome::Conflicted { txid }),
        OnchainPaymentState::Failed { failure } => Some(BumpOutcome::Failed(failure)),
        OnchainPaymentState::Negotiating => Some(BumpOutcome::Negotiating),
    }
}

fn bump_immediate_outcome(
    after: OnchainPayment,
    has_splice_bump: bool,
    prior_txid: Option<&str>,
) -> BumpDecision {
    let fee_rate = after.fee_rate;
    let estimate = after.estimate;
    match after.state {
        OnchainPaymentState::Confirmed {
            txid,
            fee,
            confirmations,
        } => BumpDecision::Done(BumpOutcome::Confirmed(SentOnchain {
            txid,
            fee,
            fee_rate,
            estimate,
            confirmations: Some(confirmations),
        })),
        OnchainPaymentState::Confirming { txid, fee } => {
            let baseline = bump_baseline_txid(Some(txid.as_str()), has_splice_bump, prior_txid);
            if baseline
                .is_some_and(|base| check_confirming_bump(base, txid.as_str()) == BumpCheck::Bumped)
            {
                BumpDecision::Done(BumpOutcome::Bumped(SentOnchain {
                    txid,
                    fee,
                    fee_rate,
                    estimate,
                    confirmations: None,
                }))
            } else {
                BumpDecision::Wait { old_txid: txid }
            }
        }
        OnchainPaymentState::Conflicted { txid, .. } => {
            BumpDecision::Done(BumpOutcome::Conflicted { txid })
        }
        OnchainPaymentState::Failed { failure } => BumpDecision::Done(BumpOutcome::Failed(failure)),
        OnchainPaymentState::Negotiating => BumpDecision::Done(BumpOutcome::Negotiating),
    }
}

fn bump_settled_outcome(current: OnchainPayment, old_txid: &str) -> Option<BumpOutcome> {
    let fee_rate = current.fee_rate;
    let estimate = current.estimate;
    match current.state {
        OnchainPaymentState::Confirming { txid, fee }
            if check_confirming_bump(old_txid, txid.as_str()) == BumpCheck::Bumped =>
        {
            Some(BumpOutcome::Bumped(SentOnchain {
                txid,
                fee,
                fee_rate,
                estimate,
                confirmations: None,
            }))
        }
        OnchainPaymentState::Confirming { .. } => None,
        _ => non_confirming_outcome(current),
    }
}

/// An id missing on either side comes from an older daemon, and the path alone decides.
fn seen_bump(event: StreamEvent, path: &str, expected: Option<&BumpId>) -> BumpEvent {
    match event {
        StreamEvent::Lagged => BumpEvent::Lagged,
        StreamEvent::OnchainPaymentBumpFailed {
            path: event_path,
            bump_id,
            failure,
        } if event_path == path
            && expected
                .zip(bump_id.as_ref())
                .is_none_or(|(expected, named)| expected == named) =>
        {
            BumpEvent::BumpFailed(failure)
        }
        StreamEvent::OnchainPaymentConfirmed { path: event_path }
        | StreamEvent::OnchainPaymentConfirming { path: event_path }
        | StreamEvent::OnchainPaymentConflicted { path: event_path }
            if event_path == path =>
        {
            BumpEvent::Changed
        }
        StreamEvent::ChannelClosed { .. }
        | StreamEvent::InvoiceExpired { .. }
        | StreamEvent::InvoicePaid { .. }
        | StreamEvent::InvoicePaymentFailed { .. }
        | StreamEvent::OnchainPaymentBumpFailed { .. }
        | StreamEvent::OnchainPaymentConfirmed { .. }
        | StreamEvent::OnchainPaymentConfirming { .. }
        | StreamEvent::OnchainPaymentConflicted { .. }
        | StreamEvent::OnchainPaymentFailed { .. }
        | StreamEvent::Other
        | StreamEvent::PaymentFailed { .. }
        | StreamEvent::PaymentSucceeded { .. } => BumpEvent::Other,
    }
}

async fn wait_for_bump<F>(
    mut events: impl Stream,
    path: &str,
    old_txid: &str,
    expected: Option<&BumpId>,
    read: impl Fn() -> F,
) -> Result<BumpOutcome, Box<dyn Error>>
where
    F: Future<Output = Result<OnchainPayment, ClientError>>,
{
    loop {
        let next = match events.next().await {
            Ok(Some(event)) => seen_bump(event, path, expected),
            Ok(None) => BumpEvent::Ended(None),
            Err(error) if error.unavailable() => BumpEvent::Ended(Some(error)),
            Err(error) => return Err(error.into()),
        };
        match next {
            BumpEvent::BumpFailed(failure) => {
                let current =
                    waiting_out(&read)
                        .await
                        .map_err(|source| CliError::BumpFailedUnread {
                            path: path.to_string(),
                            failure: failure.clone(),
                            source: Box::new(source),
                        })?;
                if let Some(outcome) = bump_settled_outcome(current, old_txid) {
                    return Ok(outcome);
                }
                return Err(CliError::BumpFailed {
                    path: path.to_string(),
                    failure,
                }
                .into());
            }
            BumpEvent::Changed => {
                let current = waiting_out(&read).await?;
                if let Some(outcome) = bump_settled_outcome(current, old_txid) {
                    return Ok(outcome);
                }
            }
            BumpEvent::Ended(Some(stream_error)) => {
                let current = match waiting_out(&read).await {
                    Ok(current) => current,
                    Err(source) => {
                        return Err(CliError::BumpStreamUnread {
                            path: path.to_string(),
                            stream_error: Box::new(stream_error),
                            source: Box::new(source),
                        }
                        .into());
                    }
                };
                if let Some(outcome) = bump_settled_outcome(current, old_txid) {
                    return Ok(outcome);
                }
                return Err(CliError::BumpStreamEnded {
                    path: path.to_string(),
                    source: Box::new(stream_error),
                }
                .into());
            }
            BumpEvent::Ended(None) | BumpEvent::Lagged => {
                let current = waiting_out(&read).await?;
                if let Some(outcome) = bump_settled_outcome(current, old_txid) {
                    return Ok(outcome);
                }
                return Err(CliError::BumpStreamInterrupted {
                    path: path.to_string(),
                }
                .into());
            }
            BumpEvent::Other => {}
        }
    }
}

async fn resolve_ambiguous_bump<F>(
    path: String,
    prior_txid: Option<&str>,
    error: ClientError,
    read: impl Fn() -> F,
) -> Result<BumpOutcome, Box<dyn Error>>
where
    F: Future<Output = Result<OnchainPayment, ClientError>>,
{
    let current = match waiting_out(&read).await {
        Ok(current) => current,
        Err(source) => {
            return Err(CliError::BumpOutcomeUnread {
                path,
                post_error: Box::new(error),
                source: Box::new(source),
            }
            .into());
        }
    };
    // `current` is an ordinary GET read, not a bump handover response.
    match bump_immediate_outcome(current, false, prior_txid) {
        BumpDecision::Done(outcome) => Ok(outcome),
        BumpDecision::Wait { old_txid } => Err(CliError::BumpOutcomeUnknown {
            path,
            txid: old_txid,
            source: Box::new(error),
        }
        .into()),
    }
}

fn described_bump_outcome(outcome: &BumpOutcome) -> String {
    match outcome {
        BumpOutcome::Bumped(sent) | BumpOutcome::Confirmed(sent) => described_onchain_sent(sent),
        BumpOutcome::Conflicted { txid } => format!("conflicted {txid}"),
        BumpOutcome::Failed(failure) => format!("failed: {failure}"),
        BumpOutcome::Negotiating => "negotiating".to_string(),
    }
}

fn print_bump_outcome(outcome: &BumpOutcome) -> Result<(), CliError> {
    let line = described_bump_outcome(outcome);
    match outcome {
        BumpOutcome::Bumped(sent) | BumpOutcome::Confirmed(sent) => {
            print_sent_onchain("the fee bump", sent, line)
        }
        BumpOutcome::Conflicted { .. } | BumpOutcome::Failed(_) | BumpOutcome::Negotiating => {
            print("the fee bump", line)
        }
    }
}

async fn bump_onchain(
    client: &Client,
    id: OnchainSendId,
    fee_rate: SatPerKvb,
) -> Result<BumpOutcome, Box<dyn Error>> {
    let mut interrupts = interrupts();
    let path = format!("/onchain-payments/{id}");
    let bump_path = format!("{path}/bump");
    let id_hex = id.to_string();
    let cancelled = CliError::Cancelled {
        path: Cow::Owned(bump_path.clone()),
    };
    let events = unless_interrupted(&mut interrupts, cancelled, async {
        Ok(client.events().await?)
    })
    .await?;
    let cancelled = CliError::Cancelled {
        path: Cow::Owned(bump_path.clone()),
    };
    let prior_txid = unless_interrupted(&mut interrupts, cancelled, async {
        Ok(confirming_txid(&client.onchain_payment(&path).await?))
    })
    .await?;
    let interrupted = CliError::Interrupted {
        path: Cow::Owned(bump_path),
        request: format!("bump {id} to {fee_rate}"),
    };
    let posted = unless_interrupted(&mut interrupts, interrupted, async {
        Ok(client.bump_onchain_payment(&id_hex, fee_rate).await)
    })
    .await?;
    let after = match posted {
        Ok(after) => after,
        Err(error) if error.unavailable() && !matches!(error, ClientError::Connect { .. }) => {
            let stopped = CliError::Stopped { path: path.clone() };
            return unless_interrupted(
                &mut interrupts,
                stopped,
                resolve_ambiguous_bump(path.clone(), prior_txid.as_deref(), error, || {
                    client.onchain_payment(&path)
                }),
            )
            .await;
        }
        Err(error) => return Err(error.into()),
    };
    let expected = after.bump_id.clone();
    match bump_immediate_outcome(after, expected.is_some(), prior_txid.as_deref()) {
        BumpDecision::Done(outcome) => Ok(outcome),
        BumpDecision::Wait { old_txid } => {
            eprintln!("waiting for the fee bump of {path} to sign; Ctrl-C stops waiting");
            let stopped = CliError::Stopped { path: path.clone() };
            unless_interrupted(
                &mut interrupts,
                stopped,
                wait_for_bump(
                    Subscribed { client, events },
                    &path,
                    &old_txid,
                    expected.as_ref(),
                    || client.onchain_payment(&path),
                ),
            )
            .await
        }
    }
}

#[derive(Debug, Eq, PartialEq)]
enum Target {
    Bolt11,
    Lnurl(LnurlTarget),
    OnChain { address: String, asked: Option<Sat> },
    Unknown,
}

/// Classifies `text` via `tender_core::scan::destination` without rejecting expired invoices
/// locally so the daemon can still match an expired BOLT11 against its retry set.
fn classify_destination(text: &str, network: Option<Network>, has_amount: bool) -> Target {
    let networks: &[Network] = match network {
        Some(Network::Regtest) => &[Network::Regtest],
        Some(Network::Signet) => &[Network::Signet],
        None => &[Network::Regtest, Network::Signet],
    };
    let mut wrong_network_address = None;
    for &net in networks {
        match scan_destination(text, net, Duration::ZERO) {
            Ok(Destination::Bolt11(_)) => return Target::Bolt11,
            Ok(Destination::Lnurl(target)) => return Target::Lnurl(target),
            Ok(Destination::OnChain(payee)) => {
                return Target::OnChain {
                    address: payee.address().to_string(),
                    asked: payee.asked(),
                };
            }
            Err(ScanError::WrongNetwork {
                found: Found::OnChain(address),
                ..
            }) => {
                wrong_network_address = Some(address.assume_checked().to_string());
            }
            Err(_) => {}
        }
    }
    // Route wrong-network addresses with an amount to `/onchain-payments` (and without one to
    // `/payments`) so the daemon reports `other-network` instead of missing-amount.
    match (wrong_network_address, has_amount) {
        (Some(address), true) => Target::OnChain {
            address,
            asked: None,
        },
        _ => Target::Unknown,
    }
}

struct PayInput {
    destination: String,
    amount: Option<PayAmount>,
    amount_msat: Option<u64>,
    all: bool,
    max_routing_fee_msat: Option<u64>,
    fee_priority: Option<FeePriority>,
    fee_rate: Option<SatPerKvb>,
    below_estimate: bool,
    id: Option<OnchainSendId>,
    send_anyway: bool,
    network: Option<Network>,
}

#[derive(Debug, Eq, PartialEq)]
enum PlannedPay {
    Bolt11(PaymentRequest),
    Lnurl(LnurlInvoiceRequest),
    OnChain {
        address: String,
        amount: SendAmount,
        fee: Option<FeeSelection>,
        id: Option<OnchainSendId>,
        send_anyway: bool,
    },
}

fn plan_pay(input: PayInput) -> Result<PlannedPay, CliError> {
    let amount = match (input.amount, input.amount_msat, input.all) {
        (Some(amount), None, false) => Some(amount),
        (None, Some(msat), false) => Some(PayAmount::Msat(Msat(msat))),
        (None, None, true) => Some(PayAmount::All),
        (None, None, false) => None,
        _ => return Err(CliError::AmountGivenTwice),
    };
    let onchain_flag = input.fee_priority.is_some()
        || input.fee_rate.is_some()
        || input.below_estimate
        || input.id.is_some()
        || input.send_anyway;
    let lightning_amount = amount.map(|amount| match amount {
        PayAmount::All => SendAmount::All,
        PayAmount::Msat(amount) => SendAmount::Exact(amount),
    });
    let max_routing_fee = input
        .max_routing_fee_msat
        .map(|fee| MaxRoutingFee(Msat(fee)));
    let target = classify_destination(&input.destination, input.network, amount.is_some());
    let plan_onchain = |address: String, asked: Option<Sat>| -> Result<PlannedPay, CliError> {
        if input.max_routing_fee_msat.is_some() {
            return Err(CliError::RoutingFeeOnChain);
        }
        let fee = match (input.fee_rate, input.below_estimate) {
            (None, true) => return Err(CliError::BelowEstimateWithoutRate),
            (None, false) => input.fee_priority.map(FeeSelection::Priority),
            (Some(rate), below_estimate) => Some(FeeSelection::Custom(NamedRate {
                rate,
                below_estimate,
            })),
        };
        let resolved_amount = match (asked, amount) {
            (Some(asked), Some(PayAmount::All)) => {
                return Err(CliError::UriAmountWithAll { asked });
            }
            (Some(asked), Some(PayAmount::Msat(given))) => {
                let asked_msat = Msat::from(asked);
                if given != asked_msat {
                    return Err(CliError::UriAmountMismatch {
                        asked,
                        asked_msat,
                        given,
                    });
                }
                SendAmount::Exact(given)
            }
            (Some(asked), None) => SendAmount::Exact(Msat::from(asked)),
            (None, Some(PayAmount::All)) => SendAmount::All,
            (None, Some(PayAmount::Msat(given))) => SendAmount::Exact(given),
            (None, None) => return Err(CliError::OnchainAmountMissing),
        };
        Ok(PlannedPay::OnChain {
            address,
            amount: resolved_amount,
            fee,
            id: input.id,
            send_anyway: input.send_anyway,
        })
    };
    let plan_bolt11 = |bolt11: String| -> Result<PlannedPay, CliError> {
        if onchain_flag {
            return Err(CliError::OnchainOptionForLightning);
        }
        Ok(PlannedPay::Bolt11(PaymentRequest {
            bolt11,
            amount: lightning_amount,
            max_routing_fee,
        }))
    };
    let plan_lnurl = |target: LnurlTarget| -> Result<PlannedPay, CliError> {
        if onchain_flag {
            return Err(CliError::OnchainOptionForLightning);
        }
        Ok(PlannedPay::Lnurl(LnurlInvoiceRequest {
            target,
            amount: lightning_amount.ok_or(CliError::LnurlAmountMissing)?,
            max_routing_fee,
        }))
    };
    match (target, onchain_flag) {
        (Target::Bolt11, _) | (Target::Unknown, false) => plan_bolt11(input.destination),
        (Target::Lnurl(target), _) => plan_lnurl(target),
        (Target::OnChain { address, asked }, _) => plan_onchain(address, asked),
        (Target::Unknown, true) => plan_onchain(input.destination.trim().to_string(), None),
    }
}

/// Pays an invoice of the service's, giving it to `tell` before the daemon is asked to pay, so
/// a send whose outcome is lost can be tried again as that invoice.
async fn pay_lnurl(
    client: &Client,
    request: &LnurlInvoiceRequest,
    mut tell: impl FnMut(String),
) -> Result<SucceededPayment, Box<dyn Error>> {
    let mut interrupts = interrupts();
    let cancelled = CliError::Cancelled {
        path: Cow::Borrowed("/lnurl-invoices"),
    };
    let invoice = unless_interrupted(&mut interrupts, cancelled, async {
        Ok(client.create_lnurl_invoice(request).await?)
    })
    .await?;
    tell(format!("invoice {}", invoice.invoice));
    if invoice.clamped {
        tell(format!(
            "the service takes at most {}, so not everything is sent",
            invoice.amount
        ));
    }
    let payment = PaymentRequest {
        bolt11: invoice.invoice,
        amount: None,
        max_routing_fee: Some(invoice.max_routing_fee),
    };
    pay_with(client, &payment, false).await.map_err(|source| {
        if source
            .downcast_ref::<CliError>()
            .is_some_and(|err| matches!(err, CliError::LnurlReusedInvoice { .. }))
        {
            return source;
        }
        CliError::LnurlPayment {
            invoice: payment.bolt11,
            source,
        }
        .into()
    })
}

fn print_paid(paid: &SucceededPayment) -> Result<(), CliError> {
    print(
        "the payment sent",
        format!(
            "paid {}, routing fee {}",
            domain::shown(paid.amount),
            domain::shown(paid.fee)
        ),
    )
}

async fn run_pay(client: &Client, input: PayInput) -> Result<(), Box<dyn Error>> {
    match plan_pay(input)? {
        PlannedPay::Bolt11(request) => print_paid(&pay(client, &request).await?)?,
        PlannedPay::Lnurl(request) => {
            let paid = pay_lnurl(client, &request, |line| eprintln!("{line}")).await?;
            print_paid(&paid)?;
        }
        PlannedPay::OnChain {
            address,
            amount,
            fee,
            id,
            send_anyway,
        } => {
            let id = match id {
                None => OnchainSendId::random().map_err(CliError::Entropy)?,
                Some(id) => id,
            };
            let request = OnchainPaymentRequest {
                id,
                address,
                amount,
                fee,
                send_anyway,
            };
            let sent = pay_onchain(client, &request).await?;
            print_sent_onchain(
                "the on-chain payment sent",
                &sent,
                described_onchain_sent(&sent),
            )?;
        }
    }
    Ok(())
}

/// One line for `channel`: its ID, peer, state, amounts, funding and type.
fn described(channel: &Channel) -> String {
    let state = match channel.state {
        ChannelState::Closing => "closing",
        ChannelState::Offline => "offline",
        ChannelState::Opening => "opening",
        ChannelState::Usable => "usable",
    };
    let funding = channel.funding.as_ref().map_or_else(
        || "no funding yet".to_string(),
        |Funding {
             txid,
             vout,
             confirmations,
         }| {
            let depth: Cow<str> = match confirmations {
                Some(0) => "unconfirmed".into(),
                Some(1) => "1 confirmation".into(),
                Some(confirmations) => format!("{confirmations} confirmations").into(),
                None => "confirmations unknown".into(),
            };
            format!("funding {txid}:{vout} {depth}")
        },
    );
    let zero_conf = match channel.zero_conf {
        Some(true) => "zero-conf",
        Some(false) => "needs confirmations",
        None => "zero-conf unknown",
    };
    let commitments = match channel.commitments {
        Some(Commitments::Anchors) => "anchor commitments",
        Some(Commitments::Other) => "other commitments",
        Some(Commitments::ZeroFee) => "zero-fee commitments",
        None => "commitments unknown",
    };
    format!(
        "{} with {}: {state}, {} capacity, {} spendable, {} receivable, {funding}, {zero_conf}, \
         {commitments}",
        channel.id, channel.counterparty, channel.capacity, channel.spendable, channel.receivable
    )
}

async fn recover(
    client: &Client,
    fee_rate: Option<SatPerVb>,
    dry_run: bool,
) -> Result<(), Box<dyn Error>> {
    let found = client.recover(fee_rate, dry_run).await?;
    described_recovery(&found)
        .into_iter()
        .try_for_each(|line| print("the recovery", line))?;
    Ok(())
}

/// A recovery's lines (spec 01, The CLI).
fn described_recovery(found: &Recovery) -> Vec<String> {
    let new = found
        .new_sweeps
        .iter()
        .map(|sweep| format!("swept {} in {}, fee {}", sweep.swept, sweep.txid, sweep.fee));
    let pending = found.pending_sweeps.iter().map(|sweep| {
        format!(
            "waiting to confirm: {} in {}, fee {}",
            sweep.swept, sweep.txid, sweep.fee
        )
    });
    let previewed = found
        .previewed_sweeps
        .iter()
        .map(|preview| match &preview.replaces {
            Some(txid) => format!(
                "preview, nothing broadcast: would replace {txid} with {} from {} output(s), fee {}",
                preview.swept, preview.inputs, preview.fee
            ),
            None => format!(
                "preview, nothing broadcast: {} from {} output(s), fee {}",
                preview.swept, preview.inputs, preview.fee
            ),
        });
    let unconfirmed = (found.unconfirmed_outputs_count > 0).then(|| {
        format!(
            "Found {} unconfirmed force-close output(s) ({}) waiting for 1 confirmation; re-run \
             tender recover once confirmed.",
            found.unconfirmed_outputs_count, found.unconfirmed
        )
    });
    let skipped = (found.skipped_uneconomic_outputs > 0).then(|| {
        format!(
            "skipped {} output(s) worth less than the fee to spend them",
            found.skipped_uneconomic_outputs
        )
    });
    let lines: Vec<String> = new
        .chain(pending)
        .chain(previewed)
        .chain(unconfirmed)
        .chain(skipped)
        .collect();
    if lines.is_empty() {
        vec![
            "Nothing to recover. Recovery from the seed sweeps only channels the LSP has already \
             force-closed; a channel still open needs its channel state, or wait for the LSP to \
             force-close it."
                .to_string(),
        ]
    } else {
        lines
    }
}

/// What `tender channels` prints: a line per channel, or one saying there are none.
fn listed(channels: &[Channel]) -> Vec<String> {
    if channels.is_empty() {
        vec!["no channels".to_string()]
    } else {
        channels.iter().map(described).collect()
    }
}

fn described_pending(part: &PendingPart<String>) -> String {
    match part {
        PendingPart::BelowDust {
            amount,
            added,
            limit,
        } => format!("{amount} below_dust (would add {added}, limit {limit})"),
        PendingPart::BelowFee { amount, rate } => format!("{amount} below_fee ({rate})"),
        PendingPart::Closing {
            amount,
            channel,
            unlocks,
        } => match unlocks {
            Unlocks::AtHeight(height) => {
                format!("{amount} closing (channel {channel}, unlocks at block {height})")
            }
            Unlocks::Released { held: None } => {
                format!("{amount} closing (channel {channel}, released)")
            }
            Unlocks::Released {
                held: Some(ClosingHold::FeeOverLimit { estimate, limit }),
            } => format!(
                "{amount} closing (channel {channel}, released, sweep held: estimate {estimate}, limit {limit})"
            ),
            Unlocks::Released {
                held: Some(ClosingHold::FeeOverShare { fee, max_share }),
            } => format!(
                "{amount} closing (channel {channel}, released, sweep held: single-output fee {fee} over {max_share} limit)"
            ),
            Unlocks::Released {
                held: Some(ClosingHold::Uneconomic { fee }),
            } => format!(
                "{amount} closing (channel {channel}, released, sweep held: uneconomic, single-output fee {fee})"
            ),
        },
        PendingPart::FeeOverLimit {
            amount,
            estimate,
            limit,
        } => format!("{amount} fee_over_limit (estimate {estimate}, limit {limit})"),
        PendingPart::FeeOverShare {
            amount,
            fee,
            max_share,
        } => format!("{amount} fee_over_share (fee {fee}, max {max_share})"),
        PendingPart::IncomingPayment { amount } => format!("{amount} incoming_payment"),
        PendingPart::NoChannel { amount } => format!("{amount} no_channel"),
        PendingPart::Outgoing {
            amount,
            payment_hash,
            timeout_height,
        } => format!(
            "{amount} outgoing (payment {payment_hash}, can time out after block {timeout_height})"
        ),
        PendingPart::Splicing { amount, signed } => match signed {
            None => format!("{amount} splicing (negotiating)"),
            Some(SignedSplice {
                txid,
                confirmations,
            }) => {
                let depth: Cow<str> = match confirmations {
                    0 => "unconfirmed".into(),
                    1 => "1 confirmation".into(),
                    n => format!("{n} confirmations").into(),
                };
                format!("{amount} splicing ({txid}, {depth})")
            }
        },
        PendingPart::Unconfirmed { amount, txid } => format!("{amount} unconfirmed ({txid})"),
        PendingPart::Waiting { amount } => format!("{amount} waiting"),
    }
}

/// What the user must do for a close that waits for coins.
fn described_close_need(need: CloseFundingNeeded) -> String {
    let CloseFundingNeeded {
        min,
        recommended,
        unconfirmed,
    } = need;
    if need.covered_by_unconfirmed() {
        return format!(
            "a close is waiting for your unconfirmed deposit of {unconfirmed} to confirm before \
             it broadcasts"
        );
    }
    let arriving = if unconfirmed.0 == 0 {
        String::new()
    } else {
        format!("; {unconfirmed} is unconfirmed so far")
    };
    format!(
        "a close needs confirmed on-chain coins to broadcast: deposit at least {min} \
         ({recommended} recommended) to an address from `tender address`{arriving}"
    )
}

fn or_unknown(value: Option<impl Display>) -> String {
    value.map_or_else(|| "unknown".to_string(), |value| value.to_string())
}

#[expect(clippy::too_many_lines, reason = "one arm per kind of entry")]
fn described_kind(kind: &ActivityKind) -> String {
    match kind {
        ActivityKind::AnchorBump {
            channel_id,
            confirmations,
            fee,
            state,
            txid,
        } => format!(
            "anchor_bump {txid} {state}, confirmations {confirmations}, fee {}, channel {}",
            or_unknown(*fee),
            or_unknown(channel_id.as_ref())
        ),
        ActivityKind::ChannelClose {
            channel_id,
            claimed,
            close,
            fee,
            funding,
            unlock_height,
        } => {
            let how = match close {
                Close::Cooperative { balance, stage } => match stage {
                    CooperativeStage::Closing => {
                        format!("cooperative, balance before {}", or_unknown(*balance))
                    }
                    CooperativeStage::Settled { loss } => format!(
                        "cooperative, balance before {}, loss {}",
                        or_unknown(*balance),
                        or_unknown(*loss)
                    ),
                },
                Close::Forced { how, .. } => match how {
                    Forced::LocalForce => "local_force",
                    Forced::Other => "other",
                    Forced::RemoteForce => "remote_force",
                    Forced::Revoked => "revoked",
                }
                .to_string(),
            };
            let funding = funding.as_ref().map_or_else(
                || "unknown".to_string(),
                |outpoint| format!("{}:{}", outpoint.txid, outpoint.vout),
            );
            let unlock = unlock_height
                .map_or_else(String::new, |height| format!(", unlocks at block {height}"));
            format!(
                "channel_close {channel_id} {}, {how}, claimed {claimed}, fee {}, funding \
                 {funding}{unlock}",
                close.state(),
                or_unknown(*fee)
            )
        }
        ActivityKind::LnReceive {
            amount,
            fee,
            payment_hash,
        } => format!("ln_receive {amount}, fee {fee}, payment {payment_hash}"),
        ActivityKind::LnSend {
            amount,
            failure,
            fee,
            payment_hash,
        } => {
            let failure = failure
                .as_ref()
                .map_or_else(String::new, |failure| format!(", failure {failure}"));
            format!(
                "ln_send {amount}, fee {}, payment {payment_hash}{failure}",
                or_unknown(*fee)
            )
        }
        ActivityKind::OnchainDeposit {
            amount,
            confirmations,
            state,
            txid,
        } => format!("onchain_deposit {amount}, {txid} {state}, confirmations {confirmations}"),
        ActivityKind::OnchainSend {
            address,
            amount,
            confirmations,
            fee,
            id,
            returned,
            state,
            txid,
        } => format!(
            "onchain_send {} to {address}, fee {}, returned {returned}, {state}, txid {}, \
             confirmations {confirmations}, id {id}",
            or_unknown(*amount),
            or_unknown(*fee),
            or_unknown(txid.as_ref())
        ),
        ActivityKind::SpliceIn {
            added,
            confirmations,
            fee,
            state,
            txid,
        } => format!(
            "splice_in {added}, fee {fee}, {state}, txid {}, confirmations {confirmations}",
            or_unknown(txid.as_ref())
        ),
        ActivityKind::Unattributed => "unattributed".to_string(),
    }
}

fn described_entry(entry: &ActivityEntry) -> String {
    let finality = if entry.finalized {
        "final"
    } else {
        "not final"
    };
    format!(
        "{} {} {} ({finality}): {} [{}]",
        rfc3339(entry.created_at),
        entry.status,
        or_unknown(entry.delta),
        described_kind(&entry.kind),
        entry.id
    )
}

fn described_checkpoint(checkpoint: Checkpoint) -> String {
    format!(
        "checkpoint: {} folded entries summing to {}, opening balance {}, updated {}",
        checkpoint.count,
        checkpoint.balance,
        or_unknown(checkpoint.opening_balance),
        rfc3339(checkpoint.updated_at)
    )
}

/// The lines every page ends with, and the one an empty page is.
fn paged(mut lines: Vec<String>, footer: Option<String>, next: Option<&Cursor>) -> Vec<String> {
    if lines.is_empty() {
        lines.push("no entries on this page".to_string());
    }
    lines.extend(footer);
    lines.extend(next.map(|next| format!("next cursor: {next}")));
    lines
}

/// What `tender activity` prints.
fn listed_activity(page: &ActivityPage) -> Vec<String> {
    let entries = page
        .entries
        .iter()
        .map(|item| match item {
            ActivityItem::Entry(entry) => described_entry(entry),
            ActivityItem::Problem { id, problem } => {
                format!("unreadable entry {}: {problem}", or_unknown(*id))
            }
        })
        .collect();
    paged(
        entries,
        page.checkpoint.map(described_checkpoint),
        page.next.as_ref(),
    )
}

fn described_invoice(listed: &ListedInvoice) -> String {
    let state = match &listed.invoice.state {
        InvoiceState::Expired => "expired".to_string(),
        InvoiceState::Open { failure: None } => "open".to_string(),
        InvoiceState::Open {
            failure: Some(failure),
        } => format!("open (last payment failed: {failure})"),
        InvoiceState::Paid(paid) => format!(
            "paid (received {}, the LSP withheld {})",
            paid.received, paid.withheld
        ),
    };
    format!(
        "{} {state} {}, payment {}, expires {}, description {:?}",
        rfc3339(listed.created_at),
        or_unknown(listed.amount),
        listed.payment_hash,
        or_unknown(listed.expires_at.map(rfc3339)),
        listed.description
    )
}

/// What `tender invoices` prints.
fn listed_invoices(page: &InvoicePage) -> Vec<String> {
    let entries = page
        .entries
        .iter()
        .map(|item| match item {
            InvoiceItem::Invoice(listed) => described_invoice(listed),
            InvoiceItem::Problem {
                payment_hash,
                created_at,
                problem,
            } => format!(
                "unreadable invoice {}, created {}: {problem}",
                or_unknown(payment_hash.as_ref()),
                or_unknown(created_at.map(rfc3339))
            ),
        })
        .collect();
    paged(entries, None, page.next.as_ref())
}

async fn activity(client: &Client, cursor: Option<Cursor>) -> Result<(), Box<dyn Error>> {
    let page = client.activity(cursor.as_ref()).await?;
    listed_activity(&page)
        .into_iter()
        .try_for_each(|line| print("the activity", line))?;
    Ok(())
}

async fn invoices(client: &Client, cursor: Option<Cursor>) -> Result<(), Box<dyn Error>> {
    let page = client.invoices(cursor.as_ref()).await?;
    listed_invoices(&page)
        .into_iter()
        .try_for_each(|line| print("the invoices", line))?;
    Ok(())
}

/// Prints the balance, warning of funds it leaves out and of a chain view older than `max_age`.
async fn balance(client: &Client, max_age: MaxAge) -> Result<(), Box<dyn Error>> {
    // Read first, so a clock that fails prints no balance.
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(CliError::ClockBeforeEpoch)?;
    let balance = client.balance().await?;
    print(
        "the balance",
        format!(
            "{} spendable, {} pending",
            balance.spendable, balance.pending
        ),
    )?;
    for part in &balance.pending_parts {
        print(
            "a pending balance part",
            format!("  {}", described_pending(part)),
        )?;
    }
    if let Some(need) = balance.close_needs_coins {
        print("the close deposit", described_close_need(need))?;
    }
    if balance.uncounted {
        eprintln!(
            "warning: some funds of a closing or closed channel, a send in flight that is not \
             known to be pending, an unrecorded splice-in, or unaccounted locked coins may not \
             be in this balance"
        );
    }
    match freshness(now, balance.synced_at, max_age) {
        Freshness::Current => {}
        Freshness::Stale { synced_at, age } => eprintln!(
            "warning: the balance is as of {}, {} s ago; a close or a confirmation since is \
             not in it",
            rfc3339(synced_at),
            age.as_secs()
        ),
        Freshness::Unsynced => eprintln!(
            "warning: the node's wallets have not both synced with the chain yet; a close or a \
             confirmation may not be in this balance"
        ),
    }
    Ok(())
}

async fn run(cli: Cli) -> Result<(), Box<dyn Error>> {
    let socket = socket_path(
        cli.socket,
        cli.network,
        std::env::var_os("XDG_RUNTIME_DIR").map(Into::into),
    )?;
    let client = Client::new(socket.clone());
    match cli.command {
        Command::Activity { cursor } => activity(&client, cursor).await?,
        Command::Address => {
            let address = client.create_address().await?;
            print("the address", address)?;
        }
        Command::Balance { max_age_secs } => {
            balance(&client, MaxAge(Duration::from_secs(max_age_secs))).await?;
        }
        Command::Bump { id, fee_rate } => {
            let outcome = bump_onchain(&client, id, fee_rate).await?;
            print_bump_outcome(&outcome)?;
        }
        Command::Channels => {
            let channels = client.channels().await?;
            listed(&channels)
                .into_iter()
                .try_for_each(|line| print("the channels", line))?;
        }
        Command::Close {
            channel,
            force,
            yes,
        } => close(&client, channel, close_mode(force, yes)?).await?,
        Command::Info => {
            let node = client.node().await?;
            print("the node ID", node.id())?;
        }
        Command::Invoices { cursor } => invoices(&client, cursor).await?,
        Command::Pay {
            destination,
            amount,
            amount_msat,
            all,
            max_routing_fee_msat,
            fee_priority,
            fee_rate,
            below_estimate,
            id,
            send_anyway,
        } => {
            run_pay(
                &client,
                PayInput {
                    destination,
                    amount,
                    amount_msat,
                    all,
                    max_routing_fee_msat,
                    fee_priority,
                    fee_rate,
                    below_estimate,
                    id,
                    send_anyway,
                    network: cli.network,
                },
            )
            .await?;
        }
        Command::Receive {
            amount_msat,
            description,
            expiry_secs,
        } => {
            let request = InvoiceRequest {
                amount: Msat(amount_msat),
                description,
                expiry_secs,
            };
            let paid = receive(&client, &request).await?;
            print(
                "the payment received",
                format!(
                    "received {}, the LSP withheld {}",
                    paid.received, paid.withheld
                ),
            )?;
        }
        Command::Recover { fee_rate, dry_run } => recover(&client, fee_rate, dry_run).await?,
        Command::Web { port, allow_send } => serve_web(port, allow_send, socket).await?,
    }
    Ok(())
}

async fn serve_web(port: Port, allow_send: bool, socket: PathBuf) -> Result<(), Box<dyn Error>> {
    let options = Options {
        allow_send,
        port,
        socket,
        assets: tender_web::ASSETS,
    };
    let terminal = Terminal {
        stdin: io::BufReader::new(io::stdin()),
        stdout: io::stdout(),
        stderr: io::stderr(),
    };
    bridge::serve(options, terminal, stops()).await?;
    Ok(())
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Err(error) => {
            eprintln!("error: starting a runtime: {error}");
            return ExitCode::FAILURE;
        }
        Ok(runtime) => runtime,
    };
    match runtime.block_on(run(cli)) {
        Err(error) => {
            eprintln!("error: {}", causes(&*error));
            ExitCode::FAILURE
        }
        Ok(()) => ExitCode::SUCCESS,
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use client::conflict;
    use domain::{EventError, parse_event};
    use serde_json::{Value, json};

    use super::*;

    const AT: &str = "/payments/09090909090909090909090909090909090909090909090909090909090909c9";

    fn refused(kind: &str, fields: &Value, location: Option<&str>) -> Box<dyn Error> {
        posted(Err(conflict(kind, fields, location))).unwrap_err()
    }

    #[test]
    fn a_post_answered_with_a_send_to_the_invoice_follows_that_send() {
        let found = posted(Err(conflict(
            "/problems/payment-exists",
            &Value::Null,
            Some(AT),
        )));
        assert_eq!(found.ok(), Some(Posted::Earlier(AT.to_string())));
        let found = refused("/problems/payment-exists", &Value::Null, None);
        assert!(
            matches!(
                found.downcast_ref(),
                Some(ClientError::InvalidProblem { .. })
            ),
            "{found:?}"
        );
    }

    #[test]
    fn a_post_answered_with_a_send_to_another_invoice_is_refused_naming_both() {
        let (pays, sent) = ("07".repeat(32), "09".repeat(31) + "c9");
        let found = refused(
            "/problems/other-invoice-sent",
            &json!({ "payment_hash": pays, "sent_payment_hash": sent }),
            Some(AT),
        );
        let Some(CliError::SentToAnother {
            pays: found_pays,
            sent: found_sent,
            path,
            refusal,
        }) = found.downcast_ref()
        else {
            panic!("{found:?}");
        };
        assert_eq!(
            (
                found_pays.to_string(),
                found_sent.to_string(),
                path.as_str()
            ),
            (pays, sent, AT)
        );
        assert!(
            matches!(**refusal, ClientError::Answered { .. }),
            "{refusal:?}"
        );
        let found = refused("/problems/other-invoice-sent", &Value::Null, Some(AT));
        assert!(
            matches!(
                found.downcast_ref(),
                Some(ClientError::InvalidProblem { .. })
            ),
            "{found:?}"
        );
    }

    #[test]
    fn a_post_answered_with_another_problem_is_that_problem() {
        let found = refused("/problems/id-reused", &Value::Null, Some(AT));
        assert!(
            matches!(
                found.downcast_ref(),
                Some(ClientError::Answered {
                    status: hyper::StatusCode::CONFLICT,
                    ..
                })
            ),
            "{found:?}"
        );
    }

    #[test]
    fn a_post_that_made_a_send_follows_it_at_its_location() {
        let made = |location: Option<&str>| {
            posted(Ok(Answer {
                location: location.map(str::to_string),
                resource: Payment {
                    amount: None,
                    state: PaymentState::Pending,
                },
            }))
        };
        assert_eq!(made(Some(AT)).ok(), Some(Posted::New(AT.to_string())));
        let found = made(None).unwrap_err();
        assert!(
            matches!(
                found.downcast_ref(),
                Some(CliError::NoLocation { what: "payment" })
            ),
            "{found:?}"
        );
    }

    #[test]
    fn a_send_read_pending_is_followed_and_one_that_ended_is_pays_ending() {
        let read = |state| Payment {
            amount: Some(Msat(1_000_000)),
            state,
        };
        assert_eq!(payment_end(read(PaymentState::Pending)), None);
        assert_eq!(
            payment_end(read(PaymentState::Succeeded {
                fee: Some(Msat(1_000))
            })),
            Some(PaymentEnd::Succeeded(SucceededPayment {
                amount: Some(Msat(1_000_000)),
                fee: Some(Msat(1_000)),
            }))
        );
        assert_eq!(
            payment_end(read(PaymentState::Failed { failure: None })),
            Some(PaymentEnd::Failed(None))
        );
        let ended = paid(AT.to_string(), PaymentEnd::Failed(None)).unwrap_err();
        assert!(
            matches!(
                ended.downcast_ref(),
                Some(CliError::PaymentFailed { path, failure: None }) if path == AT
            ),
            "{ended:?}"
        );
    }

    fn usable() -> Channel {
        Channel {
            id: "01".repeat(32),
            counterparty: "02".repeat(33),
            state: ChannelState::Usable,
            capacity: Msat(74_800_000),
            spendable: Msat(68_000_000),
            receivable: Msat(5_800_000),
            funding: Some(Funding {
                txid: "ab".repeat(32),
                vout: 1,
                confirmations: Some(0),
            }),
            zero_conf: Some(true),
            commitments: Some(Commitments::ZeroFee),
        }
    }

    #[test]
    fn a_channel_is_one_line_of_its_details() {
        assert_eq!(
            listed(&[usable()]),
            [format!(
                "{} with {}: usable, 74800000 msat capacity, 68000000 msat spendable, 5800000 \
                 msat receivable, funding {}:1 unconfirmed, zero-conf, zero-fee commitments",
                "01".repeat(32),
                "02".repeat(33),
                "ab".repeat(32)
            )]
        );
    }

    #[test]
    fn a_wallet_with_no_channel_says_so() {
        assert_eq!(listed(&[]), ["no channels"]);
    }

    #[test]
    #[expect(clippy::too_many_lines, reason = "one case per kind of part")]
    fn every_pending_part_renders_its_amount_reason_and_fields() {
        use tender_core::fee_rate::{MaxSpliceInFeeRate, SatPerVb};
        use tender_core::splice_in::MaxSpliceInFeeShare;

        assert_eq!(
            described_pending(&PendingPart::BelowDust {
                amount: Msat(766_000),
                added: Msat(545_000),
                limit: Msat(546_000),
            }),
            "766000 msat below_dust (would add 545000 msat, limit 546000 msat)"
        );
        assert_eq!(
            described_pending(&PendingPart::BelowFee {
                amount: Msat(69_000),
                rate: SatPerVb::new(2).unwrap(),
            }),
            "69000 msat below_fee (2 sat/vB)"
        );
        let closing = |amount, unlocks| PendingPart::Closing {
            amount: Msat(amount),
            channel: "cc".to_string(),
            unlocks,
        };
        assert_eq!(
            described_pending(&closing(40_000_000, Unlocks::AtHeight(144))),
            "40000000 msat closing (channel cc, unlocks at block 144)"
        );
        assert_eq!(
            described_pending(&closing(40_000_000, Unlocks::Released { held: None })),
            "40000000 msat closing (channel cc, released)"
        );
        assert_eq!(
            described_pending(&closing(
                40_000_000,
                Unlocks::Released {
                    held: Some(ClosingHold::FeeOverLimit {
                        estimate: SatPerVb::new(50).unwrap(),
                        limit: tender_core::fee_rate::MaxSweepFeeRate::default(),
                    }),
                }
            )),
            "40000000 msat closing (channel cc, released, sweep held: estimate 50 sat/vB, limit 25 sat/vB)"
        );
        assert_eq!(
            described_pending(&closing(
                4_000_000,
                Unlocks::Released {
                    held: Some(ClosingHold::FeeOverShare {
                        fee: Msat(3_019_000),
                        max_share: tender_core::closing::MaxSweepFeeShare::default(),
                    }),
                }
            )),
            "4000000 msat closing (channel cc, released, sweep held: single-output fee 3019000 msat over 30% limit)"
        );
        assert_eq!(
            described_pending(&closing(
                400_000,
                Unlocks::Released {
                    held: Some(ClosingHold::Uneconomic { fee: Msat(111_000) }),
                }
            )),
            "400000 msat closing (channel cc, released, sweep held: uneconomic, single-output fee 111000 msat)"
        );
        assert_eq!(
            described_pending(&PendingPart::FeeOverLimit {
                amount: Msat(100_000_000),
                estimate: SatPerVb::new(26).unwrap(),
                limit: MaxSpliceInFeeRate::default(),
            }),
            "100000000 msat fee_over_limit (estimate 26 sat/vB, limit 25 sat/vB)"
        );
        assert_eq!(
            described_pending(&PendingPart::FeeOverShare {
                amount: Msat(1_449_000),
                fee: Msat(435_000),
                max_share: MaxSpliceInFeeShare::default(),
            }),
            "1449000 msat fee_over_share (fee 435000 msat, max 30%)"
        );
        assert_eq!(
            described_pending(&PendingPart::IncomingPayment {
                amount: Msat(5_000),
            }),
            "5000 msat incoming_payment"
        );
        assert_eq!(
            described_pending(&PendingPart::NoChannel {
                amount: Msat(50_000_000),
            }),
            "50000000 msat no_channel"
        );
        assert_eq!(
            described_pending(&PendingPart::Outgoing {
                amount: Msat(1_001_000),
                payment_hash: "ee".to_string(),
                timeout_height: 344,
            }),
            "1001000 msat outgoing (payment ee, can time out after block 344)"
        );
        assert_eq!(
            described_pending(&PendingPart::Splicing {
                amount: Msat(49_565_000),
                signed: None,
            }),
            "49565000 msat splicing (negotiating)"
        );
        assert_eq!(
            described_pending(&PendingPart::Splicing {
                amount: Msat(49_565_000),
                signed: Some(SignedSplice {
                    txid: "aa".to_string(),
                    confirmations: 0,
                }),
            }),
            "49565000 msat splicing (aa, unconfirmed)"
        );
        assert_eq!(
            described_pending(&PendingPart::Splicing {
                amount: Msat(49_565_000),
                signed: Some(SignedSplice {
                    txid: "aa".to_string(),
                    confirmations: 1,
                }),
            }),
            "49565000 msat splicing (aa, 1 confirmation)"
        );
        assert_eq!(
            described_pending(&PendingPart::Unconfirmed {
                amount: Msat(50_000_000),
                txid: "bb".to_string(),
            }),
            "50000000 msat unconfirmed (bb)"
        );
        assert_eq!(
            described_pending(&PendingPart::Waiting {
                amount: Msat(20_000_000),
            }),
            "20000000 msat waiting"
        );
    }

    #[test]
    fn what_the_daemon_does_not_know_yet_is_said() {
        let opening = Channel {
            state: ChannelState::Opening,
            funding: None,
            zero_conf: None,
            commitments: None,
            ..usable()
        };
        let line = described(&opening);
        assert!(
            line.ends_with(
                "opening, 74800000 msat capacity, 68000000 msat spendable, 5800000 msat \
                 receivable, no funding yet, zero-conf unknown, commitments unknown"
            ),
            "{line}"
        );
    }

    #[test]
    fn a_funding_says_how_deep_it_is() {
        let at = |confirmations| {
            described(&Channel {
                funding: Some(Funding {
                    txid: "ab".repeat(32),
                    vout: 1,
                    confirmations,
                }),
                ..usable()
            })
        };
        assert!(at(Some(1)).contains(":1 1 confirmation,"));
        assert!(at(Some(6)).contains(":1 6 confirmations,"));
        assert!(at(None).contains(":1 confirmations unknown,"));
    }

    #[test]
    fn an_end_of_the_followed_resource_is_ending() {
        let event = parse_event("payment_succeeded", r#"{"path":"/payments/07"}"#).unwrap();
        assert_eq!(seen_payment(event, "/payments/07"), Seen::Ending);
    }

    #[test]
    fn a_failure_of_the_followed_send_is_ending() {
        let event = parse_event(
            "payment_failed",
            r#"{"path":"/payments/07","failure":{"reason":"route_not_found"}}"#,
        )
        .unwrap();
        assert_eq!(seen_payment(event, "/payments/07"), Seen::Ending);
    }

    #[test]
    fn an_end_of_another_resource_is_other() {
        let event = parse_event("payment_succeeded", r#"{"path":"/payments/08"}"#).unwrap();
        assert_eq!(seen_payment(event, "/payments/07"), Seen::Other);
    }

    #[test]
    fn an_event_about_it_that_ends_nothing_is_aside() {
        let event = parse_event(
            "invoice_payment_failed",
            r#"{"path":"/invoices/07","failure":{"reason":"other"}}"#,
        )
        .unwrap();
        assert!(matches!(
            seen_invoice(event, "/invoices/07"),
            Seen::Aside(_)
        ));
    }

    #[test]
    fn a_known_event_with_bad_data_is_an_error_not_skipped() {
        assert!(matches!(
            parse_event("payment_succeeded", "{}"),
            Err(EventError::Json { .. })
        ));
    }

    #[test]
    fn an_unknown_event_is_other_whatever_its_data() {
        let event = parse_event("channel_ready", "not json").unwrap();
        assert_eq!(seen_payment(event, "/payments/07"), Seen::Other);
    }

    #[test]
    fn a_named_socket_wins_over_the_networks_default() {
        let socket = socket_path(
            Some("/tmp/w.sock".into()),
            Some(Network::Signet),
            Some("/run/user/1000".into()),
        );
        assert_eq!(socket.unwrap(), PathBuf::from("/tmp/w.sock"));
    }

    #[test]
    fn the_socket_defaults_under_the_runtime_dir_in_the_networks_directory() {
        for (network, path) in [
            (
                Network::Regtest,
                "/run/user/1000/tender/regtest/tenderd.sock",
            ),
            (Network::Signet, "/run/user/1000/tender/signet/tenderd.sock"),
        ] {
            let socket = socket_path(None, Some(network), Some("/run/user/1000".into()));
            assert_eq!(socket.unwrap(), PathBuf::from(path));
        }
    }

    #[test]
    fn no_socket_and_no_network_is_refused() {
        assert!(matches!(
            socket_path(None, None, Some("/run/user/1000".into())),
            Err(CliError::NoNetwork)
        ));
    }

    #[test]
    fn no_socket_and_no_runtime_dir_is_refused() {
        assert!(matches!(
            socket_path(None, Some(Network::Regtest), None),
            Err(CliError::NoSocket)
        ));
    }

    #[test]
    fn a_lag_is_lagged() {
        let event = parse_event("lagged", r#"{"missed":3}"#).unwrap();
        assert_eq!(seen_payment(event, "/payments/07"), Seen::Lagged);
    }

    fn connect(kind: io::ErrorKind) -> ClientError {
        ClientError::Connect {
            socket: "/run/tenderd.sock".to_string(),
            source: kind.into(),
        }
    }

    fn payment(next: Result<Option<StreamEvent>, ClientError>) -> Received<Infallible, PaymentEnd> {
        received(next, |event| seen_payment(event, "/payments/07")).unwrap()
    }

    #[test]
    fn a_stream_that_ends_or_a_daemon_away_is_ended() {
        assert_eq!(payment(Ok(None)), Received::Ended);
        assert_eq!(
            payment(Err(connect(io::ErrorKind::ConnectionRefused))),
            Received::Ended
        );
    }

    #[test]
    fn a_stream_error_with_the_daemon_there_is_returned_as_it_is() {
        let refused = received(Err(connect(io::ErrorKind::PermissionDenied)), |event| {
            seen_payment(event, "/payments/07")
        });
        let Err(ClientError::Connect { source, .. }) = refused else {
            panic!("not the connect error: {refused:?}");
        };
        assert_eq!(source.kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn an_event_is_seen_as_the_follower_reads_it() {
        let event = parse_event("payment_succeeded", r#"{"path":"/payments/07"}"#).unwrap();
        assert_eq!(payment(Ok(Some(event))), Received::Seen(Seen::Ending));
    }

    #[test]
    fn an_ended_stream_resubscribes_after_a_pause_and_a_lag_at_once() {
        assert_eq!(
            step::<Infallible, PaymentEnd>(Received::Ended),
            Step::Resubscribe { after: Some(RETRY) }
        );
        assert_eq!(
            step::<Infallible, PaymentEnd>(Received::Seen(Seen::Lagged)),
            Step::Resubscribe { after: None }
        );
    }

    #[test]
    fn an_event_that_may_end_it_reads_it_at_once_and_another_waits() {
        assert_eq!(
            step::<Infallible, PaymentEnd>(Received::Seen(Seen::Ending)),
            Step::Read
        );
        assert_eq!(
            step::<Infallible, PaymentEnd>(Received::Seen(Seen::Other)),
            Step::Wait
        );
    }

    #[test]
    fn an_aside_is_passed_on() {
        assert_eq!(
            step::<_, PaymentEnd>(Received::Seen(Seen::Aside(7))),
            Step::Aside(7)
        );
    }

    /// A stream of these events, then an error that ends a follow still waiting.
    struct Sent(std::vec::IntoIter<StreamEvent>);

    impl Stream for Sent {
        fn next(&mut self) -> impl Future<Output = Result<Option<StreamEvent>, ClientError>> {
            let spent = || connect(io::ErrorKind::PermissionDenied);
            std::future::ready(self.0.next().map(Some).ok_or_else(spent))
        }

        fn resubscribe(&mut self) -> impl Future<Output = Result<(), ClientError>> {
            std::future::ready(Ok(()))
        }
    }

    /// Follows the invoice at `/invoices/07` over its expiry at `path`, a read giving `read`.
    async fn follow_expiry(
        path: &str,
        read: Option<InvoiceEnd>,
    ) -> Result<InvoiceEnd, Box<dyn Error>> {
        let data = format!(r#"{{"path":"{path}"}}"#);
        let event = parse_event("invoice_expired", &data).unwrap();
        let read = std::cell::Cell::new(Some(read));
        follow(
            Sent(vec![event].into_iter()),
            |event| seen_invoice(event, "/invoices/07"),
            move || std::future::ready(Ok(read.take().expect("one read"))),
            |end| end,
            |_| {},
        )
        .await
    }

    #[tokio::test]
    async fn an_invoice_read_open_after_its_expired_event_ends_as_expired() {
        let end = follow_expiry("/invoices/07", None).await;
        assert_eq!(end.unwrap(), InvoiceEnd::Expired);
    }

    #[tokio::test]
    async fn an_invoice_read_paid_after_its_expired_event_ends_as_paid() {
        let paid = Paid {
            received: Msat(1_000),
            withheld: Msat(0),
        };
        let end = follow_expiry("/invoices/07", Some(InvoiceEnd::Paid(paid))).await;
        assert_eq!(end.unwrap(), InvoiceEnd::Paid(paid));
    }

    #[tokio::test]
    async fn another_invoices_expired_event_does_not_end_a_follow() {
        let end = follow_expiry("/invoices/08", None).await;
        let error = end.unwrap_err();
        let error = error.downcast_ref::<ClientError>();
        assert!(error.is_some_and(|error| !error.unavailable()), "{error:?}");
    }

    const REGTEST_ADDR: &str = "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080";
    const MAINNET_ADDR: &str = "bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4";

    fn pay_input(destination: &str) -> PayInput {
        PayInput {
            destination: destination.to_string(),
            amount: None,
            amount_msat: None,
            all: false,
            max_routing_fee_msat: None,
            fee_priority: None,
            fee_rate: None,
            below_estimate: false,
            id: None,
            send_anyway: false,
            network: None,
        }
    }

    #[test]
    fn pay_amount_parses_msat_or_all_and_refuses_other_text() {
        assert_eq!("all".parse::<PayAmount>(), Ok(PayAmount::All));
        assert_eq!(
            "50000000".parse::<PayAmount>(),
            Ok(PayAmount::Msat(Msat(50_000_000)))
        );
        assert!(matches!(
            "50sat".parse::<PayAmount>(),
            Err(InvalidPayAmount { .. })
        ));
    }

    #[test]
    fn plan_pay_routes_addresses_and_bip321_uris_and_refuses_mismatched_amounts() {
        let bare = plan_pay(PayInput {
            amount: Some(PayAmount::Msat(Msat(50_000_000))),
            fee_rate: SatPerKvb::new(500).ok(),
            below_estimate: true,
            send_anyway: true,
            ..pay_input(REGTEST_ADDR)
        })
        .unwrap();
        assert_eq!(
            bare,
            PlannedPay::OnChain {
                address: REGTEST_ADDR.to_string(),
                amount: SendAmount::Exact(Msat(50_000_000)),
                fee: Some(FeeSelection::Custom(NamedRate {
                    rate: SatPerKvb::new(500).unwrap(),
                    below_estimate: true,
                })),
                id: None,
                send_anyway: true,
            }
        );

        let uri = format!("bitcoin:{REGTEST_ADDR}?amount=0.0005");
        let from_uri = plan_pay(pay_input(&uri)).unwrap();
        assert_eq!(
            from_uri,
            PlannedPay::OnChain {
                address: REGTEST_ADDR.to_string(),
                amount: SendAmount::Exact(Msat(50_000_000)),
                fee: None,
                id: None,
                send_anyway: false,
            }
        );

        let same_amount = plan_pay(PayInput {
            amount: Some(PayAmount::Msat(Msat(50_000_000))),
            ..pay_input(&uri)
        })
        .unwrap();
        assert_eq!(same_amount, from_uri);

        let mismatch = plan_pay(PayInput {
            amount: Some(PayAmount::Msat(Msat(60_000_000))),
            ..pay_input(&uri)
        })
        .unwrap_err();
        assert!(matches!(
            mismatch,
            CliError::UriAmountMismatch {
                asked: Sat(50_000),
                asked_msat: Msat(50_000_000),
                given: Msat(60_000_000),
            }
        ));

        let uri_with_all = plan_pay(PayInput {
            amount: Some(PayAmount::All),
            ..pay_input(&uri)
        })
        .unwrap_err();
        assert!(matches!(
            uri_with_all,
            CliError::UriAmountWithAll { asked: Sat(50_000) }
        ));

        let missing_amount = plan_pay(pay_input(REGTEST_ADDR)).unwrap_err();
        assert!(matches!(missing_amount, CliError::OnchainAmountMissing));

        let wrong_net_with_amount = plan_pay(PayInput {
            amount: Some(PayAmount::Msat(Msat(50_000_000))),
            network: Some(Network::Regtest),
            ..pay_input(MAINNET_ADDR)
        })
        .unwrap();
        assert!(matches!(
            wrong_net_with_amount,
            PlannedPay::OnChain { address, .. } if address == MAINNET_ADDR
        ));
    }

    #[test]
    fn plan_pay_refuses_incompatible_flags_and_double_amounts() {
        assert!(matches!(
            plan_pay(PayInput {
                amount: Some(PayAmount::Msat(Msat(1_000))),
                amount_msat: Some(1_000),
                ..pay_input(REGTEST_ADDR)
            }),
            Err(CliError::AmountGivenTwice)
        ));
        assert!(matches!(
            plan_pay(PayInput {
                amount: Some(PayAmount::Msat(Msat(50_000_000))),
                max_routing_fee_msat: Some(1_000),
                ..pay_input(REGTEST_ADDR)
            }),
            Err(CliError::RoutingFeeOnChain)
        ));
        assert!(matches!(
            plan_pay(PayInput {
                amount: Some(PayAmount::Msat(Msat(50_000_000))),
                below_estimate: true,
                ..pay_input(REGTEST_ADDR)
            }),
            Err(CliError::BelowEstimateWithoutRate)
        ));
    }

    #[test]
    fn plan_pay_routes_expired_bolt11_to_payments_and_refuses_onchain_options() {
        use tender_ldk_engine::bitcoin::secp256k1::{Secp256k1, SecretKey};
        use tender_ldk_engine::lightning_invoice::{Currency, InvoiceBuilder};
        use tender_ldk_engine::lightning_types::payment::{
            PaymentHash as LdkPaymentHash, PaymentSecret,
        };

        let secp = Secp256k1::new();
        let key = SecretKey::from_slice(&[0x42; 32]).unwrap();
        let invoice = InvoiceBuilder::new(Currency::Regtest)
            .description("expired".to_string())
            .payment_hash(LdkPaymentHash([7; 32]))
            .payment_secret(PaymentSecret([9; 32]))
            .timestamp(UNIX_EPOCH + Duration::from_secs(10))
            .expiry_time(Duration::from_secs(60))
            .min_final_cltv_expiry_delta(144)
            .build_signed(|hash| secp.sign_ecdsa_recoverable(hash, &key))
            .unwrap()
            .to_string();

        let planned = plan_pay(PayInput {
            amount: Some(PayAmount::Msat(Msat(1_000_000))),
            ..pay_input(&invoice)
        })
        .unwrap();
        assert_eq!(
            planned,
            PlannedPay::Bolt11(PaymentRequest {
                bolt11: invoice.clone(),
                amount: Some(SendAmount::Exact(Msat(1_000_000))),
                max_routing_fee: None,
            })
        );

        let bip321 = format!("bitcoin:{REGTEST_ADDR}?lightning={invoice}");
        assert!(matches!(
            plan_pay(pay_input(&bip321)).unwrap(),
            PlannedPay::Bolt11(_)
        ));

        for bad in [
            PayInput {
                fee_rate: SatPerKvb::new(2_000).ok(),
                ..pay_input(&invoice)
            },
            PayInput {
                send_anyway: true,
                ..pay_input(&invoice)
            },
        ] {
            assert!(matches!(
                plan_pay(bad),
                Err(CliError::OnchainOptionForLightning)
            ));
        }
        assert_eq!(
            plan_pay(PayInput {
                all: true,
                ..pay_input(&invoice)
            })
            .unwrap(),
            PlannedPay::Bolt11(PaymentRequest {
                bolt11: invoice.clone(),
                amount: Some(SendAmount::All),
                max_routing_fee: None,
            })
        );
    }

    #[test]
    fn onchain_events_and_end_rendering_pin_confirming_confirmed_conflicted_and_failed() {
        let id_hex = "ab".repeat(32);
        let path = format!("/onchain-payments/{id_hex}");
        for (kind, data) in [
            (
                "onchain_payment_confirming",
                format!(r#"{{"path":"{path}"}}"#),
            ),
            (
                "onchain_payment_confirmed",
                format!(r#"{{"path":"{path}"}}"#),
            ),
            (
                "onchain_payment_conflicted",
                format!(r#"{{"path":"{path}"}}"#),
            ),
            (
                "onchain_payment_failed",
                format!(r#"{{"path":"{path}","failure":{{"reason":"peer_disconnected"}}}}"#),
            ),
        ] {
            let event = parse_event(kind, &data).unwrap();
            assert_eq!(seen_onchain_payment(event, &path), Seen::Ending);
        }
        let other = parse_event(
            "onchain_payment_confirming",
            &format!(r#"{{"path":"/onchain-payments/{}"}}"#, "cd".repeat(32)),
        )
        .unwrap();
        assert_eq!(seen_onchain_payment(other, &path), Seen::Other);

        let sent = SentOnchain {
            txid: "ef".repeat(32),
            fee: Some(Msat(700_000)),
            fee_rate: SatPerKvb::new(500).unwrap(),
            estimate: SatPerKvb::new(4_000).unwrap(),
            confirmations: None,
        };
        assert_eq!(
            described_onchain_sent(&sent),
            format!(
                "sent {}, fee 700 sat (0.5 sat/vB), estimate 4 sat/vB",
                "ef".repeat(32)
            )
        );
        let confirmed = SentOnchain {
            fee: None,
            confirmations: Some(NonZeroU32::new(1).unwrap()),
            ..sent
        };
        assert_eq!(
            described_onchain_sent(&confirmed),
            format!(
                "sent {} (1 confirmation), fee unknown (0.5 sat/vB), estimate 4 sat/vB",
                "ef".repeat(32)
            )
        );
    }

    #[test]
    fn sub_one_sat_per_vb_hints_show_only_while_confirming_or_after_a_counterparty_abort() {
        let kvb = |rate| SatPerKvb::new(rate).unwrap();
        let sent = |rate, confirmations| SentOnchain {
            txid: "ef".repeat(32),
            fee: None,
            fee_rate: kvb(rate),
            estimate: kvb(1_000),
            confirmations,
        };
        assert_eq!(
            confirming_hint(&sent(999, None)),
            Some(
                "Sub-1 sat/vB sends may not relay on all nodes. If this does not confirm, bump \
                 the fee above 1 sat/vB."
            )
        );
        assert_eq!(confirming_hint(&sent(1_000, None)), None);
        assert_eq!(confirming_hint(&sent(999, NonZeroU32::new(1))), None);

        let failure = |reason: &str| {
            Failure::try_from(tender_api::Failure {
                reason: reason.to_string(),
                withheld_msat: None,
                quoted_msat: None,
            })
            .unwrap()
        };
        let aborted = failure("counterparty_aborted");
        assert_eq!(
            aborted_hint(&aborted, kvb(999)),
            Some(
                "The LSP aborted this splice. If it does not accept sub-1 sat/vB rates, retry at \
                 1 sat/vB or higher."
            )
        );
        assert_eq!(aborted_hint(&aborted, kvb(1_000)), None);
        assert_eq!(aborted_hint(&failure("peer_disconnected"), kvb(999)), None);
    }

    #[test]
    fn cli_takes_a_decimal_fee_rate_or_a_priority_but_not_both() {
        let parse = |args: &[&str]| {
            let command = ["tender", "pay", REGTEST_ADDR, "50000000"];
            Cli::try_parse_from(command.iter().chain(args))
        };
        for (args, priority, rate) in [
            (["--fee-rate", "0.1"], None, Some(100)),
            (["--fee-rate", "1.5"], None, Some(1_500)),
            (["--fee-priority", "low"], Some(FeePriority::Low), None),
        ] {
            let Command::Pay {
                fee_priority,
                fee_rate,
                ..
            } = parse(&args).unwrap().command
            else {
                panic!("{args:?} is not a pay");
            };
            assert_eq!(
                (fee_priority, fee_rate.map(SatPerKvb::get)),
                (priority, rate),
                "{args:?}"
            );
        }
        for (args, kind) in [
            (
                &["--fee-priority", "low", "--fee-rate", "1"][..],
                clap::error::ErrorKind::ArgumentConflict,
            ),
            (
                &["--fee-rate", "0.099"][..],
                clap::error::ErrorKind::ValueValidation,
            ),
            (
                &["--fee-priority", "urgent"][..],
                clap::error::ErrorKind::ValueValidation,
            ),
        ] {
            assert_eq!(parse(args).err().unwrap().kind(), kind, "{args:?}");
        }
    }

    #[test]
    fn plan_pay_names_a_priority_only_for_a_send_on_chain() {
        let input = |destination: &str| PayInput {
            amount: Some(PayAmount::Msat(Msat(50_000_000))),
            fee_priority: Some(FeePriority::High),
            ..pay_input(destination)
        };
        assert!(matches!(
            plan_pay(input(REGTEST_ADDR)),
            Ok(PlannedPay::OnChain {
                fee: Some(FeeSelection::Priority(FeePriority::High)),
                ..
            })
        ));
        assert!(matches!(
            plan_pay(input("not an address")),
            Ok(PlannedPay::OnChain { .. })
        ));
    }

    #[test]
    fn plan_pay_asks_the_service_of_an_address_or_lnurl() {
        let planned = |input| plan_pay(input).unwrap();
        let address = PayInput {
            amount: Some(PayAmount::Msat(Msat(5_000))),
            max_routing_fee_msat: Some(7),
            ..pay_input("Shop@Pay.Example")
        };
        assert_eq!(
            planned(address),
            PlannedPay::Lnurl(LnurlInvoiceRequest {
                target: "shop@pay.example".parse().unwrap(),
                amount: SendAmount::Exact(Msat(5_000)),
                max_routing_fee: Some(MaxRoutingFee(Msat(7))),
            })
        );
        for input in [
            PayInput {
                all: true,
                ..pay_input("lightning:shop@pay.example")
            },
            PayInput {
                amount: Some(PayAmount::All),
                ..pay_input("shop@pay.example")
            },
        ] {
            assert!(matches!(
                planned(input),
                PlannedPay::Lnurl(LnurlInvoiceRequest {
                    amount: SendAmount::All,
                    ..
                })
            ));
        }
        assert!(matches!(
            plan_pay(pay_input("shop@pay.example")),
            Err(CliError::LnurlAmountMissing)
        ));
        assert!(matches!(
            plan_pay(PayInput {
                all: true,
                fee_rate: SatPerKvb::new(2_000).ok(),
                ..pay_input("shop@pay.example")
            }),
            Err(CliError::OnchainOptionForLightning)
        ));
        assert!(matches!(
            plan_pay(PayInput {
                all: true,
                amount_msat: Some(1),
                ..pay_input("shop@pay.example")
            }),
            Err(CliError::AmountGivenTwice)
        ));
    }

    #[test]
    fn pay_takes_all_as_a_flag() {
        let parsed = Cli::try_parse_from(["tender", "pay", "shop@pay.example", "--all"]).unwrap();
        assert!(matches!(parsed.command, Command::Pay { all: true, .. }));
    }

    /// Reads a request to the end of its headers and the body they announce.
    async fn read_request(stream: &mut tokio::net::UnixStream) -> String {
        use tokio::io::AsyncReadExt;

        let mut read = Vec::new();
        loop {
            let text = String::from_utf8_lossy(&read).into_owned();
            if let Some((head, body)) = text.split_once("\r\n\r\n") {
                let length = head
                    .lines()
                    .find_map(|line| line.strip_prefix("content-length: "))
                    .map_or(0, |length| length.parse().unwrap());
                if body.len() >= length {
                    return text;
                }
            }
            let mut chunk = [0; 1024];
            let count = stream.read(&mut chunk).await.unwrap();
            assert!(count > 0, "the request ended early: {text}");
            read.extend_from_slice(&chunk[..count]);
        }
    }

    #[tokio::test]
    async fn an_lnurl_invoice_is_told_before_it_is_paid_and_named_if_the_send_is_lost() {
        use std::sync::{Arc, Mutex};
        use tokio::io::AsyncWriteExt;

        let socket =
            std::env::temp_dir().join(format!("tender-cli-lnurl-{}.sock", std::process::id()));
        let _ = std::fs::remove_file(&socket);
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let told = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = Arc::clone(&told);
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_request(&mut stream).await;
            assert!(request.starts_with("POST /lnurl-invoices "), "{request}");
            assert!(
                request.ends_with(r#"{"target":"shop@pay.example","all":true}"#),
                "{request}"
            );
            let body = json!({
                "invoice": "lnbcrt1fetched",
                "payment_hash": "07".repeat(32),
                "amount_msat": "9000",
                "max_routing_fee_msat": "50090",
                "clamped": true,
                "description": "coffee",
            })
            .to_string();
            let response = |status, kind, body: &str| {
                format!(
                    "HTTP/1.1 {status}\r\ncontent-type: {kind}\r\ncontent-length: {}\r\n\r\n{body}",
                    body.len()
                )
            };
            stream
                .write_all(response("200 OK", "application/json", &body).as_bytes())
                .await
                .unwrap();
            let (mut events, _) = listener.accept().await.unwrap();
            read_request(&mut events).await;
            events
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n")
                .await
                .unwrap();
            let (mut stream, _) = listener.accept().await.unwrap();
            let request = read_request(&mut stream).await;
            let told_before = seen.lock().unwrap().clone();
            assert!(request.starts_with("POST /payments "), "{request}");
            assert!(
                request.ends_with(r#"{"bolt11":"lnbcrt1fetched","max_routing_fee_msat":"50090"}"#),
                "{request}"
            );
            // Hang up unanswered, as a daemon lost mid-request does.
            drop(stream);
            drop(events);
            told_before
        });

        let request = LnurlInvoiceRequest {
            target: "shop@pay.example".parse().unwrap(),
            amount: SendAmount::All,
            max_routing_fee: None,
        };
        let client = Client::new(socket.clone());
        let error = pay_lnurl(&client, &request, |line| told.lock().unwrap().push(line))
            .await
            .unwrap_err();
        let told_before = server.await.unwrap();
        std::fs::remove_file(&socket).unwrap();

        assert_eq!(
            told_before,
            [
                "invoice lnbcrt1fetched".to_string(),
                format!(
                    "the service takes at most {}, so not everything is sent",
                    Msat(9_000)
                ),
            ]
        );
        assert!(
            matches!(
                error.downcast_ref::<CliError>(),
                Some(CliError::LnurlPayment { invoice, .. }) if invoice == "lnbcrt1fetched"
            ),
            "{error}"
        );
        assert!(
            error.to_string().contains("`tender pay lnbcrt1fetched`"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn pay_lnurl_refuses_an_invoice_the_wallet_already_sent_to() {
        let dir = std::env::temp_dir();
        let socket = dir.join(format!(
            "tender-cli-lnurl-reuse-{}-{}.sock",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let existing = format!("/payments/{}", "ab".repeat(32));
        let location = existing.clone();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 2048];
            let _ = tokio::io::AsyncReadExt::read(&mut stream, &mut buf).await;
            let body = format!(
                r#"{{"invoice":"lnbcrt1reused","payment_hash":"{}","amount_msat":"9000","max_routing_fee_msat":"50090","clamped":false,"description":"Shop"}}"#,
                "ab".repeat(32)
            );
            let answer = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{body}",
                body.len()
            );
            tokio::io::AsyncWriteExt::write_all(&mut stream, answer.as_bytes())
                .await
                .unwrap();

            let (mut events, _) = listener.accept().await.unwrap();
            let _ = tokio::io::AsyncReadExt::read(&mut events, &mut buf).await;
            tokio::io::AsyncWriteExt::write_all(
                &mut events,
                b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\n\r\n",
            )
            .await
            .unwrap();

            let (mut pay_stream, _) = listener.accept().await.unwrap();
            let _ = tokio::io::AsyncReadExt::read(&mut pay_stream, &mut buf).await;
            let problem = r#"{"type":"/problems/payment-exists","title":"A send to this invoice already exists","status":409,"detail":"exists","causes":[]}"#;
            let conflict = format!(
                "HTTP/1.1 409 Conflict\r\ncontent-type: application/problem+json\r\nlocation: {location}\r\ncontent-length: {}\r\n\r\n{problem}",
                problem.len()
            );
            tokio::io::AsyncWriteExt::write_all(&mut pay_stream, conflict.as_bytes())
                .await
                .unwrap();
        });

        let request = LnurlInvoiceRequest {
            target: "shop@pay.example".parse().unwrap(),
            amount: SendAmount::Exact(Msat(9_000)),
            max_routing_fee: None,
        };
        let client = Client::new(socket.clone());
        let error = pay_lnurl(&client, &request, |_| {}).await.unwrap_err();
        server.await.unwrap();
        std::fs::remove_file(&socket).unwrap();

        assert!(
            matches!(
                error.downcast_ref::<CliError>(),
                Some(CliError::LnurlReusedInvoice { path }) if path == &existing
            ),
            "{error}"
        );
    }

    #[test]
    fn unknown_targets_with_all_stay_on_payments_not_onchain() {
        for destination in ["\u{20bf}maria@phoenixwallet.me", "lnbc1wrongnetwork"] {
            let planned = plan_pay(PayInput {
                destination: destination.to_string(),
                amount: None,
                all: true,
                amount_msat: None,
                max_routing_fee_msat: None,
                fee_priority: None,
                fee_rate: None,
                below_estimate: false,
                id: None,
                send_anyway: false,
                network: Some(Network::Regtest),
            })
            .unwrap();
            assert!(
                matches!(&planned, PlannedPay::Bolt11(req) if req.bolt11 == destination && req.amount == Some(SendAmount::All)),
                "{destination}: {planned:?}"
            );
        }
    }

    #[test]
    fn posted_onchain_maps_conflicts_and_new_location() {
        let id = "ab".repeat(32);
        let path = format!("/onchain-payments/{id}");
        let dup = posted_onchain(Err(conflict(
            tender_api::PROBLEM_ONCHAIN_PAYMENT_DUPLICATE,
            &json!({ "existing_id": id }),
            Some(&path),
        )))
        .unwrap_err();
        assert!(matches!(
            dup.downcast_ref(),
            Some(CliError::DuplicateOnchainSend { existing_id, path: p, .. })
                if existing_id.to_string() == id && p == &path
        ));

        let exists = posted_onchain(Err(conflict(
            tender_api::PROBLEM_ONCHAIN_PAYMENT_EXISTS,
            &Value::Null,
            Some(&path),
        )))
        .unwrap();
        assert_eq!(exists, PostedOnchain::Earlier(path.clone()));

        let id_conflict = posted_onchain(Err(conflict(
            tender_api::PROBLEM_ONCHAIN_PAYMENT_ID_CONFLICT,
            &Value::Null,
            Some(&path),
        )))
        .unwrap_err();
        assert!(matches!(
            id_conflict.downcast_ref(),
            Some(CliError::OnchainIdConflict { path: p, .. }) if p == &path
        ));
    }

    fn bump_sample(rate: u64, state: OnchainPaymentState) -> OnchainPayment {
        OnchainPayment {
            id: OnchainSendId::from_str(&"ab".repeat(32)).unwrap(),
            address: REGTEST_ADDR.to_string(),
            amount: Some(Msat(50_000_000)),
            fee_rate: SatPerKvb::new(rate * 1_000).unwrap(),
            estimate: SatPerKvb::new(4_000).unwrap(),
            state,
            bump_id: None,
        }
    }

    #[test]
    fn cli_parses_bump_subcommand_and_rejects_invalid_id() {
        let id_hex = "ab".repeat(32);
        let parsed = Cli::try_parse_from(["tender", "bump", &id_hex, "0.5"]).unwrap();
        assert!(matches!(
            parsed.command,
            Command::Bump { id, fee_rate } if id.to_string() == id_hex && fee_rate.get() == 500
        ));
        assert!(Cli::try_parse_from(["tender", "bump", "not-hex", "15"]).is_err());
    }

    #[test]
    fn bump_immediate_outcome_distinguishes_sync_async_and_terminal_states() {
        let old = "11".repeat(32);
        let new = "22".repeat(32);
        let confirming = |txid: &str, rate| {
            bump_sample(
                rate,
                OnchainPaymentState::Confirming {
                    txid: txid.to_string(),
                    fee: Some(Msat(2_000_000)),
                },
            )
        };
        assert!(matches!(
            bump_immediate_outcome(confirming(&new, 10), false, Some(&old)),
            BumpDecision::Done(BumpOutcome::Bumped(sent)) if sent.txid == new
        ));
        assert_eq!(
            bump_immediate_outcome(confirming(&new, 10), true, Some(&old)),
            BumpDecision::Wait {
                old_txid: new.clone()
            }
        );
        assert_eq!(
            bump_immediate_outcome(confirming(&old, 10), false, None),
            BumpDecision::Wait {
                old_txid: old.clone()
            }
        );
        assert_eq!(
            bump_immediate_outcome(confirming(&old, 10), false, Some(&old)),
            BumpDecision::Wait {
                old_txid: old.clone()
            }
        );
        assert_eq!(
            bump_immediate_outcome(confirming(&old, 4), false, Some(&old)),
            BumpDecision::Wait {
                old_txid: old.clone()
            }
        );
        assert_eq!(
            bump_immediate_outcome(confirming(&old, 4), false, None),
            BumpDecision::Wait {
                old_txid: old.clone()
            }
        );
        assert!(matches!(
            bump_immediate_outcome(
                bump_sample(
                    4,
                    OnchainPaymentState::Confirmed {
                        txid: old.clone(),
                        fee: Some(Msat(1_000_000)),
                        confirmations: NonZeroU32::new(1).unwrap(),
                    }
                ),
                false,
                Some(&old),
            ),
            BumpDecision::Done(BumpOutcome::Confirmed(sent)) if sent.txid == old
        ));
        assert!(matches!(
            bump_immediate_outcome(
                bump_sample(
                    4,
                    OnchainPaymentState::Conflicted {
                        txid: old.clone(),
                        fee: None,
                    }
                ),
                false,
                Some(&old),
            ),
            BumpDecision::Done(BumpOutcome::Conflicted { txid }) if txid == old
        ));
        assert!(matches!(
            bump_immediate_outcome(
                bump_sample(
                    4,
                    OnchainPaymentState::Failed {
                        failure: Failure::try_from(tender_api::Failure {
                            reason: "interrupted".to_string(),
                            withheld_msat: None,
                            quoted_msat: None,
                        })
                        .unwrap(),
                    }
                ),
                false,
                Some(&old),
            ),
            BumpDecision::Done(BumpOutcome::Failed(_))
        ));
    }

    #[tokio::test]
    async fn wait_for_bump_ignores_another_bumps_failure_and_falls_back_to_the_path() {
        let path = format!("/onchain-payments/{}", "ab".repeat(32));
        let old = "11".repeat(32);
        let failed = |bump_id: Option<&str>| {
            let mut data = json!({ "path": path, "failure": { "reason": "peer_disconnected" } });
            if let Some(bump_id) = bump_id {
                data["bump_id"] = json!(bump_id);
            }
            parse_event("onchain_payment_bump_failed", &data.to_string()).unwrap()
        };
        let unchanged = || {
            std::future::ready(Ok(bump_sample(
                4,
                OnchainPaymentState::Confirming {
                    txid: old.clone(),
                    fee: None,
                },
            )))
        };
        let (a, b) = ("aa".repeat(16), "bb".repeat(16));
        let Some(StreamEvent::OnchainPaymentBumpFailed { bump_id, .. }) = Some(failed(Some(&b)))
        else {
            panic!("expected a bump failure");
        };
        for (events, expected, ends_on_a_failure) in [
            (vec![failed(Some(&a))], bump_id.as_ref(), false),
            (
                vec![failed(Some(&a)), failed(Some(&b))],
                bump_id.as_ref(),
                true,
            ),
            (vec![failed(None)], bump_id.as_ref(), true),
            (vec![failed(Some(&a))], None, true),
        ] {
            let err = wait_for_bump(Sent(events.into_iter()), &path, &old, expected, unchanged)
                .await
                .unwrap_err();
            // `Sent` answers a stream run dry, its failure ignored, with `ClientError::Connect`.
            if ends_on_a_failure {
                assert!(matches!(
                    err.downcast_ref(),
                    Some(CliError::BumpFailed { .. })
                ));
            } else {
                assert!(matches!(
                    err.downcast_ref(),
                    Some(ClientError::Connect { .. })
                ));
            }
        }
    }

    #[tokio::test]
    #[expect(clippy::too_many_lines, reason = "one scenario per bump outcome")]
    async fn wait_for_bump_handles_new_txid_failure_terminal_win_lag_and_stream_end() {
        struct EndedStream;
        impl Stream for EndedStream {
            fn next(&mut self) -> impl Future<Output = Result<Option<StreamEvent>, ClientError>> {
                std::future::ready(Ok(None))
            }

            fn resubscribe(&mut self) -> impl Future<Output = Result<(), ClientError>> {
                std::future::ready(Ok(()))
            }
        }

        let id = "ab".repeat(32);
        let path = format!("/onchain-payments/{id}");
        let old = "11".repeat(32);
        let new = "22".repeat(32);
        let confirming = |txid: &str, rate| {
            bump_sample(
                rate,
                OnchainPaymentState::Confirming {
                    txid: txid.to_string(),
                    fee: Some(Msat(2_000_000)),
                },
            )
        };
        let confirmed = bump_sample(
            4,
            OnchainPaymentState::Confirmed {
                txid: old.clone(),
                fee: Some(Msat(1_000_000)),
                confirmations: NonZeroU32::new(1).unwrap(),
            },
        );
        let confirming_event = parse_event(
            "onchain_payment_confirming",
            &json!({ "path": path }).to_string(),
        )
        .unwrap();
        let bump_failed_event = parse_event(
            "onchain_payment_bump_failed",
            &json!({ "path": path, "failure": { "reason": "peer_disconnected" } }).to_string(),
        )
        .unwrap();
        let lagged_event = parse_event("lagged", &json!({ "missed": 1 }).to_string()).unwrap();

        let reads = RefCell::new([confirming(&old, 4), confirming(&new, 10)].into_iter());
        let outcome = wait_for_bump(
            Sent(vec![confirming_event.clone(), confirming_event].into_iter()),
            &path,
            &old,
            None,
            || std::future::ready(Ok(reads.borrow_mut().next().unwrap())),
        )
        .await
        .unwrap();
        assert!(matches!(outcome, BumpOutcome::Bumped(sent) if sent.txid == new));

        let err = wait_for_bump(
            Sent(vec![bump_failed_event.clone()].into_iter()),
            &path,
            &old,
            None,
            || std::future::ready(Ok(confirming(&old, 4))),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err.downcast_ref(),
            Some(CliError::BumpFailed { path: p, failure })
                if p == &path && failure.to_string() == "peer_disconnected"
        ));

        let won = wait_for_bump(
            Sent(vec![bump_failed_event].into_iter()),
            &path,
            &old,
            None,
            || std::future::ready(Ok(confirmed.clone())),
        )
        .await
        .unwrap();
        assert!(matches!(won, BumpOutcome::Confirmed(sent) if sent.txid == old));

        let lagged_ok = wait_for_bump(
            Sent(vec![lagged_event.clone()].into_iter()),
            &path,
            &old,
            None,
            || std::future::ready(Ok(confirming(&new, 10))),
        )
        .await
        .unwrap();
        assert!(matches!(lagged_ok, BumpOutcome::Bumped(sent) if sent.txid == new));

        let lagged_err = wait_for_bump(
            Sent(vec![lagged_event].into_iter()),
            &path,
            &old,
            None,
            || std::future::ready(Ok(confirming(&old, 4))),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            lagged_err.downcast_ref(),
            Some(CliError::BumpStreamInterrupted { path: p }) if p == &path
        ));

        let ended_err = wait_for_bump(EndedStream, &path, &old, None, || {
            std::future::ready(Ok(confirming(&old, 4)))
        })
        .await
        .unwrap_err();
        assert!(matches!(
            ended_err.downcast_ref(),
            Some(CliError::BumpStreamInterrupted { path: p }) if p == &path
        ));
    }

    #[tokio::test]
    async fn resolve_ambiguous_bump_reads_instead_of_retrying() {
        let id = "ab".repeat(32);
        let path = format!("/onchain-payments/{id}");
        let old = "11".repeat(32);
        let new = "22".repeat(32);
        let confirming = |txid: &str, rate| {
            bump_sample(
                rate,
                OnchainPaymentState::Confirming {
                    txid: txid.to_string(),
                    fee: Some(Msat(2_000_000)),
                },
            )
        };
        let mut bumped_with_id = confirming(&new, 10);
        let StreamEvent::OnchainPaymentBumpFailed { bump_id, .. } = parse_event(
            "onchain_payment_bump_failed",
            &json!({
                "path": path,
                "bump_id": "aa".repeat(16),
                "failure": { "reason": "peer_disconnected" }
            })
            .to_string(),
        )
        .unwrap() else {
            panic!("expected a bump failure");
        };
        bumped_with_id.bump_id = bump_id;
        let done = resolve_ambiguous_bump(
            path.clone(),
            Some(&old),
            connect(io::ErrorKind::ConnectionRefused),
            || std::future::ready(Ok(bumped_with_id.clone())),
        )
        .await
        .unwrap();
        assert!(matches!(done, BumpOutcome::Bumped(sent) if sent.txid == new));

        let unknown = resolve_ambiguous_bump(
            path.clone(),
            Some(&old),
            connect(io::ErrorKind::ConnectionRefused),
            || std::future::ready(Ok(confirming(&old, 4))),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            unknown.downcast_ref(),
            Some(CliError::BumpOutcomeUnknown { path: p, txid, .. })
                if p == &path && txid == &old
        ));
    }

    #[tokio::test]
    async fn wait_for_bump_and_ambiguous_resolve_preserve_error_causes() {
        struct ErrorStream(Option<ClientError>);
        impl Stream for ErrorStream {
            fn next(&mut self) -> impl Future<Output = Result<Option<StreamEvent>, ClientError>> {
                std::future::ready(Err(self.0.take().unwrap()))
            }

            fn resubscribe(&mut self) -> impl Future<Output = Result<(), ClientError>> {
                std::future::ready(Ok(()))
            }
        }

        let id = "ab".repeat(32);
        let path = format!("/onchain-payments/{id}");
        let old = "11".repeat(32);
        let confirming = bump_sample(
            4,
            OnchainPaymentState::Confirming {
                txid: old.clone(),
                fee: Some(Msat(2_000_000)),
            },
        );
        let bump_failed_event = parse_event(
            "onchain_payment_bump_failed",
            &json!({ "path": path, "failure": { "reason": "peer_disconnected" } }).to_string(),
        )
        .unwrap();
        let read_err = || connect(io::ErrorKind::PermissionDenied);

        let failed_unread = wait_for_bump(
            Sent(vec![bump_failed_event].into_iter()),
            &path,
            &old,
            None,
            || std::future::ready(Err(read_err())),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            failed_unread.downcast_ref(),
            Some(CliError::BumpFailedUnread { path: p, failure, .. })
                if p == &path && failure.to_string() == "peer_disconnected"
        ));
        assert!(failed_unread.source().is_some());

        let ended = wait_for_bump(
            ErrorStream(Some(connect(io::ErrorKind::ConnectionRefused))),
            &path,
            &old,
            None,
            || std::future::ready(Ok(confirming.clone())),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            ended.downcast_ref(),
            Some(CliError::BumpStreamEnded { path: p, .. }) if p == &path
        ));
        assert!(ended.source().is_some());

        let ended_unread = wait_for_bump(
            ErrorStream(Some(connect(io::ErrorKind::ConnectionRefused))),
            &path,
            &old,
            None,
            || std::future::ready(Err(read_err())),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            ended_unread.downcast_ref(),
            Some(CliError::BumpStreamUnread { path: p, .. }) if p == &path
        ));
        assert!(ended_unread.source().is_some());

        let outcome_unread = resolve_ambiguous_bump(
            path.clone(),
            Some(&old),
            connect(io::ErrorKind::ConnectionRefused),
            || std::future::ready(Err(read_err())),
        )
        .await
        .unwrap_err();
        assert!(matches!(
            outcome_unread.downcast_ref(),
            Some(CliError::BumpOutcomeUnread { path: p, .. }) if p == &path
        ));
        assert!(outcome_unread.source().is_some());
    }

    fn activity_page(value: Value) -> ActivityPage {
        ActivityPage::try_from(serde_json::from_value::<tender_api::ActivityPage>(value).unwrap())
            .unwrap()
    }

    fn invoice_page(value: Value) -> InvoicePage {
        InvoicePage::try_from(serde_json::from_value::<tender_api::Invoices>(value).unwrap())
            .unwrap()
    }

    fn unreadable() -> Value {
        json!({"type": "/problems/x", "title": "Unreadable", "status": 500, "detail": "Check.",
               "causes": ["corrupt"]})
    }

    #[test]
    fn an_activity_page_prints_a_line_per_entry_then_the_checkpoint_and_cursor() {
        let hash = "ee".repeat(32);
        let id = format!("ls_{hash}");
        let page = activity_page(json!({
            "entries": [
                {"id": id, "created_at": "2026-12-25T14:00:00Z", "status": "failed",
                 "delta_msat": null, "finalized": false, "kind": "ln_send",
                 "amount_msat": "1000", "failure": {"reason": "route_not_found"},
                 "fee_msat": null, "payment_hash": hash},
                {"id": id, "problem": unreadable()},
            ],
            "checkpoint": {"opening_balance_msat": "5", "checkpoint_balance_msat": "-7",
                "checkpoint_count": 50, "updated_at": "2026-12-25T15:00:00Z"},
            "next": "activity.31",
        }));
        assert_eq!(
            listed_activity(&page),
            [
                format!(
                    "2026-12-25T14:00:00Z failed unknown (not final): ln_send 1000 msat, fee \
                     unknown, payment {hash}, failure route_not_found [{id}]"
                ),
                format!(
                    "unreadable entry {id}: Unreadable (/problems/x). Check.\n  because: corrupt"
                ),
                "checkpoint: 50 folded entries summing to -7 msat, opening balance 5 msat, \
                 updated 2026-12-25T15:00:00Z"
                    .to_string(),
                "next cursor: activity.31".to_string(),
            ]
        );
    }

    #[test]
    fn an_invoice_page_prints_a_line_per_entry_and_the_cursor() {
        let hash = "ab".repeat(32);
        let page = invoice_page(json!({
            "entries": [
                {"path": format!("/invoices/{hash}"), "created_at": "2026-12-25T14:00:00Z",
                 "invoice": {"payment_hash": hash, "bolt11": "lnbcrt1", "qr": "q",
                    "amount_msat": "1000", "description": "a\nb", "expires_at": null,
                    "state": "paid", "received_msat": "999", "withheld_msat": "1"}},
                {"created_at": null, "problem": unreadable()},
            ],
            "next": "invoices.31",
        }));
        assert_eq!(
            listed_invoices(&page),
            [
                format!(
                    "2026-12-25T14:00:00Z paid (received 999 msat, the LSP withheld 1 msat) \
                     1000 msat, payment {hash}, expires unknown, description \"a\\nb\""
                ),
                "unreadable invoice unknown, created unknown: Unreadable (/problems/x). \
                 Check.\n  because: corrupt"
                    .to_string(),
                "next cursor: invoices.31".to_string(),
            ]
        );
    }

    #[test]
    fn an_empty_last_page_says_so_and_names_no_cursor() {
        let activity = activity_page(json!({"entries": [], "checkpoint": null, "next": null}));
        assert_eq!(listed_activity(&activity), ["no entries on this page"]);
        let invoices = invoice_page(json!({"entries": [], "next": null}));
        assert_eq!(listed_invoices(&invoices), ["no entries on this page"]);
    }

    #[test]
    fn every_activity_kind_prints_its_fields() {
        let h = |byte: &str| byte.repeat(32);
        let line = |kind: Value| {
            let mut entry = json!({"id": format!("lr_{}", h("01")),
                "created_at": "2026-12-25T14:00:00Z", "status": "settled",
                "delta_msat": "-4", "finalized": true});
            entry
                .as_object_mut()
                .unwrap()
                .extend(kind.as_object().unwrap().clone());
            let page = activity_page(json!({"entries": [entry], "checkpoint": null, "next": null}));
            let lines = listed_activity(&page);
            let [only] = lines.as_slice() else {
                panic!("{lines:?}");
            };
            only.strip_prefix("2026-12-25T14:00:00Z settled -4 msat (final): ")
                .and_then(|rest| rest.strip_suffix(&format!(" [lr_{}]", h("01"))))
                .unwrap()
                .to_string()
        };
        let (aa, cc, ee, ff) = (h("aa"), h("cc"), h("ee"), h("ff"));
        assert_eq!(
            line(
                json!({"kind": "anchor_bump", "channel_id": null, "confirmations": 0,
                "fee_msat": null, "state": "unconfirmed", "txid": aa})
            ),
            format!("anchor_bump {aa} unconfirmed, confirmations 0, fee unknown, channel unknown")
        );
        assert_eq!(
            line(json!({"kind": "channel_close", "channel_id": cc,
                "closing_type": "cooperative", "channel_balance_msat": "5", "claimed_msat": "3",
                "fee_msat": "0", "close_loss_msat": "2", "funding_txid": ff, "funding_vout": 1,
                "state": "settled", "unlock_height": null})),
            format!(
                "channel_close {cc} settled, cooperative, balance before 5 msat, loss 2 msat, \
                 claimed 3 msat, fee 0 msat, funding {ff}:1"
            )
        );
        assert_eq!(
            line(json!({"kind": "channel_close", "channel_id": cc,
                "closing_type": "local_force", "channel_balance_msat": null,
                "claimed_msat": "0", "fee_msat": null, "close_loss_msat": null,
                "funding_txid": null, "funding_vout": null, "state": "closing",
                "unlock_height": 144})),
            format!(
                "channel_close {cc} closing, local_force, claimed 0 msat, fee unknown, funding \
                 unknown, unlocks at block 144"
            )
        );
        assert_eq!(
            line(
                json!({"kind": "ln_receive", "amount_msat": "7", "fee_msat": "1",
                "payment_hash": ee})
            ),
            format!("ln_receive 7 msat, fee 1 msat, payment {ee}")
        );
        assert_eq!(
            line(
                json!({"kind": "onchain_deposit", "amount_msat": "7", "confirmations": 6,
                "state": "confirmed", "txid": aa})
            ),
            format!("onchain_deposit 7 msat, {aa} confirmed, confirmations 6")
        );
        assert_eq!(
            line(
                json!({"kind": "onchain_send", "onchain_payment_id": ee, "address": "bcrt1q",
                "amount_msat": "7", "fee_msat": "1", "returned_msat": "0",
                "confirmations": 0, "state": "confirming", "txid": aa})
            ),
            format!(
                "onchain_send 7 msat to bcrt1q, fee 1 msat, returned 0 msat, confirming, txid \
                 {aa}, confirmations 0, id {ee}"
            )
        );
        assert_eq!(
            line(
                json!({"kind": "splice_in", "added_msat": "5", "confirmations": 0,
                "fee_msat": "3", "state": "failed", "txid": null})
            ),
            "splice_in 5 msat, fee 3 msat, failed, txid unknown, confirmations 0"
        );
        assert_eq!(line(json!({"kind": "unattributed"})), "unattributed");
    }

    #[test]
    fn an_unpaid_invoice_prints_its_state_and_last_failure() {
        let hash = "ab".repeat(32);
        let line = |state: &str, failure: Value| {
            let page = invoice_page(json!({"entries": [
                {"path": format!("/invoices/{hash}"), "created_at": "2026-12-25T14:00:00Z",
                 "invoice": {"payment_hash": hash, "bolt11": "lnbcrt1", "qr": "q",
                    "amount_msat": null, "description": "", "state": state,
                    "expires_at": "2026-12-25T15:00:00Z", "failure": failure}}
            ], "next": null}));
            listed_invoices(&page)
        };
        for (state, failure, shown) in [
            ("expired", Value::Null, "expired"),
            ("open", Value::Null, "open"),
            (
                "open",
                json!({"reason": "route_not_found"}),
                "open (last payment failed: route_not_found)",
            ),
        ] {
            assert_eq!(
                line(state, failure),
                [format!(
                    "2026-12-25T14:00:00Z {shown} unknown, payment {hash}, expires \
                     2026-12-25T15:00:00Z, description \"\""
                )]
            );
        }
    }

    #[test]
    fn the_lists_take_a_cursor() {
        let parse = |args: &[&str]| {
            Cli::try_parse_from(["tender"].iter().chain(args)).map(|cli| match cli.command {
                Command::Activity { cursor } => ("activity", cursor),
                Command::Invoices { cursor } => ("invoices", cursor),
                _ => panic!("another command"),
            })
        };
        for name in ["activity", "invoices"] {
            assert_eq!(parse(&[name]).unwrap(), (name, None));
            assert_eq!(
                parse(&[name, "--cursor", "x.31"]).unwrap(),
                (name, Some("x.31".parse().unwrap()))
            );
            for (refused, kind) in [
                (
                    &[name, "--cursor", ""][..],
                    clap::error::ErrorKind::ValueValidation,
                ),
                (&[name, "--cursor"], clap::error::ErrorKind::InvalidValue),
            ] {
                assert_eq!(parse(refused).unwrap_err().kind(), kind, "{refused:?}");
            }
        }
    }

    fn channel(byte: &str) -> Hex32 {
        byte.repeat(32).parse().unwrap()
    }

    fn listed_channel(byte: &str) -> Channel {
        Channel {
            id: byte.repeat(32),
            counterparty: "02".repeat(33),
            state: ChannelState::Usable,
            capacity: Msat(1_000),
            spendable: Msat(0),
            receivable: Msat(0),
            funding: None,
            zero_conf: None,
            commitments: None,
        }
    }

    fn closed_event(byte: &str, closing_type: &str) -> StreamEvent {
        let data = json!({
            "path": "/channels", "channel_id": byte.repeat(32), "closing_type": closing_type,
        });
        parse_event("channel_closed", &data.to_string()).unwrap()
    }

    #[test]
    fn a_force_close_needs_both_force_and_yes() {
        assert_eq!(close_mode(false, false).ok(), Some(CloseMode::Cooperative));
        assert_eq!(close_mode(true, true).ok(), Some(CloseMode::Force));
        assert!(matches!(
            close_mode(true, false),
            Err(CliError::ForceWithoutYes)
        ));
        assert!(matches!(
            close_mode(false, true),
            Err(CliError::YesWithoutForce)
        ));
    }

    #[test]
    fn close_parses_its_channel_and_flags_and_refuses_a_malformed_id() {
        let id = "ab".repeat(32);
        let parsed = Cli::try_parse_from(["tender", "close", "--channel", &id, "--force", "--yes"]);
        assert!(matches!(
            parsed.map(|cli| cli.command),
            Ok(Command::Close {
                channel: Some(ref given),
                force: true,
                yes: true,
            }) if given.to_string() == id
        ));
        assert!(Cli::try_parse_from(["tender", "close", "--channel", "ab"]).is_err());
    }

    #[test]
    fn close_without_a_channel_takes_the_only_one() {
        let sole = sole_channel(&[listed_channel("ab")]).unwrap();
        assert_eq!(sole, channel("ab"));
        let none = sole_channel(&[]).unwrap_err();
        assert!(matches!(
            none.downcast_ref(),
            Some(CliError::NoChannelToClose)
        ));
        let two = sole_channel(&[listed_channel("ab"), listed_channel("cd")]).unwrap_err();
        assert!(matches!(
            two.downcast_ref(),
            Some(CliError::MultipleChannels { count: 2 })
        ));
    }

    #[test]
    fn only_a_cooperative_close_resumes_one_already_closing() {
        let already = || {
            Err(conflict(
                "/problems/channel-already-closing",
                &Value::Null,
                None,
            ))
        };
        assert!(matches!(
            posted_close(CloseMode::Cooperative, already()),
            Ok(PostedClose::AlreadyClosing)
        ));
        assert!(posted_close(CloseMode::Force, already()).is_err());
        let refused = Err(conflict("/problems/splice-unlocked", &Value::Null, None));
        assert!(posted_close(CloseMode::Cooperative, refused).is_err());
    }

    /// Follows the close of `0xcc..`, the feed reading as `read`.
    async fn followed(
        events: Vec<StreamEvent>,
        read: Option<CloseEnd>,
    ) -> Result<CloseEnd, Box<dyn Error>> {
        follow_close(Sent(events.into_iter()), &channel("cc"), || {
            std::future::ready(Ok(read))
        })
        .await
    }

    #[tokio::test]
    async fn a_close_ends_as_its_event_says_even_when_the_cooperative_one_escalated() {
        let end = followed(vec![closed_event("cc", "local_force")], None).await;
        assert_eq!(end.unwrap(), CloseEnd::Closed(ClosingType::LocalForce));
    }

    #[tokio::test]
    async fn another_channels_close_does_not_end_a_follow() {
        let end = followed(vec![closed_event("dd", "cooperative")], None).await;
        assert!(end.unwrap_err().downcast_ref::<ClientError>().is_some());
    }

    #[tokio::test]
    async fn a_follower_that_lagged_reads_whether_the_channel_is_gone() {
        let lagged = parse_event("lagged", r#"{"missed":1}"#).unwrap();
        let end = followed(vec![lagged], Some(CloseEnd::Gone)).await;
        assert_eq!(end.unwrap(), CloseEnd::Gone);
    }

    #[test]
    fn a_close_says_how_it_ended() {
        let id = channel("cc");
        let said = |end| described_close_end(&id, end);
        assert_eq!(
            said(CloseEnd::Closed(ClosingType::Cooperative)),
            format!("channel {id} closed cooperatively")
        );
        assert_eq!(
            said(CloseEnd::Closed(ClosingType::LocalForce)),
            format!("channel {id} force-closed (funds are timelocked)")
        );
        assert_eq!(
            said(CloseEnd::Closed(ClosingType::RemoteForce)),
            format!("channel {id} closed: remote_force")
        );
    }

    #[test]
    fn a_waiting_close_names_the_deposit_it_needs() {
        let need = |unconfirmed| CloseFundingNeeded {
            min: Sat(546),
            recommended: Sat(1_200),
            unconfirmed: Sat(unconfirmed),
        };
        assert_eq!(
            described_close_need(need(0)),
            "a close needs confirmed on-chain coins to broadcast: deposit at least 546 sat \
             (1200 sat recommended) to an address from `tender address`"
        );
        assert_eq!(
            described_close_need(need(545)),
            "a close needs confirmed on-chain coins to broadcast: deposit at least 546 sat \
             (1200 sat recommended) to an address from `tender address`; 545 sat is unconfirmed \
             so far"
        );
        assert_eq!(
            described_close_need(need(546)),
            "a close is waiting for your unconfirmed deposit of 546 sat to confirm before it \
             broadcasts"
        );
    }

    #[test]
    fn recover_parses_its_flags() {
        let parsed = |args: &[&str]| {
            Cli::try_parse_from(["tender", "recover"].iter().chain(args)).map(|cli| cli.command)
        };
        assert!(matches!(
            parsed(&[]),
            Ok(Command::Recover {
                fee_rate: None,
                dry_run: false
            })
        ));
        assert!(matches!(
            parsed(&["--fee-rate", "7", "--dry-run"]),
            Ok(Command::Recover {
                fee_rate: Some(rate),
                dry_run: true
            }) if rate.get() == 7
        ));
        for refused in [["--fee-rate", "0"], ["--fee-rate", "1.5"]] {
            assert!(parsed(&refused).is_err(), "{refused:?}");
        }
    }

    fn nothing_found() -> Recovery {
        Recovery {
            new_sweeps: Vec::new(),
            pending_sweeps: Vec::new(),
            previewed_sweeps: Vec::new(),
            skipped_uneconomic_outputs: 0,
            unconfirmed_outputs_count: 0,
            unconfirmed: Sat(0),
        }
    }

    #[test]
    fn a_recovery_prints_each_sweep_and_what_it_left() {
        let txid = |byte: &str| Hex32::read("txid", byte.repeat(32)).unwrap();
        let found = Recovery {
            new_sweeps: vec![domain::Sweep {
                txid: txid("aa"),
                swept: Sat(900),
                fee: Sat(100),
            }],
            pending_sweeps: vec![domain::Sweep {
                txid: txid("bb"),
                swept: Sat(800),
                fee: Sat(200),
            }],
            previewed_sweeps: vec![
                domain::SweepPreview {
                    inputs: 2,
                    swept: Sat(700),
                    fee: Sat(300),
                    replaces: None,
                },
                domain::SweepPreview {
                    inputs: 1,
                    swept: Sat(650),
                    fee: Sat(350),
                    replaces: Some(txid("bb")),
                },
            ],
            skipped_uneconomic_outputs: 1,
            unconfirmed_outputs_count: 3,
            unconfirmed: Sat(5_000),
        };
        assert_eq!(
            described_recovery(&found),
            [
                format!("swept 900 sat in {}, fee 100 sat", "aa".repeat(32)),
                format!(
                    "waiting to confirm: 800 sat in {}, fee 200 sat",
                    "bb".repeat(32)
                ),
                "preview, nothing broadcast: 700 sat from 2 output(s), fee 300 sat".to_string(),
                format!(
                    "preview, nothing broadcast: would replace {} with 650 sat from 1 output(s), \
                     fee 350 sat",
                    "bb".repeat(32)
                ),
                "Found 3 unconfirmed force-close output(s) (5000 sat) waiting for 1 confirmation; \
                 re-run tender recover once confirmed."
                    .to_string(),
                "skipped 1 output(s) worth less than the fee to spend them".to_string(),
            ]
        );
    }

    #[test]
    fn a_recovery_that_found_nothing_says_what_it_cannot_reach() {
        let lines = described_recovery(&nothing_found());
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with("Nothing to recover."), "{lines:?}");
        assert!(lines[0].contains("still open"), "{lines:?}");
    }
}
