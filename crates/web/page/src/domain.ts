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

export type PendingPart =
  | { readonly reason: "below_dust"; readonly amount: Msat; readonly added: Msat; readonly limit: Msat }
  | { readonly reason: "below_fee"; readonly amount: Msat; readonly rate: SatPerVb }
  | {
      readonly reason: "closing";
      readonly amount: Msat;
      readonly channel: string;
      /** The block that releases the funds, as LDK expects; null once they are. */
      readonly unlockHeight: number | null;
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

/** An event of the stream: a cue to read `path` again, never money (spec 01, The API). */
export type StreamEvent =
  | {
      readonly kind: "changed";
      readonly name: string;
      readonly path: string;
      readonly failure: Failure | null;
      readonly held: HeldPart | null;
    }
  | { readonly kind: "lagged"; readonly missed: number };
