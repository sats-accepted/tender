// Spec 01, The web bridge: what a signed answer came to for the page that asked.

import { formatSatPerKvb, formatted } from "./amount.js";
import { type Answer, type Problem, mayHaveBeenMade } from "./api.js";
import * as decode from "./decode.js";

/** The problem, then its numbers, which its detail only names. */
export function said(problem: Problem): string {
  const { estimateSatPerKvb, minFeeRateSatPerKvb, limitSatPerKvb, limitMsat, minMsat, maxMsat } = problem;
  const { requiredBalanceMsat, splice } = problem;
  return [
    `${problem.title}: ${problem.detail}`,
    estimateSatPerKvb === null ? null : `Estimate: ${formatSatPerKvb(estimateSatPerKvb)}.`,
    minFeeRateSatPerKvb === null ? null : `Minimum fee rate: ${formatSatPerKvb(minFeeRateSatPerKvb)}.`,
    limitSatPerKvb === null ? null : `Fee rate limit: ${formatSatPerKvb(limitSatPerKvb)}.`,
    limitMsat === null ? null : `Limit: ${formatted(limitMsat)}.`,
    minMsat === null ? null : `Minimum: ${formatted(minMsat)}.`,
    maxMsat === null ? null : `Maximum: ${formatted(maxMsat)}.`,
    requiredBalanceMsat === null ? null : `Required balance: ${formatted(requiredBalanceMsat)}.`,
    splice === null ? null : `Splice ${splice.txid}, confirmations: ${splice.confirmations}.`,
  ]
    .filter((part) => part !== null)
    .join(" ");
}

/** A value, something to say, or nothing, as a session's end says it. */
export type Outcome<T> =
  | { readonly kind: "said"; readonly message: string }
  | { readonly kind: "silent" }
  | { readonly kind: "value"; readonly value: T };

/** What `answer` gives through `decoder`; after a `POST`, a daemon failure may have made it. */
export function outcome<T>(answer: Answer, decoder: (value: unknown) => T, posted: boolean): Outcome<T> {
  switch (answer.kind) {
    case "aborted":
    case "ended":
      return { kind: "silent" };
    case "broken":
      return { kind: "said", message: answer.error.message };
    case "ok":
      try {
        return { kind: "value", value: decoder(answer.body) };
      } catch (error) {
        if (!(error instanceof decode.DecodeError)) {
          throw error;
        }
        return { kind: "said", message: error.message };
      }
    case "problem":
      return {
        kind: "said",
        message:
          posted && mayHaveBeenMade(answer.problem)
            ? `${said(answer.problem)} The request may have been made.`
            : said(answer.problem),
      };
  }
}
