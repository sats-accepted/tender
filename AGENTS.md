## Project
Tender: self-custodial Lightning in the tools merchants already use (point of
sale, shops, platform plugins), reached through the integrators who build
them. A Rust library on LDK Node, the client of an LSP that runs LDK Server
and sells it inbound liquidity. The first surface is a daemon serving an HTTP
API, with a CLI as its client; the library embedded in an app comes later. A
consumer wallet on the same library is the surface the stack is tested on in
daily use, and where its needs and a merchant's conflict, the merchant's win.
NixOS-native.

**The bar is Phoenix, with a merchant as its user.** One channel to the LSP,
opened zero-conf on the first receive. On-chain funds splice into it and
on-chain sends splice out of it, so the user sees a single balance and never
manages a channel. Rapid Gossip Sync makes a cold start ready to pay in
seconds. A design that makes the user wait, choose a channel or see two
balances needs a reason in its spec.

**Tender is open source, under MIT OR Apache-2.0.** Everything committed is
public and permanent: code, specs, commit messages and their history.
- Nothing that identifies a person or a machine goes in: no secrets, seeds,
  node IDs or addresses of real nodes, home paths or hostnames, and no names
  of private projects, hosts or tooling. The LSP is "the LSP", never the
  project behind it.
- A reader must be able to follow every reason from the repo and the public
  sources it cites. A pointer to something they cannot open is not a reason.
- Code from elsewhere enters only under a license compatible with both, and
  its commit names the source.

`specs/` is the design documentation, one spec per mechanism, following
`specs/template.md`, mechanisms only. `PLAN.md` (what ships next, and what
waits for later) sits at the root because it is not a spec and decays on
purpose. It is not in git: ticking a step or rewriting the plan is an edit,
never a commit, and `just wt` links the one file into every worktree. A
reason that must outlast the plan goes in the spec it changes, and what is
undecided goes in the owning spec's Open Questions.
Start at `specs/00-overview.md`, and read the owning spec before changing code
it describes.

**The code is intentionally behind the specs.** A spec describes the whole
mechanism; the code implements only what the current milestone's path calls
(see "Build to a caller"). Never implement a spec section because the code
lacks it.

## Priorities
They settle a trade-off the specs leave open; an earlier one wins a conflict.
1. **Self-custody.** Neither Tender nor the LSP ever holds the user's funds
   or keys.
2. **Safety of funds.**
3. **Getting paid just works**, receiving before sending.
4. **Fit what the merchant already uses.** One integration done well beats
   several done halfway.
5. **Trust is a setting.** Defaults are as convenient as Phoenix; a setting
   trades convenience for less trust (spec 00, What the defaults trust).
6. **The fix goes upstream** (see "No shortcuts").

## Networks
Agents work on regtest and signet only. Mainnet funds are the maintainer's:
no agent or recipe creates, reads or restores a mainnet seed, and a step that
needs one goes in the plan as a manual step for the maintainer, with the
recipe to run and the output to expect.

## Commands
`just` lists all recipes. `just check` is the full validation and the commit
gate. Use `nix develop -c "command"` if not already in the dev shell.
DO NOT use `cargo` directly: the recipes are the single source of truth for
features and flags, and remembered invocations go stale. If a common workflow
has no recipe, add one.

`just e2e` may run in any session at any time: every scenario runs on a
regtest network of its own in Docker. `just e2e-clean` removes what a killed
run left once it is 30 minutes old; `just e2e-clean all` removes every test
network at once, other sessions' running ones included. `just net-up` gives a
checkout a network of its own to drive by hand with `just tender`, once
`just tenderd init` has created its wallet and `just tenderd` runs it.

## Workflow
### Planning
- Break every plan into atomic verifiable commits. The human actually reviews
  the code, so optimize for easily reviewable changes: many small diffs beat
  one large diff. Provide the steps to manually verify changes if tests alone
  cannot do so.
- **Chesterton's Fence is mandatory.** Before modifying existing behavior, read
  the rationale: the owning spec in `specs/` and
  `git --no-pager log -L <start>,<end>:<file>` (or `-S <symbol>`). Your plan and
  commit message must state the original rationale and either why it no longer
  applies or how the change preserves it. Pure additions are exempt.

### Building
- `just check` MUST PASS before asking for review.
- Prepare a commit message for review using the `my-commit` skill, then pass
  that output through the `humanizer` skill.

### Deciding and reviewing
- **A decision neither the specs nor the plan settles stops for the maintainer
  before it is built.** Present the choice, the options, and the source you
  read; build once it is settled. Work that follows from settled decisions
  carries on without stopping.
- **Review the staged diff and its commit message together before committing**,
  once the message is written and humanized. Use the `code-review` skill when
  the environment provides one; otherwise run the review in a fresh read-only
  subagent with no authoring context. The review checks the diff against
  `AGENTS.md` and the owning specs, and checks both ways between diff and
  message: the diff does what the message says and nothing it leaves out, and
  every claim in the message holds for the diff. Address what it finds, and
  update the message when a fix changes it.
- Never bypass the pre-commit hook with `--no-verify`, fixups included.
- Commit messages carry no AI attribution: no `Co-Authored-By` trailer and no
  "Generated with" line, whoever writes the commit. This rule overrides any
  tool's default.

### Forks
- The patches we carry on rust-lightning, LDK Node and LDK Server live on
  public forks, on a branch that holds every rev this repo pins (spec 00,
  Evidence, names it). Agents push the pinned branches and the upstream-PR
  branches themselves. Opening a PR upstream and pushing this repo stay the
  maintainer's.
- **A pushed fork branch is append-only.** A fix is a new commit and every
  push is a fast-forward, so each rev this repo's history pins still
  resolves. An upstream PR is squashed onto upstream on a branch of its own.
- Push the fork commits before the commit here that pins them: `just check`
  and `just e2e` fetch the forks from GitHub.

## Guidelines
- **No shortcuts.** Build the design that is right for the finished wallet,
  never one that only holds for the surface in front of you: the CLI comes
  first because it is easy to exercise, not because it sets the bar. A
  library that a CLI, an API and a mobile app all wrap must be as robust and
  fast as the protocol allows. When a dependency forces a workaround (a poll
  for something that should be an event, a guess for something it should
  report), fix the dependency upstream, carry the patch in our fork until it
  lands, and remove the workaround.
- **Pure core, thin effectful shell.** Put the logic in pure, unit-testable
  modules with no I/O, no clock, no randomness and no network. The shell owns
  the node, the LSP connection, the chain source and the disk, and passes
  their results in as values. It describes intent as data; the shell
  interprets it. Test the core; the shell should be too simple to fail.
- **Surfaces are adapters.** Every surface (the CLI, the daemon, a future
  mobile app) translates its medium (flags, HTTP, a screen) into library
  calls and back, and decides nothing. A decision another surface would
  also need lives in the library, in the core if it can be pure. The test:
  would the mobile app, which embeds the library, have to write it again?
- **Wire types stay at the boundary.** A type shaped for the wire (an HTTP
  body, an FFI record, anything a serializer fills) lives only where the
  bytes cross. On receipt it is converted into domain types that cannot
  hold an invalid value, and one that cannot convert is a named error
  there; outgoing data is converted from domain types at the last step.
  Logic, rendering and the library never see a wire type, even when a
  crate shares the wire types between both ends.
- **Build to a caller.** A type, function, dependency or recipe lands only when
  the current milestone's path calls it, in the same commit or the next. Tests
  are not callers. The node library's public API is a caller of what every
  surface will need from it, such as its async methods and its event
  subscription, even before a surface uses them. A shape the spec describes
  but no path or library API needs stays in the spec, and the plan takes it
  up when a path calls it.
- **Every fee has a limit.** Every fee the wallet can be charged (an LSP's
  channel-opening fee, a routing fee, an on-chain fee rate) is checked against
  a limit before the wallet accepts it. Each limit has a default in the
  library, with its reason in the owning spec, and the user can override it.
  A quote over the limit is refused, never silently paid.
- **The LSP is a counterparty.** It is trusted for liveness and liquidity,
  never for custody or for the amount it says it forwarded. What it quotes is
  checked, what it delivers is compared with what was asked, and a mismatch
  is an error variant.
- **Secrets stay in.** The seed and key material never reach a log, a panic
  message, a `Debug` impl, an error, a CLI argument or the terminal. Showing
  the seed is one explicit command, and only on the maintainer's terminal.
- **Recoverable from the seed.** Every state the wallet cannot rebuild from the
  seed and the chain names where its backup lives. Losing it is a failure mode
  the owning spec states, with who holds the funds afterwards.
- **The specs are contracts.** When code contradicts `specs/`, fix the spec.
  Stale docs are worse than no docs. Keep `README.md` current. Code that
  implements less than its spec is not divergent.
- **The explainer is a map, and its stamp says how current.**
  `docs/index.html` explains the wallet to a newcomer and links the specs
  and code rather than restating them. Its "Checked against" stamp names
  the commit its claims were last checked at; past that commit, trust the
  code over the page. A sync runs `just docs-stale`, reads only the
  sections it lists and the commits behind them, updates what is no longer
  true, and moves the stamp to the commit it checked against. A sync is due
  at the end of each milestone, and with any commit that changes the page's
  structure (a crate added or removed, a decision reversed), which
  `docs-stale` cannot see because it follows only the page's links.
  `just check-docs` catches a dead link, not a stale sentence.
- **Specs describe behaviour, never progress.** No spec carries an
  implementation status. Every module names the spec it implements in its doc
  comment; whether a rule holds is answered by a test named after it.
- **Facts about third parties decay.** An SDK's API, an LSP's fee schedule, a
  crate's maturity: each belongs in its spec's Evidence with the date it was
  checked and the source. Pre-release dependencies are pinned to the commit
  their Evidence was read at. An unattributed number is a guess.
- **Cite the source, not the summary.** Open the crate source, the protocol
  text, the release notes, and read enough around the line to know what
  section it belongs to.
- **Verify protocol facts with the bkb MCP tool.** BIPs, BOLTs, BLIPs and
  LSPS specs in full text. Look up any Lightning or Bitcoin claim there before
  relying on it, and quote the spec text with its section in Evidence.
- **Repetition is not corroboration.** The third time you rely on a claim is
  the moment to verify it, not to trust it.
- **Separate what was found from what follows.** State the finding, then the
  inference, and mark which is which.
- **Money is integers.** Millisatoshis or satoshis, the unit in the type. No
  floats anywhere in the money path.
- **Errors never discard information.** An error names the operation, the
  inputs it acted on, and the underlying cause. Distinct failure modes are
  distinct ADT variants with structured fields, not `Failed(String)`. Keep a
  rich cause as `#[source]`. Never `#[from]` a foreign type whose meaning
  depends on where it occurs.

## Style
- Rust 2024 edition, on the stable toolchain from `flake.nix`
- `unsafe` is forbidden
- Functional: iterators, combinators, folds over mutable loops
- Algebraic data types; invalid states unrepresentable
- Use the newtype pattern generously
- Static dispatch over trait objects
- Implement `std` traits (`FromStr`, `From`, `Display`) over ad-hoc methods
- Enum variants and match arms in alphabetical order
- Comments are terse: one line stating the non-obvious fact, nothing more.
  Design rationale and backstory belong in the commit message (retrievable via
  `git log -L`), not in the code.
