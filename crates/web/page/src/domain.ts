// Spec 01, The web bridge: what the page holds of the API's answers, in types that hold only
// what the API's contract allows; decode.ts makes them.

declare const msatBrand: unique symbol;
/** Millisatoshis, at most `u64::MAX`; never a `number`, which is exact only to 2^53. */
export type Msat = bigint & { readonly [msatBrand]: true };

declare const timestampBrand: unique symbol;
/** Seconds since the Unix epoch of a time the API wrote as `YYYY-MM-DDTHH:MM:SSZ`. */
export type Timestamp = number & { readonly [timestampBrand]: true };

declare const rateBrand: unique symbol;
/** A fee rate in sat/vB, above zero. */
export type SatPerVb = number & { readonly [rateBrand]: true };

declare const sendRateBrand: unique symbol;
/** The fee rate of a send on chain in sat/kvB, above zero. */
export type SatPerKvb = number & { readonly [sendRateBrand]: true };

declare const shareBrand: unique symbol;
/** A share of a splice-in's amount its fee may take, in percent, 1 to 99. */
export type SharePercent = number & { readonly [shareBrand]: true };

export interface Node {
  readonly id: string;
}

export interface Address {
  readonly address: string;
  readonly qr: string;
}

export interface SignedSplice {
  readonly txid: string;
  readonly confirmations: number;
}

export type ClosingHold =
  | { readonly reason: "fee_over_limit"; readonly estimate: SatPerVb; readonly limit: SatPerVb }
  | { readonly reason: "fee_over_share"; readonly fee: Msat; readonly maxShare: SharePercent }
  | { readonly reason: "uneconomic"; readonly fee: Msat };

export type ClosingUnlocks =
  | { readonly kind: "at_height"; readonly height: number }
  | { readonly kind: "released"; readonly held: ClosingHold | null };

export type PendingPart =
  | { readonly reason: "below_dust"; readonly amount: Msat; readonly added: Msat; readonly limit: Msat }
  | { readonly reason: "below_fee"; readonly amount: Msat; readonly rate: SatPerVb }
  | {
      readonly reason: "closing";
      readonly amount: Msat;
      readonly channel: string;
      readonly unlocks: ClosingUnlocks;
    }
  | {
      readonly reason: "fee_over_limit";
      readonly amount: Msat;
      readonly estimate: SatPerVb;
      readonly limit: SatPerVb;
    }
  | {
      readonly reason: "fee_over_share";
      readonly amount: Msat;
      readonly fee: Msat;
      readonly maxShare: SharePercent;
    }
  | { readonly reason: "incoming_payment"; readonly amount: Msat }
  | { readonly reason: "no_channel"; readonly amount: Msat }
  | {
      readonly reason: "outgoing";
      readonly amount: Msat;
      readonly paymentHash: string;
      /** The block after which the send can time out, which is no promise that it returns. */
      readonly timeoutHeight: number;
    }
  | { readonly reason: "splicing"; readonly amount: Msat; readonly signed: SignedSplice | null }
  | { readonly reason: "unconfirmed"; readonly amount: Msat; readonly txid: string }
  | { readonly reason: "waiting"; readonly amount: Msat };

/** `pending` is the sum of `parts`' amounts. */
export interface Balance {
  readonly spendable: Msat;
  readonly pending: Msat;
  readonly parts: readonly PendingPart[];
  readonly uncounted: boolean;
  readonly syncedAt: Timestamp | null;
  readonly lightningSyncedAt: Timestamp | null;
  readonly onchainSyncedAt: Timestamp | null;
  readonly closeNeedsCoins: CloseFundingNeeded | null;
}

/** The confirmed on-chain coins a waiting close needs before it can broadcast, in whole satoshis. */
export interface CloseFundingNeeded {
  readonly min: Msat;
  readonly recommended: Msat;
  readonly unconfirmed: Msat;
}

export type ChannelState = "closing" | "offline" | "opening" | "usable";
export type Commitments = "anchors" | "other" | "zero_fee";

export interface Funding {
  readonly txid: string;
  readonly vout: number;
  readonly confirmations: number | null;
}

export interface Channel {
  readonly id: string;
  readonly counterparty: string;
  readonly state: ChannelState;
  readonly capacity: Msat;
  readonly spendable: Msat;
  readonly receivable: Msat;
  readonly funding: Funding | null;
  readonly zeroConf: boolean | null;
  readonly commitments: Commitments | null;
}

export type LspFee =
  | { readonly kind: "overcharged"; readonly withheld: Msat; readonly quoted: Msat }
  | { readonly kind: "withheld"; readonly withheld: Msat };

/** Why a payment failed: `reason` is a code, open to codes a newer daemon adds. */
export interface Failure {
  readonly reason: string;
  readonly lspFee: LspFee | null;
}

export type InvoiceState =
  | { readonly kind: "expired" }
  | { readonly kind: "open"; readonly failure: Failure | null }
  | { readonly kind: "paid"; readonly received: Msat; readonly withheld: Msat };

export interface Invoice {
  readonly paymentHash: string;
  readonly bolt11: string;
  readonly qr: string;
  readonly amount: Msat | null;
  readonly description: string;
  readonly expiresAt: Timestamp | null;
  readonly state: InvoiceState;
}

/** An invoice `POST /api/invoices` made: open, with an amount and the LSP's fee below it. */
export interface Made {
  readonly invoice: Invoice;
  readonly amount: Msat;
  readonly lspFee: Msat;
}

export type PaymentState =
  | { readonly kind: "failed"; readonly failure: Failure | null }
  | { readonly kind: "pending" }
  | { readonly kind: "succeeded"; readonly fee: Msat | null };

export interface Payment {
  readonly paymentHash: string;
  readonly amount: Msat | null;
  readonly state: PaymentState;
}

/** An invoice fetched from an LNURL-pay service, checked and not yet paid. */
export interface LnurlInvoice {
  readonly invoice: string;
  readonly paymentHash: string;
  readonly amount: Msat;
  readonly maxRoutingFee: Msat;
  readonly clamped: boolean;
  readonly description: string;
}

export type PreflightAttempt = "again" | "first";
export type PreflightFit = "fits" | "over_with_fee";

/** What a checked send would pay; `fit` is null while no channel is usable. */
export interface PreflightQuote {
  readonly amount: Msat;
  readonly maxFee: Msat;
  readonly fit: PreflightFit | null;
}

export interface PaymentPreflight {
  readonly paymentHash: string;
  readonly description: string;
  readonly expiresAt: Timestamp | null;
  readonly attempt: PreflightAttempt;
  /** The most one payment can carry now, routing fees included; null while no channel is usable. */
  readonly limit: Msat | null;
  /** Null for an invoice that names no amount, checked without one. */
  readonly quote: PreflightQuote | null;
}

export type RoutingFeeEstimate =
  | { readonly status: "estimated"; readonly fee: Msat; readonly maxFee: Msat }
  | { readonly status: "no_snapshot"; readonly maxFee: Msat }
  | { readonly status: "no_usable_channel"; readonly maxFee: Msat }
  | { readonly status: "route_not_found"; readonly limit: Msat | null; readonly maxFee: Msat };

export type HeldPart =
  | {
      readonly reason: "fee_over_limit";
      readonly amount: Msat;
      readonly estimate: SatPerVb;
      readonly limit: SatPerVb;
    }
  | {
      readonly reason: "fee_over_share";
      readonly amount: Msat;
      readonly fee: Msat;
      readonly maxShare: SharePercent;
    };

declare const signedBrand: unique symbol;
/** A change in millisatoshis, within `i128`. */
export type SignedMsat = bigint & { readonly [signedBrand]: true };

export type ActivityStatus = "failed" | "pending" | "settled";
export type ActivityClosingType = "cooperative" | "local_force" | "other" | "remote_force" | "revoked";
export type ActivityCloseState = "closing" | "settled";
export type ActivityTxState = "confirmed" | "conflicted" | "unconfirmed";
export type ActivitySpliceState = "confirmed" | "conflicted" | "failed" | "unconfirmed";
export type OnchainPaymentState = "confirmed" | "confirming" | "conflicted" | "failed" | "negotiating";

/** Where an on-chain send's own resource stands; only a signed version has a txid and a fee. */
export type OnchainSendState =
  | { readonly kind: "negotiating" }
  | { readonly kind: "confirming"; readonly txid: string; readonly fee: Msat | null; readonly confirmations: 0 }
  | {
      readonly kind: "confirmed";
      readonly txid: string;
      readonly fee: Msat | null;
      /** At least 1. */
      readonly confirmations: number;
    }
  | { readonly kind: "conflicted"; readonly txid: string; readonly fee: Msat | null; readonly confirmations: 0 }
  | { readonly kind: "failed"; readonly failure: Failure };

export interface OnchainPayment {
  readonly id: string;
  readonly address: string;
  readonly amount: Msat | null;
  readonly feeRate: SatPerKvb;
  readonly estimate: SatPerKvb;
  readonly state: OnchainSendState;
  /** The latest splice fee bump recorded at a signed send; null without one, or from a daemon that names none. */
  readonly bumpId: string | null;
}

export type OnchainPaymentSource = "direct" | "splice_out";

/** The on-chain coins a direct send cannot spend. */
export interface LeftOutCoins {
  readonly locked: Msat;
  readonly unconfirmed: Msat;
}

/** What a checked on-chain send would do now; nothing of it is made. */
export type OnchainPaymentPreflight = {
  readonly amount: Msat;
  readonly fee: Msat;
  readonly feeRate: SatPerKvb;
  readonly estimate: SatPerKvb;
} & (
  | { readonly source: Extract<OnchainPaymentSource, "direct">; readonly leftOut: LeftOutCoins | null }
  | { readonly source: Extract<OnchainPaymentSource, "splice_out">; readonly leftOut: null }
);

export type FeePriority = "high" | "low" | "medium";

/** What a send at one priority would do: its cost, or why it would be refused. */
export type TierOutcome =
  | { readonly kind: "available"; readonly amount: Msat; readonly fee: Msat }
  | { readonly kind: "refused"; readonly title: string; readonly detail: string };

export interface TierQuote<P extends FeePriority = FeePriority> {
  readonly priority: P;
  readonly rate: SatPerKvb;
  /** A send naming this priority is refused for its rate. */
  readonly overLimit: boolean;
  readonly outcome: TierOutcome;
}

/** A checked on-chain send priced at each priority; nothing of it is made. */
export type OnchainTierPreflight = {
  /** The most a priority may bid. */
  readonly limit: SatPerKvb;
  readonly allTiersEqual: boolean;
  readonly atMinimum: boolean;
  readonly tiers: readonly [TierQuote<"low">, TierQuote<"medium">, TierQuote<"high">];
} & (
  | { readonly source: Extract<OnchainPaymentSource, "direct">; readonly leftOut: LeftOutCoins | null }
  | { readonly source: Extract<OnchainPaymentSource, "splice_out">; readonly leftOut: null }
);

/** How a channel was closed; only a cooperative close has a balance from before it, and a loss once settled. */
export type Close =
  | { readonly type: "cooperative"; readonly state: "closing"; readonly balance: Msat | null }
  | {
      readonly type: "cooperative";
      readonly state: "settled";
      readonly balance: Msat | null;
      readonly loss: SignedMsat | null;
    }
  | { readonly type: Exclude<ActivityClosingType, "cooperative">; readonly state: ActivityCloseState };

export interface Outpoint {
  readonly txid: string;
  readonly vout: number;
}

export type ActivityKind =
  | {
      readonly kind: "anchor_bump";
      readonly channel: string | null;
      readonly confirmations: number;
      readonly fee: Msat | null;
      readonly state: ActivityTxState;
      readonly txid: string;
    }
  | {
      readonly kind: "channel_close";
      readonly channel: string;
      readonly close: Close;
      readonly claimed: SignedMsat;
      readonly fee: Msat | null;
      readonly funding: Outpoint | null;
      readonly unlockHeight: number | null;
    }
  | { readonly kind: "ln_receive"; readonly amount: Msat; readonly fee: Msat; readonly paymentHash: string }
  | {
      readonly kind: "ln_send";
      readonly amount: Msat;
      /** Only on an entry whose status is `failed`. */
      readonly failure: Failure | null;
      readonly fee: Msat | null;
      readonly paymentHash: string;
    }
  | {
      readonly kind: "onchain_deposit";
      readonly amount: Msat;
      readonly confirmations: number;
      readonly state: ActivityTxState;
      readonly txid: string;
    }
  | {
      readonly kind: "onchain_send";
      readonly paymentId: string;
      readonly address: string;
      readonly amount: Msat | null;
      readonly fee: Msat | null;
      /** What of the amount and fee came back to the wallet's own addresses. */
      readonly returned: Msat;
      readonly confirmations: number;
      readonly state: OnchainPaymentState;
      readonly txid: string | null;
    }
  | {
      readonly kind: "splice_in";
      readonly added: Msat;
      readonly confirmations: number;
      readonly fee: Msat;
      readonly state: ActivitySpliceState;
      readonly txid: string | null;
    }
  | { readonly kind: "unattributed" };

export interface ActivityEntry {
  readonly id: string;
  readonly createdAt: Timestamp;
  readonly status: ActivityStatus;
  /** The change to the balance; null while it is not yet known. */
  readonly delta: SignedMsat | null;
  readonly finalized: boolean;
  readonly kind: ActivityKind;
}

export type ActivityPageItem =
  | { readonly kind: "entry"; readonly entry: ActivityEntry }
  | { readonly kind: "problem"; readonly id: string | null; readonly title: string; readonly detail: string };

export interface ActivityCheckpoint {
  readonly openingBalance: SignedMsat | null;
  readonly balance: SignedMsat;
  readonly count: number;
  readonly updatedAt: Timestamp;
}

export interface ActivityPage {
  readonly entries: readonly ActivityPageItem[];
  readonly checkpoint: ActivityCheckpoint | null;
  readonly next: string | null;
}

export type CloseMode = "cooperative" | "force";

/** A close the node accepted; a cooperative one can still end as a force-close. */
export interface CloseAccepted {
  readonly channelId: string;
  readonly counterparty: string;
  readonly requestedMode: CloseMode;
}

export interface ClosedChannel {
  readonly channel: string;
  readonly type: ActivityClosingType;
}

/** An event of the stream: a cue to read `path` again, never money (spec 01, The API). */
export type StreamEvent =
  | {
      readonly kind: "changed";
      readonly name: string;
      readonly path: string;
      readonly failure: Failure | null;
      readonly held: HeldPart | null;
      readonly bumpId: string | null;
      /** Set on `channel_closed` alone. */
      readonly closed: ClosedChannel | null;
    }
  | { readonly kind: "lagged"; readonly missed: number };
