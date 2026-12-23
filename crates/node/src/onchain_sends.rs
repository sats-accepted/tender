//! Spec 03, Records and restarts, and spec 04, Key layout and schema versioning: the
//! `tender / onchain_payments` records of sends on chain, and their repair at start.

use std::fmt;
use std::str::FromStr;

use ldk_node::bitcoin::address::NetworkUnchecked;
use ldk_node::bitcoin::hashes::Hash as _;
use ldk_node::bitcoin::{Address, Txid};
use ldk_node::lightning::ln::channel_state::SpliceCandidateStatus;
use ldk_node::lightning::util::persist::PageToken;
use ldk_node::lightning_types::payment::PaymentHash;
use ldk_node::{
    ChannelDetails, Event, Node, NodeError, SpliceContribution, SpliceFailureReason,
    SpliceParameters, UserSpliceId,
};
use tender_core::amount::{Msat, Sat};
use tender_core::fee_rate::{FeeRate, ResolvedRate, SatPerVb};
use tender_core::onchain_send::{Amount, NamedRate};

use crate::kv::{
    KvError, KvOperation, KvStore, ONCHAIN_PAYMENTS_SECONDARY, PRIMARY, RECORD_VERSION,
    RecordDecodeError, kv_io, parse_payment_hash_key, payment_hash_key,
};
use crate::splice_in::next_user_splice_id;

/// A send on chain, by the 32 bytes its client chose.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(crate) struct OnchainSendId(pub(crate) [u8; 32]);

/// The record's key: 64 lowercase hex characters.
impl fmt::Display for OnchainSendId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&payment_hash_key(PaymentHash(self.0)))
    }
}

/// What the client asked for; a retry under the same id must ask for the same.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Request {
    pub(crate) address: Address,
    pub(crate) amount: Amount,
    pub(crate) fee_rate: Option<NamedRate>,
}

/// One try at a request, on record before LDK is asked for its splice.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Attempt {
    /// LDK's estimate when the attempt was made.
    pub(crate) estimate: FeeRate,
    pub(crate) user_splice_id: UserSpliceId,
    /// `None` until LDK has built the splice.
    pub(crate) built: Option<Built>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Built {
    /// What arrives at the address.
    pub(crate) amount: Sat,
    pub(crate) fee: Sat,
}

/// What the wallet pays for one version; in a round the LSP started, only for the wallet's part.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Cost {
    pub(crate) fee: Sat,
    pub(crate) rate: FeeRate,
}

/// A signed transaction that pays the send, whoever started its round.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct SignedVersion {
    pub(crate) txid: Txid,
    /// `None` if LDK did not list the round as signed when the version was recorded.
    pub(crate) cost: Option<Cost>,
}

/// The versions of a signed send, oldest first: at least one, and none is ever removed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Versions {
    first: SignedVersion,
    later: Vec<SignedVersion>,
}

impl Versions {
    fn one(first: SignedVersion) -> Self {
        Self {
            first,
            later: Vec::new(),
        }
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = &SignedVersion> {
        std::iter::once(&self.first).chain(&self.later)
    }

    /// With `version` last, or with the cost its transaction lacked; `None` if nothing changes.
    fn with(mut self, version: SignedVersion) -> Option<Self> {
        let known = std::iter::once(&mut self.first)
            .chain(&mut self.later)
            .find(|known| known.txid == version.txid);
        match known {
            None => self.later.push(version),
            Some(known) if known.cost.is_none() && version.cost.is_some() => {
                known.cost = version.cost;
            }
            Some(_) => return None,
        }
        Some(self)
    }
}

/// Why a send failed before any version of it was signed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum OnchainSendFailure {
    CannotInitiateRbf,
    ChannelClosing,
    ContributionInvalid,
    CounterpartyAborted,
    FeeRateTooLow,
    /// A restart found the attempt on record and nothing of it in LDK.
    Interrupted,
    LocallyCanceled,
    NegotiationError,
    PeerDisconnected,
    /// LDK Node returned an error when asked for the splice.
    Refused,
    Unknown,
}

impl OnchainSendFailure {
    const EVERY: [Self; 11] = [
        Self::CannotInitiateRbf,
        Self::ChannelClosing,
        Self::ContributionInvalid,
        Self::CounterpartyAborted,
        Self::FeeRateTooLow,
        Self::Interrupted,
        Self::LocallyCanceled,
        Self::NegotiationError,
        Self::PeerDisconnected,
        Self::Refused,
        Self::Unknown,
    ];

    /// The reason's name, in `snake_case`; also its record form.
    pub(crate) const fn code(self) -> &'static str {
        match self {
            Self::CannotInitiateRbf => "cannot_initiate_rbf",
            Self::ChannelClosing => "channel_closing",
            Self::ContributionInvalid => "contribution_invalid",
            Self::CounterpartyAborted => "counterparty_aborted",
            Self::FeeRateTooLow => "fee_rate_too_low",
            Self::Interrupted => "interrupted",
            Self::LocallyCanceled => "locally_canceled",
            Self::NegotiationError => "negotiation_error",
            Self::PeerDisconnected => "peer_disconnected",
            Self::Refused => "refused",
            Self::Unknown => "unknown",
        }
    }
}

impl From<Option<&SpliceFailureReason>> for OnchainSendFailure {
    fn from(reason: Option<&SpliceFailureReason>) -> Self {
        match reason {
            None | Some(SpliceFailureReason::Unknown) => Self::Unknown,
            Some(SpliceFailureReason::CannotInitiateRbf) => Self::CannotInitiateRbf,
            Some(SpliceFailureReason::ChannelClosing) => Self::ChannelClosing,
            Some(SpliceFailureReason::ContributionInvalid) => Self::ContributionInvalid,
            Some(SpliceFailureReason::CounterpartyAborted { .. }) => Self::CounterpartyAborted,
            Some(SpliceFailureReason::FeeRateTooLow) => Self::FeeRateTooLow,
            Some(SpliceFailureReason::LocallyCanceled) => Self::LocallyCanceled,
            Some(SpliceFailureReason::NegotiationError { .. }) => Self::NegotiationError,
            Some(SpliceFailureReason::PeerDisconnected) => Self::PeerDisconnected,
        }
    }
}

/// Text that is not the name of an [`OnchainSendFailure`].
#[derive(Clone, Debug, Eq, PartialEq, thiserror::Error)]
#[error("{0:?} is not a reason a send on chain fails for")]
pub struct NotOnchainSendFailure(pub String);

impl FromStr for OnchainSendFailure {
    type Err = NotOnchainSendFailure;

    fn from_str(code: &str) -> Result<Self, NotOnchainSendFailure> {
        Self::EVERY
            .into_iter()
            .find(|failure| failure.code() == code)
            .ok_or_else(|| NotOnchainSendFailure(code.to_string()))
    }
}

/// What the store knows of a send. Whether a signed one is confirming, confirmed or conflicted is
/// never stored, as a reorg can change it: `tender_core::onchain_send::state` derives it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Recorded {
    /// No version is signed. A retry replaces the attempt.
    Failed(OnchainSendFailure),
    Negotiating,
    Signed(Versions),
}

/// A `tender / onchain_payments / <id_hex>` record.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct OnchainSend {
    pub(crate) request: Request,
    pub(crate) attempt: Attempt,
    /// The attempts a retry replaced, oldest first; LDK can still sign one a crash brought back.
    pub(crate) replaced: Vec<UserSpliceId>,
    pub(crate) recorded: Recorded,
}

/// The send an id already names, so that no attempt was recorded under it.
#[cfg_attr(
    not(test),
    expect(dead_code, reason = "for the send endpoint, still to come")
)]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum Existing {
    /// A send of another request.
    OtherRequest(Box<OnchainSend>),
    /// The same request, being negotiated or signed.
    Underway(Box<OnchainSend>),
}

/// An attempt on record that LDK has yet to be asked for. Dropping it records nothing, so an attempt
/// whose outcome is unknown stays negotiating.
#[must_use = "LDK is to be asked for this attempt's splice"]
#[derive(Debug)]
pub(crate) struct BegunSend {
    id: OnchainSendId,
    user_splice_id: UserSpliceId,
}

impl BegunSend {
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "for the send endpoint, still to come")
    )]
    pub(crate) fn user_splice_id(&self) -> UserSpliceId {
        self.user_splice_id
    }
}

#[cfg_attr(
    not(test),
    expect(dead_code, reason = "for the send endpoint, still to come")
)]
#[derive(Debug, thiserror::Error)]
pub(crate) enum BeginError {
    #[error("reading OS entropy for the splice of send {id}")]
    Entropy {
        id: OnchainSendId,
        #[source]
        source: getrandom::Error,
    },
    #[error(transparent)]
    Kv(#[from] KvError),
}

/// A signed round of a splice, as read from an event or LDK's channels.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Round {
    version: SignedVersion,
    built: Option<Built>,
}

impl OnchainSend {
    /// The rate the attempt bid (spec 03, Fee rate).
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "for the send endpoint, still to come")
    )]
    pub(crate) fn rate(&self) -> ResolvedRate {
        self.request
            .fee_rate
            .map_or(ResolvedRate::Estimate(self.attempt.estimate), |named| {
                ResolvedRate::Named(named.rate)
            })
    }

    /// Whether `user_splice_id` is of any attempt at the send.
    fn holds(&self, user_splice_id: UserSpliceId) -> bool {
        self.attempt.user_splice_id == user_splice_id || self.replaced.contains(&user_splice_id)
    }

    /// The record of a new attempt at `request`, given the record under its id.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "for the send endpoint, still to come")
    )]
    fn begin(known: Option<Self>, request: Request, attempt: Attempt) -> Result<Self, Existing> {
        let replaced = match known {
            None => Vec::new(),
            Some(known) if known.request != request => {
                return Err(Existing::OtherRequest(Box::new(known)));
            }
            Some(known) => match known.recorded {
                Recorded::Failed(_) => {
                    let mut replaced = known.replaced;
                    replaced.push(known.attempt.user_splice_id);
                    replaced
                }
                Recorded::Negotiating | Recorded::Signed(_) => {
                    return Err(Existing::Underway(Box::new(known)));
                }
            },
        };
        Ok(Self {
            request,
            attempt,
            replaced,
            recorded: Recorded::Negotiating,
        })
    }

    /// With what LDK built for the attempt of `user_splice_id`, or `None` if nothing changes.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "for the send endpoint, still to come")
    )]
    fn with_built(mut self, user_splice_id: UserSpliceId, built: Built) -> Option<Self> {
        (self.attempt.user_splice_id == user_splice_id && self.attempt.built.is_none()).then(|| {
            self.attempt.built = Some(built);
            self
        })
    }

    /// With `round` of `user_splice_id` signed, or `None` if it is on record or of no attempt. A
    /// signature overrides a failure, and one of a replaced attempt counts too: its transaction may
    /// be broadcast, so another attempt could pay again.
    fn with_round(mut self, user_splice_id: UserSpliceId, round: Round) -> Option<Self> {
        if !self.holds(user_splice_id) {
            return None;
        }
        self.recorded = Recorded::Signed(match self.recorded {
            Recorded::Failed(_) | Recorded::Negotiating => Versions::one(round.version),
            Recorded::Signed(versions) => versions.with(round.version)?,
        });
        if self.attempt.user_splice_id == user_splice_id {
            self.attempt.built = self.attempt.built.or(round.built);
        }
        Some(self)
    }

    /// Failed, or `None` if the send is signed or has failed already, or the failure is of a
    /// replaced attempt: a failed fee bump leaves the versions before it to confirm.
    fn with_failure(
        self,
        user_splice_id: UserSpliceId,
        failure: OnchainSendFailure,
    ) -> Option<Self> {
        match self.recorded {
            Recorded::Negotiating if self.attempt.user_splice_id == user_splice_id => Some(Self {
                recorded: Recorded::Failed(failure),
                ..self
            }),
            Recorded::Failed(_) | Recorded::Negotiating | Recorded::Signed(_) => None,
        }
    }
}

/// The flags of a record that say which form a field takes.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OnchainSendTag {
    Amount,
    Attempt,
    BelowEstimate,
    Built,
    Cost,
    FeeRate,
    State,
}

impl fmt::Display for OnchainSendTag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Amount => "amount",
            Self::Attempt => "attempt",
            Self::BelowEstimate => "below-estimate",
            Self::Built => "built splice",
            Self::Cost => "version cost",
            Self::FeeRate => "fee rate",
            Self::State => "state",
        })
    }
}

/// The attempt tag of a splice-out, the only kind there is.
const SPLICE_OUT: u8 = 1;

fn encode_optional<const N: usize>(out: &mut Vec<u8>, fields: Option<[u64; N]>) {
    match fields {
        None => out.push(0),
        Some(fields) => {
            out.push(1);
            for field in fields {
                out.extend_from_slice(&field.to_be_bytes());
            }
        }
    }
}

fn encode(send: &OnchainSend) -> Vec<u8> {
    let OnchainSend {
        request,
        attempt,
        replaced,
        recorded,
    } = send;
    let mut out = vec![RECORD_VERSION];
    let address = request.address.to_string();
    out.extend_from_slice(&(address.len() as u64).to_be_bytes());
    out.extend_from_slice(address.as_bytes());
    encode_optional(
        &mut out,
        match request.amount {
            Amount::All => None,
            Amount::Exact(exact) => Some([Msat::from(exact.sat()).0]),
        },
    );
    encode_optional(&mut out, request.fee_rate.map(|named| [named.rate.get()]));
    if let Some(named) = request.fee_rate {
        out.push(u8::from(named.below_estimate));
    }
    out.extend_from_slice(&attempt.estimate.sat_per_kwu().to_be_bytes());
    out.push(SPLICE_OUT);
    out.extend_from_slice(&attempt.user_splice_id.0.to_be_bytes());
    encode_optional(
        &mut out,
        attempt.built.map(|built| [built.amount.0, built.fee.0]),
    );
    out.extend_from_slice(&(replaced.len() as u64).to_be_bytes());
    for user_splice_id in replaced {
        out.extend_from_slice(&user_splice_id.0.to_be_bytes());
    }
    match recorded {
        Recorded::Failed(failure) => {
            out.push(1);
            out.extend_from_slice(failure.code().as_bytes());
        }
        Recorded::Negotiating => out.push(0),
        Recorded::Signed(versions) => {
            out.push(2);
            out.extend_from_slice(&(versions.iter().count() as u64).to_be_bytes());
            for SignedVersion { txid, cost } in versions.iter() {
                out.extend_from_slice(&txid.to_byte_array());
                encode_optional(
                    &mut out,
                    cost.map(|cost| [cost.fee.0, cost.rate.sat_per_kwu()]),
                );
            }
        }
    }
    out
}

/// What is left to read of a record of `len` bytes.
struct Reader<'a> {
    rest: &'a [u8],
    len: usize,
}

impl<'a> Reader<'a> {
    fn bytes(&mut self, count: usize) -> Result<&'a [u8], RecordDecodeError> {
        let (bytes, rest) =
            self.rest
                .split_at_checked(count)
                .ok_or(RecordDecodeError::Truncated {
                    len: self.len,
                    min_len: (self.len - self.rest.len()).saturating_add(count),
                })?;
        self.rest = rest;
        Ok(bytes)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], RecordDecodeError> {
        let mut array = [0; N];
        array.copy_from_slice(self.bytes(N)?);
        Ok(array)
    }

    fn u64(&mut self) -> Result<u64, RecordDecodeError> {
        self.array().map(u64::from_be_bytes)
    }

    fn flag(&mut self, field: OnchainSendTag) -> Result<bool, RecordDecodeError> {
        match self.array()? {
            [0] => Ok(false),
            [1] => Ok(true),
            [tag] => Err(RecordDecodeError::InvalidOnchainSendTag { field, tag }),
        }
    }

    fn optional<const N: usize>(
        &mut self,
        field: OnchainSendTag,
    ) -> Result<Option<[u64; N]>, RecordDecodeError> {
        if !self.flag(field)? {
            return Ok(None);
        }
        let mut fields = [0; N];
        for slot in &mut fields {
            *slot = self.u64()?;
        }
        Ok(Some(fields))
    }

    fn text(&mut self, count: usize) -> Result<&'a str, RecordDecodeError> {
        std::str::from_utf8(self.bytes(count)?).map_err(|_| RecordDecodeError::NotUtf8)
    }

    fn user_splice_id(&mut self) -> Result<UserSpliceId, RecordDecodeError> {
        self.array().map(u128::from_be_bytes).map(UserSpliceId)
    }

    fn version(&mut self) -> Result<SignedVersion, RecordDecodeError> {
        Ok(SignedVersion {
            txid: Txid::from_byte_array(self.array()?),
            cost: self
                .optional(OnchainSendTag::Cost)?
                .map(|[fee, rate]| {
                    Ok(Cost {
                        fee: Sat(fee),
                        rate: fee_rate(rate)?,
                    })
                })
                .transpose()?,
        })
    }
}

fn fee_rate(sat_per_kwu: u64) -> Result<FeeRate, RecordDecodeError> {
    if sat_per_kwu < FeeRate::LDK_FLOOR_SAT_PER_KWU {
        return Err(RecordDecodeError::FeeRateBelowFloor { sat_per_kwu });
    }
    Ok(FeeRate::from_sat_per_kwu(sat_per_kwu))
}

fn decode_request(reader: &mut Reader<'_>) -> Result<Request, RecordDecodeError> {
    // A length past `usize` is past the record's end too.
    let address_len = usize::try_from(reader.u64()?).unwrap_or(usize::MAX);
    let address = reader
        .text(address_len)?
        .parse::<Address<NetworkUnchecked>>()
        .map_err(|source| RecordDecodeError::InvalidAddress(Box::new(source)))?
        // Checked before it was recorded, and `schema_version` binds the store to one network.
        .assume_checked();
    let amount =
        reader
            .optional(OnchainSendTag::Amount)?
            .map_or(Ok(Amount::All), |[msat]: [u64; 1]| {
                Msat(msat)
                    .try_into()
                    .map(Amount::Exact)
                    .map_err(RecordDecodeError::InvalidAmount)
            })?;
    let fee_rate = reader
        .optional(OnchainSendTag::FeeRate)?
        .map(|[sat_per_vb]: [u64; 1]| {
            Ok(NamedRate {
                rate: SatPerVb::new(sat_per_vb).map_err(RecordDecodeError::InvalidFeeRate)?,
                below_estimate: reader.flag(OnchainSendTag::BelowEstimate)?,
            })
        })
        .transpose()?;
    Ok(Request {
        address,
        amount,
        fee_rate,
    })
}

fn decode_attempt(reader: &mut Reader<'_>) -> Result<Attempt, RecordDecodeError> {
    let estimate = fee_rate(reader.u64()?)?;
    let [tag] = reader.array()?;
    if tag != SPLICE_OUT {
        return Err(RecordDecodeError::InvalidOnchainSendTag {
            field: OnchainSendTag::Attempt,
            tag,
        });
    }
    Ok(Attempt {
        estimate,
        user_splice_id: reader.user_splice_id()?,
        built: reader
            .optional(OnchainSendTag::Built)?
            .map(|[amount, fee]| Built {
                amount: Sat(amount),
                fee: Sat(fee),
            }),
    })
}

fn decode_replaced(reader: &mut Reader<'_>) -> Result<Vec<UserSpliceId>, RecordDecodeError> {
    let count = reader.u64()?;
    (0..count).map(|_| reader.user_splice_id()).collect()
}

fn decode_recorded(reader: &mut Reader<'_>) -> Result<Recorded, RecordDecodeError> {
    match reader.array()? {
        [0] => Ok(Recorded::Negotiating),
        [1] => reader
            .text(reader.rest.len())?
            .parse()
            .map(Recorded::Failed)
            .map_err(RecordDecodeError::UnknownOnchainSendFailure),
        [2] => {
            let later = reader
                .u64()?
                .checked_sub(1)
                .ok_or(RecordDecodeError::NoSignedVersion)?;
            Ok(Recorded::Signed(Versions {
                first: reader.version()?,
                later: (0..later)
                    .map(|_| reader.version())
                    .collect::<Result<_, _>>()?,
            }))
        }
        [tag] => Err(RecordDecodeError::InvalidOnchainSendTag {
            field: OnchainSendTag::State,
            tag,
        }),
    }
}

fn decode(bytes: &[u8]) -> Result<OnchainSend, RecordDecodeError> {
    let (&found, rest) = bytes.split_first().ok_or(RecordDecodeError::Empty)?;
    if found != RECORD_VERSION {
        return Err(RecordDecodeError::UnsupportedVersion {
            found,
            known: RECORD_VERSION,
        });
    }
    let mut reader = Reader {
        rest,
        len: bytes.len(),
    };
    let send = OnchainSend {
        request: decode_request(&mut reader)?,
        attempt: decode_attempt(&mut reader)?,
        replaced: decode_replaced(&mut reader)?,
        recorded: decode_recorded(&mut reader)?,
    };
    if reader.rest.is_empty() {
        Ok(send)
    } else {
        Err(RecordDecodeError::TrailingBytes {
            count: reader.rest.len(),
        })
    }
}

/// A page of records, newest first.
struct Page {
    sends: Vec<(OnchainSendId, OnchainSend)>,
    unreadable: usize,
    next: Option<PageToken>,
}

/// The send a splice belongs to.
enum Owner {
    /// None of the readable records; the splice may be of one of the `unreadable`.
    NoneReadable {
        unreadable: usize,
    },
    Send(OnchainSendId),
}

impl KvStore {
    /// Reads and decodes `tender / onchain_payments / <id_hex>`.
    pub(crate) async fn onchain_send(
        &self,
        id: OnchainSendId,
    ) -> Result<Option<OnchainSend>, KvError> {
        let key = id.to_string();
        let bytes = self
            .read_optional(PRIMARY, ONCHAIN_PAYMENTS_SECONDARY, &key)
            .await
            .map_err(|source| {
                kv_io(
                    KvOperation::Read {
                        primary: PRIMARY.to_string(),
                        secondary: ONCHAIN_PAYMENTS_SECONDARY.to_string(),
                        key: key.clone(),
                    },
                    source,
                )
            })?;
        bytes
            .as_deref()
            .map(decode)
            .transpose()
            .map_err(|source| KvError::CorruptRecord {
                secondary: ONCHAIN_PAYMENTS_SECONDARY.to_string(),
                key,
                source,
            })
    }

    /// Changes the record of `id` to what `change` makes of it, unless that is an `Err`. An
    /// undecodable record fails the read, so it is never overwritten (spec 04).
    async fn change_onchain_send<E>(
        &self,
        id: OnchainSendId,
        change: impl FnOnce(Option<OnchainSend>) -> Result<OnchainSend, E>,
    ) -> Result<Result<(), E>, KvError> {
        // Without the lock, a failure could overwrite a signature written since its read.
        let _changing = self.onchain_sends.lock().await;
        let changed = match change(self.onchain_send(id).await?) {
            Err(unchanged) => return Ok(Err(unchanged)),
            Ok(changed) => changed,
        };
        let key = id.to_string();
        self.write(PRIMARY, ONCHAIN_PAYMENTS_SECONDARY, &key, encode(&changed))
            .await
            .map_err(|source| {
                kv_io(
                    KvOperation::Write {
                        primary: PRIMARY.to_string(),
                        secondary: ONCHAIN_PAYMENTS_SECONDARY.to_string(),
                        key,
                    },
                    source,
                )
            })?;
        Ok(Ok(()))
    }

    /// Changes the record of `id`, unless there is none or `change` is `None`; whether it did.
    async fn change_known_send(
        &self,
        id: OnchainSendId,
        change: impl FnOnce(OnchainSend) -> Option<OnchainSend>,
    ) -> Result<bool, KvError> {
        let changed = self
            .change_onchain_send(id, |known| known.and_then(change).ok_or(()))
            .await?;
        Ok(changed.is_ok())
    }

    /// Records an attempt at `request` under `id`, if the id is new or its last attempt failed. LDK
    /// may be asked for the splice only with the [`BegunSend`] this returns.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "for the send endpoint, still to come")
    )]
    pub(crate) async fn begin_onchain_send(
        &self,
        id: OnchainSendId,
        request: Request,
        estimate: FeeRate,
    ) -> Result<Result<BegunSend, Existing>, BeginError> {
        // New for every attempt: LDK Node may repeat the events of an earlier one.
        let user_splice_id =
            next_user_splice_id().map_err(|source| BeginError::Entropy { id, source })?;
        let attempt = Attempt {
            estimate,
            user_splice_id,
            built: None,
        };
        let begun = self
            .change_onchain_send(id, |known| OnchainSend::begin(known, request, attempt))
            .await?;
        Ok(begun.map(|()| BegunSend { id, user_splice_id }))
    }

    /// Records the contribution LDK Node returned for the attempt.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "for the send endpoint, still to come")
    )]
    pub(crate) async fn onchain_send_built(
        &self,
        begun: BegunSend,
        contribution: &SpliceContribution,
    ) -> Result<(), KvError> {
        let BegunSend { id, user_splice_id } = begun;
        if let Some(built) = built(contribution) {
            self.change_known_send(id, |send| send.with_built(user_splice_id, built))
                .await?;
        }
        Ok(())
    }

    /// Records that LDK Node returned `error` when asked for the splice, so LDK has nothing of it.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "for the send endpoint, still to come")
    )]
    pub(crate) async fn onchain_send_refused(
        &self,
        begun: BegunSend,
        error: &NodeError,
    ) -> Result<(), KvError> {
        let BegunSend { id, user_splice_id } = begun;
        log::warn!("LDK Node refused splice {user_splice_id} of send {id}: {error}");
        self.fail_onchain_send(id, user_splice_id, OnchainSendFailure::Refused)
            .await?;
        Ok(())
    }

    /// Records that the attempt failed, unless the send is signed; whether it did.
    async fn fail_onchain_send(
        &self,
        id: OnchainSendId,
        user_splice_id: UserSpliceId,
        failure: OnchainSendFailure,
    ) -> Result<bool, KvError> {
        self.change_known_send(id, |send| send.with_failure(user_splice_id, failure))
            .await
    }

    async fn sign_onchain_send(
        &self,
        id: OnchainSendId,
        user_splice_id: UserSpliceId,
        round: Round,
    ) -> Result<bool, KvError> {
        self.change_known_send(id, |send| {
            let replaced = send.attempt.user_splice_id != user_splice_id;
            let signed = send.with_round(user_splice_id, round)?;
            if replaced {
                log::error!(
                    "transaction {} of send {id} is signed for splice {user_splice_id}, which a \
                     retry has replaced: the send may pay twice",
                    round.version.txid
                );
            }
            Some(signed)
        })
        .await
    }

    /// The page after `page`'s, passing over undecodable keys and values (spec 04).
    async fn onchain_sends_page(&self, page: Option<PageToken>) -> Result<Page, KvError> {
        let listed = self
            .list_page(PRIMARY, ONCHAIN_PAYMENTS_SECONDARY, page)
            .await
            .map_err(|source| {
                kv_io(
                    KvOperation::List {
                        primary: PRIMARY.to_string(),
                        secondary: ONCHAIN_PAYMENTS_SECONDARY.to_string(),
                    },
                    source,
                )
            })?;
        let mut sends = Vec::with_capacity(listed.keys.len());
        let mut unreadable = 0_usize;
        for key in listed.keys {
            let Some(PaymentHash(id)) = parse_payment_hash_key(&key) else {
                log::warn!(
                    "passing over undecodable key {PRIMARY}/{ONCHAIN_PAYMENTS_SECONDARY}/{key}"
                );
                unreadable += 1;
                continue;
            };
            let id = OnchainSendId(id);
            match self.onchain_send(id).await {
                Err(KvError::CorruptRecord { source, .. }) => {
                    log::warn!(
                        "passing over undecodable record \
                         {PRIMARY}/{ONCHAIN_PAYMENTS_SECONDARY}/{key}: {source}"
                    );
                    unreadable += 1;
                }
                Err(error) => return Err(error),
                Ok(send) => sends.extend(send.map(|send| (id, send))),
            }
        }
        Ok(Page {
            sends,
            unreadable,
            next: listed.next_page_token,
        })
    }

    /// The send with an attempt of `user_splice_id`, read newest first until it is found.
    async fn onchain_send_of(&self, user_splice_id: UserSpliceId) -> Result<Owner, KvError> {
        let mut page = None;
        let mut unreadable = 0_usize;
        loop {
            let read = self.onchain_sends_page(page).await?;
            unreadable += read.unreadable;
            let found = read
                .sends
                .into_iter()
                .find(|(_, send)| send.holds(user_splice_id));
            match (found, read.next) {
                (Some((id, _)), _) => return Ok(Owner::Send(id)),
                (None, None) => return Ok(Owner::NoneReadable { unreadable }),
                (None, next) => page = next,
            }
        }
    }
}

fn built(contribution: &SpliceContribution) -> Option<Built> {
    match &contribution.parameters {
        SpliceParameters::In { .. } => None,
        SpliceParameters::Out { outputs } => match outputs.as_slice() {
            [output] => Some(Built {
                amount: Sat(output.amount_sats),
                fee: Sat(contribution.estimated_fee_sats),
            }),
            _ => None,
        },
    }
}

/// The signed rounds LDK lists that carry the wallet's contribution, oldest first, with its id.
fn signed_rounds(
    channels: &[ChannelDetails],
) -> impl Iterator<Item = (Option<UserSpliceId>, Round)> {
    channels
        .iter()
        .filter_map(|channel| channel.splice_details.as_ref())
        .flat_map(|details| &details.candidates)
        .filter_map(|candidate| {
            let SpliceCandidateStatus::Negotiated { txid, .. } = candidate.status else {
                return None;
            };
            let contribution = candidate.contribution.as_ref()?;
            let round = Round {
                version: SignedVersion {
                    txid,
                    cost: Some(Cost {
                        fee: Sat(contribution.estimated_fee_sats),
                        rate: FeeRate::from_sat_per_kwu(contribution.feerate_sat_per_kwu),
                    }),
                },
                built: built(contribution),
            };
            Some((contribution.user_splice_id, round))
        })
}

/// Applies a splice event of LDK Node's to the send it belongs to, if any, and returns that send if
/// its record changed. `channels` are LDK's as the event is handled.
///
/// A round the LSP started, to replace the wallet's, carries the wallet's contribution and its
/// `user_splice_id` along, so its [`Event::SpliceNegotiated`] adds a version like any other.
pub(crate) async fn record_event(
    kv: &KvStore,
    channels: &[ChannelDetails],
    event: &Event,
) -> Result<Option<OnchainSendId>, KvError> {
    enum Outcome {
        Failed(OnchainSendFailure),
        Signed(Txid),
    }
    let (user_splice_id, outcome) = match event {
        Event::SpliceNegotiated {
            new_funding_txo,
            user_splice_id: Some(user_splice_id),
            ..
        } => (*user_splice_id, Outcome::Signed(new_funding_txo.txid)),
        Event::SpliceNegotiationFailed {
            reason,
            user_splice_id: Some(user_splice_id),
            ..
        } => (*user_splice_id, Outcome::Failed(reason.as_ref().into())),
        _ => return Ok(None),
    };
    let id = match (kv.onchain_send_of(user_splice_id).await?, &outcome) {
        (Owner::NoneReadable { unreadable: 1.. }, Outcome::Signed(txid)) => {
            log::error!(
                "splice {user_splice_id} is signed as {txid} and may be of a send whose record \
                 cannot be read"
            );
            return Ok(None);
        }
        (Owner::NoneReadable { .. }, _) => return Ok(None),
        (Owner::Send(id), _) => id,
    };
    let changed = match outcome {
        Outcome::Failed(failure) => kv.fail_onchain_send(id, user_splice_id, failure).await?,
        Outcome::Signed(txid) => {
            let round = signed_rounds(channels)
                .map(|(_, round)| round)
                .find(|round| round.version.txid == txid)
                .unwrap_or(Round {
                    version: SignedVersion { txid, cost: None },
                    built: None,
                });
            kv.sign_onchain_send(id, user_splice_id, round).await?
        }
    };
    Ok(changed.then_some(id))
}

async fn repair_with(
    kv: &KvStore,
    channels: &[ChannelDetails],
    is_splice_request_pending: impl Fn(UserSpliceId) -> bool,
) -> Result<(), KvError> {
    let mut page = None;
    loop {
        let Page { sends, next, .. } = kv.onchain_sends_page(page).await?;
        for (id, send) in sends {
            let user_splice_id = send.attempt.user_splice_id;
            let mut settled = !matches!(send.recorded, Recorded::Negotiating);
            for (splice, round) in signed_rounds(channels) {
                if let Some(splice) = splice.filter(|splice| send.holds(*splice)) {
                    kv.sign_onchain_send(id, splice, round).await?;
                    settled = true;
                }
            }
            if !settled && !is_splice_request_pending(user_splice_id) {
                kv.fail_onchain_send(id, user_splice_id, OnchainSendFailure::Interrupted)
                    .await?;
            }
        }
        if next.is_none() {
            return Ok(());
        }
        page = next;
    }
}

/// Spec 03, Records and restarts: once the queued events have been replayed and before the node
/// starts, adds the signed rounds LDK lists that a record lacks, and fails as interrupted each
/// unsigned send LDK has nothing of.
pub(crate) async fn repair(
    kv: &KvStore,
    node: &Node,
    channels: &[ChannelDetails],
) -> Result<(), KvError> {
    repair_with(kv, channels, |id| node.splice_request_pending(id)).await
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::future::Future;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use ldk_node::bitcoin::OutPoint;
    use ldk_node::lightning::io;
    use ldk_node::lightning::util::persist::{
        KVStore, KVStoreSync as _, PaginatedKVStore, PaginatedKVStoreSyncWrapper,
        PaginatedListResponse,
    };
    use ldk_node::lightning_types::string::UntrustedString;
    use ldk_node::{SpliceCandidate, SpliceDetails, SpliceOutput, UserChannelId};
    use proptest::prelude::*;

    use super::*;
    use crate::kv::{Memory, SharedStore};
    use crate::splice_in::tests::usable_channel;

    const ID: OnchainSendId = OnchainSendId([0xab; 32]);
    const FIRST: UserSpliceId = UserSpliceId(1);
    const SECOND: UserSpliceId = UserSpliceId(2);

    fn block_on<F: Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(future)
    }

    fn address(text: &str) -> Address {
        text.parse::<Address<NetworkUnchecked>>()
            .unwrap()
            .assume_checked()
    }

    fn request() -> Request {
        Request {
            address: address("bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080"),
            amount: Amount::Exact(Msat(50_000_000).try_into().unwrap()),
            fee_rate: None,
        }
    }

    fn named(sat_per_vb: u64, below_estimate: bool) -> NamedRate {
        NamedRate {
            rate: SatPerVb::new(sat_per_vb).unwrap(),
            below_estimate,
        }
    }

    fn attempt(user_splice_id: UserSpliceId) -> Attempt {
        Attempt {
            estimate: FeeRate::from_sat_per_kwu(500),
            user_splice_id,
            built: None,
        }
    }

    const BUILT: Built = Built {
        amount: Sat(50_000),
        fee: Sat(700),
    };

    fn txid(byte: u8) -> Txid {
        Txid::from_byte_array([byte; 32])
    }

    fn version(byte: u8) -> SignedVersion {
        SignedVersion {
            txid: txid(byte),
            cost: Some(Cost {
                fee: Sat(u64::from(byte) * 100),
                rate: FeeRate::from_sat_per_kwu(1_000 * u64::from(byte)),
            }),
        }
    }

    fn versions(bytes: &[u8]) -> Recorded {
        Recorded::Signed(Versions {
            first: version(bytes[0]),
            later: bytes[1..].iter().copied().map(version).collect(),
        })
    }

    fn send(recorded: Recorded) -> OnchainSend {
        OnchainSend {
            request: request(),
            attempt: attempt(FIRST),
            replaced: Vec::new(),
            recorded,
        }
    }

    /// `send(recorded)`, with what LDK listed beside the round that signed it.
    fn send_built(recorded: Recorded) -> OnchainSend {
        OnchainSend {
            attempt: Attempt {
                built: Some(BUILT),
                ..attempt(FIRST)
            },
            ..send(recorded)
        }
    }

    fn store() -> (Arc<Memory>, KvStore) {
        let memory = Arc::new(Memory::default());
        let (_, kv) = SharedStore::pair(PaginatedKVStoreSyncWrapper(Arc::clone(&memory)));
        (memory, kv)
    }

    fn put(memory: &Memory, id: OnchainSendId, bytes: Vec<u8>) {
        memory
            .write(PRIMARY, ONCHAIN_PAYMENTS_SECONDARY, &id.to_string(), bytes)
            .unwrap();
    }

    fn raw(memory: &Memory, id: OnchainSendId) -> Vec<u8> {
        memory
            .read(PRIMARY, ONCHAIN_PAYMENTS_SECONDARY, &id.to_string())
            .unwrap()
    }

    fn read(kv: &KvStore, id: OnchainSendId) -> OnchainSend {
        block_on(kv.onchain_send(id)).unwrap().unwrap()
    }

    const ESTIMATE: FeeRate = FeeRate::from_sat_per_kwu(500);

    fn begin(kv: &KvStore, request: Request) -> Result<BegunSend, Existing> {
        block_on(kv.begin_onchain_send(ID, request, ESTIMATE)).unwrap()
    }

    /// A candidate of the wallet's splice-out, with the cost [`version`] gives its transaction.
    fn candidate(user_splice_id: UserSpliceId, status: SpliceCandidateStatus) -> SpliceCandidate {
        let byte = match &status {
            SpliceCandidateStatus::Negotiated { txid, .. }
            | SpliceCandidateStatus::AwaitingSignatures { txid, .. } => txid.to_byte_array()[0],
            _ => 1,
        };
        let cost = version(byte).cost.unwrap();
        SpliceCandidate {
            contribution: Some(SpliceContribution {
                parameters: SpliceParameters::Out {
                    outputs: vec![SpliceOutput {
                        amount_sats: BUILT.amount.0,
                        script_pubkey: request().address.script_pubkey(),
                    }],
                },
                estimated_fee_sats: cost.fee.0,
                feerate_sat_per_kwu: cost.rate.sat_per_kwu(),
                user_splice_id: Some(user_splice_id),
            }),
            status,
        }
    }

    fn negotiated(byte: u8) -> SpliceCandidateStatus {
        SpliceCandidateStatus::Negotiated {
            txid: txid(byte),
            new_channel_value_satoshis: 40_000,
        }
    }

    fn channel(candidates: Vec<SpliceCandidate>) -> ChannelDetails {
        ChannelDetails {
            splice_details: Some(SpliceDetails {
                candidates,
                confirmed_candidate: None,
                received_splice_locked_txid: None,
            }),
            ..usable_channel()
        }
    }

    fn signed_event(user_splice_id: Option<UserSpliceId>, byte: u8) -> Event {
        let channel = usable_channel();
        Event::SpliceNegotiated {
            channel_id: channel.channel_id,
            user_channel_id: UserChannelId(42),
            counterparty_node_id: channel.counterparty.node_id,
            new_funding_txo: OutPoint::new(txid(byte), 0),
            user_splice_id,
        }
    }

    fn failed_event(user_splice_id: UserSpliceId) -> Event {
        let channel = usable_channel();
        Event::SpliceNegotiationFailed {
            channel_id: channel.channel_id,
            user_channel_id: UserChannelId(42),
            counterparty_node_id: channel.counterparty.node_id,
            reason: Some(SpliceFailureReason::PeerDisconnected),
            parameters: None,
            user_splice_id: Some(user_splice_id),
        }
    }

    fn event(kv: &KvStore, channels: &[ChannelDetails], event: &Event) -> Option<OnchainSendId> {
        block_on(record_event(kv, channels, event)).unwrap()
    }

    /// The repair at start, when LDK has nothing pending but what `channels` list.
    fn repair_idle(kv: &KvStore, channels: &[ChannelDetails]) -> Result<(), KvError> {
        block_on(repair_with(kv, channels, |_| false))
    }

    #[test]
    fn a_record_has_the_layout_of_spec_04() {
        let address = request().address.to_string();
        let mut head = vec![1, 0, 0, 0, 0, 0, 0, 0, 44];
        head.extend_from_slice(address.as_bytes());
        let mut splice = vec![0, 0, 0, 0, 0, 0, 1, 0xf4, 1];
        splice.extend_from_slice(&[0; 15]);
        splice.push(1);

        let bare = OnchainSend {
            request: Request {
                amount: Amount::All,
                ..request()
            },
            ..send(Recorded::Failed(OnchainSendFailure::Interrupted))
        };
        let expected = [
            &head[..],
            &[0, 0],
            &splice,
            &[0],
            &[0; 8],
            &[1],
            b"interrupted",
        ]
        .concat();
        assert_eq!(encode(&bare), expected);

        let full = OnchainSend {
            request: Request {
                fee_rate: Some(named(3, true)),
                ..request()
            },
            replaced: vec![SECOND],
            ..send_built(versions(&[7]))
        };
        let expected = [
            &head[..],
            &[1, 0, 0, 0, 0, 2, 0xfa, 0xf0, 0x80],
            &[1, 0, 0, 0, 0, 0, 0, 0, 3, 1],
            &splice,
            &[1, 0, 0, 0, 0, 0, 0, 0xc3, 0x50],
            &[0, 0, 0, 0, 0, 0, 0x02, 0xbc],
            &[0, 0, 0, 0, 0, 0, 0, 1],
            &2_u128.to_be_bytes(),
            &[2, 0, 0, 0, 0, 0, 0, 0, 1],
            &[7; 32],
            &[1, 0, 0, 0, 0, 0, 0, 0x02, 0xbc],
            &[0, 0, 0, 0, 0, 0, 0x1b, 0x58],
        ]
        .concat();
        assert_eq!(encode(&full), expected);
    }

    #[test]
    fn a_record_with_a_value_no_send_has_is_undecodable() {
        // Offsets in the record of 'all' at no named rate, after the version, the length and the
        // address of 44 characters.
        const AMOUNT: usize = 53;
        const FEE_RATE: usize = AMOUNT + 1;
        const ESTIMATE: usize = FEE_RATE + 1;
        const ATTEMPT: usize = ESTIMATE + 8;
        const BUILT: usize = ATTEMPT + 17;
        const STATE: usize = BUILT + 1 + 8;
        let all = OnchainSend {
            request: Request {
                amount: Amount::All,
                ..request()
            },
            ..send(Recorded::Negotiating)
        };
        let good = encode(&all);
        assert_eq!(good.len(), STATE + 1);
        let bad_tag = |at: usize, tag| {
            let mut bytes = good.clone();
            bytes[at] = tag;
            decode(&bytes)
        };
        for (at, tag, field) in [
            (AMOUNT, 2, OnchainSendTag::Amount),
            (FEE_RATE, 2, OnchainSendTag::FeeRate),
            (ATTEMPT, 0, OnchainSendTag::Attempt),
            (ATTEMPT, 2, OnchainSendTag::Attempt),
            (BUILT, 2, OnchainSendTag::Built),
            (STATE, 3, OnchainSendTag::State),
        ] {
            assert_eq!(
                bad_tag(at, tag),
                Err(RecordDecodeError::InvalidOnchainSendTag { field, tag })
            );
        }
        for found in [0, 2] {
            assert_eq!(
                bad_tag(0, found),
                Err(RecordDecodeError::UnsupportedVersion { found, known: 1 })
            );
        }
        assert_eq!(
            bad_tag(ESTIMATE + 6, 0),
            Err(RecordDecodeError::FeeRateBelowFloor { sat_per_kwu: 0xf4 })
        );
        assert!(matches!(
            bad_tag(9, b'x'),
            Err(RecordDecodeError::InvalidAddress(_))
        ));
        assert_eq!(bad_tag(9, 0xff), Err(RecordDecodeError::NotUtf8));

        let with =
            |at: usize, inserted: &[u8]| decode(&[&good[..at], inserted, &good[at + 1..]].concat());
        assert!(matches!(
            with(AMOUNT, &[1, 0, 0, 0, 0, 0, 0, 0, 1]),
            Err(RecordDecodeError::InvalidAmount(_))
        ));
        assert!(matches!(
            with(FEE_RATE, &[1, 0, 0, 0, 0, 0, 0, 0, 0, 0]),
            Err(RecordDecodeError::InvalidFeeRate(_))
        ));
        assert_eq!(
            with(FEE_RATE, &[1, 0, 0, 0, 0, 0, 0, 0, 1, 2]),
            Err(RecordDecodeError::InvalidOnchainSendTag {
                field: OnchainSendTag::BelowEstimate,
                tag: 2
            })
        );
        assert_eq!(
            with(STATE, &[2, 0, 0, 0, 0, 0, 0, 0, 0]),
            Err(RecordDecodeError::NoSignedVersion)
        );
        assert!(matches!(
            with(STATE, b"\x01no_such_reason"),
            Err(RecordDecodeError::UnknownOnchainSendFailure(_))
        ));
        assert_eq!(decode(&[]), Err(RecordDecodeError::Empty));
        assert_eq!(
            decode(&[&good[..], &[9]].concat()),
            Err(RecordDecodeError::TrailingBytes { count: 1 })
        );
    }

    #[test]
    fn a_failure_is_recorded_by_ldks_reason() {
        let text = || UntrustedString("why".to_string());
        for (reason, failure) in [
            (None, OnchainSendFailure::Unknown),
            (
                Some(SpliceFailureReason::CannotInitiateRbf),
                OnchainSendFailure::CannotInitiateRbf,
            ),
            (
                Some(SpliceFailureReason::ChannelClosing),
                OnchainSendFailure::ChannelClosing,
            ),
            (
                Some(SpliceFailureReason::ContributionInvalid),
                OnchainSendFailure::ContributionInvalid,
            ),
            (
                Some(SpliceFailureReason::CounterpartyAborted { msg: text() }),
                OnchainSendFailure::CounterpartyAborted,
            ),
            (
                Some(SpliceFailureReason::FeeRateTooLow),
                OnchainSendFailure::FeeRateTooLow,
            ),
            (
                Some(SpliceFailureReason::LocallyCanceled),
                OnchainSendFailure::LocallyCanceled,
            ),
            (
                Some(SpliceFailureReason::NegotiationError {
                    msg: "why".to_string(),
                }),
                OnchainSendFailure::NegotiationError,
            ),
            (
                Some(SpliceFailureReason::PeerDisconnected),
                OnchainSendFailure::PeerDisconnected,
            ),
            (
                Some(SpliceFailureReason::Unknown),
                OnchainSendFailure::Unknown,
            ),
        ] {
            assert_eq!(OnchainSendFailure::from(reason.as_ref()), failure);
        }
        for failure in OnchainSendFailure::EVERY {
            assert_eq!(failure.code().parse(), Ok(failure));
        }
    }

    #[test]
    fn an_attempt_bids_the_named_rate_and_otherwise_the_estimate() {
        let estimate = send(Recorded::Negotiating);
        assert_eq!(
            estimate.rate(),
            ResolvedRate::Estimate(FeeRate::from_sat_per_kwu(500))
        );
        let named_rate = OnchainSend {
            request: Request {
                fee_rate: Some(named(1, true)),
                ..request()
            },
            ..estimate
        };
        assert_eq!(
            named_rate.rate(),
            ResolvedRate::Named(SatPerVb::new(1).unwrap())
        );
    }

    #[test]
    fn a_new_id_records_its_request_before_anything_is_signed() {
        let (memory, kv) = store();
        assert_eq!(block_on(kv.onchain_send(ID)).unwrap(), None);
        let begun = begin(&kv, request()).unwrap();
        let recorded = OnchainSend {
            attempt: attempt(begun.user_splice_id()),
            ..send(Recorded::Negotiating)
        };
        assert_eq!(read(&kv, ID), recorded);
        assert_eq!(raw(&memory, ID), encode(&recorded));
        // The outcome of asking LDK is unknown.
        drop(begun);
        assert_eq!(read(&kv, ID), recorded);
    }

    #[test]
    fn a_retry_of_a_send_that_is_negotiating_or_signed_records_no_attempt() {
        for recorded in [Recorded::Negotiating, versions(&[7])] {
            let (memory, kv) = store();
            let known = send(recorded);
            put(&memory, ID, encode(&known));
            assert_eq!(
                begin(&kv, request()).unwrap_err(),
                Existing::Underway(Box::new(known.clone()))
            );
            assert_eq!(read(&kv, ID), known);
        }
    }

    #[test]
    fn an_id_taken_by_another_request_is_told_apart_and_left_alone() {
        let exact = |msat| Amount::Exact(Msat(msat).try_into().unwrap());
        let others = [
            Request {
                address: address("bcrt1q6z64a43mjgkcq0ul2znwneq3spghrlau9slefp"),
                ..request()
            },
            Request {
                amount: Amount::All,
                ..request()
            },
            Request {
                amount: exact(50_001_000),
                ..request()
            },
            Request {
                fee_rate: Some(named(2, false)),
                ..request()
            },
            Request {
                fee_rate: Some(named(2, true)),
                ..request()
            },
        ];
        for recorded in [
            Recorded::Failed(OnchainSendFailure::PeerDisconnected),
            Recorded::Negotiating,
            versions(&[7]),
        ] {
            for (at, first) in others.iter().enumerate() {
                let known = OnchainSend {
                    request: first.clone(),
                    ..send(recorded.clone())
                };
                for other in others[at + 1..].iter().chain([&request()]) {
                    let (memory, kv) = store();
                    put(&memory, ID, encode(&known));
                    assert_eq!(
                        begin(&kv, other.clone()).unwrap_err(),
                        Existing::OtherRequest(Box::new(known.clone()))
                    );
                    assert_eq!(read(&kv, ID), known);
                }
            }
        }
    }

    /// A send tried three times, the third being negotiated.
    fn retried() -> OnchainSend {
        OnchainSend {
            attempt: attempt(UserSpliceId(3)),
            replaced: vec![FIRST, SECOND],
            ..send(Recorded::Negotiating)
        }
    }

    #[test]
    fn a_retry_of_a_failed_send_replaces_its_attempt_and_keeps_the_ids_before_it() {
        let (_, kv) = store();
        let mut ids = Vec::new();
        for estimate in [500, 900, 700].map(FeeRate::from_sat_per_kwu) {
            let begun = block_on(kv.begin_onchain_send(ID, request(), estimate))
                .unwrap()
                .unwrap();
            let user_splice_id = begun.user_splice_id();
            assert!(!ids.contains(&user_splice_id));
            assert_eq!(
                read(&kv, ID),
                OnchainSend {
                    attempt: Attempt {
                        estimate,
                        ..attempt(user_splice_id)
                    },
                    replaced: ids.clone(),
                    ..send(Recorded::Negotiating)
                }
            );
            ids.push(user_splice_id);
            block_on(kv.onchain_send_refused(begun, &NodeError::ChannelSplicingFailed)).unwrap();
            assert_eq!(
                read(&kv, ID).recorded,
                Recorded::Failed(OnchainSendFailure::Refused)
            );
        }
    }

    #[test]
    fn a_late_failure_of_a_replaced_attempt_changes_nothing() {
        let (memory, kv) = store();
        put(&memory, ID, encode(&retried()));
        for replaced in [FIRST, SECOND] {
            assert_eq!(event(&kv, &[], &failed_event(replaced)), None);
        }
        assert_eq!(read(&kv, ID), retried());
    }

    #[test]
    fn a_late_signature_of_a_replaced_attempt_is_a_version_and_ends_the_retries() {
        let failed = Recorded::Failed(OnchainSendFailure::PeerDisconnected);
        for (recorded, signed) in [
            (Recorded::Negotiating, versions(&[7])),
            (failed, versions(&[7])),
            (versions(&[9]), versions(&[9, 7])),
        ] {
            let (memory, kv) = store();
            let known = OnchainSend {
                recorded,
                ..retried()
            };
            put(&memory, ID, encode(&known));
            let channels = [channel(vec![candidate(FIRST, negotiated(7))])];
            let late = signed_event(Some(FIRST), 7);
            assert_eq!(event(&kv, &channels, &late), Some(ID));
            // What LDK built for the first attempt is not taken for the third's.
            let after = OnchainSend {
                recorded: signed,
                ..retried()
            };
            assert_eq!(read(&kv, ID), after);
            assert_eq!(
                begin(&kv, request()).unwrap_err(),
                Existing::Underway(Box::new(after.clone()))
            );
            assert_eq!(event(&kv, &[], &failed_event(UserSpliceId(3))), None);
            assert_eq!(read(&kv, ID), after);
        }
    }

    #[test]
    fn what_ldk_built_is_recorded_once_and_for_its_attempt_alone() {
        let contribution = candidate(FIRST, negotiated(7)).contribution.unwrap();
        let begun = |user_splice_id| BegunSend {
            id: ID,
            user_splice_id,
        };
        let (memory, kv) = store();
        put(&memory, ID, encode(&send(Recorded::Negotiating)));
        block_on(kv.onchain_send_built(begun(SECOND), &contribution)).unwrap();
        assert_eq!(read(&kv, ID), send(Recorded::Negotiating));
        block_on(kv.onchain_send_built(begun(FIRST), &contribution)).unwrap();
        assert_eq!(read(&kv, ID), send_built(Recorded::Negotiating));
        let later = candidate(FIRST, negotiated(9)).contribution.unwrap();
        block_on(kv.onchain_send_built(begun(FIRST), &later)).unwrap();
        assert_eq!(read(&kv, ID), send_built(Recorded::Negotiating));
    }

    #[test]
    fn a_round_the_lsp_started_is_added_to_the_versions_of_the_send_it_carries() {
        let (memory, kv) = store();
        put(&memory, ID, encode(&send(Recorded::Negotiating)));
        let mut channels = [channel(vec![candidate(FIRST, negotiated(7))])];
        assert_eq!(
            event(&kv, &channels, &signed_event(Some(FIRST), 7)),
            Some(ID)
        );
        assert_eq!(read(&kv, ID), send_built(versions(&[7])));

        // LDK carries the wallet's contribution into the LSP's round, its id with it.
        channels[0] = channel(vec![
            candidate(FIRST, negotiated(7)),
            candidate(FIRST, negotiated(9)),
        ]);
        assert_eq!(
            event(&kv, &channels, &signed_event(Some(FIRST), 9)),
            Some(ID)
        );
        assert_eq!(read(&kv, ID), send_built(versions(&[7, 9])));

        // LDK Node repeats an event until it is acknowledged.
        for byte in [9, 7] {
            assert_eq!(
                event(&kv, &channels, &signed_event(Some(FIRST), byte)),
                None
            );
        }
        assert_eq!(read(&kv, ID), send_built(versions(&[7, 9])));
    }

    #[test]
    fn a_signed_round_ldk_no_longer_lists_is_recorded_without_its_cost() {
        let (memory, kv) = store();
        put(&memory, ID, encode(&send(versions(&[7]))));
        assert_eq!(event(&kv, &[], &signed_event(Some(FIRST), 9)), Some(ID));
        let Recorded::Signed(recorded) = read(&kv, ID).recorded else {
            panic!("the send is signed");
        };
        let uncosted = SignedVersion {
            txid: txid(9),
            cost: None,
        };
        assert_eq!(
            recorded.iter().copied().collect::<Vec<_>>(),
            [version(7), uncosted]
        );
    }

    #[test]
    fn a_missing_cost_is_filled_in_once_ldk_lists_the_round_and_then_kept() {
        let uncosted = |byte| SignedVersion {
            cost: None,
            ..version(byte)
        };
        let known = send(Recorded::Signed(Versions {
            first: uncosted(7),
            later: vec![uncosted(9)],
        }));
        let channels = [channel(vec![
            candidate(FIRST, negotiated(7)),
            candidate(FIRST, negotiated(9)),
        ])];
        let (memory, kv) = store();
        put(&memory, ID, encode(&known));
        repair_idle(&kv, &channels).unwrap();
        assert_eq!(read(&kv, ID).recorded, versions(&[7, 9]));

        put(&memory, ID, encode(&known));
        for byte in [9, 7] {
            let signed = signed_event(Some(FIRST), byte);
            assert_eq!(event(&kv, &[], &signed), None);
            assert_eq!(event(&kv, &channels, &signed), Some(ID));
            assert_eq!(event(&kv, &channels, &signed), None);
        }
        assert_eq!(read(&kv, ID).recorded, versions(&[7, 9]));

        let mut dearer = candidate(FIRST, negotiated(7));
        dearer.contribution.as_mut().unwrap().estimated_fee_sats += 1;
        let channels = [channel(vec![dearer])];
        assert_eq!(event(&kv, &channels, &signed_event(Some(FIRST), 7)), None);
        assert_eq!(read(&kv, ID).recorded, versions(&[7, 9]));
    }

    #[test]
    fn a_failed_fee_bump_leaves_a_signed_send_signed() {
        let (memory, kv) = store();
        put(&memory, ID, encode(&send(versions(&[7, 9]))));
        assert_eq!(event(&kv, &[], &failed_event(FIRST)), None);
        assert_eq!(read(&kv, ID), send(versions(&[7, 9])));
    }

    #[test]
    fn a_signature_overrides_a_failure_recorded_for_the_same_attempt() {
        let (memory, kv) = store();
        let interrupted = Recorded::Failed(OnchainSendFailure::Interrupted);
        put(&memory, ID, encode(&send(interrupted)));
        let channels = [channel(vec![candidate(FIRST, negotiated(7))])];
        assert_eq!(
            event(&kv, &channels, &signed_event(Some(FIRST), 7)),
            Some(ID)
        );
        assert_eq!(read(&kv, ID), send_built(versions(&[7])));
        assert!(matches!(begin(&kv, request()), Err(Existing::Underway(_))));
    }

    #[test]
    fn a_failed_negotiation_fails_an_unsigned_send_with_ldks_reason() {
        let (memory, kv) = store();
        put(&memory, ID, encode(&send(Recorded::Negotiating)));
        assert_eq!(event(&kv, &[], &failed_event(FIRST)), Some(ID));
        let failed = send(Recorded::Failed(OnchainSendFailure::PeerDisconnected));
        assert_eq!(read(&kv, ID), failed);
        assert_eq!(event(&kv, &[], &failed_event(FIRST)), None);
        assert_eq!(read(&kv, ID), failed);
    }

    #[test]
    fn an_event_of_no_send_changes_none() {
        let (memory, kv) = store();
        put(&memory, ID, encode(&send(Recorded::Negotiating)));
        for other in [
            signed_event(None, 7),
            signed_event(Some(SECOND), 7),
            failed_event(SECOND),
        ] {
            assert_eq!(event(&kv, &[], &other), None);
        }
        assert_eq!(read(&kv, ID), send(Recorded::Negotiating));
    }

    #[test]
    fn at_start_an_unsigned_send_ldk_has_nothing_of_is_interrupted() {
        for channels in [vec![], vec![usable_channel()]] {
            let (memory, kv) = store();
            put(&memory, ID, encode(&send(Recorded::Negotiating)));
            repair_idle(&kv, &channels).unwrap();
            assert_eq!(
                read(&kv, ID),
                send(Recorded::Failed(OnchainSendFailure::Interrupted))
            );
        }
    }

    #[test]
    fn at_start_a_signed_send_is_never_interrupted_and_a_failed_one_keeps_its_reason() {
        for recorded in [
            versions(&[7]),
            versions(&[7, 9]),
            Recorded::Failed(OnchainSendFailure::CounterpartyAborted),
        ] {
            let (memory, kv) = store();
            put(&memory, ID, encode(&send(recorded.clone())));
            repair_idle(&kv, &[]).unwrap();
            assert_eq!(read(&kv, ID), send(recorded));
        }
    }

    #[test]
    fn at_start_a_send_ldk_still_has_a_request_of_stays_negotiating() {
        let (memory, kv) = store();
        put(&memory, ID, encode(&send(Recorded::Negotiating)));
        let awaiting = SpliceCandidateStatus::AwaitingSignatures {
            is_initiator: true,
            funding_feerate_sat_per_1000_weight: 500,
            new_channel_value_satoshis: 40_000,
            txid: txid(7),
        };
        let listed = channel(vec![candidate(FIRST, awaiting)]);
        let asked = Cell::new(None);
        block_on(repair_with(&kv, std::slice::from_ref(&listed), |id| {
            asked.set(Some(id));
            true
        }))
        .unwrap();
        assert_eq!(asked.get(), Some(FIRST));
        assert_eq!(read(&kv, ID), send(Recorded::Negotiating));
    }

    #[test]
    fn at_start_a_send_gains_every_signed_round_ldk_lists_for_it() {
        let channels = [channel(vec![
            candidate(UserSpliceId(3), negotiated(5)),
            candidate(FIRST, negotiated(7)),
            candidate(SECOND, negotiated(9)),
        ])];
        for (recorded, repaired) in [
            (Recorded::Negotiating, versions(&[7, 9])),
            (versions(&[7]), versions(&[7, 9])),
            (versions(&[3, 7]), versions(&[3, 7, 9])),
            (versions(&[7, 9]), versions(&[7, 9])),
        ] {
            let (memory, kv) = store();
            let retried = OnchainSend {
                attempt: attempt(SECOND),
                replaced: vec![FIRST],
                ..send(recorded)
            };
            put(&memory, ID, encode(&retried));
            repair_idle(&kv, &channels).unwrap();
            assert_eq!(read(&kv, ID).recorded, repaired);
        }
    }

    fn id(byte: u8) -> OnchainSendId {
        OnchainSendId([byte; 32])
    }

    fn unsigned(byte: u8) -> OnchainSend {
        OnchainSend {
            attempt: attempt(UserSpliceId(byte.into())),
            ..send(Recorded::Negotiating)
        }
    }

    #[test]
    fn the_repair_and_the_search_for_an_events_send_read_every_page() {
        let (memory, kv) = store();
        for byte in 1..=5 {
            put(&memory, id(byte), encode(&unsigned(byte)));
        }
        // The oldest record is on the last page.
        assert_eq!(event(&kv, &[], &signed_event(Some(FIRST), 7)), Some(id(1)));
        repair_idle(&kv, &[]).unwrap();
        assert!(matches!(read(&kv, id(1)).recorded, Recorded::Signed(_)));
        for byte in 2..=5 {
            assert_eq!(
                read(&kv, id(byte)).recorded,
                Recorded::Failed(OnchainSendFailure::Interrupted)
            );
        }
    }

    #[test]
    fn an_unreadable_record_stops_no_start_blocks_its_id_and_is_never_written() {
        let (memory, kv) = store();
        let newer = [&[RECORD_VERSION + 1], &encode(&unsigned(3))[1..]].concat();
        let unreadable = [(id(3), newer), (id(4), vec![]), (id(5), vec![1, 2, 3])];
        put(&memory, id(1), encode(&unsigned(1)));
        for (id, bytes) in &unreadable {
            put(&memory, *id, bytes.clone());
        }
        memory
            .write(PRIMARY, ONCHAIN_PAYMENTS_SECONDARY, "no_id", vec![1])
            .unwrap();
        put(&memory, id(6), encode(&unsigned(6)));

        let awaited = channel(vec![candidate(UserSpliceId(3), negotiated(7))]);
        repair_idle(&kv, std::slice::from_ref(&awaited)).unwrap();
        assert_eq!(
            event(&kv, &[awaited], &signed_event(Some(UserSpliceId(3)), 7)),
            None
        );
        for byte in [1, 6] {
            assert_eq!(
                read(&kv, id(byte)).recorded,
                Recorded::Failed(OnchainSendFailure::Interrupted)
            );
        }
        for (id, bytes) in unreadable {
            let splice = UserSpliceId(3);
            let failure = OnchainSendFailure::Unknown;
            let begun = || BegunSend {
                id,
                user_splice_id: splice,
            };
            let contribution = candidate(splice, negotiated(7)).contribution.unwrap();
            let retried = match block_on(kv.begin_onchain_send(id, request(), ESTIMATE)) {
                Err(BeginError::Kv(error)) => Err(error),
                other => panic!("{other:?}"),
            };
            let error = NodeError::ChannelSplicingFailed;
            let refused = [
                retried,
                block_on(kv.onchain_send(id)).map(drop),
                block_on(kv.onchain_send_built(begun(), &contribution)),
                block_on(kv.onchain_send_refused(begun(), &error)),
                block_on(kv.fail_onchain_send(id, splice, failure)).map(drop),
            ];
            for refused in refused {
                assert!(
                    matches!(
                        &refused,
                        Err(KvError::CorruptRecord { secondary, key, .. })
                            if secondary == ONCHAIN_PAYMENTS_SECONDARY && *key == id.to_string()
                    ),
                    "{refused:?}"
                );
            }
            assert_eq!(raw(&memory, id), bytes);
        }
    }

    /// A store in memory whose reads yield to other tasks, and whose writes fail once `writes` more
    /// have succeeded.
    struct Interleaved {
        memory: PaginatedKVStoreSyncWrapper<Arc<Memory>>,
        writes: AtomicUsize,
    }

    fn interleaved(memory: &Arc<Memory>, writes: usize) -> KvStore {
        KvStore::from_store(Interleaved {
            memory: PaginatedKVStoreSyncWrapper(Arc::clone(memory)),
            writes: AtomicUsize::new(writes),
        })
    }

    impl KVStore for Interleaved {
        fn read(
            &self,
            primary: &str,
            secondary: &str,
            key: &str,
        ) -> impl Future<Output = Result<Vec<u8>, io::Error>> + 'static + Send {
            let read = KVStore::read(&self.memory, primary, secondary, key);
            async move {
                let read = read.await;
                tokio::task::yield_now().await;
                read
            }
        }

        fn write(
            &self,
            primary: &str,
            secondary: &str,
            key: &str,
            buf: Vec<u8>,
        ) -> impl Future<Output = Result<(), io::Error>> + 'static + Send {
            let left = self
                .writes
                .try_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                    left.checked_sub(1)
                });
            let write = left
                .is_ok()
                .then(|| KVStore::write(&self.memory, primary, secondary, key, buf));
            async move {
                match write {
                    None => Err(io::Error::new(io::ErrorKind::Other, "the crash")),
                    Some(write) => write.await,
                }
            }
        }

        fn remove(
            &self,
            primary: &str,
            secondary: &str,
            key: &str,
            lazy: bool,
        ) -> impl Future<Output = Result<(), io::Error>> + 'static + Send {
            KVStore::remove(&self.memory, primary, secondary, key, lazy)
        }

        fn list(
            &self,
            primary: &str,
            secondary: &str,
        ) -> impl Future<Output = Result<Vec<String>, io::Error>> + 'static + Send {
            KVStore::list(&self.memory, primary, secondary)
        }
    }

    impl PaginatedKVStore for Interleaved {
        fn list_paginated(
            &self,
            primary: &str,
            secondary: &str,
            page_token: Option<PageToken>,
        ) -> impl Future<Output = Result<PaginatedListResponse, io::Error>> + 'static + Send
        {
            PaginatedKVStore::list_paginated(&self.memory, primary, secondary, page_token)
        }
    }

    #[test]
    fn a_failure_never_overwrites_a_signature_written_at_the_same_time() {
        let memory = Arc::new(Memory::default());
        let kv = interleaved(&memory, usize::MAX);
        put(&memory, ID, encode(&send(Recorded::Negotiating)));
        block_on(async {
            let round = Round {
                version: version(7),
                built: None,
            };
            let (signed, failed) = tokio::join!(
                kv.sign_onchain_send(ID, FIRST, round),
                kv.fail_onchain_send(ID, FIRST, OnchainSendFailure::Unknown),
            );
            assert!(signed.unwrap());
            assert!(!failed.unwrap());
        });
        assert_eq!(read(&kv, ID), send(versions(&[7])));
    }

    #[test]
    fn two_requests_at_once_with_one_id_record_one_attempt() {
        let memory = Arc::new(Memory::default());
        let kv = interleaved(&memory, usize::MAX);
        block_on(async {
            let (first, second) = tokio::join!(
                kv.begin_onchain_send(ID, request(), ESTIMATE),
                kv.begin_onchain_send(ID, request(), ESTIMATE),
            );
            let recorded = OnchainSend {
                attempt: attempt(first.unwrap().unwrap().user_splice_id()),
                ..send(Recorded::Negotiating)
            };
            assert_eq!(
                second.unwrap().unwrap_err(),
                Existing::Underway(Box::new(recorded.clone()))
            );
            assert_eq!(kv.onchain_send(ID).await.unwrap(), Some(recorded));
        });
    }

    #[test]
    fn a_repair_cut_short_after_any_write_is_finished_by_the_next() {
        // Send 1 lacks two rounds LDK lists, sends 2 and 3 are unsigned, and send 4 has failed.
        const WRITES: usize = 4;
        let channels = [channel(vec![
            candidate(FIRST, negotiated(7)),
            candidate(FIRST, negotiated(9)),
        ])];
        for crash_after in 0..=WRITES {
            let memory = Arc::new(Memory::default());
            for byte in 1..=3 {
                put(&memory, id(byte), encode(&unsigned(byte)));
            }
            let failed = OnchainSend {
                recorded: Recorded::Failed(OnchainSendFailure::ChannelClosing),
                ..unsigned(4)
            };
            put(&memory, id(4), encode(&failed));

            let cut_short = repair_idle(&interleaved(&memory, crash_after), &channels);
            assert_eq!(cut_short.is_ok(), crash_after == WRITES);

            let kv = interleaved(&memory, WRITES - crash_after);
            repair_idle(&kv, &channels).unwrap();
            assert_eq!(read(&kv, id(1)), send_built(versions(&[7, 9])));
            for byte in [2, 3] {
                assert_eq!(
                    read(&kv, id(byte)).recorded,
                    Recorded::Failed(OnchainSendFailure::Interrupted)
                );
            }
            assert_eq!(read(&kv, id(4)), failed);
        }
    }

    fn any_address() -> impl Strategy<Value = Address> {
        prop_oneof![
            Just("bcrt1qw508d6qejxtdg4y5r3zarvary0c5xw7kygt080"),
            Just("bcrt1p0xlxvlhemja6c4dqv22uapctqupfhlxm9h8z3k2e72q4k9hcz7vqc8gma6"),
            Just("mipcBbFg9gMiCh81Kj8tqqdgoZub1ZJRfn"),
            Just("2MzQwSSnBHWHqSAqtTVQ6v47XtaisrJa1Vc"),
        ]
        .prop_map(address)
    }

    fn any_request() -> impl Strategy<Value = Request> {
        let amount = proptest::option::of(1..=u64::MAX / 1_000).prop_map(|sats| {
            sats.map_or(Amount::All, |sats| {
                Amount::Exact(Msat(sats * 1_000).try_into().unwrap())
            })
        });
        let fee_rate = proptest::option::of(
            (1..=u64::MAX, any::<bool>()).prop_map(|(rate, below)| named(rate, below)),
        );
        (any_address(), amount, fee_rate).prop_map(|(address, amount, fee_rate)| Request {
            address,
            amount,
            fee_rate,
        })
    }

    fn any_fee_rate() -> impl Strategy<Value = FeeRate> {
        any::<u64>().prop_map(FeeRate::from_sat_per_kwu)
    }

    fn any_built() -> impl Strategy<Value = Built> {
        any::<(u64, u64)>().prop_map(|(amount, fee)| Built {
            amount: Sat(amount),
            fee: Sat(fee),
        })
    }

    fn any_attempt() -> impl Strategy<Value = Attempt> {
        (
            any_fee_rate(),
            any::<u128>(),
            proptest::option::of(any_built()),
        )
            .prop_map(|(estimate, splice, built)| Attempt {
                estimate,
                user_splice_id: UserSpliceId(splice),
                built,
            })
    }

    fn any_version() -> impl Strategy<Value = SignedVersion> {
        let cost = (any::<u64>(), any_fee_rate()).prop_map(|(fee, rate)| Cost {
            fee: Sat(fee),
            rate,
        });
        (0..=8_u8, proptest::option::of(cost)).prop_map(|(byte, cost)| SignedVersion {
            txid: txid(byte),
            cost,
        })
    }

    fn any_failure() -> impl Strategy<Value = OnchainSendFailure> {
        proptest::sample::select(OnchainSendFailure::EVERY.to_vec())
    }

    fn any_recorded() -> impl Strategy<Value = Recorded> {
        prop_oneof![
            any_failure().prop_map(Recorded::Failed),
            Just(Recorded::Negotiating),
            (
                any_version(),
                proptest::collection::vec(any_version(), 0..4)
            )
                .prop_map(|(first, later)| Recorded::Signed(Versions { first, later })),
        ]
    }

    fn any_send() -> impl Strategy<Value = OnchainSend> {
        let replaced = proptest::collection::vec(any::<u128>().prop_map(UserSpliceId), 0..4);
        (any_request(), any_attempt(), replaced, any_recorded()).prop_map(
            |(request, attempt, replaced, recorded)| OnchainSend {
                request,
                attempt,
                replaced,
                recorded,
            },
        )
    }

    /// A change the wallet can make to a record.
    #[derive(Clone, Debug)]
    enum Step {
        Begin(Request, Attempt),
        Built(UserSpliceId, Built),
        Fail(UserSpliceId, OnchainSendFailure),
        Sign(UserSpliceId, SignedVersion),
    }

    fn any_splice() -> impl Strategy<Value = UserSpliceId> {
        (1..=4_u128).prop_map(UserSpliceId)
    }

    fn any_step() -> impl Strategy<Value = Step> {
        prop_oneof![
            (prop_oneof![any_request(), Just(request())], any_splice())
                .prop_map(|(request, splice)| Step::Begin(request, attempt(splice))),
            (any_splice(), any_built()).prop_map(|(splice, built)| Step::Built(splice, built)),
            (any_splice(), any_failure()).prop_map(|(splice, why)| Step::Fail(splice, why)),
            (any_splice(), any_version()).prop_map(|(splice, version)| Step::Sign(splice, version)),
        ]
    }

    fn signed(send: &OnchainSend) -> Vec<SignedVersion> {
        match &send.recorded {
            Recorded::Failed(_) | Recorded::Negotiating => Vec::new(),
            Recorded::Signed(versions) => versions.iter().copied().collect(),
        }
    }

    proptest! {
        #[test]
        fn every_record_decodes_to_the_send_it_was_encoded_from(send in any_send()) {
            prop_assert_eq!(decode(&encode(&send)), Ok(send));
        }

        #[test]
        fn a_record_cut_short_is_undecodable(send in any_send(), cut: prop::sample::Index) {
            let bytes = encode(&send);
            prop_assert!(decode(&bytes[..cut.index(bytes.len())]).is_err());
        }

        #[test]
        fn a_damaged_record_is_undecodable_or_reads_as_what_it_holds(
            send in any_send(),
            at: prop::sample::Index,
            byte: u8,
        ) {
            let mut bytes = encode(&send);
            let at = at.index(bytes.len());
            bytes[at] = byte;
            if let Ok(read) = decode(&bytes) {
                prop_assert_eq!(decode(&encode(&read)), Ok(read));
            }
        }

        #[test]
        fn no_change_alters_the_request_or_drops_a_signed_version_or_an_attempt(
            steps in proptest::collection::vec(any_step(), 1..12),
        ) {
            let mut known = send(Recorded::Negotiating);
            for step in steps {
                let before = known.clone();
                let changed = match step {
                    Step::Begin(request, attempt) => {
                        OnchainSend::begin(Some(known.clone()), request, attempt).ok()
                    }
                    Step::Built(splice, built) => known.clone().with_built(splice, built),
                    Step::Fail(splice, failure) => known.clone().with_failure(splice, failure),
                    Step::Sign(splice, version) => {
                        let round = Round { version, built: None };
                        let after = known.clone().with_round(splice, round);
                        let on_record = signed(after.as_ref().unwrap_or(&known))
                            .iter()
                            .any(|known| known.txid == version.txid);
                        prop_assert!(on_record || !known.holds(splice));
                        prop_assert!(after.is_none() || known.holds(splice));
                        after
                    }
                };
                known = changed.unwrap_or(known);
                prop_assert_eq!(&known.request, &before.request);
                let after = signed(&known);
                prop_assert!(after.len() >= signed(&before).len());
                for (before, after) in signed(&before).iter().zip(&after) {
                    prop_assert_eq!(after.txid, before.txid);
                    prop_assert!(before.cost.is_none() || after.cost == before.cost);
                }
                prop_assert!(known.replaced.starts_with(&before.replaced));
                prop_assert!(known.holds(before.attempt.user_splice_id));
                let is_signed = |send: &OnchainSend| matches!(send.recorded, Recorded::Signed(_));
                prop_assert!(!is_signed(&before) || is_signed(&known));
            }
        }
    }
}
