# Spec [NN]: [Component Name]

## Motivation

Why does this exist? What problem does it solve or what capability does it
unlock? State what was rejected and why — a decision whose alternatives are
unrecorded cannot be revisited, only re-argued.

## Behavior

Observable behavioral contract. Describe what the system does, not how.

Use whatever format fits the component:

- **Rules**: "When X, the system must Y."
- **State transitions**: "A session in state S, upon event E, transitions to S'."
- **Invariants**: "At no point shall X be true while Y is true."
- **Protocols**: "Channel sends A, agent responds with B, channel acks with C."

If you can't write a test for a statement, it's too vague.

## Boundaries

What this component owns. What it does not own. What it assumes about its
environment. Where it interfaces with other components and what contracts it
expects them to uphold.

## Failure Modes

What can go wrong and what the system must do about it. Not implementation
details -- observable recovery behavior. Where money is involved, name who
holds the value after each failure and what is owed.

## Constraints

Hard requirements that restrict the solution space: security properties,
performance bounds, resource limits, economics, compatibility with existing
components.

## Evidence

External and third-party facts this spec depends on that the code cannot show
(pinned upstream or fork internals, protocol quotes, SDK APIs, LSP fee
schedules, hardware datasheets, crate license or maturity audits). Keep one
flat list and overwrite entries in place when a pin bumps. Do not add
date-grouped diary headings. Each entry names the claim, the date checked, and
the source. Mark anything inferred rather than measured. Facts about third
parties decay, and an unattributed number cannot be told from a guess.

Keep other kinds of evidence where they belong:

- Line-specific hazards go in a one-line code comment beside the constant or
  call.
- Dated verification runs, live measurements, and rationale for changing
  existing behavior go in commit messages (`git log -L` or `-S`).
- Do not summarize our own tests, flake checks, or internal modules here. Code
  and tests own those. Move genuine untested gaps to `Open Questions` or
  `Failure Modes`.

## Open Questions

Unresolved decisions. Things you don't know yet. What would settle each one.
