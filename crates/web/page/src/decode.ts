// Spec 01, The web bridge: the API's answers, read from `unknown` into the types of domain.ts.
// Each invariant is a DecodeError named after the CLI's `InvalidResponse` variant it shares.

import type {
  ActivityCheckpoint,
  ActivityClosingType,
  ActivityCloseState,
  ActivityEntry,
  ActivityKind,
  ActivityPage,
  ActivityPageItem,
  ActivitySpliceState,
  ActivityStatus,
  ActivityTxState,
  Address,
  Balance,
  Channel,
  ChannelState,
  Close,
  CloseAccepted,
  CloseMode,
  ClosedChannel,
  CloseFundingNeeded,
  ClosingHold,
  Commitments,
  Failure,
  FeePriority,
  Funding,
  HeldPart,
  Invoice,
  InvoiceState,
  LeftOutCoins,
  LnurlInvoice,
  LspFee,
  Made,
  Msat,
  Node,
  OnchainPayment,
  OnchainPaymentPreflight,
  OnchainPaymentSource,
  OnchainPaymentState,
  OnchainSendState,
  OnchainTierPreflight,
  Outpoint,
  Payment,
  PaymentPreflight,
  PaymentState,
  PendingPart,
  PreflightAttempt,
  PreflightFit,
  PreflightQuote,
  RoutingFeeEstimate,
  SatPerKvb,
  SatPerVb,
  SharePercent,
  SignedMsat,
  StreamEvent,
  TierOutcome,
  TierQuote,
  Timestamp,
} from "./domain.js";
import { MIN_SAT_PER_KVB } from "./amount.js";

export type DecodeKind =
  | "ActivityFailureNotFailed"
  | "ActivityId"
  | "CloseFieldRuledOut"
  | "CloseFundingNotWholeSats"
  | "ConfirmationsWithoutFunding"
  | "EmptyAddress"
  | "EmptyAddressQr"
  | "EmptyFailureReason"
  | "EmptyField"
  | "EmptyNodeId"
  | "EmptyPendingChannelId"
  | "EmptyPendingPaymentHash"
  | "EmptyPendingTxid"
  | "EndedInvoiceWithFailure"
  | "EventMissingClose"
  | "EventMissingFailure"
  | "EventMissingHeld"
  | "EventWithUnexpectedBumpId"
  | "EventWithUnexpectedClose"
  | "EventWithUnexpectedFailure"
  | "EventWithUnexpectedHeld"
  | "FeeEstimateNotOverLimit"
  | "HalfAFunding"
  | "HalfSignedSplice"
  | "InvalidBumpId"
  | "InvalidFeeRate"
  | "InvalidFeeShare"
  | "LockedClosingWithHold"
  | "LspFeeNotBelowAmount"
  | "MadeEnded"
  | "MadeWithoutAmount"
  | "Malformed"
  | "NoLspFee"
  | "NonFailedPaymentWithFailure"
  | "NotHex32"
  | "OnchainConfirmationsNonZero"
  | "OnchainConfirmedZeroConfirmations"
  | "OnchainEmptyAddress"
  | "OnchainFailedMissingFailure"
  | "OnchainInvalidId"
  | "OnchainInvalidRate"
  | "OnchainNonFailedWithFailure"
  | "OnchainSignedMissingConfirmations"
  | "OnchainSignedMissingFee"
  | "OnchainSignedMissingTxid"
  | "OnchainTiersOrder"
  | "OnchainUnsignedWithBumpId"
  | "OnchainUnsignedWithSignedFields"
  | "PaidMissingAmounts"
  | "PendingSumMismatch"
  | "PreflightFitMismatch"
  | "PreflightHalfQuote"
  | "QuotedWithoutWithheld"
  | "SucceededMissingFee"
  | "SyncedAt"
  | "UnpaidWithAmounts"
  | "UnsucceededWithFee";

/** An answer that breaks the API's contract; `field` names the time a `SyncedAt` is about. */
export class DecodeError extends Error {
  constructor(
    readonly kind: DecodeKind,
    detail: string,
    readonly field: string | null = null,
  ) {
    super(`the daemon's answer broke the API contract: ${detail}`);
    this.name = "DecodeError";
  }
}

const U64_MAX = 18_446_744_073_709_551_615n;
const I128_MAX = 170_141_183_460_469_231_731_687_303_715_884_105_727n;

function malformed(at: string, expected: string): DecodeError {
  return new DecodeError("Malformed", `${at} is not ${expected}`);
}

type Fields = Readonly<Record<string, unknown>>;

function object(value: unknown, at: string): Fields {
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    throw malformed(at, "an object");
  }
  return value as Fields;
}

function array(value: unknown, at: string): readonly unknown[] {
  if (!Array.isArray(value)) {
    throw malformed(at, "an array");
  }
  return value;
}

function present(fields: Fields, name: string, at: string): unknown {
  if (!(name in fields)) {
    throw malformed(`${at}.${name}`, "present");
  }
  return fields[name];
}

/** A field that is absent or null reads as null, as serde reads an `Option`. */
function optional<T>(fields: Fields, name: string, read: (value: unknown, at: string) => T, at: string): T | null {
  const value = fields[name];
  return value === undefined || value === null ? null : read(value, `${at}.${name}`);
}

function string(value: unknown, at: string): string {
  if (typeof value !== "string") {
    throw malformed(at, "a string");
  }
  return value;
}

function boolean(value: unknown, at: string): boolean {
  if (typeof value !== "boolean") {
    throw malformed(at, "a boolean");
  }
  return value;
}

function integer(value: unknown, at: string, max: number): number {
  if (typeof value !== "number" || !Number.isSafeInteger(value) || value < 0 || value > max) {
    throw malformed(at, `an integer from 0 to ${max}`);
  }
  return value;
}

const u8 = (value: unknown, at: string): number => integer(value, at, 0xff);
const u32 = (value: unknown, at: string): number => integer(value, at, 0xffff_ffff);
const u64 = (value: unknown, at: string): number => integer(value, at, Number.MAX_SAFE_INTEGER);

/** Millisatoshis from a string of decimal digits; `BigInt` alone takes `""`, `" 12 "` and `"0x10"`. */
export function msat(value: unknown, at: string): Msat {
  if (typeof value !== "string" || !/^[0-9]+$/.test(value) || BigInt(value) > U64_MAX) {
    throw malformed(at, "millisatoshis as decimal digits up to u64::MAX");
  }
  return BigInt(value) as Msat;
}

/** A signed change from a string as tender-api writes it: no `+`, no leading zero, no `-0`. */
export function signedMsat(value: unknown, at: string): SignedMsat {
  if (typeof value === "string" && /^(0|-?[1-9][0-9]*)$/.test(value)) {
    const read = BigInt(value);
    if (read >= -I128_MAX - 1n && read <= I128_MAX) {
      return read as SignedMsat;
    }
  }
  throw malformed(at, "signed millisatoshis as decimal digits within i128");
}

/** A time as `YYYY-MM-DDTHH:MM:SSZ` in or after 1970 that names a real date and time, as tender-api's `parse_rfc3339`. */
export function timestamp(text: string): Timestamp | null {
  const match = /^([0-9]{4})-([0-9]{2})-([0-9]{2})T([0-9]{2}):([0-9]{2}):([0-9]{2})Z$/.exec(text);
  if (match === null) {
    return null;
  }
  const [year, month, day, hour, minute, second] = match.slice(1).map(Number);
  if (
    year === undefined ||
    month === undefined ||
    day === undefined ||
    hour === undefined ||
    minute === undefined ||
    second === undefined ||
    year < 1970 ||
    hour > 23 ||
    minute > 59 ||
    second > 59
  ) {
    return null;
  }
  const millis = Date.UTC(year, month - 1, day, hour, minute, second);
  const date = new Date(millis);
  const real =
    date.getUTCFullYear() === year && date.getUTCMonth() === month - 1 && date.getUTCDate() === day;
  return real ? ((millis / 1000) as Timestamp) : null;
}

function time(value: unknown, at: string): Timestamp {
  const read = timestamp(string(value, at));
  if (read === null) {
    throw malformed(at, "a time as YYYY-MM-DDTHH:MM:SSZ");
  }
  return read;
}

function syncTime(fields: Fields, name: string): Timestamp | null {
  const value = fields[name];
  if (value === undefined || value === null) {
    return null;
  }
  const read = typeof value === "string" ? timestamp(value) : null;
  if (read === null) {
    throw new DecodeError("SyncedAt", `balance ${name} is not an RFC 3339 UTC timestamp`, name);
  }
  return read;
}

function rate(value: unknown, at: string, reason: string, field: string): SatPerVb {
  const read = u64(value, at);
  if (read === 0) {
    throw new DecodeError("InvalidFeeRate", `pending ${reason} part has zero ${field}`);
  }
  return read as SatPerVb;
}

function share(value: unknown, at: string): SharePercent {
  const read = u8(value, at);
  if (read < 1 || read > 99) {
    throw new DecodeError(
      "InvalidFeeShare",
      `pending fee_over_share part has max_share_percent ${read} outside 1..=99`,
    );
  }
  return read as SharePercent;
}

function txid(value: unknown, at: string, reason: string): string {
  const read = string(value, at);
  if (read === "") {
    throw new DecodeError("EmptyPendingTxid", `pending ${reason} part has an empty txid`);
  }
  return read;
}

export function node(value: unknown): Node {
  const fields = object(value, "node");
  const id = string(present(fields, "id", "node"), "node.id");
  if (id === "") {
    throw new DecodeError("EmptyNodeId", "the daemon returned an empty node ID");
  }
  return { id };
}

export function address(value: unknown): Address {
  const fields = object(value, "address");
  const read = string(present(fields, "address", "address"), "address.address");
  if (read === "") {
    throw new DecodeError("EmptyAddress", "the daemon returned an empty address");
  }
  const qr = string(present(fields, "qr", "address"), "address.qr");
  if (qr === "") {
    throw new DecodeError("EmptyAddressQr", "the daemon returned an address with an empty qr");
  }
  return { address: read, qr };
}

function feeOverLimit(fields: Fields, at: string): { estimate: SatPerVb; limit: SatPerVb } {
  return {
    estimate: rate(present(fields, "estimate_sat_per_vb", at), `${at}.estimate_sat_per_vb`, "fee_over_limit", "estimate_sat_per_vb"),
    limit: rate(present(fields, "limit_sat_per_vb", at), `${at}.limit_sat_per_vb`, "fee_over_limit", "limit_sat_per_vb"),
  };
}

function feeOverShare(fields: Fields, at: string): { fee: Msat; maxShare: SharePercent } {
  return {
    fee: msat(present(fields, "fee_msat", at), `${at}.fee_msat`),
    maxShare: share(present(fields, "max_share_percent", at), `${at}.max_share_percent`),
  };
}

function closingHold(value: unknown, at: string): ClosingHold {
  const fields = object(value, at);
  const reason = string(present(fields, "reason", at), `${at}.reason`);
  switch (reason) {
    case "fee_over_limit": {
      const estimate = rate(
        present(fields, "estimate_sat_per_vb", at),
        `${at}.estimate_sat_per_vb`,
        "closing",
        "estimate_sat_per_vb",
      );
      const limit = rate(
        present(fields, "limit_sat_per_vb", at),
        `${at}.limit_sat_per_vb`,
        "closing",
        "limit_sat_per_vb",
      );
      if (estimate <= limit) {
        throw new DecodeError(
          "FeeEstimateNotOverLimit",
          `pending closing part has estimate (${estimate} sat/vB) not above limit (${limit} sat/vB)`,
        );
      }
      return { reason, estimate, limit };
    }
    case "fee_over_share":
      return {
        reason,
        fee: msat(present(fields, "fee_msat", at), `${at}.fee_msat`),
        maxShare: share(present(fields, "max_share_percent", at), `${at}.max_share_percent`),
      };
    case "uneconomic":
      return {
        reason,
        fee: msat(present(fields, "fee_msat", at), `${at}.fee_msat`),
      };
    default:
      throw malformed(`${at}.reason`, "a reason of a closing hold");
  }
}

function pendingPart(value: unknown, at: string): PendingPart {
  const fields = object(value, at);
  const amount = msat(present(fields, "amount_msat", at), `${at}.amount_msat`);
  const reason = string(present(fields, "reason", at), `${at}.reason`);
  const field = (name: string): unknown => present(fields, name, at);
  switch (reason) {
    case "below_dust":
      return {
        reason,
        amount,
        added: msat(field("added_msat"), `${at}.added_msat`),
        limit: msat(field("limit_msat"), `${at}.limit_msat`),
      };
    case "below_fee":
      return {
        reason,
        amount,
        rate: rate(field("fee_rate_sat_per_vb"), `${at}.fee_rate_sat_per_vb`, reason, "fee_rate_sat_per_vb"),
      };
    case "closing": {
      const channel = string(field("channel_id"), `${at}.channel_id`);
      if (channel === "") {
        throw new DecodeError("EmptyPendingChannelId", "pending closing part has an empty channel ID");
      }
      const unlockHeight = optional(fields, "unlock_height", u32, at);
      const held = optional(fields, "held", closingHold, at);
      if (unlockHeight !== null && held !== null) {
        throw new DecodeError(
          "LockedClosingWithHold",
          `pending closing part has both unlock_height (${unlockHeight}) and a sweep hold`,
        );
      }
      const unlocks =
        unlockHeight === null
          ? { kind: "released" as const, held }
          : { kind: "at_height" as const, height: unlockHeight };
      return { reason, amount, channel, unlocks };
    }
    case "fee_over_limit":
      return { reason, amount, ...feeOverLimit(fields, at) };
    case "fee_over_share":
      return { reason, amount, ...feeOverShare(fields, at) };
    case "incoming_payment":
    case "no_channel":
    case "waiting":
      return { reason, amount };
    case "outgoing": {
      const paymentHash = string(field("payment_hash"), `${at}.payment_hash`);
      if (paymentHash === "") {
        throw new DecodeError("EmptyPendingPaymentHash", "pending outgoing part has an empty payment hash");
      }
      return { reason, amount, paymentHash, timeoutHeight: u32(field("timeout_height"), `${at}.timeout_height`) };
    }
    case "splicing": {
      const splice = optional(fields, "txid", string, at);
      const confirmations = optional(fields, "confirmations", u32, at);
      if ((splice === null) !== (confirmations === null)) {
        throw new DecodeError(
          "HalfSignedSplice",
          "pending splicing part names a txid or confirmations without the other",
        );
      }
      if (splice === "") {
        throw new DecodeError("EmptyPendingTxid", "pending splicing part has an empty txid");
      }
      return {
        reason,
        amount,
        signed: splice === null || confirmations === null ? null : { txid: splice, confirmations },
      };
    }
    case "unconfirmed":
      return { reason, amount, txid: txid(field("txid"), `${at}.txid`, reason) };
    default:
      throw malformed(`${at}.reason`, "a reason of a pending part");
  }
}

export function balance(value: unknown): Balance {
  const fields = object(value, "balance");
  const parts = array(present(fields, "pending", "balance"), "balance.pending").map((part, index) =>
    pendingPart(part, `balance.pending[${index}]`),
  );
  const pending = msat(present(fields, "pending_msat", "balance"), "balance.pending_msat");
  const sum = parts.reduce((total, part) => total + part.amount, 0n);
  if (sum !== pending) {
    throw new DecodeError(
      "PendingSumMismatch",
      `balance pending_msat (${pending}) does not equal the sum of its pending parts (${sum} msat)`,
    );
  }
  return {
    spendable: msat(present(fields, "spendable_msat", "balance"), "balance.spendable_msat"),
    pending,
    parts,
    uncounted: boolean(present(fields, "uncounted", "balance"), "balance.uncounted"),
    syncedAt: syncTime(fields, "synced_at"),
    lightningSyncedAt: syncTime(fields, "lightning_synced_at"),
    onchainSyncedAt: syncTime(fields, "onchain_synced_at"),
    closeNeedsCoins: optional(fields, "close_needs_coins", closeFundingNeeded, "balance"),
  };
}

function closeFundingNeeded(value: unknown, at: string): CloseFundingNeeded {
  const fields = object(value, at);
  const wholeSats = (name: string): Msat => {
    const amount = msat(present(fields, name, at), `${at}.${name}`);
    if (amount % 1000n !== 0n) {
      throw new DecodeError("CloseFundingNotWholeSats", `${at}.${name} is not a whole number of satoshis`);
    }
    return amount;
  };
  return {
    min: wholeSats("min_msat"),
    recommended: wholeSats("recommended_msat"),
    unconfirmed: wholeSats("unconfirmed_msat"),
  };
}

function channelState(value: unknown, at: string): ChannelState {
  const read = string(value, at);
  switch (read) {
    case "closing":
    case "offline":
    case "opening":
    case "usable":
      return read;
    default:
      throw malformed(at, "a channel state");
  }
}

function commitments(value: unknown, at: string): Commitments {
  const read = string(value, at);
  switch (read) {
    case "anchors":
    case "other":
    case "zero_fee":
      return read;
    default:
      throw malformed(at, "a kind of commitments");
  }
}

function channel(value: unknown, at: string): Channel {
  const fields = object(value, at);
  const id = string(present(fields, "channel_id", at), `${at}.channel_id`);
  const fundingTxid = optional(fields, "funding_txid", string, at);
  const vout = optional(fields, "funding_vout", u32, at);
  const confirmations = optional(fields, "confirmations", u32, at);
  let funding: Funding | null = null;
  if (fundingTxid !== null && vout !== null) {
    funding = { txid: fundingTxid, vout, confirmations };
  } else if (fundingTxid !== null || vout !== null) {
    throw new DecodeError("HalfAFunding", `channel ${id} names a funding txid or vout without the other`);
  } else if (confirmations !== null) {
    throw new DecodeError(
      "ConfirmationsWithoutFunding",
      `channel ${id} reports ${confirmations} confirmations with no funding output`,
    );
  }
  return {
    id,
    counterparty: string(present(fields, "counterparty", at), `${at}.counterparty`),
    state: channelState(present(fields, "state", at), `${at}.state`),
    capacity: msat(present(fields, "capacity_msat", at), `${at}.capacity_msat`),
    spendable: msat(present(fields, "spendable_msat", at), `${at}.spendable_msat`),
    receivable: msat(present(fields, "receivable_msat", at), `${at}.receivable_msat`),
    funding,
    zeroConf: optional(fields, "zero_conf", boolean, at),
    commitments: optional(fields, "commitments", commitments, at),
  };
}

const closeMode = (value: unknown, at: string): CloseMode =>
  oneOf<CloseMode>(["cooperative", "force"], "a close mode")(value, at);

export function closeChannel(value: unknown): CloseAccepted {
  const at = "close";
  const fields = object(value, at);
  return {
    channelId: hex32(present(fields, "channel_id", at), `${at}.channel_id`),
    counterparty: nonEmpty(present(fields, "counterparty", at), `${at}.counterparty`),
    requestedMode: closeMode(present(fields, "requested_mode", at), `${at}.requested_mode`),
  };
}

export function channels(value: unknown): readonly Channel[] {
  const fields = object(value, "channels");
  return array(present(fields, "channels", "channels"), "channels.channels").map((item, index) =>
    channel(item, `channels.channels[${index}]`),
  );
}

function failure(value: unknown, at: string): Failure {
  const fields = object(value, at);
  const reason = string(present(fields, "reason", at), `${at}.reason`);
  if (reason === "") {
    throw new DecodeError("EmptyFailureReason", "a failure object has an empty reason");
  }
  const withheld = optional(fields, "withheld_msat", msat, at);
  const quoted = optional(fields, "quoted_msat", msat, at);
  let lspFee: LspFee | null = null;
  if (withheld !== null) {
    lspFee = quoted === null ? { kind: "withheld", withheld } : { kind: "overcharged", withheld, quoted };
  } else if (quoted !== null) {
    throw new DecodeError(
      "QuotedWithoutWithheld",
      `failure ${JSON.stringify(reason)} names quoted_msat (${quoted}) without withheld_msat`,
    );
  }
  return { reason, lspFee };
}

export function invoice(value: unknown): Invoice {
  const at = "invoice";
  const fields = object(value, at);
  const hash = string(present(fields, "payment_hash", at), `${at}.payment_hash`);
  const received = optional(fields, "received_msat", msat, at);
  const withheld = optional(fields, "withheld_msat", msat, at);
  const failed = optional(fields, "failure", failure, at);
  const stateName = string(present(fields, "state", at), `${at}.state`);
  const unpaid = (name: string): void => {
    if (received !== null || withheld !== null) {
      throw new DecodeError("UnpaidWithAmounts", `invoice ${hash} is ${name} yet carries received or withheld amounts`);
    }
  };
  const ended = (name: string): void => {
    if (failed !== null) {
      throw new DecodeError("EndedInvoiceWithFailure", `invoice ${hash} is ${name} yet carries a failure`);
    }
  };
  let state: InvoiceState;
  switch (stateName) {
    case "expired":
      unpaid(stateName);
      ended(stateName);
      state = { kind: "expired" };
      break;
    case "open":
      unpaid(stateName);
      state = { kind: "open", failure: failed };
      break;
    case "paid":
      ended(stateName);
      if (received === null || withheld === null) {
        throw new DecodeError("PaidMissingAmounts", `invoice ${hash} is paid without received_msat and withheld_msat`);
      }
      state = { kind: "paid", received, withheld };
      break;
    default:
      throw malformed(`${at}.state`, "an invoice state");
  }
  return {
    paymentHash: hash,
    bolt11: string(present(fields, "bolt11", at), `${at}.bolt11`),
    qr: string(present(fields, "qr", at), `${at}.qr`),
    amount: optional(fields, "amount_msat", msat, at),
    description: string(present(fields, "description", at), `${at}.description`),
    expiresAt: optional(fields, "expires_at", time, at),
    state,
  };
}

/** The answer of `POST /api/invoices`: open, with `amount_msat` and `lsp_fee_msat` below it (spec 01, The API). */
export function made(value: unknown): Made {
  const read = invoice(value);
  const fields = object(value, "invoice");
  const hash = read.paymentHash;
  if (read.state.kind !== "open") {
    throw new DecodeError("MadeEnded", `invoice ${hash} was made ${read.state.kind}, not open`);
  }
  const lspFee = optional(fields, "lsp_fee_msat", msat, "invoice");
  if (lspFee === null) {
    throw new DecodeError("NoLspFee", `invoice ${hash} was made without lsp_fee_msat`);
  }
  if (read.amount === null) {
    throw new DecodeError("MadeWithoutAmount", `invoice ${hash} was made without amount_msat`);
  }
  if (lspFee >= read.amount) {
    throw new DecodeError(
      "LspFeeNotBelowAmount",
      `invoice ${hash} names an LSP fee of ${lspFee}, not below its amount ${read.amount}`,
    );
  }
  return { invoice: read, amount: read.amount, lspFee };
}

export function payment(value: unknown): Payment {
  const at = "payment";
  const fields = object(value, at);
  const hash = string(present(fields, "payment_hash", at), `${at}.payment_hash`);
  const failed = optional(fields, "failure", failure, at);
  const hasFee = "fee_msat" in fields;
  const stateName = string(present(fields, "state", at), `${at}.state`);
  const noFee = (name: string): void => {
    if (hasFee) {
      throw new DecodeError("UnsucceededWithFee", `payment ${hash} is ${name} yet carries a fee_msat field`);
    }
  };
  const noFailure = (name: string): void => {
    if (failed !== null) {
      throw new DecodeError("NonFailedPaymentWithFailure", `payment ${hash} is ${name} yet carries a failure`);
    }
  };
  let state: PaymentState;
  switch (stateName) {
    case "failed":
      noFee(stateName);
      state = { kind: "failed", failure: failed };
      break;
    case "pending":
      noFee(stateName);
      noFailure(stateName);
      state = { kind: "pending" };
      break;
    case "succeeded":
      noFailure(stateName);
      if (!hasFee) {
        throw new DecodeError("SucceededMissingFee", `payment ${hash} succeeded without a fee_msat field`);
      }
      state = { kind: "succeeded", fee: optional(fields, "fee_msat", msat, at) };
      break;
    default:
      throw malformed(`${at}.state`, "a payment state");
  }
  return { paymentHash: hash, amount: optional(fields, "amount_msat", msat, at), state };
}

export function lnurlInvoice(value: unknown): LnurlInvoice {
  const at = "lnurl_invoice";
  const fields = object(value, at);
  const invoice = string(present(fields, "invoice", at), `${at}.invoice`);
  if (invoice === "") {
    throw new DecodeError("EmptyField", "lnurl invoice is empty", `${at}.invoice`);
  }
  return {
    invoice,
    paymentHash: hex32(present(fields, "payment_hash", at), `${at}.payment_hash`),
    amount: msat(present(fields, "amount_msat", at), `${at}.amount_msat`),
    maxRoutingFee: msat(present(fields, "max_routing_fee_msat", at), `${at}.max_routing_fee_msat`),
    clamped: boolean(present(fields, "clamped", at), `${at}.clamped`),
    description: string(present(fields, "description", at), `${at}.description`),
  };
}

const preflightAttempt = (value: unknown, at: string): PreflightAttempt =>
  oneOf<PreflightAttempt>(["again", "first"], "a preflight attempt")(value, at);
const preflightFit = (value: unknown, at: string): PreflightFit =>
  oneOf<PreflightFit>(["fits", "over_with_fee"], "a preflight fit")(value, at);

export function preflight(value: unknown): PaymentPreflight {
  const at = "preflight";
  const fields = object(value, at);
  const paymentHash = hex32(present(fields, "payment_hash", at), `${at}.payment_hash`);
  const amount = optional(fields, "amount_msat", msat, at);
  const maxFee = optional(fields, "max_fee_msat", msat, at);
  const limit = optional(fields, "limit_msat", msat, at);
  const fit = optional(fields, "fit", preflightFit, at);
  if ((fit !== null) !== (amount !== null && limit !== null)) {
    throw new DecodeError(
      "PreflightFitMismatch",
      `preflight of ${paymentHash} must name a fit exactly when it names an amount and a limit`,
    );
  }
  let quote: PreflightQuote | null = null;
  if (amount !== null && maxFee !== null) {
    quote = { amount, maxFee, fit };
  } else if (amount !== null || maxFee !== null) {
    throw new DecodeError(
      "PreflightHalfQuote",
      `preflight of ${paymentHash} names amount_msat or max_fee_msat without the other`,
    );
  }
  return {
    paymentHash,
    description: string(present(fields, "description", at), `${at}.description`),
    expiresAt: optional(fields, "expires_at", time, at),
    attempt: preflightAttempt(present(fields, "attempt", at), `${at}.attempt`),
    limit,
    quote,
  };
}

export function estimate(value: unknown): RoutingFeeEstimate {
  const at = "estimate";
  const fields = object(value, at);
  const maxFee = msat(present(fields, "max_fee_msat", at), `${at}.max_fee_msat`);
  const status = string(present(fields, "status", at), `${at}.status`);
  switch (status) {
    case "estimated":
      return { status, fee: msat(present(fields, "fee_msat", at), `${at}.fee_msat`), maxFee };
    case "no_snapshot":
    case "no_usable_channel":
      return { status, maxFee };
    case "route_not_found":
      return { status, limit: optional(fields, "limit_msat", msat, at), maxFee };
    default:
      throw malformed(`${at}.status`, "a status of a fee estimate");
  }
}

function heldPart(value: unknown, at: string): HeldPart {
  const fields = object(value, at);
  const amount = msat(present(fields, "amount_msat", at), `${at}.amount_msat`);
  const reason = string(present(fields, "reason", at), `${at}.reason`);
  switch (reason) {
    case "fee_over_limit":
      return { reason, amount, ...feeOverLimit(fields, at) };
    case "fee_over_share":
      return { reason, amount, ...feeOverShare(fields, at) };
    default:
      throw malformed(`${at}.reason`, "a reason of a held part");
  }
}

function oneOf<T extends string>(values: readonly T[], what: string): (value: unknown, at: string) => T {
  return (value, at) => {
    const found = values.find((each) => each === value);
    if (found === undefined) {
      throw malformed(at, what);
    }
    return found;
  };
}

const activityStatus = oneOf<ActivityStatus>(["failed", "pending", "settled"], "an activity status");
const closingType = oneOf<ActivityClosingType>(
  ["cooperative", "local_force", "other", "remote_force", "revoked"],
  "a closing type",
);
const closeState = oneOf<ActivityCloseState>(["closing", "settled"], "a close state");
const txState = oneOf<ActivityTxState>(["confirmed", "conflicted", "unconfirmed"], "a transaction state");
const spliceState = oneOf<ActivitySpliceState>(
  ["confirmed", "conflicted", "failed", "unconfirmed"],
  "a splice state",
);
const onchainState = oneOf<OnchainPaymentState>(
  ["confirmed", "confirming", "conflicted", "failed", "negotiating"],
  "a state of an on-chain payment",
);

function hex32(value: unknown, at: string): string {
  const read = string(value, at);
  if (!/^[0-9a-f]{64}$/.test(read)) {
    throw new DecodeError("NotHex32", `${at} is not 64 lowercase hex digits`);
  }
  return read;
}

function nonEmpty(value: unknown, at: string): string {
  const read = string(value, at);
  if (read === "") {
    throw new DecodeError("EmptyField", `${at} is empty`);
  }
  return read;
}

function activityId(value: unknown, at: string): string {
  const read = string(value, at);
  if (read === "") {
    throw new DecodeError("ActivityId", `${at} is not an activity id`);
  }
  return read;
}

function close(fields: Fields, id: string, at: string): Close {
  const type = closingType(present(fields, "closing_type", at), `${at}.closing_type`);
  const state = closeState(present(fields, "state", at), `${at}.state`);
  const balance = optional(fields, "channel_balance_msat", msat, at);
  const loss = optional(fields, "close_loss_msat", signedMsat, at);
  const ruledOut = (field: string): DecodeError =>
    new DecodeError("CloseFieldRuledOut", `channel close ${id} carries ${field}, which its closing type and state rule out`);
  if (type === "cooperative") {
    if (state === "settled") {
      return { type, state, balance, loss };
    }
    if (loss !== null) {
      throw ruledOut("close_loss_msat");
    }
    return { type, state, balance };
  }
  if (balance !== null) {
    throw ruledOut("channel_balance_msat");
  }
  if (loss !== null) {
    throw ruledOut("close_loss_msat");
  }
  return { type, state };
}

function activityKind(fields: Fields, id: string, status: ActivityStatus, at: string): ActivityKind {
  const read = <T>(name: string, decoder: (value: unknown, at: string) => T): T =>
    decoder(present(fields, name, at), `${at}.${name}`);
  const kind = read("kind", string);
  switch (kind) {
    case "anchor_bump":
      return {
        kind,
        channel: optional(fields, "channel_id", hex32, at),
        confirmations: read("confirmations", u32),
        fee: optional(fields, "fee_msat", msat, at),
        state: read("state", txState),
        txid: read("txid", hex32),
      };
    case "channel_close": {
      const channel = read("channel_id", hex32);
      const txid = optional(fields, "funding_txid", hex32, at);
      const vout = optional(fields, "funding_vout", u32, at);
      let funding: Outpoint | null = null;
      if (txid !== null && vout !== null) {
        funding = { txid, vout };
      } else if (txid !== null || vout !== null) {
        throw new DecodeError("HalfAFunding", `channel ${channel} names a funding txid or vout without the other`);
      }
      return {
        kind,
        channel,
        close: close(fields, id, at),
        claimed: read("claimed_msat", signedMsat),
        fee: optional(fields, "fee_msat", msat, at),
        funding,
        unlockHeight: optional(fields, "unlock_height", u32, at),
      };
    }
    case "ln_receive":
      return {
        kind,
        amount: read("amount_msat", msat),
        fee: read("fee_msat", msat),
        paymentHash: read("payment_hash", hex32),
      };
    case "ln_send": {
      const failed = optional(fields, "failure", failure, at);
      if (failed !== null && status !== "failed") {
        throw new DecodeError("ActivityFailureNotFailed", `activity entry ${id} carries a failure but is not a failed send`);
      }
      return {
        kind,
        amount: read("amount_msat", msat),
        failure: failed,
        fee: optional(fields, "fee_msat", msat, at),
        paymentHash: read("payment_hash", hex32),
      };
    }
    case "onchain_deposit":
      return {
        kind,
        amount: read("amount_msat", msat),
        confirmations: read("confirmations", u32),
        state: read("state", txState),
        txid: read("txid", hex32),
      };
    case "onchain_send":
      return {
        kind,
        paymentId: read("onchain_payment_id", hex32),
        address: read("address", nonEmpty),
        amount: optional(fields, "amount_msat", msat, at),
        fee: optional(fields, "fee_msat", msat, at),
        returned: read("returned_msat", msat),
        confirmations: read("confirmations", u32),
        state: read("state", onchainState),
        txid: optional(fields, "txid", hex32, at),
      };
    case "splice_in":
      return {
        kind,
        added: read("added_msat", msat),
        confirmations: read("confirmations", u32),
        fee: read("fee_msat", msat),
        state: read("state", spliceState),
        txid: optional(fields, "txid", hex32, at),
      };
    case "unattributed":
      return { kind };
    default:
      throw malformed(`${at}.kind`, "a kind of activity");
  }
}

function activityEntry(fields: Fields, at: string): ActivityEntry {
  const id = activityId(present(fields, "id", at), `${at}.id`);
  const status = activityStatus(present(fields, "status", at), `${at}.status`);
  return {
    id,
    createdAt: time(present(fields, "created_at", at), `${at}.created_at`),
    status,
    delta: optional(fields, "delta_msat", signedMsat, at),
    finalized: boolean(present(fields, "finalized", at), `${at}.finalized`),
    kind: activityKind(fields, id, status, at),
  };
}

function activityItem(value: unknown, at: string): ActivityPageItem {
  const fields = object(value, at);
  if (!("problem" in fields)) {
    return { kind: "entry", entry: activityEntry(fields, at) };
  }
  const problem = object(fields["problem"], `${at}.problem`);
  nonEmpty(present(problem, "type", `${at}.problem`), `${at}.problem.type`);
  return {
    kind: "problem",
    id: optional(fields, "id", activityId, at),
    title: string(present(problem, "title", `${at}.problem`), `${at}.problem.title`),
    detail: string(present(problem, "detail", `${at}.problem`), `${at}.problem.detail`),
  };
}

function checkpoint(value: unknown, at: string): ActivityCheckpoint {
  const fields = object(value, at);
  return {
    openingBalance: optional(fields, "opening_balance_msat", signedMsat, at),
    balance: signedMsat(present(fields, "checkpoint_balance_msat", at), `${at}.checkpoint_balance_msat`),
    count: u64(present(fields, "checkpoint_count", at), `${at}.checkpoint_count`),
    updatedAt: time(present(fields, "updated_at", at), `${at}.updated_at`),
  };
}

export function activityPage(value: unknown): ActivityPage {
  const at = "activity";
  const fields = object(value, at);
  return {
    entries: array(present(fields, "entries", at), `${at}.entries`).map((item, index) =>
      activityItem(item, `${at}.entries[${index}]`),
    ),
    checkpoint: optional(fields, "checkpoint", checkpoint, at),
    next: optional(fields, "next", nonEmpty, at),
  };
}

function onchainSendState(fields: Fields, id: string, at: string): OnchainSendState {
  const kind = onchainState(present(fields, "state", at), `${at}.state`);
  const txid = optional(fields, "txid", string, at);
  const confirmations = optional(fields, "confirmations", u32, at);
  const failed = optional(fields, "failure", failure, at);
  // As the CLI: an absent `fee_msat` is not yet signed, and a null one a fee LDK does not know.
  const hasFee = "fee_msat" in fields;
  const fee = optional(fields, "fee_msat", msat, at);
  const what = `on-chain payment ${id} is ${kind}`;
  const unsigned = (): void => {
    if (txid !== null || hasFee || confirmations !== null) {
      throw new DecodeError("OnchainUnsignedWithSignedFields", `${what} yet carries signed fields`);
    }
  };
  const noFailure = (): void => {
    if (failed !== null) {
      throw new DecodeError("OnchainNonFailedWithFailure", `${what} yet carries a failure`);
    }
  };
  const signed = (): { txid: string; fee: Msat | null; confirmations: number } => {
    noFailure();
    if (txid === null || txid === "") {
      throw new DecodeError("OnchainSignedMissingTxid", `${what} without a non-empty txid`);
    }
    if (!hasFee) {
      throw new DecodeError("OnchainSignedMissingFee", `${what} without a fee_msat field`);
    }
    if (confirmations === null) {
      throw new DecodeError("OnchainSignedMissingConfirmations", `${what} without confirmations`);
    }
    return { txid, fee, confirmations };
  };
  switch (kind) {
    case "confirmed": {
      const read = signed();
      if (read.confirmations === 0) {
        throw new DecodeError("OnchainConfirmedZeroConfirmations", `${what} with zero confirmations`);
      }
      return { kind, ...read };
    }
    case "confirming":
    case "conflicted": {
      const read = signed();
      if (read.confirmations !== 0) {
        throw new DecodeError(
          "OnchainConfirmationsNonZero",
          `${what} with ${read.confirmations} confirmations, expected 0`,
        );
      }
      return { kind, txid: read.txid, fee: read.fee, confirmations: 0 };
    }
    case "failed":
      unsigned();
      if (failed === null) {
        throw new DecodeError("OnchainFailedMissingFailure", `${what} without a failure object`);
      }
      return { kind, failure: failed };
    case "negotiating":
      unsigned();
      noFailure();
      return { kind };
  }
}

function bumpIdText(value: unknown, at: string): string {
  const read = string(value, at);
  if (!/^[0-9a-f]{32}$/.test(read)) {
    throw new DecodeError("InvalidBumpId", `${at} ${JSON.stringify(read)} is not 32 lowercase hex digits`);
  }
  return read;
}

/** A send's fee rate; the API writes none below 100 sat/kvB. */
function sendRate(fields: Fields, name: string, at: string, of: string): SatPerKvb {
  const read = u64(present(fields, name, at), `${at}.${name}`);
  if (read < MIN_SAT_PER_KVB) {
    throw new DecodeError("OnchainInvalidRate", `${of} has ${name} below ${MIN_SAT_PER_KVB}`);
  }
  return read as SatPerKvb;
}

export function onchainPayment(value: unknown): OnchainPayment {
  const at = "onchain_payment";
  const fields = object(value, at);
  const id = string(present(fields, "id", at), `${at}.id`);
  if (!/^[0-9a-f]{64}$/.test(id)) {
    throw new DecodeError("OnchainInvalidId", `on-chain payment has invalid id ${JSON.stringify(id)}`);
  }
  const address = string(present(fields, "address", at), `${at}.address`);
  if (address === "") {
    throw new DecodeError("OnchainEmptyAddress", `on-chain payment ${id} has an empty address`);
  }
  const feeRate = (name: string): SatPerKvb => sendRate(fields, name, at, `on-chain payment ${id}`);
  const read = {
    id,
    address,
    amount: optional(fields, "amount_msat", msat, at),
    feeRate: feeRate("fee_rate_sat_per_kvb"),
    estimate: feeRate("estimate_sat_per_kvb"),
    state: onchainSendState(fields, id, at),
    bumpId: optional(fields, "bump_id", bumpIdText, at),
  };
  const { kind } = read.state;
  if (read.bumpId !== null && (kind === "failed" || kind === "negotiating")) {
    throw new DecodeError("OnchainUnsignedWithBumpId", `on-chain payment ${id} is ${kind} yet carries a bump_id`);
  }
  return read;
}

const onchainSource = oneOf<OnchainPaymentSource>(["direct", "splice_out"], "an on-chain payment source");

function leftOutCoins(value: unknown, at: string): LeftOutCoins {
  const fields = object(value, at);
  return {
    locked: msat(present(fields, "locked_msat", at), `${at}.locked_msat`),
    unconfirmed: msat(present(fields, "unconfirmed_msat", at), `${at}.unconfirmed_msat`),
  };
}

export function onchainPreflight(value: unknown): OnchainPaymentPreflight {
  const at = "onchain_preflight";
  const fields = object(value, at);
  const rateOf = (name: string): SatPerKvb => sendRate(fields, name, at, "on-chain preflight");
  const source = onchainSource(present(fields, "source", at), `${at}.source`);
  const leftOut = optional(fields, "left_out", leftOutCoins, at);
  const read = {
    amount: msat(present(fields, "amount_msat", at), `${at}.amount_msat`),
    fee: msat(present(fields, "fee_msat", at), `${at}.fee_msat`),
    feeRate: rateOf("fee_rate_sat_per_kvb"),
    estimate: rateOf("estimate_sat_per_kvb"),
  };
  if (source === "direct") {
    return { ...read, source, leftOut };
  }
  if (leftOut !== null) {
    throw malformed(`${at}.left_out`, "absent for a splice-out");
  }
  return { ...read, source, leftOut };
}

function tierOutcome(value: unknown, at: string): TierOutcome {
  const fields = object(value, at);
  const kind = oneOf<TierOutcome["kind"]>(["available", "refused"], "a tier outcome")(
    present(fields, "kind", at),
    `${at}.kind`,
  );
  if (kind === "available") {
    return {
      kind,
      amount: msat(present(fields, "amount_msat", at), `${at}.amount_msat`),
      fee: msat(present(fields, "fee_msat", at), `${at}.fee_msat`),
    };
  }
  const problem = object(present(fields, "problem", at), `${at}.problem`);
  return {
    kind,
    title: string(present(problem, "title", `${at}.problem`), `${at}.problem.title`),
    detail: string(present(problem, "detail", `${at}.problem`), `${at}.problem.detail`),
  };
}

function tierQuote<P extends FeePriority>(value: unknown, priority: P, at: string): TierQuote<P> {
  const fields = object(value, at);
  const named = string(present(fields, "priority", at), `${at}.priority`);
  if (named !== priority) {
    throw new DecodeError("OnchainTiersOrder", `${at} is ${JSON.stringify(named)}, not ${priority}`);
  }
  return {
    priority,
    rate: sendRate(fields, "rate_sat_per_kvb", at, `on-chain ${priority} tier`),
    overLimit: boolean(present(fields, "over_limit", at), `${at}.over_limit`),
    outcome: tierOutcome(present(fields, "outcome", at), `${at}.outcome`),
  };
}

export function onchainTiers(value: unknown): OnchainTierPreflight {
  const at = "onchain_tiers";
  const fields = object(value, at);
  const source = onchainSource(present(fields, "source", at), `${at}.source`);
  const leftOut = optional(fields, "left_out", leftOutCoins, at);
  const tiers = present(fields, "tiers", at);
  if (!Array.isArray(tiers) || tiers.length !== 3) {
    throw malformed(`${at}.tiers`, "three tiers");
  }
  const read = {
    limit: sendRate(fields, "limit_sat_per_kvb", at, "on-chain tier preflight"),
    allTiersEqual: boolean(present(fields, "all_tiers_equal", at), `${at}.all_tiers_equal`),
    atMinimum: boolean(present(fields, "at_minimum", at), `${at}.at_minimum`),
    tiers: [
      tierQuote(tiers[0], "low", `${at}.tiers[0]`),
      tierQuote(tiers[1], "medium", `${at}.tiers[1]`),
      tierQuote(tiers[2], "high", `${at}.tiers[2]`),
    ] as const,
  };
  if (source === "direct") {
    return { ...read, source, leftOut };
  }
  if (leftOut !== null) {
    throw malformed(`${at}.left_out`, "absent for a splice-out");
  }
  return { ...read, source, leftOut };
}

/** The events whose data names why something failed, and the one that names a held part. */
const FAILING: ReadonlySet<string> = new Set([
  "invoice_payment_failed",
  "onchain_payment_bump_failed",
  "onchain_payment_failed",
  "payment_failed",
  "splice_in_failed",
]);
const HOLDING = "splice_in_held";
const CLOSING = "channel_closed";

/** One event of the stream, from its type and its data's text. */
export function streamEvent(name: string, data: string): StreamEvent {
  let value: unknown;
  try {
    value = JSON.parse(data);
  } catch {
    throw malformed(`the data of a ${name} event`, "JSON");
  }
  const fields = object(value, name);
  if (name === "lagged") {
    return { kind: "lagged", missed: u64(present(fields, "missed", name), `${name}.missed`) };
  }
  const path = string(present(fields, "path", name), `${name}.path`);
  const failed = optional(fields, "failure", failure, name);
  const held = optional(fields, "held", heldPart, name);
  if (FAILING.has(name) && failed === null) {
    throw new DecodeError("EventMissingFailure", `event ${name} for ${path} is missing its failure object`);
  }
  if (!FAILING.has(name) && failed !== null) {
    throw new DecodeError("EventWithUnexpectedFailure", `event ${name} for ${path} carries an unexpected failure`);
  }
  if (name === HOLDING && held === null) {
    throw new DecodeError("EventMissingHeld", `event ${name} for ${path} is missing its held part`);
  }
  if (name !== HOLDING && held !== null) {
    throw new DecodeError("EventWithUnexpectedHeld", `event ${name} for ${path} carries an unexpected held part`);
  }
  const bumpId = optional(fields, "bump_id", bumpIdText, name);
  if (name !== "onchain_payment_bump_failed" && bumpId !== null) {
    throw new DecodeError("EventWithUnexpectedBumpId", `event ${name} for ${path} carries an unexpected bump_id`);
  }
  const channel = optional(fields, "channel_id", hex32, name);
  const type = optional(fields, "closing_type", closingType, name);
  let closed: ClosedChannel | null = null;
  if (name === CLOSING) {
    if (channel === null || type === null) {
      throw new DecodeError("EventMissingClose", `event ${name} for ${path} is missing its channel or closing type`);
    }
    closed = { channel, type };
  } else if (channel !== null || type !== null) {
    throw new DecodeError("EventWithUnexpectedClose", `event ${name} for ${path} carries an unexpected channel close`);
  }
  return { kind: "changed", name, path, failure: failed, held, bumpId, closed };
}
