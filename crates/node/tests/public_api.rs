//! Spec 01, Start: external callers build `Settings` and use `tender_node`'s public API without
//! depending on `tender_core` or `tender_ldk_engine` directly.

use std::num::NonZeroU64;
use std::time::Duration;

use tender_node::{
    ActivityArithmeticError, ActivityCursor, ActivityDecodeError, ActivityEntry,
    ActivityEntryError, ActivityId, ActivityIdError, ActivityKind, ActivityPage, ActivityPageEntry,
    ActivityPageError, ActivityPageNext, ActivityStatus, ActivityStoreError, ActivityTagField,
    ArithmeticOp, Balance, BalanceReport, BarkAddress, Bolt11Invoice, BuildError, BumpCheck,
    BumpEnd, BumpOnchainError, BumpOnchainReason, CashuRequest, ChainQuery, ChainRequestError,
    Channel, ChannelId, CheckpointSummary, CloseAccepted, CloseActivityStatus, CloseChannelError,
    CloseError, CloseFundingNeeded, CloseMode, ClosingHold, ClosingType, CorruptMetaError,
    CorruptRowError, CreationError, Currency, CursorError, DEFAULT_EXPIRY_SECS, DecodeError,
    DepositConfirmation, Destination, DuplicateSend, EntropyError, ErrorKind, EsploraLimits,
    EsploraSyncConcurrency, EsploraUrl, ExactAmount, FINALIZATION_DEPTH, FailStop, FailStopCause,
    FailStopOperation, FailStopRecord, FailedBack, FeePriority, FeeRate, FeeSelection,
    FeeShareOutOfRange, FollowBumpError, FollowOnchainError, Found, GraphSyncBoundError, HeldCoin,
    HeldPart, InvalidCursorCause, Invoice, InvoiceCurrency, InvoiceCursor, InvoiceEnd,
    InvoiceEntry, InvoiceEntryError, InvoiceError, InvoicePage, InvoiceState, InvoicesError,
    LeftOut, LightningSyncInterval, LnSendActivityStatus, LockReport, LockReportError, LogFilePath,
    LogLevel, LogSink, LostLockRecord, Lsp, MAX_UNATTRIBUTED_ENTRIES, Malformed,
    MaxActivityEntries, MaxActivityEntriesTooLow, MaxCloseFeeRate, MaxLiquidityFee,
    MaxOnchainSendFeeRate, MaxRoutingFee, MaxSpliceInFeeRate, MaxSpliceInFeeShare, MaxSweepFeeRate,
    MaxSweepFeeShare, Method, Mnemonic, Msat, NamedRate, Network, NetworkGraphCapacity,
    NodeEntropy, NodeError, NotExactAmount, NotFailedBack, NotFeeShare, NotMsat, NotNetwork,
    NotReason, NotSendFailure, OnchainActivityStatus, OnchainAmount, OnchainFeeEstimates,
    OnchainPayee, OnchainPayment, OnchainPreflight, OnchainRefused, OnchainSendActivityStatus,
    OnchainSendEnd, OnchainSendError, OnchainSendFailure, OnchainSendId, OnchainSendReason,
    OnchainSendSource, OnchainSendState, OnchainSyncInterval, OnchainTierPreflight,
    OnchainTierQuote, PRUNE_BATCH, PageNext, Paid, ParseInvoiceError, ParseOrSemanticError,
    ParserContract, PayError, Payable, Payment, PaymentHash, PaymentId, PaymentSizes, PendingPart,
    Ppm, PreviewedRecoverySweep, Priced, PublicKey, QuoteRefusal, RateRefused, Reason, Receivable,
    ReceiveError, RecordAccess, RecordDecodeError, RecoverError, RecoveredSweep, Refusal,
    ResolvedRate, RetrySet, RgsLimits, RgsSyncStatus, RgsTimeout, RgsUrl, Sat, SatPerKvb, SatPerVb,
    ScanError, SendEnd, SendFailure, SendState, Settings, SignedMsat, SignedSend, SignedSplice,
    SocketAddress, SocketAddressParseError, SpliceInActivityStatus, SpliceInError, SpliceInFailure,
    StartError, StaticRemoteRecoveryReport, StuckSendAfter, Subscription, TierQuoteOutcome,
    ToSelfDelay, TxPrevoutBudget, UnattributedId, Unlocks, UserSpliceId, VssStoreId,
    VssStoreIdError, Wallet, WalletEvent, WalletSyncTimes, address_qr, bip39, bitcoin,
    bump_baseline_txid, check_confirming_bump, core as tender_node_core, destination,
    estimated_replacement_fee, ldk_network, parse_lnurl_target, payable_from_destination,
    receive_qr,
};
use tender_node::{
    Bolt11SendAllError, LnurlError, LnurlSendError, LnurlTransportError, NameHint,
    PreparedLightningSend,
};
use tender_node::{
    CallbackUrl, LightningAddress, LnurlParamsError, LnurlPayParams, LnurlPayUrl, LnurlTarget,
    LnurlTargetError, LnurlVerifyError, OutsideSendable, SendAllError, SendAllPlan, UrlError,
};

#[cfg(feature = "storage-vss")]
mod vss {
    use std::collections::HashMap;
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Arc;

    use tender_node::{
        FailStop, FreshnessCell, FreshnessCellError, FreshnessCellState, FreshnessHandoffState,
        FreshnessMark, FreshnessMismatch, FreshnessStartMode, KeyMismatch, LeasePolicy, Mnemonic,
        PersistentDeviceId, Settings, SettingsError, StartError, StoreIdentity, VssConfig,
        VssLeaseLost, VssStartMode, VssStoreBuildError, VssStoreIdError, VssUrl, Wallet,
    };
    use tokio::runtime::Handle;

    struct Cell;

    impl FreshnessCell for Cell {
        fn read<'a>(
            &'a self,
            _: &'a StoreIdentity,
        ) -> Pin<
            Box<
                dyn Future<Output = Result<Option<FreshnessCellState>, FreshnessCellError>>
                    + Send
                    + 'a,
            >,
        > {
            Box::pin(async {
                Ok(Some(FreshnessCellState {
                    handoff: FreshnessHandoffState::Active,
                    mark: FreshnessMark {
                        lease_epoch: 1,
                        freshness_seq: 1,
                        lineage_hash: [0; 32],
                    },
                }))
            })
        }

        fn write<'a>(
            &'a self,
            _: &'a StoreIdentity,
            _: &'a FreshnessCellState,
        ) -> Pin<Box<dyn Future<Output = Result<(), FreshnessCellError>> + Send + 'a>> {
            Box::pin(async { Ok(()) })
        }
    }

    /// A host's start on a remote store, type-checked and never run.
    #[expect(dead_code, reason = "naming the signature is the check")]
    async fn start(
        settings: &Settings,
        mnemonic: Mnemonic,
        url: VssUrl,
        runtime: Handle,
    ) -> Result<Option<VssLeaseLost>, Box<StartError>> {
        let vss = VssConfig {
            url,
            headers: HashMap::new(),
            lease_policy: LeasePolicy::default(),
            start_mode: VssStartMode::InitializeEmpty,
            freshness: Some((Arc::new(Cell), FreshnessStartMode::Normal)),
            max_response_body_size: Some(1 << 24),
        };
        let wallet = Wallet::start_with_vss(
            settings,
            mnemonic,
            vss,
            runtime,
            |_: &FailStop| {},
            Arc::new(|_: VssLeaseLost| {}),
        )
        .await?;
        Ok(wallet.vss_lease_lost())
    }

    #[expect(dead_code, reason = "naming the variants is the check")]
    fn start_refusal(error: StartError) -> Option<FreshnessMismatch> {
        match error {
            StartError::OpenVssStore { url: _, source } => match *source {
                VssStoreBuildError::FreshnessMismatch { mismatch, .. } => Some(mismatch),
                _ => None,
            },
            StartError::VssStoreId(_error @ VssStoreIdError::Derivation(_)) => None,
            _ => None,
        }
    }

    #[test]
    fn a_host_is_told_a_vss_url_it_cannot_use() {
        assert_eq!(
            "vss.invalid".parse::<VssUrl>(),
            Err(SettingsError::VssUrl {
                url: "vss.invalid".to_string(),
            })
        );
    }

    #[tokio::test]
    async fn a_host_can_name_the_lease_and_freshness_types() {
        let id = StoreIdentity::derive("https://vss.invalid", "store");
        assert!(matches!(Cell.read(&id).await, Ok(Some(_))));
        let _ = (
            FreshnessStartMode::ResetCell,
            LeasePolicy::DeviceId(PersistentDeviceId([0; 32])),
            VssLeaseLost { lease_epoch: 1 },
            VssStartMode::ForceTakeover { expected_epoch: 0 },
            VssStoreBuildError::MissingFreshnessManifest,
            FreshnessMismatch::Key {
                primary_namespace: String::new(),
                secondary_namespace: String::new(),
                key: "manager".to_string(),
                mismatch: KeyMismatch::Missing,
            },
        );
    }
}

async fn list_invoices(
    wallet: &Wallet,
    cursor: Option<InvoiceCursor>,
) -> Result<(Option<InvoiceCursor>, Vec<Option<Invoice>>), InvoicesError> {
    let page: InvoicePage = wallet.invoices(cursor).await?;
    let next = page.next;
    let items = page
        .entries
        .into_iter()
        .map(|entry| match entry {
            InvoiceEntry::Invoice { invoice, .. } => Some(invoice),
            InvoiceEntry::Problem { error, .. } => {
                let _: ErrorKind = error.kind();
                None
            }
        })
        .collect();
    Ok((next, items))
}

fn match_invoices_error(error: &InvoicesError) -> Option<PageNext<'_>> {
    match error {
        InvoicesError::InvalidCursor { source, .. } => {
            let _ = match source {
                InvalidCursorCause::NotUtf8(_) => true,
                InvalidCursorCause::Rejected(_) => false,
            };
        }
        InvoicesError::Clock { .. }
        | InvoicesError::Kv { .. }
        | InvoicesError::List { .. }
        | InvoicesError::LookupMismatch { .. }
        | InvoicesError::NotRunning { .. }
        | InvoicesError::Payments { .. }
        | InvoicesError::Shutdown { .. } => {}
    }
    error.next()
}

fn match_invoice_entry_error(error: &InvoiceEntryError) -> ErrorKind {
    match error {
        InvoiceEntryError::ClaimInProgress { .. }
        | InvoiceEntryError::CorruptPaymentRecord { .. }
        | InvoiceEntryError::CorruptRecord(_)
        | InvoiceEntryError::InvalidKey { .. }
        | InvoiceEntryError::MissingRecord { .. }
        | InvoiceEntryError::UnreadableValue(_)
        | InvoiceEntryError::Unrecorded { .. } => error.kind(),
    }
}

fn receivable_fee(receivable: &Receivable) -> (PaymentHash, Msat) {
    (receivable.invoice.payment_hash(), receivable.lsp_fee)
}

async fn lock_parts(wallet: &Wallet) -> Result<(Option<DecodeError>, Sat), LockReportError> {
    let report: LockReport = wallet.lock_report().await?;
    let _coins: Option<(bitcoin::OutPoint, Sat)> = report
        .held
        .first()
        .map(|coin: &HeldCoin| (coin.outpoint, coin.value));
    let error = match &report.rebuilt {
        Some(LostLockRecord::Undecodable { error, .. }) => Some(error.clone()),
        Some(LostLockRecord::Deleted | LostLockRecord::Unreadable { .. }) | None => None,
    };
    Ok((error, report.held_total()))
}

async fn send_on_chain(
    wallet: &Wallet,
    id: OnchainSendId,
    to: bitcoin::Address<bitcoin::address::NetworkUnchecked>,
    amount: Option<ExactAmount>,
    rate: SatPerKvb,
) -> Result<(Option<Sat>, ResolvedRate, Option<SignedSend<bitcoin::Txid>>), OnchainSendReason> {
    let amount = amount.map_or(OnchainAmount::All, OnchainAmount::Exact);
    let named = FeeSelection::Custom(NamedRate {
        rate,
        below_estimate: false,
    });
    let sent = wallet
        .send_onchain(id, to, amount, named, DuplicateSend::Refuse)
        .await;
    let payment: OnchainPayment = match sent.map_err(OnchainSendError::into_reason) {
        Err(
            OnchainSendReason::DuplicateInFlight { existing }
            | OnchainSendReason::Underway { existing },
        ) => *existing,
        sent => sent?.1,
    };
    let built_amount: Option<Sat> = payment.built_amount;
    let _: (Option<Sat>, SatPerKvb) = (payment.effective_amount(), payment.effective_fee_rate());
    let _failure: Option<OnchainSendFailure> = match payment.state {
        OnchainSendState::Failed(failure) => Some(failure),
        OnchainSendState::Negotiating | OnchainSendState::Signed(_) => None,
    };
    let sent = wallet.onchain_payment(id).await;
    let state = sent
        .map_err(OnchainSendError::into_reason)?
        .map(|sent| sent.state);
    let bumped: Result<OnchainPayment, BumpOnchainError> = wallet.bump_onchain(id, rate).await;
    let _bump_reason: Option<BumpOnchainReason> = bumped.err().map(BumpOnchainError::into_reason);
    let follow_onchain: Result<OnchainSendEnd, FollowOnchainError> = wallet
        .follow_onchain(id, Some(Duration::from_secs(3)))
        .await;
    if let Err(err) = &follow_onchain {
        let _: ErrorKind = err.kind();
    }
    Ok(match state {
        Some(OnchainSendState::Signed(signed)) => (built_amount, payment.rate, Some(signed)),
        _ => (built_amount, payment.rate, None),
    })
}

async fn follow_onchain_bump(
    wallet: &Wallet,
    events: Subscription,
    returned: Box<OnchainPayment>,
    prior_txid: bitcoin::Txid,
) -> Result<BumpEnd, ErrorKind> {
    wallet
        .follow_bump(events, returned, prior_txid, Some(Duration::from_secs(3)))
        .await
        .map_err(|err: FollowBumpError| {
            let _: bool = matches!(
                err,
                FollowBumpError::Ended { .. }
                    | FollowBumpError::Lagged { .. }
                    | FollowBumpError::MissingAfterBumpFailed { .. }
                    | FollowBumpError::NoBumpInProgress { .. }
                    | FollowBumpError::NoSend { .. }
                    | FollowBumpError::ReadAfterBumpFailed { .. }
                    | FollowBumpError::Send(_)
            );
            err.kind()
        })
}

fn onchain_refusal(error: &OnchainSendError) -> (ErrorKind, Option<(Sat, Option<FeeRate>)>) {
    let limits = match error.reason() {
        OnchainSendReason::Rate(RateRefused::OverLimit { estimate, .. }) => {
            Some((Sat(0), Some(*estimate)))
        }
        OnchainSendReason::Refused(OnchainRefused::OverMaximum { max, .. }) => Some((*max, None)),
        _ => None,
    };
    (error.kind(), limits)
}

async fn preflight_on_chain(
    wallet: &Wallet,
    to: bitcoin::Address<bitcoin::address::NetworkUnchecked>,
    amount: OnchainAmount,
    fee: FeeSelection,
) -> Result<(Sat, Sat, FeeRate, ResolvedRate, Option<LeftOut>), ErrorKind> {
    let preflight: OnchainPreflight = wallet
        .preflight_onchain(to, amount, fee, DuplicateSend::Refuse)
        .await
        .map_err(|reason: OnchainSendReason| reason.kind())?;
    let left_out = match preflight.source {
        OnchainSendSource::Direct { left_out } => Some(left_out),
        OnchainSendSource::SpliceOut => None,
    };
    let _: (bool, bool) = (preflight.over_limit, preflight.below_estimate());
    Ok((
        preflight.amount,
        preflight.fee,
        preflight.estimate,
        preflight.rate,
        left_out,
    ))
}

type TierParts = (
    FeePriority,
    SatPerKvb,
    bool,
    bool,
    Option<(Sat, Sat)>,
    Option<OnchainRefused<bitcoin::Txid>>,
);

async fn preflight_tiers_on_chain(
    wallet: &Wallet,
    to: bitcoin::Address<bitcoin::address::NetworkUnchecked>,
    amount: OnchainAmount,
) -> Result<
    (
        bool,
        bool,
        MaxOnchainSendFeeRate,
        OnchainSendSource,
        [TierParts; 3],
    ),
    ErrorKind,
> {
    let preflight: OnchainTierPreflight = wallet
        .preflight_onchain_tiers(to, amount, DuplicateSend::Refuse)
        .await
        .map_err(|reason: OnchainSendReason| reason.kind())?;
    let tiers = preflight.tiers.map(|quote: OnchainTierQuote| {
        let (available, refused) = match quote.outcome {
            TierQuoteOutcome::Available { amount, fee } => (Some((amount, fee)), None),
            TierQuoteOutcome::Refused(refused) => (None, Some(refused)),
        };
        (
            quote.priority,
            quote.rate,
            quote.over_limit,
            quote.below_estimate,
            available,
            refused,
        )
    });
    Ok((
        preflight.all_tiers_equal,
        preflight.at_minimum,
        preflight.limit,
        preflight.source,
        tiers,
    ))
}

type DestinationParts<'a> = (
    Option<&'a Payable>,
    Option<&'a LnurlTarget>,
    Option<&'a OnchainPayee>,
);

fn destination_parts(parsed: &Destination) -> DestinationParts<'_> {
    match parsed {
        Destination::Bolt11(payable) => (Some(payable), None, None),
        Destination::Lnurl(target) => (None, Some(target), None),
        Destination::OnChain(payee) => (None, None, Some(payee)),
    }
}

fn lnurl_parts(target: &LnurlTarget) -> (Option<&LightningAddress>, Option<&LnurlPayUrl>) {
    match target {
        LnurlTarget::Address(address) => (Some(address), None),
        LnurlTarget::Url(url) => (None, Some(url)),
    }
}

fn payable_parts(payable: &Payable) -> (&str, &Bolt11Invoice, PaymentHash, Vec<PaymentHash>) {
    let retry_set: &RetrySet = payable.retry_set();
    (
        payable.input(),
        payable.invoice(),
        retry_set.chosen(),
        retry_set.hashes().collect(),
    )
}

fn match_public_errors(
    channel: &Channel,
    start: &StartError,
    receive: &ReceiveError,
    parse: &ParseInvoiceError,
    decode: &RecordDecodeError,
    entropy: &EntropyError,
) -> (ChannelId, ErrorKind) {
    let id: ChannelId = channel.id;
    let _build: Option<&BuildError> = match start {
        StartError::Build { source, .. } => Some(source),
        _ => None,
    };
    let _receive: Option<(Option<&QuoteRefusal>, Option<&CreationError>)> = match receive {
        ReceiveError::Description { source, .. } => Some((None, Some(source))),
        ReceiveError::Quote { source, .. } => {
            let _sizes: Option<&PaymentSizes> = match source {
                QuoteRefusal::AmountOutsideSizes { sizes }
                | QuoteRefusal::FeeOverLimit { sizes, .. } => sizes.first(),
                _ => None,
            };
            Some((Some(source), None))
        }
        _ => None,
    };
    let scan: Option<&ScanError> = match parse {
        ParseInvoiceError::Clock(_) | ParseInvoiceError::Shutdown(_) => None,
        ParseInvoiceError::Duplicate { expired, .. }
        | ParseInvoiceError::SentToAnother { expired, .. } => Some(expired),
        ParseInvoiceError::Scan(source)
        | ParseInvoiceError::Unchecked {
            expired: source, ..
        } => Some(source),
    };
    let _repeats: Option<(PaymentHash, SendState)> = match parse {
        ParseInvoiceError::Duplicate {
            payment_hash,
            state,
            ..
        } => Some((*payment_hash, *state)),
        _ => None,
    };
    let _sent_to_another: Option<(PaymentHash, PaymentHash, SendState)> = match parse {
        ParseInvoiceError::SentToAnother {
            pays, sent, state, ..
        } => Some((*pays, *sent, *state)),
        _ => None,
    };
    let _unchecked: Option<&PayError> = match parse {
        ParseInvoiceError::Unchecked { source, .. } => Some(source),
        _ => None,
    };
    let _pays: Option<PaymentHash> = match scan {
        Some(ScanError::Expired { retry_set, .. }) => Some(retry_set.chosen()),
        _ => None,
    };
    let _malformed: Option<(
        Option<&ParseOrSemanticError>,
        Option<BarkAddress>,
        Option<CashuRequest>,
    )> = match scan {
        Some(ScanError::Malformed { cause, .. }) => Some(match cause {
            Malformed::Bark(why) => (None, Some(*why), None),
            Malformed::Bolt11(source) => (Some(source), None, None),
            Malformed::Cashu(why) => (None, None, Some(*why)),
            _ => (None, None, None),
        }),
        _ => None,
    };
    let _found: Option<(&Found, Option<InvoiceCurrency>)> = match scan {
        Some(ScanError::WrongNetwork { found, .. }) => Some(match found {
            Found::Bolt11(currency) => (found, Some(*currency)),
            _ => (found, None),
        }),
        _ => None,
    };
    let _method: Option<Method> = match scan {
        Some(ScanError::UnsupportedMethod { method, .. }) => Some(*method),
        _ => None,
    };
    let _broke: Option<ParserContract> = match scan {
        Some(ScanError::Parser { broke, .. }) => Some(*broke),
        _ => None,
    };
    let _network: Option<&NotNetwork> = match decode {
        RecordDecodeError::UnknownNetwork(source) => Some(source),
        _ => None,
    };
    let _bip39: Option<&bip39::Error> = match entropy {
        EntropyError::Bip39(source) => Some(source),
        EntropyError::BitCount { .. } => None,
    };
    (id, receive.kind())
}

async fn list_activity(
    wallet: &Wallet,
    cursor: Option<ActivityCursor>,
) -> Result<(Option<ActivityCursor>, Vec<Option<ActivityEntry>>), ActivityPageError> {
    let page: ActivityPage<ActivityPageEntry> = wallet.activity(cursor).await?;
    let _: Option<CheckpointSummary> = page.checkpoint;
    let next = page.next;
    let items = page
        .entries
        .into_iter()
        .map(|entry| match entry {
            ActivityPageEntry::Entry(entry) => Some(entry),
            ActivityPageEntry::Problem { error, .. } => {
                let _: ErrorKind = error.kind();
                None
            }
        })
        .collect();
    Ok((next, items))
}

fn match_activity_error(error: &ActivityPageError) -> Option<ActivityPageNext<'_>> {
    match error {
        ActivityPageError::CorruptMeta { .. }
        | ActivityPageError::InvalidCursor { .. }
        | ActivityPageError::Kv { .. }
        | ActivityPageError::List { .. }
        | ActivityPageError::Shutdown { .. }
        | ActivityPageError::Task { .. } => {}
    }
    let _: ErrorKind = error.kind();
    error.next()
}

#[expect(
    clippy::type_complexity,
    reason = "single signature pinning all remaining re-exported public types"
)]
const _: Option<
    fn(
        &Wallet,
        (
            Invoice,
            InvoiceState,
            InvoiceEnd,
            Paid,
            Bolt11Invoice,
            PaymentHash,
            Currency,
        ),
        (
            Payment,
            SendState,
            SendEnd,
            PayError,
            InvoiceError,
            WalletEvent,
            DepositConfirmation,
            FailedBack,
            Refusal,
        ),
        (
            NodeError,
            NotFailedBack,
            NotMsat,
            HeldPart,
            PendingPart<bitcoin::Txid, ChannelId, PaymentHash>,
            SignedSplice<bitcoin::Txid>,
            SpliceInError,
            SpliceInFailure,
            Unlocks,
        ),
        (
            ActivityArithmeticError,
            ActivityDecodeError,
            ActivityEntryError,
            ActivityId,
            ActivityIdError,
            ActivityKind,
            ActivityStatus,
            ActivityStoreError,
            ActivityTagField,
            ArithmeticOp,
            CloseActivityStatus,
            ClosingType,
            CorruptMetaError,
            CorruptRowError,
            LnSendActivityStatus,
            MaxActivityEntriesTooLow,
            NotSendFailure,
            OnchainActivityStatus,
            OnchainSendActivityStatus,
            Priced,
            SendFailure,
            SignedMsat,
            SpliceInActivityStatus,
            UnattributedId,
            UserSpliceId,
        ),
    ),
> = None;

fn lnurl_types_are_accessible() {
    let _ = Wallet::network as fn(&Wallet) -> Network;
    let _ =
        Wallet::parse_lnurl_target as fn(&Wallet, &str) -> Result<LnurlTarget, LnurlTargetError>;
    let _ = Wallet::parse_destination;
    let _ = Wallet::resolve_lnurl;
    let _ = Wallet::prepare_lnurl_send;
    let _ = Wallet::prepare_lnurl_send_all;
    let _ = Wallet::prepare_bolt11_send_all;
    let _: Option<(
        PreparedLightningSend,
        LnurlError,
        LnurlSendError,
        LnurlTransportError,
        NameHint,
        Bolt11SendAllError,
    )> = None;
    let _ = lnurl_parts as fn(&LnurlTarget) -> (Option<&LightningAddress>, Option<&LnurlPayUrl>);
    let _ = "a@b".parse::<LnurlTarget>() as Result<LnurlTarget, LnurlTargetError>;
    let _ = parse_lnurl_target as fn(&str, Network) -> Result<LnurlTarget, LnurlTargetError>;
    let _ = LnurlPayParams::callback_url
        as fn(&LnurlPayParams, Msat) -> Result<String, OutsideSendable>;
    let _ = LnurlPayParams::probe_amount as fn(&LnurlPayParams) -> Option<Msat>;
    let _: Option<LnurlParamsError> = None;
    let _ = CallbackUrl::new as fn(&str, Network) -> Result<CallbackUrl, UrlError>;
    let _: Option<(LnurlVerifyError, SendAllPlan, SendAllError)> = None;
    let _ = payable_from_destination as fn(&str, Destination) -> Result<Payable, ScanError>;
    let _ = estimated_replacement_fee as fn(Sat, SatPerKvb, SatPerKvb) -> Sat;
    let _ = check_confirming_bump::<str> as fn(&str, &str) -> BumpCheck;
    let _ = bump_baseline_txid::<str>
        as for<'a> fn(Option<&'a str>, bool, Option<&'a str>) -> Option<&'a str>;
    let _ = SatPerKvb::is_sub_one as fn(SatPerKvb) -> bool;
    let _ = tender_node_core::fee_rate::SatPerKvb::is_sub_one as fn(SatPerKvb) -> bool;
    let reason = Reason::from(SendFailure::RouteNotFound);
    assert_eq!(reason.as_send_failure(), SendFailure::RouteNotFound);
    assert_eq!(SendFailure::from(reason), SendFailure::RouteNotFound);
    assert_eq!("nope".parse::<Reason>(), Err(NotReason("nope".to_string())));
}

#[test]
fn settings_and_rgs_types_are_accessible_from_tender_node_alone() {
    let address: SocketAddress = "127.0.0.1:9735".parse().unwrap();
    let node_id: PublicKey = "02eec7245d6b7d2ccb30380bfbe2a3648cd7a942653f5aa340edcea1f283686619"
        .parse()
        .unwrap();
    let esplora_url: EsploraUrl = "http://127.0.0.1:3002".parse().unwrap();
    let rgs_url: RgsUrl = "http://127.0.0.1:8080".parse().unwrap();
    let log_path: LogFilePath = "/tmp/node.log".parse().unwrap();
    let settings = Settings {
        network: Network::Regtest,
        esplora_url,
        esplora_limits: EsploraLimits::new(
            EsploraSyncConcurrency::new(1).unwrap(),
            TxPrevoutBudget::new(TxPrevoutBudget::MIN_BYTES).unwrap(),
            TxPrevoutBudget::MIN_BYTES,
        )
        .unwrap()
        .with_max_response_bytes(1_048_576)
        .unwrap(),
        lightning_sync_interval: Some(LightningSyncInterval::new(10).unwrap()),
        onchain_sync_interval: Some(OnchainSyncInterval::new(10).unwrap()),
        log: LogSink::File {
            path: Some(log_path),
            max_level: Some(LogLevel::Info),
        },
        lsp: Lsp { address, node_id },
        rgs_url,
        rgs_timeout: Some(RgsTimeout(NonZeroU64::new(30).unwrap())),
        rgs_limits: RgsLimits {
            max_channels: Some(28_671),
            max_nodes: Some(7_167),
            max_snapshot_bytes: Some(2_097_152),
            max_feature_bytes: Some(256),
            max_node_addresses: Some(4),
        },
        network_graph_capacity: Some(NetworkGraphCapacity {
            nodes: 100,
            channels: 200,
        }),
        persist_network_graph: true,
        our_to_self_delay: ToSelfDelay::new(ToSelfDelay::MIN).unwrap(),
        max_liquidity_fee: MaxLiquidityFee {
            proportional: Ppm(20_000),
            total: Some(Msat(100_000)),
        },
        max_routing_fee: Some(MaxRoutingFee(Msat(5_000))),
        max_splice_in_fee_rate: MaxSpliceInFeeRate::default(),
        max_onchain_send_fee_rate: MaxOnchainSendFeeRate::default(),
        max_splice_in_fee_share: MaxSpliceInFeeShare::default(),
        max_sweep_fee_rate: MaxSweepFeeRate::default(),
        max_sweep_fee_share: MaxSweepFeeShare::default(),
        max_close_fee_rate: MaxCloseFeeRate::default(),
        allow_close_fee_above_limit: true,
        max_activity_entries: MaxActivityEntries::default(),
        stuck_send_after: StuckSendAfter::default(),
    };
    assert_eq!(ldk_network(settings.network), bitcoin::Network::Regtest);
    let status = RgsSyncStatus::Rejected(GraphSyncBoundError::TooManyNodes {
        count: 8_000,
        max: 7_167,
    });
    assert!(matches!(
        status,
        RgsSyncStatus::Rejected(GraphSyncBoundError::TooManyNodes {
            count: 8_000,
            max: 7_167,
        })
    ));

    let err_range: Result<MaxSweepFeeShare, FeeShareOutOfRange> = MaxSweepFeeShare::new(0);
    assert_eq!(err_range, Err(FeeShareOutOfRange { percent: 0 }));
    let err_parse: Result<MaxSweepFeeShare, NotFeeShare> = "100".parse();
    assert_eq!(err_parse, Err(NotFeeShare::OutOfRange { percent: 100 }));
    for hold in [
        ClosingHold::FeeOverLimit {
            estimate: SatPerVb::new(50).unwrap(),
            limit: MaxSweepFeeRate::default(),
        },
        ClosingHold::FeeOverShare {
            fee: Msat(3_019_000),
            max_share: MaxSweepFeeShare::default(),
        },
        ClosingHold::Uneconomic { fee: Msat(111_000) },
    ] {
        let unlocks = Unlocks::Released { held: Some(hold) };
        assert!(matches!(unlocks, Unlocks::Released { held: Some(_) }));
    }
}

#[test]
fn settings_and_public_api_types_are_accessible_from_tender_node_alone() {
    let mnemonic = Mnemonic::from_entropy(&[0_u8; 16]).unwrap();
    let _entropy: NodeEntropy = mnemonic.entropy();
    let store_id: Result<VssStoreId, VssStoreIdError> = mnemonic.vss_store_id(Network::Regtest);
    assert_eq!(
        store_id.unwrap().as_str(),
        "83b333550d9f63df8caef777aa8d6aa9de2fd9254e3607c28d73181bf23be360"
    );

    let balance = Balance {
        spendable: Msat(1_000),
        pending: Msat(0),
    };
    let report = BalanceReport {
        balance,
        close_needs_coins: None,
        pending: Vec::new(),
        uncounted: false,
        synced: WalletSyncTimes::default(),
    };
    assert_eq!(report.balance.spendable, Msat(1_000));
    assert_eq!(DEFAULT_EXPIRY_SECS, 3_600);
    const {
        assert!(FINALIZATION_DEPTH == 6 && PRUNE_BATCH == 50 && MAX_UNATTRIBUTED_ENTRIES == 32);
    }
    let _ = (list_activity, match_activity_error);

    let _bad_msat: NotMsat = "abc".parse::<Msat>().unwrap_err();
    let _bad_network: NotNetwork = "testnet".parse::<Network>().unwrap_err();
    let _bad_socket: SocketAddressParseError =
        "not-an-address".parse::<SocketAddress>().unwrap_err();
    let _ = receivable_fee as fn(&Receivable) -> (PaymentHash, Msat);
    let _ = lock_parts;
    let _ = (
        list_invoices,
        match_invoices_error,
        match_invoice_entry_error,
    );
    let _ = "invoices.".parse::<InvoiceCursor>().unwrap_err() as CursorError;
    let _ = (
        send_on_chain,
        follow_onchain_bump,
        preflight_on_chain,
        onchain_refusal,
    );
    let _ = preflight_tiers_on_chain;
    let _ = Wallet::onchain_fee_estimates as fn(&Wallet) -> OnchainFeeEstimates;
    let _ = Wallet::onchain_fee_estimate as fn(&Wallet) -> SatPerVb;
    assert_eq!(ExactAmount::try_from(Msat(0)), Err(NotExactAmount::Zero));
    let _ = destination as fn(&str, Network, Duration) -> Result<Destination, ScanError>;
    let _ = destination_parts as fn(&Destination) -> DestinationParts<'_>;
    lnurl_types_are_accessible();
    let _ = payable_parts as fn(&Payable) -> (&str, &Bolt11Invoice, PaymentHash, Vec<PaymentHash>);
    let _ = match_public_errors
        as fn(
            &Channel,
            &StartError,
            &ReceiveError,
            &ParseInvoiceError,
            &RecordDecodeError,
            &EntropyError,
        ) -> (ChannelId, ErrorKind);
}

/// The recovery's report and errors, named from `tender_node` alone.
#[expect(dead_code, reason = "naming the signature is the check")]
async fn recovery_api(
    wallet: &Wallet,
    fee_rate: Option<SatPerVb>,
) -> Result<
    (
        Vec<RecoveredSweep>,
        Vec<PreviewedRecoverySweep>,
        Option<Msat>,
    ),
    RecoverError,
> {
    let report: StaticRemoteRecoveryReport =
        wallet.recover_static_remote_outputs(fee_rate, true).await?;
    Ok((
        report.new_sweeps,
        report.previewed_sweeps,
        Some(report.unconfirmed),
    ))
}

fn recovery_causes(error: &RecoverError) -> Option<&ChainRequestError> {
    match error {
        RecoverError::BroadcastAmbiguous { source, .. }
        | RecoverError::BroadcastFailed { source, .. }
        | RecoverError::ChainQuery { source, .. } => Some(source),
        RecoverError::ChainSourceNotSupported
        | RecoverError::Client(_)
        | RecoverError::CorruptRecord { .. }
        | RecoverError::Destination(_)
        | RecoverError::FailStopped(_)
        | RecoverError::FeeRateBelowFloor { .. }
        | RecoverError::FeeRateOverLimit { .. }
        | RecoverError::Node(_)
        | RecoverError::OutpointNotSupported { .. }
        | RecoverError::ScanTimeout { .. }
        | RecoverError::Shutdown(_)
        | RecoverError::Signing { .. }
        | RecoverError::Store { .. }
        | RecoverError::WalletRecord { .. } => None,
    }
}

#[test]
fn a_recovery_error_is_usable_from_tender_node_alone() {
    let query = ChainQuery::SweepStatus {
        txid: "ab".repeat(32).parse().unwrap(),
    };
    let error = RecoverError::ChainQuery {
        query,
        attempts: 8,
        source: ChainRequestError::TimedOut {
            waited: Duration::from_secs(10),
        },
    };
    assert!(recovery_causes(&error).is_some());
    assert_eq!(error.kind(), ErrorKind::Transient);
    let store = RecoverError::Store {
        access: RecordAccess::Write,
        source: bitcoin::io::Error::from(bitcoin::io::ErrorKind::Other),
    };
    assert_eq!(store.kind(), ErrorKind::Internal);
}

fn close_channel_api<'a>(
    accepted: &CloseAccepted,
    error: &'a CloseError,
) -> (
    ChannelId,
    CloseMode,
    ErrorKind,
    Option<&'a CloseChannelError>,
) {
    let source = match error {
        CloseError::AlreadyClosing { .. }
        | CloseError::ChannelNotFound { .. }
        | CloseError::FailStopped(_)
        | CloseError::MonitorUpdatePending { .. }
        | CloseError::MultipleChannels { .. }
        | CloseError::NoChannel
        | CloseError::PeerDisconnected { .. }
        | CloseError::PendingHtlcEvents { .. }
        | CloseError::Shutdown(_)
        | CloseError::SpliceInProgress { .. }
        | CloseError::SpliceStarting { .. }
        | CloseError::SpliceUnlocked { .. }
        | CloseError::StoreFreshnessUnproven => None,
        CloseError::Failed { source, .. } => Some(source),
    };
    let _ = (Wallet::close_channel, Wallet::force_close_channel);
    (
        accepted.channel_id,
        accepted.requested_mode,
        error.kind(),
        source,
    )
}

#[test]
fn close_channel_api_is_usable_from_tender_node_alone() {
    let report = BalanceReport {
        balance: Balance {
            spendable: Msat(0),
            pending: Msat(0),
        },
        close_needs_coins: Some(CloseFundingNeeded {
            min: Sat(546),
            recommended: Sat(1_000),
            unconfirmed: Sat(0),
        }),
        pending: Vec::new(),
        uncounted: false,
        synced: WalletSyncTimes::default(),
    };
    assert!(
        report
            .close_needs_coins
            .is_some_and(|need| !need.covered_by_unconfirmed())
    );
    let _ = close_channel_api;
    let _ = WalletEvent::ChannelClosed {
        channel_id: ChannelId([0; 32]),
        closing_type: ClosingType::LocalForce,
    };
}

fn fail_stop_parts(
    stop: &FailStop,
) -> (
    FailStopOperation,
    Option<PaymentId>,
    Option<bitcoin::io::ErrorKind>,
) {
    let payment = match stop.record {
        FailStopRecord::InputOwners | FailStopRecord::Wallet => None,
        FailStopRecord::Payment(id) => Some(id),
    };
    let kind = match &stop.cause {
        FailStopCause::Cancelled => None,
        FailStopCause::Io { kind, .. } => Some(*kind),
    };
    (stop.operation, payment, kind)
}

#[test]
fn fail_stop_and_qr_text_are_usable_from_tender_node_alone() {
    let payment = FailStop {
        operation: FailStopOperation::PaymentSentWrite,
        record: FailStopRecord::Payment(PaymentId([7; 32])),
        cause: FailStopCause::Io {
            kind: bitcoin::io::ErrorKind::Other,
            message: String::from("injected"),
        },
    };
    assert_eq!(
        fail_stop_parts(&payment),
        (
            FailStopOperation::PaymentSentWrite,
            Some(PaymentId([7; 32])),
            Some(bitcoin::io::ErrorKind::Other),
        )
    );
    let wallet = FailStop {
        operation: FailStopOperation::WalletFlush,
        record: FailStopRecord::Wallet,
        cause: FailStopCause::Cancelled,
    };
    assert_eq!(
        fail_stop_parts(&wallet),
        (FailStopOperation::WalletFlush, None, None)
    );
    assert_eq!(receive_qr("lnbcrt1qqq"), "bitcoin:?lightning=LNBCRT1QQQ");
    let address: bitcoin::Address<bitcoin::address::NetworkUnchecked> =
        "bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080"
            .parse()
            .unwrap();
    assert_eq!(
        address_qr(&address.assume_checked()),
        "bitcoin:BCRT1QW508D6QEJXTDG4Y5R3ZARVARY0C5XW7KYGT080"
    );
}
