// Spec 01, The web bridge: written by `just web-fixtures` from tender-api's EVENT_NAMES.
export const EVENT_NAMES = [
  "invoice_expired",
  "invoice_paid",
  "invoice_payment_failed",
  "lagged",
  "onchain_payment_bump_failed",
  "onchain_payment_confirmed",
  "onchain_payment_confirming",
  "onchain_payment_conflicted",
  "onchain_payment_failed",
  "onchain_received",
  "payment_failed",
  "payment_succeeded",
  "splice_in_confirmed",
  "splice_in_failed",
  "splice_in_held",
  "splice_in_started",
] as const;
