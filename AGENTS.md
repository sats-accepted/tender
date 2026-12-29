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
never a commit, and it lives only in the main checkout: sessions start there
and work in a worktree by path. A reason that must outlast the plan goes in
the spec it changes, and what is undecided goes in the owning spec's Open
questions. Designs and review drafts go in `.drafts/` in the main checkout,
which `.gitignore`'s `.*` keeps out of git.
Start at `specs/00-overview.md`, and read the owning spec before changing code
it describes.

**The code is intentionally behind the specs.** A spec describes the whole
mechanism; the code implements only what the current milestone's path calls
(except the node library's public API for what every surface will need, such
as its async methods and event subscription). Never implement a spec section
because the code lacks it.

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
`just` lists all recipes. `just pre-commit` is the fast local commit gate run
by `.githooks/pre-commit`; `just check` is the full hermetic validation and
merge gate (including `nix flake check` and `just audit`). Use
`nix develop -c "command"` if not already in the dev shell.
DO NOT use `cargo` directly: the recipes are the single source of truth for
features and flags, and remembered invocations go stale. If a common workflow
has no recipe, add one.

`just e2e` may run in any session at any time: every scenario runs on a
regtest network of its own in Docker. `just e2e-clean` removes what a killed
run left once it is 30 minutes old; `just e2e-clean all` removes every test
network at once, other sessions' running ones included. `just net-up` gives a
checkout a network of its own to drive by hand with `just tender`, once
`just tenderd init` has created its wallet and `just tenderd` runs it.

## Forks
- The patches we carry on rust-lightning, LDK Node, LDK Server,
  rust-esplora-client, bdk and bitcoin-payment-instructions live on public
  GitHub forks, on branches that hold every rev this repo pins (spec 00,
  External evidence, names them). Agents push
  the pinned branches and the upstream-PR branches themselves. Opening a PR
  upstream and pushing this repo stay the maintainer's.
- **A pushed fork branch is append-only.** A fix is a new commit and every
  push is a fast-forward, so each rev this repo's history pins still
  resolves. An upstream PR is squashed onto upstream on a branch of its own.
- Push the fork commits before the commit here that pins them: `just pre-commit`,
  `just check` and `just e2e` fetch the forks from GitHub.
- Before pinning a fork commit, run its full lib and integration suites in
  `nix develop <path-to-this-repo>#fork`, which exports `BITCOIND_EXE`
  (wallet-enabled `bitcoind` 32.1; in LDK Node, an older `bitcoind` times out
  `rbf_splice_out_max` deterministically, which looks like a regression) and
  `ELECTRS_EXE` (source-built Blockstream `electrs` from `nix/esplora.nix`,
  `a5e1bd6ed`) alongside the pinned Rust toolchain, `cargo-nextest` and
  `libeatmydata` on Linux.
  Fall back to the fork's download script (`scripts/download_bitcoind_electrs.sh`
  in LDK Node, `scripts/download_bitcoind.sh` in LDK Server, or
  `contrib/download_bitcoind_electrs.sh` in rust-lightning) when reproducing an
  upstream CI failure that depends on exact CI binaries. Run LDK Node
  integration tests at `--test-threads=8` (the default trips the harness's
  ~10 s `electrs` waits) under `eatmydata` on Linux with stragglers rerun alone,
  plus the `io::sqlite_store` lib tests un-wrapped for real `fsync` durability,
  and compare any failure against the last full-pass pin. Nodes with zero-fee
  commitments need a chain source that submits packages: `bitcoind` RPC, not
  the test Esplora.
- Set a fresh `TMPDIR` removed on exit for fork test runs (e.g. under
  `git rev-parse --path-format=absolute --git-common-dir`): LDK Node's
  `random_storage_path()` never removes its node dirs, and a killed run leaves
  `electrs` and `bitcoind` data dirs of ~860 MB each.
- In rust-lightning, the dev toolchain is newer than upstream's, so run
  `rustfmt --edition 2021` on touched files only (never `cargo fmt --all`), and
  `(cd <crate> && ../ci/check-lint.sh)` for each crate touched
  (`ci/check-lint.sh` takes no crate arguments), keeping only findings on
  changed lines.
- New TLV types and enum variant IDs a fork adds take fork-private numbers
  (`1_000_001` for a field, `253` for a `u8` upgradable-enum variant), even in
  commits meant for upstream; the upstream PR renumbers. Rebasing onto an
  upstream that took the next number for another field would otherwise make the
  fork misread data it wrote.
- An upstream-PR branch carries whatever AI disclosure upstream's `CLAUDE.md`
  or `CONTRIBUTING.md` asks for; pinned fork branches and this repo carry none.

## Guidelines
- **No shortcuts.** Build the design that is right for the finished wallet,
  never one that only holds for the surface in front of you: the CLI comes
  first because it is easy to exercise, not because it sets the bar. A
  library that a CLI, an API and a mobile app all wrap must be as robust and
  fast as the protocol allows. When a dependency forces a workaround (a poll
  for something that should be an event, a guess for something it should
  report), fix the dependency upstream, carry the patch in our fork until it
  lands, and remove the workaround.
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
- **Specs follow the five-section UK template.** Every spec uses UK spelling
  with sentence-case headings: `Motivation` (including `Rejected:`),
  `Behaviour` (observable rules, state transitions, invariants, and error
  semantics; point to `crates/api` or OpenAPI instead of mirroring typed DTO
  fields in prose), `Failure modes`, `Boundaries & constraints`, `External
  evidence`, and optional `Open questions` (omitted when empty). No spec
  carries an
  implementation status. Every module names the spec it implements in its
  `//!` doc comment; whether a rule holds is answered by a test named after it.
- **Put each kind of evidence in one place.** Spec `External evidence` holds
  external and third-party facts the code cannot show (SDK APIs, LSP fee
  schedules, pinned upstream or fork internals, protocol quotes, hardware
  datasheets, crate licence or maturity audits), with the date checked and
  source, grouped under `### <dependency>` headings and overwritten in place
  when a pin bumps (never date-grouped diary headings). Pin pre-release
  dependencies to the commit their `External evidence` was read at.
  Line-specific hazards belong in one-line code comments beside the constant
  or call. Dated verification runs, live measurements, and rationale for
  changing existing behaviour belong in commit messages (`git log -L` / `-S`).
  Do not summarize our own tests, flake checks, or internal modules in
  `External evidence`. Move genuine untested gaps to `Open questions` or
  `Failure modes`.
- **Verify protocol facts with bkb**, the Bitcoin Knowledge Base
  (https://github.com/tnull/bitcoin-knowledge-base): BIPs, BOLTs, bLIPs and
  LSPS specs in full text. Its MCP server, `bkb-mcp`, is in the dev shell and
  queries the API `BKB_API_URL` names, such as https://bitcoinknowledge.dev
  (unset, a local server at 127.0.0.1:3000).
  Look up any Lightning or Bitcoin claim there before relying on it, and
  quote the spec text with its section in `External evidence`.
- **Money is integers.** Millisatoshis or satoshis, the unit in the type. No
  floats anywhere in the money path.
- **Rust error conventions.** Keep rich causes as `#[source]`, use
  `#[error(transparent)]` + `#[from]` only for complete internal errors, and
  never `#[from]` a foreign type whose meaning depends on where it occurs.

## Style
- Rust 2024 edition, on the stable toolchain from `flake.nix`
- `unsafe` is forbidden
- Functional: iterators, combinators, folds over mutable loops
- Use the newtype pattern generously
- Static dispatch over trait objects
- Implement `std` traits (`FromStr`, `From`, `Display`) over ad-hoc methods
- Enum variants and match arms in alphabetical order
- Lint exceptions use `#[expect(lint, reason = "...")]` or workspace `[lints]`
