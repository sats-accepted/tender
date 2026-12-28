# Spec [NN]: [Component Name]

## Motivation

Why does this exist? What problem does it solve or what capability does it
unlock? State what was rejected and why under `Rejected:`. A decision whose
alternatives are unrecorded cannot be revisited, only re-argued.

## Behaviour

Observable behavioural contract. Describe what the system does, not how.

Use whatever format fits the component:

- **Rules**: "When X, the system must Y."
- **State transitions**: "A session in state S, upon event E, transitions to S'."
- **Invariants**: "At no point shall X be true while Y is true."
- **Protocols**: "Channel sends A, agent responds with B, channel acks with C."

Do not write field-by-field prose copies of typed schemas or DTOs that already
live in code (such as `crates/api` or OpenAPI). Point to those types for exact
field inventories and state only the behavioural invariants, error semantics,
and rules the types alone cannot express.

If you cannot write a test for a statement, it is too vague.

## Failure modes

What can go wrong and what the system must do about it. State observable
recovery behaviour, not implementation details. Where money is involved, name
who holds the value after each failure and what is owed.

## Boundaries & constraints

What this component owns, what it does not own, what it assumes about its
environment, where it interfaces with other components, and the contracts it
expects them to uphold.

Hard requirements that restrict the solution space: security properties,
performance bounds, resource limits, economics, and compatibility with existing
components.

## External evidence

External and third-party facts this spec depends on that the code cannot show
(pinned upstream or fork internals, protocol quotes, SDK APIs, LSP fee
schedules, hardware datasheets, crate licence or maturity audits). Group
entries under `### <dependency>` headings and overwrite entries in place when a
pin bumps. Do not add date-grouped diary headings. Each entry names the claim,
the date checked, and the source. Mark anything inferred rather than measured.
Facts about third parties decay, and an unattributed number cannot be told from
a guess.

Keep other kinds of evidence where they belong:

- Line-specific hazards go in a one-line code comment beside the constant or
  call.
- Dated verification runs, live measurements, and rationale for changing
  existing behaviour go in commit messages (`git log -L` or `-S`).
- Do not summarize our own tests, flake checks, or internal modules here. Code
  and tests own those. Move genuine untested gaps to `Open questions` or
  `Failure modes`.

## Open questions

Unresolved decisions, things not yet known, and what would settle each one.
Omit this heading completely when empty.
