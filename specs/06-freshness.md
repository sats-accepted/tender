# Spec 06: Freshness

## Motivation

Snapshot consistency and freshness are separate properties. A consistent
snapshot guarantees that the keys inside it agree with each other, not that it
is the latest state the node persisted. A Lightning node that starts on a stale
snapshot (from a rolled-back remote VSS database or an older local backup)
risks broadcasting a revoked commitment and losing the channel balance under
BOLT 5.

Upstream LDK Node's `VssStore` seals `-1` as the version into every
encrypted blob (`vss_schema_version` included), sends `version = -1` and
`global_version = None`, resets its in-process counter `next_version = 1` on
every boot, and discards the authenticated `PlaintextBlob.version` on read
(External evidence). The authenticated blob carries no freshness signal at all.

Running VSS with no local storage (a serverless host or stateless
microcontroller) is a first-class default. It trusts the VSS server for
freshness as well as availability (spec 00, What the defaults trust). Under
"Trust is a setting", the library fixes `VssStore` to use real conditional
per-key versions, sealed blob versions, and an authenticated manifest, omitting
`global_version` so unrelated non-money writes stay concurrent. It also offers
an opt-in durable, failure-atomic `FreshnessCell` trait for hosts with small
local non-volatile storage (microcontroller NVS, mobile app storage, or a file
on disk) to detect server rollback locally.

Rejected:

- **Sending `PutObjectRequest.global_version` on every write (or on money-state
  writes alone)**: on every write, it forces a single client-side global write
  lock that serialises channel updates behind periodic non-money writes
  (`bdk_wallet`, `network_graph`). Upstream `vss-server` updates
  `GLOBAL_VERSION_KEY` only when `request.global_version` is `Some(g)`
  (External evidence), so `None` writes do not conflict with `Some(g)` writes.
  On money-state writes alone, it is redundant: `vss_freshness_manifest`'s
  conditional per-key `KeyValue.version` (co-written atomically under the
  money-state freshness lock) already serialises money-state writes and
  advances a sealed monotonic `freshness_seq`, whereas `GLOBAL_VERSION_KEY` is
  an unauthenticated server integer that adds an extra `vss_db` row write with
  no extra security.
- **Bare `lease_epoch` in the cell**: stays constant throughout a session, so
  it misses every same-session rollback.
- **Bare `global_version` in the cell (without an authenticated manifest)**:
  `ListKeyVersionsResponse.global_version` is an unauthenticated server integer
  (External evidence) that a rolling-back server can forge. Even with sealed
  per-key versions, the server can keep any single recent non-channel key
  (`network_graph`, `scorer`, `bdk_wallet`, or `tender/invoices/<h>`) at the
  latest `global_version` while rolling back `{ChannelManager, ChannelMonitor,
  ChannelMonitorUpdate}` together to an earlier consistent pair, passing
  `global_version >= cell`, per-key `PlaintextBlob.version ==
  GetObjectResponse.value.version`, and LDK's `ChannelManager`-vs-`ChannelMonitor`
  check (External evidence). Non-money writes advancing `global_version` also
  break single-step lineage checks.
- **Bare counters `(lease_epoch, freshness_seq)` without lineage binding**:
  cannot distinguish divergent authenticated histories sharing a counter after
  a fork or reset, and silently accepts an unseen intermediate snapshot from
  another device's session.
- **Bare `ChannelManager` hash in the cell**: unordered, so a crash between VSS
  ack and cell write leaves the store ahead with a different hash, bricking
  start as a false rollback; also misses rolled-back `ChannelMonitor`s and
  `tender` records.
- **Per-monitor `update_id` map in the cell**: grows with channel count, misses
  `ChannelManager` and `tender` rollbacks, and misses rollback of a full
  `ChannelMonitor` rewrite at the same `update_id` (chain-sync rewrites).
- **Monotonic counter in the cell without an authenticated manifest**: checks
  only `max(key_version) >= cell`, letting a server keep one recent key high
  while rolling back a `ChannelMonitor` or deleting a `ChannelMonitorUpdate`.
- **Writing the cell before VSS acknowledges**: a crash or reset between the
  two leaves the cell ahead of the server, creating a false rollback that
  blocks start. Writing after VSS acknowledges and before returning `Ok(())` to
  LDK avoids false rollbacks and leaves at most one unacknowledged write
  unrecorded.
- **Counting every store write in the cell**: LDK Node persists `network_graph`
  and `scorer` periodically even though RGS rebuilds them. Counting non-money
  writes adds flash wear and page-erase stalls on a microcontroller.

## Behaviour

A start that the store refuses returns `StartError::OpenVssStore`, which carries
the `VssStoreBuildError` named below.

### Default stateless mode and its hard limit

- Running VSS without a `FreshnessCell` is the default, first-class VSS mode.
  With real conditional versions and `vss_freshness_manifest`, a cell-less
  client catches a server pairing an older ciphertext with a newer key version
  and detects inconsistent channel snapshots. It **cannot** detect a consistent
  whole-store rollback by the VSS server (or an operator restoring an older
  backup). It trusts the VSS server for freshness as well as availability
  (spec 00, What the defaults trust).
- **Hard limit without a cell**: when reconnecting to an honest LSP that still
  has the channel, BOLT 2 `channel_reestablish` with
  `next_remote_commitment_number` above ours and valid
  `your_last_per_commitment_secret` makes LDK halt via `panic_on_stale_state`
  before broadcasting a revoked commitment, leaving the honest LSP to
  force-close to static `to_remote` (External evidence). Funds remain at stake
  in three cases:
  1. `Node::start` runs `initialize_wallets` chain sync *before* peers connect
     (External evidence), so a stale `ChannelMonitor` can queue a revoked
     holder commitment before `channel_reestablish` arrives, for a sent HTLC
     past its expiry or a claimed received one near it (spec 00, Failure
     modes). Confirmed coins send it at once. Without confirmed coins, it is
     saved with the monitor across restarts, and a later deposit sends it if
     the funding is still unspent. An honest LSP that the node reaches closes
     on the latest state first, so the later-deposit case takes an LSP that is
     unreachable, holds its close back, or cannot get it confirmed. The channel
     balance is lost once the revoked commitment confirms.
  2. An LSP colluding with the VSS operator can withhold honest
     `channel_reestablish`, induce a revoked broadcast, and sweep the channel
     balance under BOLT 5.
  3. An honest LSP that has already closed the channel no longer knows it and
     answers `channel_reestablish` with an invalid one (External evidence). The
     wallet closes on that. Unless it has seen a spend of the funding confirm,
     it queues its own commitment, which is revoked if the store is stale, with
     no payment near expiry. Confirmed coins send it at once; without any it
     waits as in 1. A wallet restarted after halting on the LSP's proof hits
     this if the LSP closed in between. A host must therefore never start from
     an old copy, and after such a halt must not start a wallet with coins on
     chain until the LSP's close has confirmed.
- Restoring any historical backup (local or remote) to resume an active channel
  is forbidden unless verified to be the exact latest persisted state.

### Closes the user asks for

- A force-close broadcasts the wallet's latest commitment, which on a
  rolled-back store is a revoked one that lets the LSP take the whole channel
  balance. The wallet therefore refuses a force-close the user asks for on any
  store the host supplies, until that store's freshness is proven. A local
  SQLite store is trusted: no remote party can roll it back. Restoring an old
  copy of it and force-closing still loses the balance.
- A VSS store that `Wallet::start_with_vss` built is proven for a session that
  either created the store or verified it against a `FreshnessCell` that had
  already seen it. A start on a non-empty store with no cell, an empty cell
  (`Ok(None)`) or `ResetCell` trusts the server once, so the refusal holds for
  that whole session and lifts on the next verified start. A store passed to
  `Wallet::start_with_store`, a `VssStore` included, is never proven.
- A cooperative close is allowed on either. It signs a split of the channel as
  the wallet knows it, and broadcasts no commitment.
- **Hard limit:** a cooperative close can end as a force-close. If the two
  sides do not finish `closing_signed` within two one-minute timer ticks, LDK
  force-closes on the wallet's own commitment (External evidence). An LSP that
  colludes with the VSS operator can stall on purpose and so obtain that
  broadcast from a rolled-back store. This adds no party to the trust the
  default already places (above, case 2): the same pair can do it by
  withholding `channel_reestablish`.
- These refusals cover only closes the user asks for. LDK still closes on its
  own, from any store (above).

### Conditional per-key versions and sealed blob versions

- In `crates/ldk-engine` (`tender-ldk-engine`), alongside the lease-epoch
  client (spec 05), `VssStore` replaces per-key `version = -1` with real
  conditional per-key versions while keeping `global_version = None` so
  unrelated non-money writes run concurrently:
  - on open, `VssStore` caches per-key versions from startup reads and manifest
    lookups. For any other key mutated later with no cached version, `VssStore`
    queries `ListKeyVersions(key_prefix = obfuscated_key, page_size = 1)` once
    (zero value bytes; `0` if absent, else `v`) instead of scanning the store
    at startup; multi-op `write_batch` calls pre-resolve uncached keys under
    their individual per-key locks before acquiring `money_state_lock`;
  - every `PutObjectRequest` sends `global_version: None` and conditional
    per-key `KeyValue.version` (`0` for create, `v` for update/delete),
    preserving caller `ops` order in `transaction_items` (with
    `vss_freshness_manifest` appended last when money state changes) and
    omitting already-absent keys from `delete_items` because VSS conditional
    `delete_items` returns `CONFLICT_EXCEPTION` on missing keys (External
    evidence). Every `DeleteObjectRequest` sends conditional per-key `version`;
  - after a successful write, `VssStore` increments that key's cached version
    (`v + 1`). After any successful delete (`DeleteObjectRequest` or
    `PutObjectRequest.delete_items`), `VssStore` invalidates the cached per-key
    version to **absent** (never incrementing), so the next create sends
    `version = 0`; omitted absent removals in a batch are evicted from the
    version cache so negative entries never accumulate;
  - every write seals the written per-key version (`expected_version + 1 >= 1`)
    into `StorableBuilder::build` (`PlaintextBlob.version`, authenticated under
    `data_encryption_key` and `V1` AAD). Every read checks
    `deconstruct(...).1 == GetObjectResponse.value.version` (`>= 1`), failing
    closed on mismatch.
- **Guarantees held without `global_version`**:
  1. old-blob / current-version substitution on a key is caught by
     `PlaintextBlob.version == GetObjectResponse.value.version` (`>= 1`),
     subject to the untracked-key recreate limit below (manifest-tracked keys
     are immune via `content_sha256`);
  2. cross-key / selective channel-state rollback is caught by
     `vss_freshness_manifest`'s per-key `(version: u64, content_sha256)`
     (subject to the unbounded-record residual under Coverage vs residual);
  3. whole-store rollback and divergent lineage (with `FreshnessCell`) are
     caught by `FreshnessMark(lease_epoch, freshness_seq, lineage_hash)`
     against `vss_freshness_manifest`;
  4. stale-writer fencing is enforced server-side by `lease_epoch` and
     `vss_key_fences` (spec 05) plus conditional per-key `KeyValue.version`.
- **Unconditional rejection of `-1` and untracked-key recreate limit**:
  - `PlaintextBlob.version <= 0` (including unpatched LDK Node's `-1`) is
    rejected unconditionally on every key of every store. Pre-manifest `V1`
    stores written by unpatched LDK Node are never adopted in-place (below).
  - Deleting and recreating an untracked (non-manifest) key resets its VSS
    `vss_db.version` to `1` (External evidence), so an older `version = 1`
    ciphertext from an earlier incarnation of that untracked key still
    authenticates `1`. Manifest-tracked keys are immune via `content_sha256`.

### Authenticated manifest and money-state scope

- `VssStore` maintains internal key `"" / "" / vss_freshness_manifest` on both
  cell-less and cell-equipped hosts. The key is obfuscated with `V1` AAD like
  `vss_schema_version`, written with its own conditional `KeyValue.version`
  sealed into `PlaintextBlob.version`, excluded from `KVStore::list`,
  `MigratableKVStore::list_all_keys` and empty/V0 detection, and costs zero
  extra HTTP round-trips (one extra item in the same `PutObjectRequest`). It
  holds:
  - `format_version: u8` (`1`), `lease_epoch: u64`, `freshness_seq: u64`
    (matching the manifest's `PlaintextBlob.version >= 1`),
    `prev_lineage_hash: [u8; 32]` (`[0; 32]` at genesis), and `lineage_hash:
    [u8; 32] = SHA-256("tender-vss-lineage-v1" || prev_lineage_hash ||
    lease_epoch || freshness_seq || canonical_manifest_body)`;
  - `manager: Option<(version: u64, content_sha256: [u8; 32])>` (`version >= 1`)
    for `"" / manager`;
  - `monitors`: sorted map of each live `monitors / "" / <m>` key to
    `(version: u64, monitor_sha256: [u8; 32], superseded_through: u64,
    pending_updates: [(update_id: u64, version: u64, content_sha256: [u8;
    32])])` (all `version >= 1`), bounded by live channels times
    `PERSISTER_MAX_PENDING_UPDATES` (`100` in LDK Node, External evidence);
  - the staged updates of monitors not yet listed (below);
  - `tender_schema` and `tender_migration`, each `Option<(version: u64,
    content_sha256: [u8; 32])>` (`version >= 1`) for `tender / "" /
    {schema_version, migration}`.
- **Money-state scope**: only three write classes (and non-lazy removals of
  existing keys within them) advance `freshness_seq`, co-write
  `vss_freshness_manifest` atomically inside the same fenced `PutObjectRequest`
  (using `delete_items` for non-lazy removals of existing money-state keys),
  and update `FreshnessCell`:
  1. `ChannelMonitor` and `ChannelMonitorUpdate` (`monitors / "" / *` and
     `monitor_updates / *`, excluding late superseded updates, `lazy: true`
     removals of superseded/archived updates, and any removal of an update
     whose `<m>` the manifest does not list and has not staged);
  2. `ChannelManager` (`"" / manager`);
  3. Wallet records (`tender / *`, Lightning payments and their hash index
     included), LDK Node's prepared direct-send records
     (`prepared_onchain_txs`, spec 03, Records and restarts), its input
     ownership records (`input_owners`, spec 03) and its outbound reservations
     and tombstones (`outbound_reservations`, `outbound_tombstones`), which
     keep a removed send's attempt IDs from being reused. Apart from
     `tender / "" / {schema_version, migration}`, these advance the manifest
     without being listed in it, which keeps the manifest bounded.
- **Updates ahead of their monitor**: an incremental update can be written
  before its channel's first full `monitors / "" / <m>`. The manifest then holds
  it as staged under `<m>`, and the write advances `freshness_seq` like any
  other. The first full monitor write moves the staged entries above its
  `latest_update_id` into `<m>.pending_updates` and drops the rest. Removing a
  staged update or archiving `<m>` forgets it. At startup a staged update the
  server lacks is dropped, since no monitor applies it, and one it holds must
  match.
- **Superseded monitor updates**:
  `MonitorUpdatingPersisterAsync::update_persisted_channel` invokes incremental
  `monitor_updates` writes inside `async move` on poll, while invoking full
  `monitors` writes synchronously (External evidence), so a late-polled
  incremental update can arrive after a full monitor write. On every full
  `monitors / "" / <m>` write, `VssStore` extracts the monitor's actual
  `latest_update_id` high-water mark (External evidence), sets
  `<m>.superseded_through = max(<m>.superseded_through, latest_update_id)`, and
  prunes `<m>.pending_updates` with `update_id <= superseded_through`. Any
  incremental `monitor_updates / <m> / <u_i>` arriving under the write lock
  with `u_i <= superseded_through` is excluded from `pending_updates`, so LDK's
  `lazy: true` cleanup never leaves a dangling entry that blocks restart. At
  the next build, LDK non-lazily removes what a lost lazy removal left under an
  archived monitor (spec 05, External evidence); those removals bypass the
  manifest and `FreshnessCell`.
- Non-money periodic or rebuildable keys (`network_graph`, `scorer`,
  `node_metrics`, `external_pathfinding_scores_cache`, `peers`, legacy `events`
  drained once at startup, `onchain_tx_records`, `pending_payments`,
  `bdk_wallet`,
  archived monitors) and their removals (`lazy: true` and `lazy: false`) bypass
  `vss_freshness_manifest` and `FreshnessCell`.
- **Coverage vs residual**: `FreshnessCell` catches whole-store rollback after
  any money-state write. The manifest's per-key `(version: u64,
  content_sha256)` catches selective rollback, substitution or deletion of
  `"" / manager`, any live `monitors / "" / <m>`, any non-superseded
  `monitor_updates / <m> / <u_i>`, or `tender / "" / {schema_version,
  migration}`. Residual (spec 03 and spec 04, Failure modes): selective
  rollback or deletion of an individual unbounded historical `tender` record
  (`onchain_payments/<id>`, `payments/<id>`, `payment_hashes/<h>`,
  `invoices/<h>`, `open_invoices/<h>`, `splice_ins/<id>`), prepared direct-send
  record, input ownership record, outbound reservation or outbound tombstone
  while `vss_freshness_manifest` stays intact. A tombstone rolled back that way
  no longer keeps its attempt IDs from being reused.

### Opt-in `FreshnessCell`, write order and write classes

- **Trait**: `FreshnessCell`, with async `read` and `write` methods returning
  `Pin<Box<dyn Future<...> + Send + 'a>>` keyed by `StoreIdentity`.
  `tender-ldk-engine` owns it and its types
  (`tender_ldk_engine::io::vss_store`), and `tender-node` re-exports them
  (`tender_node::io::vss_store`). Implementations must not block a Tokio worker
  thread. When used on a caller-supplied runtime that may shut down while a
  write is in flight, implementations must serialise physical writes in
  submission order (for example via a dedicated FIFO storage thread) or the
  host must stop and drain the store before dropping its runtime.
- **Failure-atomicity and durability contract**: `write` must be both
  **failure-atomic** (crash, reset or power loss during `write` leaves either
  the complete previous or complete new `FreshnessCellState`, never torn or
  corrupt bytes) and **durable on return** (survives crash, reset or power loss
  once `Ok(())` returns). Examples: a CRC-checked / wear-levelled non-volatile
  key-value partition on a microcontroller, durable app storage on mobile, or
  `<data_dir>/<network>/freshness.cell` (mode `0600`, temp file + `sync_all` +
  atomic `rename` + parent-dir `sync_all`) on the daemon.
- **Keying (`StoreIdentity`)**: `SHA-256("tender-vss-store-identity-v1" ||
  canonical_vss_url || "\0" || store_id)` (normalising scheme, host, port and
  path, trimming trailing slashes; `store_id` from spec 05), so a new server
  URL, network or mnemonic gets a fresh cell key and never reads as a rollback.
- **Contents (`FreshnessCellState`, fixed 50 bytes)**: `format_version: u8`
  (`1`), `handoff_state: u8` (`Active` or `HandedOff`), and `FreshnessMark {
  lease_epoch: u64, freshness_seq: u64, lineage_hash: [u8; 32] }`.
- **Write order and serialisation**: `VssStore` preserves synchronous call
  order per target key across `PutObjectRequest`, `BatchKVStore::write_batch`,
  and `DeleteObjectRequest` (including `lazy: true`, spec 04, Contract #4 and
  #9; spec 05).
  - Unrelated non-money `PutObjectRequest`s (`network_graph`, `scorer`,
    `bdk_wallet`, `payments`, `peers`, etc.), pure non-money `write_batch`
    calls, and standalone non-lazy non-money `DeleteObjectRequest`s (including
    the one-shot startup removal of a legacy `events` key) run **concurrently**
    across unrelated keys under per-key locks (acquired in canonical sorted
    order for batches), conditional per-key `KeyValue.version`, and
    `vss_key_fences`. They never block behind a global `PutObject` lock or
    `RenewLease`, never arm the money-state freeze gate, and cancel on store
    drop before lease takeover.
  - `lazy: true` removals, money-state cleanups among them, run one at a time
    on a client of their own (spec 05).
  - Only money-state writes, money-state non-lazy removes, and `write_batch`
    calls containing a money-state op serialise under the **money-state
    freshness lock**, so `vss_freshness_manifest`'s `key_seq`,
    `freshness_seq`, and conditional per-key `version`s advance in strict
    commit order while preserving synchronous per-key call order. On
    money-state writes, removes, or batches that change the manifest (including
    `tender/*` unlisted keys), `VssStore` commits all surviving
    `transaction_items` (in caller order) plus ONE trailing
    `vss_freshness_manifest` item alongside any existing-key `delete_items` in
    one `PutObjectRequest` with `global_version: None` on `VssStore`'s runtime
    (returning early without sending an empty request or advancing
    `FreshnessCell` if every op was superseded or an omitted absent remove).
    **Only after VSS acknowledges success** does `VssStore` update its cached
    per-key versions and spawn ONE `cell.write(id, Active(FreshnessMark(E,
    new_seq, new_lineage)))` outside store-drop cancellation, **before
    returning `Ok(())` to LDK or the caller**.
  - **In-process monotonic cell guard**: `VssStore` serialises cell writes
    in-process per `StoreIdentity` and reads the cell inside that critical
    section before writing. On normal writes, it refuses with
    `FreshnessCellError::Regressed` if the cell is `HandedOff`, has a higher
    `(lease_epoch, freshness_seq)`, or has the same `(lease_epoch,
    freshness_seq)` with a different `lineage_hash`, and skips writing when the
    cell already holds the exact same `Active` mark. Under
    `FreshnessStartMode::ResetCell`, the startup write requires the cell to
    still match the state observed at startup read and refuses with
    `FreshnessCellError::Regressed` if another writer changed or erased it in
    between. Cross-process concurrent writers sharing a host cell still require
    host-level locking.
- **Ambiguous VSS commit, cancellation, or `cell.write` error**:
  - on an ambiguous non-money `PutObjectRequest` or standalone
    `DeleteObjectRequest` (non-money or `lazy: true`, via transport/timeout
    error or cancelled future), `VssStore` invalidates only that key's cached
    version (re-queried before any subsequent mutation) without blocking
    unrelated keys or `RenewLease`;
  - on any ambiguous money-state `PutObjectRequest`, dropped/cancelled caller
    future, or `cell.write` error:
    - `VssStore` **never reuses `new_seq` or `key_seq` for different content**,
      **freezes the money-state freshness gate** (refusing all further
      money-state writes until restart/reconciliation), and returns
      `Err(io::Error)` without acknowledging the write (halting LDK on
      monitor/manager failure and failing the API call on `tender/*`);
    - because `cell.write` is failure-atomic, recovery re-reads the cell and
      handles either complete state cleanly: if the cell stayed at `cur_seq`,
      startup accepts either uncommitted VSS (`cur_seq`, exact `lineage_hash`
      match) or committed VSS (`new_seq`, direct descendant `prev_lineage_hash
      == cell.lineage_hash`); if the cell landed at `new_seq`, startup sees an
      exact `lineage_hash` match against committed VSS at `new_seq`. When the
      error was `FreshnessCellError::Regressed`, the cell instead holds a newer
      session's mark, a divergent lineage, or `HandedOff`: a normal restart
      checks VSS against that newer mark, or refuses with
      `FreshnessMismatch::HandedOff` when handed off.
  - **Lasting `Transient` `EventSink` error vs frozen `FreshnessCell`**: a
    lasting pre-submission transient error during Phase 1 `EventSink::on_event`
    (such as a local SQLite I/O error, a pre-send read failure before
    `put_object`, or a non-money key write) does **not** freeze the money-state
    freshness gate; instead, the engine producer backs off and retries
    (blocking LDK's receive queue until the store recovers or the node stops,
    which may also let Phase 2 settled-snapshot reconciliation record a
    temporary phantom `Unattributed` entry until recovery, spec 03). By
    contrast, any post-submission `put_object` failure, cancelled future, or
    `cell.write` error on a money-state key — including `tender/*` keys such as
    `tender/activity`, which route through `Slot::Unlisted` and
    `commit_money_state` with `FreezeOnDrop` armed before `put_object` —
    freezes the money-state freshness gate immediately, refusing every further
    money-state write until restart and reconciliation even though the sink
    classifies the returned `io::Error` as `Transient`.
- **Crash between VSS ack and `cell.write` completion** (impact by write
  class): if the server kept `new_seq`, startup catches the cell up to
  `new_seq` and resumes. An adversarial server can instead roll back *only*
  that single unacknowledged write to `cur_seq` (exact match on
  `cell.lineage_hash`). Impact by class:
  1. **`ChannelMonitor` / `ChannelMonitorUpdate`**: LDK withholds dependent
     messages (`revoke_and_ack`, preimage release, funding broadcast) until
     `ChainMonitor::channel_monitor_updated` runs after `KVStore::write`
     returns `Ok(())` (External evidence). Rolling back that unacknowledged
     update is harmless; once `Ok(())` returns, the cell already holds
     `new_seq`.
  2. **`ChannelManager`**: LDK does not gate peer messages on manager
     persistence, and `lightning-background-processor` flushes deferred
     `ChainMonitor` updates only *after* `kv_store.write("manager")` returns
     `Ok(())` (External evidence). No queued monitor update from that cycle was
     flushed. If an earlier monitor update is ahead of the rolled-back manager,
     `ChannelManager::read` force-closes using the latest `ChannelMonitor`
     (`ClosureReason::OutdatedChannelManager`, External evidence), costing
     force-close fees rather than a revoked commitment.
  3. **Wallet records (`tender/*`) and prepared direct-send records**: for
     unsigned intents, invoice creation and failure records, Tender awaits
     `KVStore::write` before signing or replying, so rolling back an
     unacknowledged write loses at most an unreturned invoice/failure record or
     unsigned intent. Appending `(txid, fee, rate)` to `onchain_payments/<id>`
     happens after LDK Node already signed a direct send, direct bump or
     splice-out (spec 03, Records and restarts), so recovering an unacknowledged
     append relies on startup reconciliation from LDK Node's durable
     prepared-transaction record or pending splice, depending on that record's
     freshness. Whole-store rollback of prepared records is caught via
     `freshness_seq`; selective-key loss of an individual
     `onchain_payments/<id>` or prepared record remains a payment-safety risk
     (spec 03, Failure modes).

### Pre-build verification, pinned consumption, handoff and migration

- **Pre-build verification and pinned snapshot (no TOCTOU)**:
  `Builder::build_with_store` reads `ChannelMonitor`s, `ChannelMonitorUpdate`s
  and `ChannelManager` during build, before `Node::start` (External evidence).
  Freshness verification therefore runs inside `VssStore` setup **before
  `Builder::build_with_store`**. `VssStore` reads `vss_freshness_manifest` and
  every manifest-tracked key and namespace (`"" / manager`,
  `list("monitors", "")`, each live `monitors / "" / <m>`, each
  `list("monitor_updates", <m>)` and required `monitor_updates / <m> / <u_i>`,
  `tender / "" / {schema_version, migration}`), checks every authenticated
  `(PlaintextBlob.version, SHA-256(plaintext))` and exact presence/absence and
  key sets, and **pins the verified snapshot (plaintexts, absences and listed
  key sets) in memory**. A lost lazy removal leaves its key behind (spec 05),
  so a listed `monitor_updates / <m>` key at or below `<m>.superseded_through`
  is no mismatch: LDK does not apply it. `Builder::build_with_store` and
  Tender's schema check consume `read` and `list` directly from that pinned
  snapshot. Any subsequent live read of a tracked key checks
  `(PlaintextBlob.version, SHA-256(plaintext))` and presence/absence against
  the live in-memory manifest, failing closed on contradiction.
- **Empty-store bootstrap (`initialized == false`, spec 05)**: in one fenced
  `PutObjectRequest` with `global_version = None` and `key_seq = 1` on both
  keys, `VssStore` writes `vss_schema_version = V1` (`KeyValue.version = 0`,
  sealing `1`) and the initial `vss_freshness_manifest` (`lease_epoch = E_new`,
  the acquired epoch rather than literal `1`; `freshness_seq = 1`;
  `prev_lineage_hash = [0; 32]`; `KeyValue.version = 0`, sealing `1`), pins the
  empty snapshot, and writes `Active(FreshnessMark(E_new, 1, lineage_hash))` to
  `FreshnessCell` if attached.
- **Missing manifest refusal
  (`VssStoreBuildError::MissingFreshnessManifest`)**: for any non-empty `V1`
  store (`vss_schema_version == V1` present) where `vss_freshness_manifest` is
  absent (e.g. written by unpatched LDK Node or deleted manifest), `VssStore`
  cleanly releases the VSS lease (quiescent, spec 05), leaves any
  `FreshnessCell` untouched, and refuses startup with
  `VssStoreBuildError::MissingFreshnessManifest`. Pre-manifest `V1` stores are
  never adopted in-place, and `FreshnessStartMode::ResetCell` never bypasses
  this refusal. Because `store_id` derives deterministically from seed and
  network (spec 05), `--init-vss` cannot pick a new `store_id` on the same
  server. Recovery is seed-only (spec 02): stop any running instance, wipe that
  `(user_token, store_id)`'s rows server-side (`vss_db`, `vss_store_leases`,
  `vss_key_fences`), and start with `--init-vss` /
  `VssStartMode::InitializeEmpty` (plus confirmed `--reset-freshness-cell` /
  `FreshnessStartMode::ResetCell` if a populated `FreshnessCell` is attached
  for that `(vss_url, store_id)`).
- **Populated cell, uninitialised store**: a cell that has seen a store the
  server now calls never written (`initialized == false`) refuses with
  `FreshnessMismatch`, releases the lease and leaves the cell as it was, so a
  wiped server cannot reseed it. Only `ResetCell` runs the empty-store
  bootstrap over a populated cell.
- **Startup check with a populated `FreshnessCell`**: when attached, startup
  reads `cell.read(id)` **before any VSS network contact (including
  `GetLease`)**. Any read or decode error refuses immediately with
  `VssStoreBuildError::FreshnessCellFailed`, never falling back to unchecked
  start:
  1. before `AcquireLease` (spec 05), refuse immediately with
     `VssStoreBuildError::FreshnessMismatch` without acquiring a lease if cell
     state is `HandedOff(_)`, if store is `EMPTY`, or if `pre_epoch <
     cell_epoch` (from `GetLease` under `TakeoverOnStart`, `DeviceId`, or
     `Strict` normal starts, or caller-supplied `<epoch>` on `--force-takeover
     <epoch>`);
  2. for `Active(FreshnessMark(cell_epoch, cell_seq, cell_lineage))`, after
     `AcquireLease` yields `E_new` and `vss_schema_version == V1` passes
     (before `Builder::build_with_store`), read and decrypt
     `vss_freshness_manifest` (refusing with `MissingFreshnessManifest` if
     absent, or `FreshnessMismatch` if corrupt) and verify:
     - `manifest.lineage_hash` recomputes from `manifest.prev_lineage_hash`,
       `lease_epoch`, `freshness_seq`, and canonical body;
     - `manifest.freshness_seq == manifest_key_version` (`>= 1`), matching
       `GetObjectResponse.value.version`, and `manifest.lease_epoch <=
       pre_epoch`;
     - **lineage continuity**: either exact match (`manifest.freshness_seq ==
       cell_seq`, `manifest.lease_epoch == cell_epoch`, `manifest.lineage_hash
       == cell_lineage`) or single direct descendant (`manifest.freshness_seq
       == cell_seq + 1`, `manifest.lease_epoch >= cell_epoch`,
       `manifest.prev_lineage_hash == cell_lineage`);
     - every manifest-tracked key (`"" / manager`, `tender / "" /
       {schema_version, migration}`, exact `list("monitors", "")` key set, and
       for each live `<m>`, every `(u_i, expected_ver, expected_sha256)` in
       `pending_updates` with no extra `monitor_updates / <m> / <u_j>` having
       `u_j > superseded_through`) matches its authenticated
       `(PlaintextBlob.version, SHA-256(plaintext))` (`>= 1`, matching
       `GetObjectResponse.value.version`) or pinned absence.
  3. on any mismatch, cleanly release the VSS lease (quiescent, spec 05), leave
     the cell unchanged, and refuse startup with
     `VssStoreBuildError::FreshnessMismatch` naming cell state/checkpoint,
     store epoch/manifest checkpoint, and any mismatched key. If `AcquireLease`
     already took over an earlier epoch, that earlier instance remains fenced
     at its old epoch even after `E_new` is released;
  4. on match:
     - **double-crash catch-up**: if `manifest.freshness_seq == cell_seq + 1`,
       durably write `Active(manifest.lease_epoch, manifest.freshness_seq,
       manifest.lineage_hash)` to `FreshnessCell` **before** issuing any new
       remote VSS write (including on recovery retries, preserving
       `manifest.freshness_seq - cell.freshness_seq in {0, 1}` across
       consecutive crashes);
     - pin the verified snapshot, seed cached per-key versions, conditionally
       commit `(E_new, manifest.freshness_seq + 1, prev =
       manifest.lineage_hash)` to VSS (`global_version = None`), and durably
       write `Active(E_new, manifest.freshness_seq + 1, new_lineage)` to
       `FreshnessCell` before `Builder::build_with_store`.
- **Startup manifest advance without a cell (existing `V1` store)**: after
  `AcquireLease` yields `E_new` and `vss_schema_version == V1` passes (before
  `Builder::build_with_store`), `VssStore` reads `vss_freshness_manifest`
  (refusing with `MissingFreshnessManifest` and releasing the lease cleanly if
  absent), verifies internal manifest-to-key consistency by recomputing
  `lineage_hash` and checking every tracked key's `(version: u64,
  content_sha256)` (`>= 1`, matching `GetObjectResponse.value.version`) or
  pinned absence (refusing with `FreshnessMismatch` and releasing the lease
  cleanly on corruption or substitution), pins the verified snapshot, seeds
  cached per-key versions, and conditionally commits `(E_new,
  manifest.freshness_seq + 1, prev = manifest.lineage_hash)` to VSS
  (`global_version = None`) so `freshness_seq` and `lineage_hash` stay
  continuous across cell-less and cell-equipped sessions.
- **Multi-device handoff scope**: a `FreshnessCell` protects only its own
  observed lineage:
  - **Deliberate handoff from A to B**: before starting B, A durably marks its
    cell `HandedOff` (on clean handoff shutdown before or with `ReleaseLease`).
    While `HandedOff`, A refuses every normal start before `AcquireLease` until
    either B's latest `FreshnessMark` is imported into A's cell over a trusted
    channel (**protected handoff**, zero freshness trust across devices) or
    gated `FreshnessStartMode::ResetCell` is confirmed.
  - **Unmarked superseded device**: if A stopped without marking `HandedOff`
    and B later took over (e.g. `--force-takeover`), A has no independent
    record of B's session. A dishonest VSS server can replay A's exact last
    checkpoint `(E_A, seq_A, H_A)` or B's first startup advance `(E_B,
    seq_A + 1, H_{A+1})` with a matching `GetLease` response, and **A will pass
    silently without warning**, booting stale channel state with the channel
    balance at risk under BOLT 5. Never power an unmarked superseded device
    back on without transferring the current device's `FreshnessMark` or wiping
    the old device.
- **Fresh device, mnemonic restore, or erased cell**: when `cell.read(id)`
  returns `Ok(None)`, the device **trusts the VSS server once** on that start:
  it reads `vss_freshness_manifest` (refusing with `MissingFreshnessManifest`
  if absent), verifies manifest-to-key consistency, pins the verified snapshot,
  advances the manifest to `(E_new, seq + 1)`, and seeds the cell before
  `Builder::build_with_store`.
- **Server migration and gated override (`FreshnessStartMode::ResetCell`)**:
  startup refuses with `VssStoreBuildError::FreshnessMismatch` on a same-URL
  server migration that resets `lease_epoch` or `freshness_seq`, a `HandedOff`
  cell without checkpoint transfer, or deliberate `--init-vss` onto the same
  `(vss_url, store_id)` with a populated cell. Bypassing requires
  `FreshnessStartMode::ResetCell` (`--reset-freshness-cell` on the daemon)
  **gated on explicit interactive/physical user confirmation** (on a dedicated
  device, confirmation on its own screen; never an automatic retry, sticky
  config default, or silent fallback). Once confirmed, `ResetCell`:
  - skips the populated-cell / `HandedOff` lineage refusal (pre- and
    post-`AcquireLease`);
  - verifies internal manifest-to-key consistency on an existing
    manifest-bearing `V1` store (still refusing a missing manifest with
    `MissingFreshnessManifest`, or running empty-store bootstrap when combined
    with `--init-vss` on an empty store);
  - pins the verified snapshot, advances or initialises the manifest in VSS,
    and durably reseeds `FreshnessCell` to `Active(FreshnessMark(E_new,
    new_seq, new_lineage))` before `Builder::build_with_store`.

  Never override a cell onto stale channel state. On genuine rollback, restore
  the true latest VSS state or wipe the store server-side and run `--init-vss`
  for seed-only recovery (spec 02).

## Failure modes

| Failure | What the user sees | Who holds the funds |
|---|---|---|
| Existing non-empty `V1` VSS store has no `vss_freshness_manifest` (e.g. written by unpatched LDK Node, or manifest deleted) | Refused at start (`VssStoreBuildError::MissingFreshnessManifest`) before `Builder::build_with_store` and `Node::start`, releasing the VSS lease cleanly and leaving any `FreshnessCell` untouched. Never adopted in-place and never bypassed by `ResetCell`. Because `store_id` derives from the seed and network (spec 05), recovery is seed-only: stop any running instance, wipe the store's rows server-side for `(user_token, store_id)`, then start with `--init-vss` (plus confirmed `--reset-freshness-cell` if a populated cell is attached) | Unaffected while refused (nothing moved). Once wiped for seed-only recovery (spec 02): on-chain funds are the wallet's. Channel balance becomes the wallet's once an honest LSP answers zero-commitment `channel_reestablish` by force-closing to static `to_remote` (unswept until static-output scanning lands, spec 02, Open questions). Pending HTLCs at the loss are not recovered, and spec 02's LSP trust applies |
| VSS server rolls back store (whole-store or selective channel-key rollback), serves divergent lineage, or a server migration / `HandedOff` cell / unseen multi-device session diverges from a populated `FreshnessCell` | Refused (`VssStoreBuildError::FreshnessMismatch`, naming cell state/checkpoint, store checkpoint, and any mismatched key) before `Builder::build_with_store` and `Node::start`, releasing VSS lease cleanly and leaving cell untouched. Genuine rollback: restore true latest VSS state or wipe the store server-side and run `--init-vss` for seed-only recovery (spec 02), never override onto stale state. Deliberate handoff (`HandedOff`): import current device's `FreshnessMark` over a trusted channel, or confirm gated `FreshnessStartMode::ResetCell` / `--reset-freshness-cell` (retaining VSS freshness trust for unseen session). **Unmarked superseded device**: if old device stopped without `HandedOff`, a dishonest VSS server can replay its exact checkpoint or successor's startup `seq + 1` with matching `GetLease`, passing silently without warning. Verified server migration / deliberate `--init-vss` reset: gated `ResetCell`. Residuals: selective rollback of an individual unbounded `tender/*`, prepared direct-send, input ownership, outbound reservation or outbound tombstone record while manifest stays intact, and deleted-and-recreated `version = 1` substitution on untracked keys | Unaffected for channel state within cell's observed lineage. If an unmarked superseded device restarts against a dishonest replay, or if `ResetCell` is confirmed onto stale state or an intermediate unseen snapshot, broadcasting a revoked commitment lets the LSP claim the channel balance under BOLT 5. Selective loss of `onchain_payments/<id>` or a prepared record risks duplicate on-chain sends (spec 03). Selective loss of a settled send's `payments/<id>` lets a retry of its invoice pay again once LDK has pruned the payment (spec 01). Selective loss of an input ownership record, outbound reservation or outbound tombstone weakens the guard it holds against a coin or attempt ID being used twice (spec 03) |
| VSS server rolls back store on a stateless host (no `FreshnessCell`, or fresh/erased cell on first start), or user restores a stale local backup over an active channel | Node loads stale channel state silently. On reconnect to an honest LSP that still has the channel, `channel_reestablish` triggers `panic_on_stale_state` unless `initialize_wallets` queues a revoked holder commitment first (spec 00, Failure modes). An LSP that has closed the channel sends an invalid `channel_reestablish`, on which the wallet queues a revoked holder commitment. Confirmed coins send that one at once; with none it stays queued across restarts until a deposit pays for it or the LSP's own close confirms. A colluding LSP can withhold `channel_reestablish` and induce a revoked broadcast | At risk: if a revoked commitment is broadcast (offline/startup HTLC timeout before reconnect, a deposit that pays for one queued then before the LSP's close confirms, a reconnect after the LSP closed and before that close confirms, or colluding LSP + VSS operator), LSP claims the entire channel balance under BOLT 5. If honest LSP triggers `panic_on_stale_state` first, awaits LSP force-close to static `to_remote` (spec 02) |
| `FreshnessCell` fails to read, decode, or write failure-atomically and durably, or a money-state `PutObjectRequest` commit is ambiguous/cancelled | On start: refused (`VssStoreBuildError::FreshnessCellFailed`), never falling back to unchecked start. At runtime: `VssStore` never reuses `freshness_seq` or `key_seq` for different content, freezes the money-state freshness gate, and returns `Err(io::Error)` without acknowledging (halting LDK on monitor/manager failure and failing API call on `tender/*`). On recovery, re-reading the failure-atomic cell handles both complete states: with old state (`cur_seq`), VSS is either an exact match or the `new_seq` direct descendant and the cell catches up to `new_seq` before any `new_seq + 1` remote advance; with new state (`new_seq`), VSS is an exact match. If the write was refused with `FreshnessCellError::Regressed`, the cell holds a newer session's mark, a divergent lineage, or `HandedOff`, and a normal restart reconciles against that mark or refuses with `FreshnessMismatch::HandedOff` | Unaffected while stopped, within `to_self_delay`. If cell is erased and recreated empty, next start trusts VSS server once |
| The money-state freshness gate freezes while the node runs, for any cause in the row above | Every later money-state write fails and LDK's background processor panics at its next `ChannelManager` write. `Wallet::vss_lease_lost` stays `None`, because a frozen gate is not a lost lease. A host on VSS therefore builds with `panic = "abort"` so that the process ends and a restart reconciles. One that unwinds and halts only on `VssLeaseLost` keeps running with no processor | Unaffected if the process restarts at once. If it runs on, channel updates stall and pending HTLCs can reach their expiry and force-close the channel |
| The store gives up on a non-money write that reaches the server later | The next write of that key meets a version conflict, and the store keeps the version it expected, so as not to overwrite what another writer stored. The key, such as `bdk_wallet` or `events`, then refuses every write until a restart | Unaffected. Nothing moved |

## Boundaries & constraints

This spec owns VSS rollback detection, conditional per-key `KeyValue.version`,
sealed `PlaintextBlob.version` verification, `vss_freshness_manifest`,
pre-build pinned snapshot consumption, the optional `FreshnessCell` trait,
write-class crash analysis, handoff state (`HandedOff`), and
`FreshnessStartMode::ResetCell`.

It does not own:
- Local stores, `store.mode`, `wallet.lock`, or `tender` key layout/queries
  (spec 04).
- VSS `store_id` derivation, `SigsAuth`, `lease_epoch` leasing, `LeasePolicy`,
  `vss_key_fences` server retry-before-CAS, or quiescence-gated `ReleaseLease`
  (spec 05).
- Seed-only recovery when a store is genuinely lost or stale (spec 02).
- Prepared direct-send reconciliation semantics (spec 03).

This spec requires `crates/ldk-engine` (`tender-ldk-engine`) to implement the
`VssStore` rules under Behaviour (conditional per-key versions, sealed blob
versions, atomic `vss_freshness_manifest`, money-state freshness-gate freezing,
pre-build verification with pinned snapshot consumption, `n + 1` cell catch-up,
and optional `FreshnessCell` / `HandedOff` integration), alongside spec 05's
lease-epoch client and offered upstream to LDK Node.

Constraints:
- Running VSS without a `FreshnessCell` is the default stateless VSS mode. It
  trusts the VSS server for freshness (no rollback) as well as availability.
  The channel balance is at stake if a rolled-back state broadcasts a revoked
  commitment before an honest `channel_reestablish`, on the invalid one an
  honest LSP sends for a channel it has closed, or against a colluding LSP
  (spec 00, What the defaults trust).
- Supplying a durable, failure-atomic `FreshnessCell` removes that trust for
  the cell's own observed lineage on subsequent starts. A fresh device,
  mnemonic restore, erased cell, unmarked superseded device (not marked
  `HandedOff` before another device ran), or unseen session on another device
  without transferring its latest `FreshnessMark` still trusts the VSS server
  for freshness across that gap.
- Restoring a historical backup to resume an active channel is forbidden unless
  verified latest.

## External evidence

### LDK Node

- **Upstream `VssStore` versions** (upstream `09dc294`, the fork's base,
  checked 2026-12-31; `src/io/vss_store.rs`): `next_version`
  (`:93, 107, 184-195`) starts at `1` on each boot and only orders in-process
  writes to a key (`execute_locked_write`, `:742-770`), never reaching the
  server or blob. `write_internal` (`:574, 579`) and
  `determine_and_write_schema_version` (`:901-904`) seal `-1` through
  `StorableBuilder::build`, and `read_internal` (`:557`) keeps
  `deconstruct(...).0`, discarding `PlaintextBlob.version`.
- **Start order** (`crates/ldk-engine`, extracted from fork `6d3123f`, checked
  2027-01-01): `Builder::build` loads `ChannelMonitor`s with their updates and
  the `ChannelManager` (`crates/ldk-engine/src/builder.rs:1590-1612,
  1752-1775`, with `PERSISTER_MAX_PENDING_UPDATES = 100` at `:109`) before
  `Node::start`, which runs `chain_source.initialize_wallets` before peers
  connect (`crates/ldk-engine/src/lib.rs:468-476`).

### rust-lightning

All at fork `1e8a300cc`, checked 2027-01-01, under `lightning/src/` unless the
path names another crate.

- **A cooperative close that stalls force-closes**:
  `timer_check_closing_negotiation_progress` (`ln/channel.rs:11712`) errors on
  the second timer tick at which `closing_signed` negotiation is ready and
  unfinished, `timer_tick_occurred` (`ln/channelmanager.rs:9624, 9695`)
  force-closes the channel on that error, and the background processor ticks
  every 60 s (`lightning-background-processor/src/lib.rs:136`,
  `FRESHNESS_TIMER`).
- **Stale state on reconnect**: a `channel_reestablish` with
  `next_remote_commitment_number` above ours and a valid
  `your_last_per_commitment_secret` calls `panic_on_stale_state`
  (`ln/channel.rs:11172-11188`). A stale `ChannelMonitor` with an expired HTLC
  can broadcast before that message arrives
  (`chain/channelmonitor.rs:6108, 6548-6607`), and a colluding LSP can withhold
  it.
- **Messages wait for monitor persistence**: while a monitor update is in
  progress the manager holds its messages (`ln/channelmanager.rs:11447-11455`)
  until `ChainMonitor::channel_monitor_updated`
  (`chain/chainmonitor.rs:807`) lets the channel resume
  (`ln/channelmanager.rs:11598`).
- **Manager persistence**: `ChannelManager` is written out of band, and a
  stale one is resolved by force-closing from the `ChannelMonitor`
  (`ln/channelmanager.rs:2840-2848`, `ClosureReason::OutdatedChannelManager`,
  `:20391`), while a monitor behind the manager returns
  `DecodeError::DangerousValue` (`:20779-20792`). The background processor
  persists the manager before it flushes deferred `ChainMonitor` updates
  (`lightning-background-processor/src/lib.rs:1129-1150`).
- **Monitor writes and removals**: a full monitor serialises with an optional
  sentinel, a version prefix and `latest_update_id: u64`
  (`util/persist.rs:1427-1435`, `chain/channelmonitor.rs:1625-1630`).
  `MonitorUpdatingPersisterAsync` queues full-monitor writes at once
  (`util/persist.rs:1821, 1851`) but issues incremental `monitor_updates`
  writes inside `async move` on poll (`:1811-1815`). It removes live monitors
  on archive (`:1888`) and gapped updates (`:1599`) with `lazy = false`, and
  cleans up superseded or archived `monitor_updates` with `lazy = true`
  (`:1739, 1905, 1922`).
- **A channel the manager does not hold**: its `channel_reestablish` is
  answered with one whose commitment numbers are zero, then an error
  (`ln/channelmanager.rs:14240-14268`: "If the closing transaction from our
  point of view remains unconfirmed, it'll enter a race with the
  counterparty's to-be-broadcast latest commitment transaction."). A funded
  channel that receives a `next_commitment_number` of zero closes
  (`ln/channel.rs:11164-11170`), and its monitor then queues the latest holder
  commitment unless it has seen a spend of the funding confirm
  (`chain/channelmonitor.rs:4512-4532`).

### vss-client-ng

- Fork `e724f4f`, checked 2027-01-01:
  - `src/util/storable_builder.rs:46-104`: authenticates `PlaintextBlob {
    value, version }` under ChaCha20-Poly1305 with `aad`.
  - `src/types.rs:39-66, 112-130, 146-177, 222-258, 377-441`:
    `PutObjectRequest.global_version` enforces store-wide conditional writes;
    `KeyValue.version` enforces per-key conditional writes and deletes
    (`delete_items` fails with `CONFLICT_EXCEPTION` on absent keys);
    `DeleteObjectRequest` has no `global_version`; `ListKeyVersionsResponse`
    returns `global_version` on the first page, read before the key versions;
    `PlaintextBlob.version` is for client version integrity.

### vss-server

- Fork `6b123c1`, checked 2026-12-31 (`impls/src/postgres_store.rs`): a write
  with `version = -1` sets `vss_db.version` to `1` (`:655-678`), a key created
  with `version = 0` starts at `1` (`:681-703`), and a conditional update sets
  `version + 1` (`:706-728`). `PutObject` appends `GLOBAL_VERSION_KEY` only
  when `request.global_version` is `Some(g)` (`:1006-1015, 1075-1085`), so
  `global_version = None` writes neither increment nor conflict on it.
