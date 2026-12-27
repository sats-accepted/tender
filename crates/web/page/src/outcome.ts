// Spec 01, The web bridge: what a signed answer came to for the page that asked.

import { type Answer, type Problem, mayHaveBeenMade } from "./api.js";
import * as decode from "./decode.js";

export function said(problem: Problem): string {
  return `${problem.title}: ${problem.detail}`;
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
