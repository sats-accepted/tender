# Spec 04: Storage

## Motivation

Tender's library runs on hosts with different storage environments:

- a daemon or desktop with a local disk;
- a mobile app with local storage and a remote backup;
- an embedder on a microcontroller with no local filesystem and no SQLite build,
  which keeps state only in a remote Versioned Storage Service (VSS).

The library dictates no store. Each host chooses where its state lives and what
that choice trades:

- **Local (SQLite, or a host's own local store).** No external server is needed.
  Losing the disk loses channel state unless it is backed up. Recovery from the
  mnemonic alone is bounded by spec 02.
- **VSS only (a stateless device, default VSS mode).** The client encrypts
  state, and the state survives the loss of the device. Every channel update
  waits on a remote write. The server enforces single-instance ownership (spec
  05). The VSS server is trusted for availability and freshness unless the host
  supplies an opt-in `FreshnessCell` (spec 06; spec 00, What the defaults
  trust).

The daemon offers SQLite (local, default) or VSS (remote).

### Choices and rejected alternatives

**Wallet records in LDK Node's store, under primary namespace `tender`.** The
wallet's own records are invoices, send failures, active splice-ins, sends on
chain, activity entries and checkpoint metadata. They live in the same
`PaginatedKVStore` that LDK Node uses, under primary namespace `tender`. One
store covers the whole wallet: one backup boundary, one single-instance
boundary, no `wallet.sqlite`, and no unconditional `rusqlite` in `tender-node`.
This reverses two rejections from spec 01 (`7740303`):

- **Earlier rejection: wallet records in LDK Node's store.** Keeping
  `wallet.sqlite` fails on hosts without a local filesystem or `libsqlite3-sys`.
  It also splits backups and single-instance locking across two backends.
- **Earlier rejection: per-record files.** Every wallet record in spec 01 and
  spec 03 is small and keyed by one unique ID (`payment_hash`, `user_splice_id`
  or client `id`). No domain change spans two records, and every API read is a
  point lookup by ID. SQLite transactions and indexes are replaced by four
  things: single-key atomic writes on `KVStore`, a small active `open_invoices`
  namespace, an authoritative O(1) `inbound_payments_by_hash` index in LDK Node,
  and `PaginatedKVStore::list_paginated`.

**Rejected: a local filesystem store (`FilesystemStoreV2`) in the daemon or
library.**
The daemon initially ran `FilesystemStoreV2` (`796c7dd`) only because LDK Node's
SQLite store pinned `rusqlite <0.40` (under `RUSTSEC-2026-0459`, spec 00,
Evidence). LDK Node's move to `sqlite-thin` (`666399f`, Evidence) removed that
constraint. `SqliteStore` is LDK Node's default (`Builder::build`) and is
exported publicly in `ldk_node::io`. It keeps one database instead of one file
per key. It serves `list_paginated` from a composite index in O(log N + page
size), where `FilesystemStoreV2` walks the directory, `stat()`s every file and
sorts in RAM for each page (Evidence). LDK Node keeps `fs_store` `pub(crate)`,
does not re-export `lightning_persister`, and does not expose a `KVStore` handle
from `Builder::build_with_fs_store` (Evidence). So `tender-node` has no
`storage-filesystem` feature or filesystem wrapper. An embedder that wants a
filesystem store passes its own `PaginatedKVStore` to
`Wallet::start_with_store`.

**Rejected: `DELETE` + `FULL` (default) or `DELETE` + `EXTRA` for SQLite.**
LDK Node's `SqliteStore` at `cc477bc` inherits SQLite's `DELETE` + `FULL`
defaults (Evidence). Under `DELETE` + `FULL`, SQLite does not sync the parent
directory after it unlinks the rollback journal. Power loss after a commit can
therefore roll back the last committed `ChannelMonitor` update (Evidence).
`DELETE` + `EXTRA` syncs journal, database and directory on every commit (three
syncs per write). `WAL` + `FULL` is ACID and durable across power loss with one
WAL sync per commit (Evidence). It also fails closed on network filesystems
where WAL is unsupported.

**Rejected: a wallet-owned store trait with SQLite and KV adapters.** A SQLite
adapter beside LDK Node's `SqliteStore` or `VssStore` would keep `wallet.sqlite`
and `rusqlite` in the daemon. It would also duplicate migrations, backup
boundaries and tests.

**Rejected: the system's SQLite.** Carried from spec 01 (`7740303`). Host SQLite
sits outside `Cargo.lock` and supply-chain audit. `storage-sqlite` bundles
SQLite via LDK Node's `storage-sqlite-bundled` (Evidence).

**Rejected: requiring multi-key transactions in the `KVStore` contract.**
Neither `KVStore` nor `FilesystemStoreV2` exposes multi-key transactions
(Evidence). Single-key `KVStore` is the portable baseline, and every crash-safe
transition (including `open_invoices` beside `invoices`) holds without backend
batching.

**Rejected: scanning every historical invoice on start, or every LDK payment on
an invoice read.** Reading all `invoices` on start, or scanning all pages of
`Node::list_payments` on `GET /invoices/{payment_hash}`, costs O(total history)
reads. Tender keeps active deadlines in `open_invoices`, and LDK Node gets an
authoritative O(1) `inbound_payments_by_hash` index. Together they keep startup
O(open invoices), and every invoice read and expiry check O(1).

**Rejected: manual claim (`manually_handle_unknown_bolt11_payments` +
`claim_for_id`).** There are four reasons:

- `claim_for_id` and `fail_for_id` look up `payment_id` in `payment_store` and
  then act on `ChannelManager` by `payment_hash` only. A stale replay of a
  timed-out attempt can therefore claim or fail a later retry on the same hash
  (Evidence).
- Resolving a stuck `Claiming` record still requires the same authoritative LDK
  check anyway, because `claim_funds` returns `()` and `HTLCHandlingFailed`
  leaves `payment_store` `Pending`.
- `receive_via_jit_channel_with_offer` does not take a caller `payment_hash`.
- Inbound claims (plus LSPS2 zero-conf funding transaction broadcast, Evidence)
  become gated on Tender's event loop running continuously.

**Rejected: multiple top-level primary namespaces, or the empty primary
namespace.** One primary namespace, `tender`, follows `KVStore`'s guidance
(Evidence), minimizes the collision surface with upstream LDK, and groups wallet
keys cleanly in `MigratableKVStore::list_all_keys`.

**Rejected: migrating existing `wallet.sqlite` or `fs_store/` data.** Only
regtest and signet data dirs exist (spec 00). A migrator would keep `rusqlite`
in `tender-node` only for test-network records. Existing `wallet.sqlite` files
are ignored, following the no-migration precedent that `7740303` set for earlier
test-network records. `store.mode` binding and `StartError::LegacyStore` prevent
silently opening an empty store beside existing state, which would trigger an
LSP force-close (spec 02).

## Behavior

### Choosing a store

- `tender-node` does not compile any store unconditionally. Cargo features
  forward LDK Node's store features: `storage-sqlite` (default, bundled via
  `storage-sqlite-bundled`) and `storage-vss`.
- `Wallet::start_with_store` takes two arguments:
  - an owned, move-only `S: PaginatedKVStore + Send + Sync + 'static`. It is one
    exclusive session, never a cloned `Arc` shared across starts.
  - an explicit `LogSink` (`Facade`, `Custom(Arc<dyn LogWriter>)`, or `File {
    path, max_level }`).

  It wraps `S` internally once for LDK Node and `tender`. It never falls back to
  `<storage_dir_path>/ldk_node.log` (Evidence), and it does not take or open any
  data dir, lock file or SQLite database.
- `Wallet::start` (behind `storage-sqlite`, default) takes the `DataDir`
  alongside `Settings` and opens `SqliteStore` in `<data_dir>/<network>/` (spec
  01, The data dir):
  - it enforces mode `0700` on `<data_dir>/<network>/`, acquires `wallet.lock`,
    and checks `store.mode` before it opens any store file;
  - it refuses with `StartError::LegacyStore` (naming both paths and telling the
    user to move `fs_store/` aside) if `fs_store/` exists without
    `ldk_node_data.sqlite`;
  - it then does these steps in order:
    1. writes `store.mode` (`sqlite`, `initializing`) when absent;
    2. tightens `ldk_node_data.sqlite` and any `-journal`, `-wal` or `-shm`
       sidecars to mode `0600` (`StartError::NodeStoreMode`);
    3. opens `SqliteStore`;
    4. checks or initializes `tender / "" / schema_version`;
    5. promotes `store.mode` to `ready`;
  - it defaults the log sink to `<data_dir>/<network>/ldk_node.log`.
- **SQLite durability pragmas.** `SqliteStore` (LDK Node fork) sets `PRAGMA
  journal_mode = WAL` and `PRAGMA synchronous = FULL` on open and reads back
  both effective pragmas. It refuses to open if the effective `journal_mode` is
  not `wal` or the effective `synchronous` is below `FULL` (`2`).
- **Lazy removals on SQLite** (LDK Node fork). A `lazy: true` removal joins a
  queue, and a background task deletes all waiting removals in one transaction.
  A batch that fails is rolled back, logged and dropped. Removals still waiting
  when the store is dropped or the process ends are lost. Losing them leaves
  stale keys behind and costs space (Evidence).
- **The data dir is on a local disk.** SQLite does not support `WAL` over a
  network filesystem, and its locking over NFS is unreliable (Failure Modes,
  Evidence).
- **Daemon options.** `tenderd` selects SQLite (default) or VSS via flags or
  environment variables (`--vss-url`, `--init-vss`, `--vss-lease-policy`,
  `--force-takeover <epoch>` in spec 05; `--reset-freshness-cell` in spec 06).
- **Local store binding (`store.mode`) and cross-backend serialization.** Every
  data-dir start (`Wallet::start`, and `tenderd` with VSS) first acquires
  `<data_dir>/<network>/wallet.lock`, which serializes SQLite and VSS starts on
  that directory. Under that lock, `store.mode` holds the state (`initializing`
  or `ready`) and the backend identity (`sqlite`, or `vss` with canonical URL
  and derived `store_id`). It has mode `0600` and is written atomically via temp
  file, `sync_all`, rename and dir sync. These rules apply:
  - if `store.mode` disagrees with the configured backend, VSS URL or
    `store_id`, start is refused naming both;
  - if `store.mode` is `ready` for `sqlite` and `ldk_node_data.sqlite` or its
    `tender / "" / schema_version` is missing, start is refused without
    recreating an empty store;
  - if `store.mode` is `initializing` for the matching backend, startup resumes
    initialization and promotes `store.mode` to `ready` once
    `vss_schema_version` (on VSS) and `tender / "" / schema_version` are
    durable;
  - if `store.mode` is absent and VSS is configured while `ldk_node_data.sqlite`
    or `fs_store/` exists, start is refused naming the existing local store;
  - on a first VSS start with `store.mode` absent, `store.mode` (`vss`,
    `initializing`) is written only after `AcquireLease` succeeds (spec 05). A
    mistyped URL or refused lease therefore leaves `store.mode` absent and
    releases `wallet.lock`.
- **Local backups.** For SQLite (`WAL` + `FULL`), a consistent backup does one
  of these:
  - copies `ldk_node_data.sqlite`, only after a clean stop with no `-wal` or
    `-journal` file present;
  - uses SQLite's Online Backup API or `VACUUM INTO`.

  Never copy `ldk_node_data.sqlite` while the node runs or while a `-wal` file
  exists. Restoring any historical backup over an active channel is forbidden
  unless it is verified to be the exact latest persisted state (spec 06).

### Key layout and schema versioning

- Every wallet record lives under primary namespace `tender`, conforms to
  `KVSTORE_NAMESPACE_KEY_ALPHABET` (max 120 bytes; Evidence), and has a leading
  1-byte format version. Each namespace has its own:

  | Secondary namespace | Key | Value | Lifetime |
  |---|---|---|---|
  | `""` | `schema_version` | Version byte (`1`), schema version integer (`5`), canonical network name | Permanent |
  | `""` | `migration` | Version byte (`1`), `from_version` and `to_version` integers | Present only while migrating |
  | `activity` | `<activity_id>` (`ab_`, `cc_`, `lr_`, `ls_`, `od_`, `os_`, `si_`, or `un_` followed by fixed-width lowercase hex) | Version byte (`1`), 1-byte kind tag (`0..=7`), 8-byte big-endian Unix timestamp (seconds), 1-byte finalized flag (`0` or `1`), and kind-specific big-endian binary payload (1-byte `0`/`1` option/bool tags, 8-byte big-endian UTF-8 lengths) | Folded into `checkpoint` once finalized (or failed for `ls_` sends) beyond cap |
  | `activity_meta` | `checkpoint` | Version byte (`1`), optional 16-byte big-endian signed `opening_balance`, 16-byte big-endian signed `checkpoint_balance`, 8-byte big-endian `checkpoint_count`, 8-byte big-endian `updated_at_secs`, 8-byte big-endian `pending_delete` count followed by each entry's 8-byte big-endian key byte length, `<activity_id>` UTF-8 key, and 16-byte big-endian signed folded delta | Permanent once written |
  | `activity_meta` | `close_txs_<channel_id_hex>` (64 lowercase hex) | Version byte (`1`), optional 32-byte raw closing `txid`, optional 4-byte big-endian `settled_at_height`, 8-byte big-endian confirmed tx count followed by each entry's 32-byte raw `txid`, 16-byte big-endian signed claimed msat, optional 8-byte big-endian fee msat, and 1-byte `is_coop_close` flag | Removed when `cc_<channel_id>` is folded into `checkpoint` |
  | `invoices` | `<payment_hash_hex>` (64 lowercase hex) | Version byte (`1`), 8-byte big-endian BOLT11 byte length, BOLT11 UTF-8 text, 1-byte failure tag (`0` absent, `1` present), optional UTF-8 latest failed-back reason (reason code, plus withheld and quoted msat for `lsp_overcharged`; spec 01, The API) | Permanent |
  | `open_invoices` | `<payment_hash_hex>` (64 lowercase hex) | Version byte (`2` for an invoice the wallet bought capacity for, else `1`), 8-byte big-endian Unix timestamp (seconds) of expiry deadline (`expires_at + 4 h`, spec 01) | Removed when paid or expired |
  | `sends` | `<payment_hash_hex>` (64 lowercase hex) | Version byte (`1`), latest send failure reason code, written only for a send whose failed record older code wrote (spec 01, Invoices and sends) | Removed on retry |
  | `splice_ins` | `<user_splice_id_hex>` (32 lowercase hex) | Version byte (`1`), 8-byte big-endian fee rate in sat/kWu (`>= 253`), 1-byte contribution tag (`0` absent, `1` present followed by 8-byte big-endian added satoshis and 8-byte big-endian estimated fee satoshis), 1-byte state tag (`0` negotiating, `1` signed followed by 32-byte raw txid) (spec 03, Records and restarts) | Removed once locked or failed |
  | `onchain_payments` | `<id_hex>` (64 lowercase hex) | Version byte (`3`; versions `1` and `2` remain readable on upgrade with empty bump metadata, and `1` with `next_direct_version = 0`), then with every count/amount/rate integer 8-byte big-endian and every option a 1-byte tag (`0` absent, `1` present): the immutable request (address byte length and UTF-8 text; optional amount in msat, absent for `all`; optional named fee rate in sat/vB, followed if present by 1-byte `below_estimate`), the attempt (estimate in sat/kWu, `>= 253`; 1-byte kind: `1` a splice-out followed by its 16-byte big-endian `user_splice_id`, or `2` a direct send followed by its 4-byte big-endian `version`; optional built amount and fee in satoshis), in versions `2` and `3` a 4-byte big-endian `next_direct_version` (strictly greater than `version` when kind is `2`), the number of splice-out attempts that retries replaced and the 16-byte `user_splice_id` of each, oldest first, 1-byte state (`0` negotiating; `1` failed before signing, followed by the UTF-8 reason code; `2` signed, followed by the number of signed versions, at least 1, and each version, those of one funding oldest first (spec 03, Records and restarts): 32-byte raw txid, optional fee in satoshis and rate in sat/kWu, absent if LDK no longer listed the round when it was recorded, and in version `3` the number of `bump_splices` and the 16-byte `user_splice_id` of each, optional 4-byte `pending_direct_bump`, and optional 4-byte `latest_direct_bump`). The attempt's rate is the named one, else the estimate | Permanent (idempotency ledger) |

- At start, under exclusive store ownership and before `Node::start`, startup
  reads `tender / "" / migration` and `tender / "" / schema_version`:
  - if `migration` is undecodable, or `migration.to_version > KNOWN`, refuse
    start naming the marker and versions;
  - if `schema_version` is present:
    - refuse if it is undecodable, names the wrong network, or has `found >
      KNOWN`;
    - otherwise, finish any in-progress `migration(from, to)` (`to <= KNOWN`)
      idempotently (checking each record's version byte), write
      `schema_version(to, network)`, and remove `migration`;
    - then advance sequentially one version at a time: write `migration(current,
      next)` before mutating records, transform idempotently, write
      `schema_version(next, network)`, and remove `migration`. Adding an empty
      secondary namespace writes only `schema_version`;
  - if `schema_version` is missing:
    - if `migration` or any known secondary namespace under `tender` is
      non-empty, refuse start naming the unexpected data;
    - **detectable `tender`-wipe guard**: if `store.mode` is `ready` or any LDK
      Node namespace (`manager`, `bdk_wallet`, `payments`, etc.) is non-empty,
      refuse start (`TenderNamespaceMissing`) rather than create an empty
      `tender` namespace. Resuming requires an explicit recovery action that
      acknowledges loss of the `onchain_payments` idempotency ledger (spec 03,
      Failure Modes). A crash after `vss_schema_version` on first init, while
      `store.mode` is `initializing` and no LDK state exists, resumes cleanly.
      `MissingInitializedState` (spec 05) catches wiped VSS keys on an
      initialized store earlier;
    - otherwise the store is genuinely fresh: write `tender / "" /
      schema_version` (`5`, `network`).
- A wallet record is undecodable if it has version byte `0`, malformed bytes,
  trailing bytes, or a version byte greater than known. Reading that resource
  answers `500` naming the record and version. A collection read carries that
  `500` in the entry's `problem` and serves the rest of the page. Startup repair
  and event handling never overwrite or delete the record.
  - In `tender / activity`, passing over a corrupt row also marks
    `corrupt_rows_present`, so reconciliation suspends instead of booking
    spurious drift.
  - A corrupt or `InvalidData` `tender / activity_meta / checkpoint` is never
    overwritten. Activity row writes pass over checkpoint updates and mark
    `corrupt_rows_present`. That keeps reconciliation and checkpointing
    suspended and keeps the event loop alive for payments. Checkpoint and resume
    operations fail with `CorruptMeta`, and paginated reads fail the page with
    `CorruptMeta`.
  - Keys in `tender / invoices` are never removed.
- `schema_version` moves when an older build would act wrongly on the store. A
  record's version byte covers the other changes. A change that an older build
  can pass over, at a cost named in Failure Modes, raises that namespace's
  version and leaves `schema_version`, so the older build still opens the store.
- Schema 2 adds `onchain_payments`. A build on schema 1 would act wrongly on a
  store that holds a send: it acknowledges the send's `SpliceNegotiated` without
  recording it. Once that splice locks, LDK no longer lists it, so the next
  newer build would mark a paid send `interrupted`, and a retry would pay it
  again. The step from 1 to 2 changes no record, so it writes only
  `schema_version`.
- Schema 3 adds version `2` `onchain_payments` records that carry direct-send
  attempts (`kind = 2`, 4-byte `version`) and `next_direct_version`. A build on
  schema 2 cannot decode a version `2` record and passes over it, acknowledging
  events without updating it. Existing version `1` records remain readable as
  splice-out attempts with `next_direct_version = 0`, so the step from 2 to 3
  changes no record and writes only `schema_version`.
- Schema 4 adds version `3` `onchain_payments` records that carry bump metadata
  (`bump_splices`, `pending_direct_bump`, and `latest_direct_bump`) inside the
  `signed` variant, so `negotiating` and `failed` cannot represent bump state. A
  build on schema 3 cannot decode a version `3` record and passes over it,
  acknowledging events without updating it. Existing version `1` and `2` records
  remain readable with empty bump metadata, so the step from 3 to 4 changes no
  record and writes only `schema_version`.
- Schema 5 adds `tender / activity` and `tender / activity_meta` for the unified
  activity feed and its two-phase checkpoint state. A build on schema 4 would
  ignore activity writes and acknowledge events without updating the feed or
  checkpoint, which leaves history out of sync. Upgrading from 4 to 5 changes no
  existing record and writes only `schema_version`. Both new namespaces start
  empty with `opening_balance` unset, so the first settled snapshot records the
  baseline.
- A change to the format of an `onchain_payments` record moves `schema_version`
  too, for the same reason: an older build passes over a record it cannot read,
  and acknowledges that send's events without recording them. A new failure
  reason code is such a change, because an older build cannot decode it.
- Leftover `wallet.sqlite` files are neither read nor migrated.

### Atomicity, startup repair and crash recovery

- Every mutation to `sends`, `splice_ins`, `onchain_payments`, or an invoice's
  failure reason is a single atomic `KVStore::write` or `KVStore::remove`.
  Persistence before LDK calls, per-`id` serialization, and direct-send and
  splice-out state transitions follow spec 03, Records and restarts.
- **Creating an invoice.** Write `open_invoices/<h>` first, then `invoices/<h>`.
  Return the invoice only after the `invoices/<h>` write succeeds. A crash
  between them leaves an orphan `open_invoices/<h>`, which startup repair
  removes on an authoritative `NotFound` from `invoices/<h>`. A crash after both
  leaves an unseen open invoice that expires normally.
- **Recording a received payment.** On `PaymentReceived`, update `invoices/<h>`
  (clearing failure) first, then remove `open_invoices/<h>`. Startup repair
  heals a crash between them via `Node::inbound_payment_by_hash`.
- **Expiring open invoices (three-phase batch).** For `due` invoices past their
  deadline:
  1. **Read-only evaluation.** For each `payment_hash` in `due`, read
     `invoices/<h>`, query `Node::inbound_payment_by_hash(&payment_hash)`
     (serialized with `PaymentClaimed`, with no `list_payments` scan), and use
     the wall clock to classify the invoice:
     - `Claimed`: remove `open_invoices/<h>` in Phase 2 and emit nothing.
     - `Missing` (authoritative `NotFound` on `invoices/<h>`): remove
       `open_invoices/<h>` in Phase 2 and emit nothing.
     - `Expired` (authoritative `None` and `now > deadline`): remove
       `open_invoices/<h>` in Phase 2 and emit `InvoiceExpired` in Phase 3.
     - `Open(deadline)`: the lookup returned either `None` with the clock
       stepped back (`now <= deadline`), or `ClaimInProgress`, which re-arms at
       `max(deadline, now + WAKE_CAP)`. Keep `open_invoices/<h>` and re-add
       `deadline` to memory in Phase 3. This way every decodable `open_invoices`
       entry stays in the in-memory deadline set while the node runs, and it
       still expires if a claim later fails back.
     - `Skip` (undecodable `invoices/<h>`): keep `open_invoices/<h>` untouched.

     On any read or lookup error, remove zero keys, emit zero `InvoiceExpired`,
     and stop the event loop with `Unhandled::Expiry` naming the unresolved
     `payment_hashes`. On a task join failure, stop it with
     `Unhandled::ExpiryUnfinished` naming the full `due` slice.
  2. **Index removal.** Remove `open_invoices/<h>` only for `Claimed`, `Missing`
     and `Expired`. On a removal error in the middle of the batch, stop
     immediately with `Unhandled::Expiry` naming the unresolved `payment_hashes`
     (`/events` `503`) and emit zero `InvoiceExpired`.
  3. **Event emission.** Once all Phase 2 removals succeed, emit
     `InvoiceExpired` for each `Expired` item and re-add `Open(deadline)` items
     to memory.

  After an error or crash in the middle of Phase 2:
  - `Claimed` and `Expired` items that were already removed still read `paid` or
    `expired` from the permanent `invoices/<h>` and `inbound_payment_by_hash`;
  - the next startup repair (below) re-evaluates the remaining entries;
  - live `/events` clients re-read state when the stream ends (spec 01, Invoices
    and sends).
- **Exclusive startup repair.** These steps complete before `Wallet::start` or
  `Wallet::start_with_store` returns a live `Wallet`: schema check and
  migration, replay of queued LDK events, `open_invoices` repair and deadline
  load, and `splice_ins` and `onchain_payments` reconciliation. On every
  startup, `open_invoices` repair lists only `tender / open_invoices`, reads
  only the referenced `tender / invoices/<h>` keys (it never scans all
  historical `invoices` or rebuilds a cache via `list_payments`), and queries
  `Node::inbound_payment_by_hash`:
  - remove `open_invoices/<h>` (with no event raised, spec 01) only on an
    authoritative `ErrorKind::NotFound` from `invoices/<h>`, on `Claimed`, or on
    an authoritative `None` with `now > deadline`;
  - retain `open_invoices/<h>` untouched in these cases:
    - `invoices/<h>` fails to decode (repair passes over it so reads report
      `500`);
    - `inbound_payment_by_hash` reports `ClaimInProgress` (repair requeues its
      `deadline` into the in-memory deadline set, so expiry stays tracked if the
      claim fails back);
    - the invoice is unclaimed with `now <= deadline` (repair requeues its
      `deadline` into the in-memory deadline set);
  - on any backend or transport error, fail startup rather than drop index
    entries.
- **Durable event acknowledgement.** `EventQueue` (LDK Node fork) serializes
  `add_event` and `event_handled` under one async lock across `read/encode ->
  persist_queue -> publish to memory`. A failure before commit replays on
  restart. If a reply is lost after a remote commit, the event may already be
  acknowledged. Tender persists its own record before it calls `event_handled`,
  and keeps every event handler idempotent on replay.
- **Two-phase activity checkpointing.** Pruning of `tender / activity` runs only
  after `event_handled` returns. It is serialized with upserts and
  reconciliation under one writer lock, and it never folds `Pending` entries or
  refuses writes.
  1. **Phase 1.** Write `tender / activity_meta / checkpoint` with the updated
     `checkpoint_balance`, `checkpoint_count`, and a non-empty `pending_delete`
     that maps each folded key to its signed delta. Immediately after Phase 1
     succeeds, subtract the batch's delta from the in-memory `settled_sum` and
     remove those keys from the in-memory index, so a failed Phase 2 delete
     never double-counts in memory.
  2. **Phase 2.** Delete each key in `pending_delete` non-lazily from `tender /
     activity`, then write `checkpoint` with an empty `pending_delete`.

  If a crash or I/O failure interrupts Phase 2, the next startup or checkpoint
  step deletes any remaining keys in `pending_delete` and clears
  `pending_delete` without re-adding `checkpoint_balance`.

  A live upsert can reuse a key still listed in `pending_delete` (for example, a
  retried `ls_` send or a late sweep updating a `cc_` close):
  - If the old row is still present on disk, the upsert reverses that key's
    folded delta and count in `checkpoint` and persists the updated `checkpoint`
    before it writes the reused row.
  - If Phase 2 already deleted the old row on disk, the upsert removes the key
    from `pending_delete` without reversing `checkpoint_balance` or
    `checkpoint_count`, and persists the updated `checkpoint` before it writes
    the new row.

  In either case it then inserts the new row's full delta into the in-memory
  index. Any error or cancellation while writing `checkpoint` invalidates the
  cached `checkpoint` and resets the in-memory index to rescan from the store.
- **Background activity index build.** Startup reads only `tender /
  activity_meta / checkpoint` and does not block on a scan of `tender /
  activity`. A background task pages `tender / activity` with at most 8
  concurrent reads to build the in-memory `ActivityIndex`, while live upserts
  buffer in `pending_updates` keyed by `ActivityId`. When the scan completes,
  the task:
  - merges `pending_updates` by key (replacing any scanned value for that key
    rather than adding its delta twice);
  - skips keys still in `pending_delete`;
  - propagates `corrupt_rows_present` if any row failed to decode;
  - marks the index ready.

  On a transient KV I/O error, the index stays unready and keeps its buffered
  updates, so a later retry completes it.

### Queries and pagination

- **Inbound payment-hash index and pre-`claim_funds` barrier** (LDK Node fork).
  LDK Node persists `inbound_payments_by_hash / <payment_hash_hex> -> 32-byte
  PaymentId` in its `KVStore`. The index is restored before startup reads and
  repair, and is serialized with `Node::inbound_payment_by_hash` under a claim
  lock:
  - inside `LdkEvent::PaymentClaimable`, rejected payments (invalid TLV,
    outbound collision, overcharge, unknown preimage) fail backwards without
    writing the index, so the invoice stays `open` and retryable. Once checks
    pass, and immediately before `channel_manager.claim_funds(preimage)`, LDK
    Node durably writes `inbound_payments_by_hash / <payment_hash_hex> ->
    payment_id`. If that write fails, it returns `Err(ReplayEvent())` without
    calling `claim_funds`. `LdkEvent::PaymentClaimed` also ensures the index key
    exists before it marks `payments / <payment_id>` as `Succeeded`.
  - **Qualifying `Claimed` predicate**: `PaymentKind::Bolt11 { hash, .. }` with
    `hash == payment_hash`, `PaymentDirection::Inbound`, and
    `PaymentStatus::Succeeded` (never `Outbound`, `Pending`, `Failed`, or
    non-Bolt11).
  - **`Node::inbound_payment_by_hash(&payment_hash)` outcomes** (fail closed on
    uncertainty, with no `list_payments` fallback scan):
    - `Claimed { details: PaymentDetails }`: an index entry or the legacy O(1)
      `PaymentId(payment_hash.0)` probe matches the qualifying predicate. The
      invoice reads `paid`.
    - `ClaimInProgress { payment_id: Option<PaymentId> }`: `payments /
      <payment_id>` has not yet reached qualifying `Succeeded`, and either the
      durable barrier exists (with `Some(payment_id)`) or a pending inbound HTLC
      or claim arrived in `ChannelManager` before a barrier was written
      (`None`). `GET /invoices/{payment_hash}` answers `503` (never `expired`),
      and expiry and repair defer until `PaymentClaimed` completes. A crash
      between the barrier write and `ChannelManager` progress, or an attempt-A
      timeout followed by an attempt-B retry on the same hash, can leave the
      barrier behind. In those cases, expiry and repair defer until
      `ChannelManager`
      authoritatively reconciles current attempts and proves that no pending
      inbound HTLC or queued `PaymentClaimed` remains and that `payments /
      <payment_id>` is not `Succeeded`.
    - `None`: there is no barrier and no pending LDK claim, and the legacy probe
      is absent or non-qualifying. This is an authoritative unclaimed miss.
  - **`GET /invoices` (`Wallet::invoices`)** asks for a page's hashes in one
    `Node::inbound_payments_by_hash` call, made only if the page holds a
    readable invoice record. The same outcomes apply to each entry, except:
    - the call is read-only: a barrier with no pending claim behind it is left
      in place, for a single lookup or startup repair to remove;
    - a payment record or index entry that it cannot decrypt or decode
      (`CorruptPaymentRecord`) is that entry's problem only, and the other
      entries are served;
    - a store failure fails the whole page, as does an answer that is not one
      item for each hash asked, in order;
    - the entries are not a point-in-time snapshot.
  - Stores that predate the index run a one-time version-guarded backfill that
    indexes only qualifying `Claimed` records. Ordinary startups never scan
    `list_payments`.
- **Point lookups**:
  - `GET /invoices/{payment_hash}`: one `KVStore::read` of `tender / invoices /
    <payment_hash_hex>` and one O(1)
    `Node::inbound_payment_by_hash(&payment_hash)`;
  - `GET /payments/{payment_hash}`: one O(1)
    `Node::payment_record(&PaymentId(payment_hash.0))`, which holds the send's
    amount and why its latest attempt failed. Only for a failed record that
    older code wrote, it also does one `KVStore::read` of `tender / sends /
    <payment_hash_hex>`;
  - `GET /onchain-payments/{id}`: one `KVStore::read` of `tender /
    onchain_payments / <id_hex>`, plus one of these:
    - for a splice-out with a single attempt, one local `splice_out_rounds` call
      (N + 1 local calls when a send has N > 1 attempts after retries);
    - for a direct send, one `prepared_onchain_txs` read while a direct
      attempt's `built` is unset, plus O(versions) local BDK `tx_status`.
- **Startup scans and collection paging**:
  - open-invoice deadlines list only `tender / open_invoices`, read only the
    referenced `tender / invoices/<h>` keys, and query O(1)
    `Node::inbound_payment_by_hash` (with no `all_invoices` bulk load and no
    `list_payments` rebuild);
  - active splice-ins list `tender / splice_ins`;
  - sends on chain stream `tender / onchain_payments` page by page via
    `PaginatedKVStore::list_paginated`:
    - The start reads every record once and asks LDK Node about the rounds of
      each. It keeps in memory only the ids of the open sends, and of the
      attempts that LDK reported ended and still calls pending (spec 03, Records
      and restarts).
    - A change in the status of a splice-out's transaction reads each open send
      once, and no other send. It queries the send's local rounds: 1 call for a
      single attempt, N + 1 for N > 1 attempts. The change comes when LDK Node
      starts to follow the transaction, at most once per block for its first 6
      confirmations, and at a competing spend's first and sixth.
    - `SpliceNegotiated` and `SpliceNegotiationFailed` read records newest first
      up to the send they belong to, and all of them if they belong to none, as
      a splice-in's do.

    The start and these two events have no bound but the number of sends. This
    is accepted because sends on chain are few, and an index would be a second
    record to keep in step;
  - collection endpoints page newest-first directly over
    `PaginatedKVStore::list_paginated` using its opaque `PageToken` (creation
    order stays stable across updates, Evidence). `tender / activity` serves
    pages immediately, before the background index scan finishes. It skips keys
    that are listed in `pending_delete` or already removed by concurrent Phase 2
    pruning. It surfaces corrupt or unreadable rows as entry-level problems
    without failing valid neighbors. It attaches `checkpoint` summary metadata
    on the final page only.

### Local single-instance lock

- Before opening a local store in `<data_dir>/<network>/`, the local store
  adapter takes a non-blocking exclusive OS file lock (`File::try_lock` /
  `flock(LOCK_EX | LOCK_NB)`) on `wallet.lock`.
- The lock and every store under it go through one path. Before the lock, a
  relative data dir is resolved against the working directory once, and the
  network's directory is canonicalized once. So neither a later change of
  working directory nor a link retargeted on the path puts another directory's
  store under this lock. A path that is not UTF-8 is refused, because LDK Node
  takes its storage dir as a string: the absolute path is refused before
  anything is created, and the canonical path is refused before the lock.
- Tender never removes `wallet.lock`. While the wallet runs, the host must not
  unlink or replace it, must not rename or replace any component of the
  canonical path, and must open the database only under this lock.
- A locked directory refuses start before reading wallet records or node state,
  naming `wallet.lock`. A start that fails before it opens the store releases
  the lock. Once the store is opened, the lock stays held until process exit,
  because `SqliteStore`'s `StoreRuntime::Drop` calls `shutdown_background`
  rather than draining blocking writes (Evidence). A killed process releases the
  lock when the OS closes its descriptors.
- `Wallet::start_with_store` never touches `wallet.lock` or calls
  `File::try_lock` (which returns `Unsupported` on targets such as `espidf`,
  Evidence). Spec 05 specifies remote VSS single-instance enforcement.

### Contract for a host's own `KVStore`

A host that passes a custom `PaginatedKVStore` to `Wallet::start_with_store`
must uphold:

1. **Exclusive writer session.** Each owned handle is one exclusive session
   (never cloned across two concurrent starts) that enforces at most one valid
   writer at the store by fencing stale writes and deletes. To also stop a second
   process from taking over a running instance, every client sharing the
   store must opt into `DeviceId` or `Strict` (spec 05 for VSS).
2. **Durability on return.** `KVStore::write` and non-lazy `KVStore::remove`
   survive crash or power loss on `Ok(())`. `lazy: true` removals may finish
   later or be lost.
3. **Atomic single-key replacement.** A crash during `write` leaves the complete
   old value or the complete new value, never torn bytes.
4. **Per-key linear order and read-after-write consistency.** `write` and
   `remove` on one key take effect in synchronous call order. Once `write` or
   `lazy: false` `remove` returns `Ok(())`, subsequent `read` and `list` calls
   observe it. A later `write` cancels or overwrites a pending `lazy: true`
   removal (Evidence).
   After a `write` or `remove` reports an error or is abandoned, the store's
   visible state equals its durable state before the next build reads it, so a
   reader then sees only what survives a crash. A fail-stop's recovery rests on
   this (spec 01, Failure Modes, which states what breaking it costs). On SQLite
   it is an assumption, not a proof (Evidence).
5. **Namespace isolation and valid alphabet.** Keys are scoped by `(primary,
   secondary, key)` over `KVSTORE_NAMESPACE_KEY_ALPHABET` (max 120 bytes). An
   empty `primary` implies an empty `secondary`. `tender` is isolated from LDK.
   Missing keys return `ErrorKind::NotFound`, and unknown namespaces list empty.
6. **Stable pagination across updates.** `list_paginated` returns at most 50
   keys per page, orders them newest-first by creation order, and keeps a key's
   position unchanged across value updates. Returned tokens remain valid across
   restarts and after any key is removed, including the key the token was made
   from. A token that the store cannot parse is refused with
   `ErrorKind::InvalidInput`. A stored value that cannot be decrypted or decoded
   returns `ErrorKind::InvalidData` (distinct from outages). `tender / invoices`
   keys are never removed.
7. **Confidentiality and integrity at rest.** Local files have mode `0600` in a
   `0700` dir. Remote stores encrypt both keys and values client-side with
   seed-derived authenticated encryption that binds each ciphertext to its key
   as AAD (as `VssStore` V1 does, refusing V0).
8. **Freshness (no silent rollback).** The store does not serve a snapshot of
   channel state older than the one last persisted. On stateless remote storage
   without a local `FreshnessCell`, this is a trust assumption on the server
   (spec 06; spec 00, What the defaults trust).

## Boundaries

This spec owns store selection and features, local data-dir binding
(`store.mode`), local single-instance locking (`wallet.lock`), SQLite
durability, the `tender` namespace layout, schema versioning, startup repair,
O(1) queries and pagination, and the custom `KVStore` contract.

It does not own:
- Remote VSS identity, authentication, server-side `lease_epoch` and handoff
  (spec 05).
- VSS conditional versioning, `vss_freshness_manifest`, and optional
  `FreshnessCell` rollback detection (spec 06).
- Domain record contents and state machines (spec 01 for invoices/send
  failures; spec 03 for `splice_ins`/`onchain_payments` and direct-send
  operation IDs).
- Mnemonic storage and seed-only recovery (spec 02).
- Daemon directory layout `<data_dir>/<network>/` (spec 01, The data dir).

LDK Node, `rust-lightning` and `lightning-liquidity` own their KV namespaces;
Tender owns `tender`. Every pin update rechecks their primary namespaces to
confirm that `tender` remains unused. The files to check are `src/io/mod.rs`,
LDK Node's `src/payment/reservation.rs` and `src/payment/tombstone.rs`,
`lightning/src/util/persist.rs`, and `lightning-liquidity/src/persist.rs`. The
wipe guard lists every one of those namespaces.

LDK Node fork patches required by this spec (each offered upstream):
- **`SqliteStore`**:
  - set `PRAGMA journal_mode = WAL` and `PRAGMA synchronous = FULL`, verify the
    effective pragmas on open, and refuse incompatible settings;
  - delete lazy removals in one background transaction.
- **`EventQueue`**: serialize `add_event` and `event_handled` under one async
  lock across `read/encode -> persist_queue -> publish to memory`.
- **`PaymentStore` / `Node`**: a durable `inbound_payments_by_hash` index and
  pre-`claim_funds` barrier in `KVStore`, with these properties:
  - written immediately before `claim_funds` on an accepted `PaymentClaimable`,
    never on rejected payments, and ensured in `PaymentClaimed`;
  - restored before startup reads and repair;
  - exposed via `Node::inbound_payment_by_hash` (single lookup serialized with
    claim processing) and `Node::inbound_payments_by_hash` (read-only batched
    lookup with per-entry corruption isolation);
  - returns `Claimed` (qualifying inbound Bolt11 `Succeeded` only),
    `ClaimInProgress`, or `None`;
  - has a one-time version-guarded backfill for stores that predate the index.

## Failure Modes

| Failure | What the user sees | Who holds the funds |
|---|---|---|
| Local data dir holds `fs_store/` without `ldk_node_data.sqlite` on `Wallet::start` | Start refused (`StartError::LegacyStore` naming both paths and telling the user to move `fs_store/` aside) | Unaffected; nothing moved |
| Local data dir created before `store.mode` existed (holds `ldk_node_data.sqlite` with LDK state and no `tender` namespace) | Start refused (`TenderNamespaceMissing`) with no in-place adoption or recovery action; close its channel, then recreate the data dir | The wallet's, on chain once the channel closes; a channel left open when the dir is deleted returns to the wallet only after the LSP force-closes it |
| Configured backend or VSS endpoint disagrees with `store.mode`, `store.mode` is `ready` for SQLite with `ldk_node_data.sqlite` missing, or VSS starts on a dir holding local SQLite or `fs_store/` | Start refused naming mismatch or missing/existing store; nothing recreated or overwritten | Unaffected; nothing moved |
| SQLite effective `journal_mode` is not `wal` or effective `synchronous` is below `FULL` | Start refused naming effective pragma values | Unaffected; nothing moved |
| Local store cannot be opened, or wallet schema migration fails | Start refused naming store and cause; nothing recreated | Unaffected; nothing moved |
| Store holds newer `schema_version`, `migration` with `to_version > KNOWN`, cross-network `schema_version`, or orphan `tender` keys with no `schema_version` | Start refused naming versions, network or marker | Unaffected; nothing moved |
| Second local daemon starts on the same data dir and network | Refused before opening store, naming `wallet.lock` | Unaffected; nothing moved |
| Local data dir is on a network filesystem (NFS) | `WAL` fails closed where shared memory is unsupported; `flock` is emulated with `fcntl` locks, and SQLite locking over NFS is unreliable (Evidence) | At risk if a host bypasses WAL and runs two instances or corrupts SQLite on NFS |
| Another program (not Tender) runs LDK Node on a local data dir while Tender does | Nothing refuses it until `SqliteStore` and `FilesystemStoreV2` take the lock upstream (Open Questions) | At risk: two nodes overwrite each other's channel state (inference) |
| Local disk lost with no backup, mnemonic kept | Restore starts a fresh store; seed-only recovery applies (spec 02, Failure Modes) | On-chain: wallet's. Channel balance: awaits LSP force-close and static `to_remote` sweep. Pending HTLCs: not wallet's |
| Crash between writing `open_invoices/<h>` and `invoices/<h>`, or between updating `invoices/<h>` and removing `open_invoices/<h>` | Nothing visible; exclusive startup repair heals before requests are served | Unaffected |
| Crash after both `open_invoices/<h>` and `invoices/<h>` succeed before create response reaches caller | Invoice sits open with no caller holding its string and expires normally | Unaffected; nothing moved |
| Daemon is killed, or quit with a second signal while starting or stopping | Next start resumes from what LDK Node last persisted (`ChannelManager` written before the `ChannelMonitor`s it changed, Evidence); on VSS, follow spec 05 lease recovery | Unaffected |
| `tender` namespace wiped while LDK state or a `ready` marker remains | Refused at start (`TenderNamespaceMissing`, releasing VSS lease cleanly per spec 05), blocking on-chain send retries until explicit recovery acknowledges ledger loss. Residual undetectable loss: selective deletion of individual `onchain_payments/<id>` keys while `schema_version` remains, or full store wipe + seed-only restore | Stopped while refused (subject to spec 01's `to_self_delay`). Once resumed, custody unaffected; **payment-safety failure**: reusing a prior `id` after `onchain_payments` loss risks duplicate on-chain sends (spec 03) |
| Shared store backend fails while running (disk full, I/O error, VSS down) | Both Tender and LDK persistence fail; LDK panics on unrecoverable persistence failure (Evidence); on VSS, transient outages without unrecoverable persistence failure are ridden out (spec 05) | Unaffected while stopped, within `to_self_delay` |
| A payment-store call on a send's path, or a write of the wallet's lock records (spec 03), has an unknown outcome (a write that returned an error or was abandoned) | The node fail-stops: every send answers `503 fail-stopped`, the node stops itself, receiving included, and `tenderd` exits 74 without draining, so every connection drops without a response (spec 01). A known limitation: one storage error stops the whole node until a restart. There is no sends-only mode, and the only recovery is the restart, which the deployment runs. A persistent fault, such as a full disk or a read-only filesystem, crash-loops the node until the operator fixes the store; the first exit is 74, a later one can fail earlier with 1 on Tender's own writes or 101 on the file logger. A backend that hangs hangs the call; LDK Node adds no deadline | As spec 01's fail-stop row. While it is down the node is offline like any stopped node: an inbound HTLC left unresolved near its expiry can make the LSP close the channel on chain, and a revoked commitment broadcast then goes unpunished if the outage outlasts `to_self_delay` |
| Event-loop write or `event_handled` persistence fails | Event loop stops and `/events` answers `503` naming record (spec 01). Serialized `EventQueue` replays pre-commit failures. After a lost remote reply following commit, the event may already be acked. Tender is safe under both via persist-before-ack and idempotent handlers | Unaffected (shared-backend row applies if backend is down) |
| Batch expiry check or `open_invoices/<h>` removal fails in event loop | Zero `InvoiceExpired` emitted and event loop stops (`/events` `503`). Evaluation or removal errors report `Unhandled::Expiry` naming the unresolved `payment_hashes`. Join failure reports `Unhandled::ExpiryUnfinished` naming the full `due` slice. Already-removed items still read `paid`/`expired`. Remaining entries re-evaluate on next startup repair (retaining corrupt, `ClaimInProgress`, and clock-rolled-back `Open`). Subscribers re-read on stream end (spec 01) | Unaffected (shared-backend row applies if backend is down) |
| Accepted inbound claim in flight (between pre-`claim_funds` barrier, `claim_funds`, `PaymentClaimed`/`ReplayEvent`, and `payments` update to `Succeeded`, including across restarts) | `Node::inbound_payment_by_hash` returns `ClaimInProgress`: `GET /invoices/{payment_hash}` answers `503` (never `expired`) and expiry/repair defer until `Succeeded` (or `ChannelManager` proves no HTLC/`PaymentClaimed` remains after a pre-`claim_funds` crash) | Unaffected; never flips `expired` to `paid` |
| Single wallet record has version `0`, malformed bytes, or unknown future version | Reading that resource answers `500` naming record and version; collection reads carry that `500` in that entry's `problem` while serving the rest of the page; startup repair leaves it untouched; start, event loop and `/balance` pass over it; `onchain_payments/<id>` retry/bump answer `500` (spec 01, spec 03) | Custody unaffected; open-invoice payments still claim |
| An older build opens a store holding `open_invoices` rows of version `2` | It passes them over: no `invoice_expired` for those invoices, and each row stays until its invoice is paid or a newer build expires it | Unaffected; payments to them still claim |
| A build on an older schema (`1`, `2`, `3` or `4`) opens a store a newer build has started on | Start refused naming both schema versions, whether or not the store holds a send on chain; there is no way back to the older build | Unaffected; nothing moved |
| Two-phase activity checkpoint interrupted after Phase 1 writes `pending_delete` | Next startup or checkpoint attempt deletes remaining `pending_delete` keys and clears `pending_delete` without re-adding `checkpoint_balance`; reusing a key before Phase 2 persists the unpended `checkpoint` before writing the row so resume preserves it | Unaffected; activity totals stay exact |
| Transient KV I/O failure during background activity index scan | Index remains unready and reconciliation/pruning stay suspended until a retry completes the scan; paginated activity reads continue serving directly from `tender / activity` | Unaffected |
| Send failure record cannot be removed before retry | Retry answers `500` naming record and is not sent (spec 01) | Unaffected; nothing moved |

## Constraints

- `tender-node` has no unconditional store dependency and does not depend on
  `rusqlite`.
- `storage-sqlite` uses bundled SQLite (`storage-sqlite-bundled`), never system
  SQLite, and enforces verified `PRAGMA journal_mode = WAL` and `PRAGMA
  synchronous = FULL`.
- Data-dir creation, mode enforcement and `File::try_lock` live only in local
  store adapters, never in `Wallet::start_with_store`, so targets without
  `flock` (such as `espidf`) compile and run cleanly.
- `Wallet::start_with_store` requires an explicit `LogSink` and an owned
  single-session handle. It never defaults to `<storage_dir_path>/ldk_node.log`.
- LDK Node requires a multi-threaded Tokio runtime
  (`RuntimeFlavor::MultiThread`, Evidence) on every store path, including custom
  `PaginatedKVStore` backends.
- Every key and namespace under `tender` conforms to
  `KVSTORE_NAMESPACE_KEY_ALPHABET` and `KVSTORE_NAMESPACE_KEY_MAX_LEN`, and
  every value starts with a 1-byte format version.
- Primary namespace `tender` is rechecked against LDK Node, `rust-lightning` and
  `lightning-liquidity` on every pin update.
- Tests verify the `inbound_payments_by_hash` pre-`claim_funds` barrier. They
  cover an attempt-A timeout followed by an attempt-B retry on the same payment
  hash, and a crash between writing the barrier and `ChannelManager` progress.

## Evidence

Read on 2026-12-18 unless another date is named: LDK Node fork `cc477bc`
(branch `wallet-0.3`), rust-lightning fork `8653ce2e1` (pinned by `cc477bc`),
`sqlite-thin` 0.1.0, `libsqlite3-sys` 0.39.1, SQLite documentation
(`https://sqlite.org/pragma.html#pragma_synchronous`,
`https://sqlite.org/howtocorrupt.html`, `https://sqlite.org/wal.html`), and
Rust `std` from `rustc 1.99.1` (`58cf8f9c3`, 2026-10-13).

- **SQLite durability pragmas, defaults and permissions**:
  - LDK Node `a85058b` (`f7598ba`, `131a147`, pinned by Tender `b5fe1f1`; read
    2026-12-18, re-verified 2026-12-19): `Builder::build` opens `SqliteStore`
    at `ldk_node_data.sqlite` (`src/builder.rs:792-807`, `SQLITE_DB_FILE_NAME`
    at `src/io/sqlite_store/mod.rs:35`). `SqliteStore` creates a new file mode
    `0600` on Unix without tightening an existing one (`mod.rs:402-411`), sets
    `PRAGMA main.journal_mode = 'wal'` and `PRAGMA main.synchronous = 'FULL'`
    before reading `user_version` or running migrations, reads both effective
    values back, and refuses to open with an `io::Error` wrapping
    `DurabilityModeError` when either differs (`configure_durability`,
    `src/io/sqlite_store/mod.rs:59-99, 134-166, 419`). On the default path,
    `Builder::build` maps `DurabilityModeError` to
    `BuildError::KVStoreDurabilityModeUnsupported { pragma, requested,
    effective }` and other setup failures to `BuildError::KVStoreSetupFailed`
    (`src/builder.rs:256-263, 797-805, 2905-2934`).
  - LDK Node `cc477bc` (`src/io/sqlite_store/mod.rs:34, 48, 53-80, 128-185,
    246-340, 609-625`; `src/builder.rs:782`) previously inherited SQLite's
    `DELETE` + `FULL` defaults; both `cc477bc` and `a85058b` create
    `ldk_node_data.sqlite` inside `create_dir_all_private`
    (`src/io/utils.rs:56-62`, setting `0o700` only on newly created dirs), do
    not take an OS file lock, hold one `Arc<Mutex<Connection>>`, dispatch I/O on
    an internal `StoreRuntime` (`src/runtime.rs:363-376`, `Drop` calls
    `shutdown_background`), index `list_paginated` via `idx_*_paginated` (`ORDER
    BY sort_order DESC, key ASC LIMIT 51`, `PAGE_SIZE = 50`), and inherit
    `sqlite-thin` 0.1.0's 5,000 ms busy timeout (`src/connection.rs:22`).
    `sqlite_store` and `vss_store` are `pub mod` (`src/io/mod.rs:15, 20`);
    `fs_store` is `pub(crate)` (`:11`) and `lightning_persister` is not
    re-exported (`src/lib.rs:90-210`).
  - `libsqlite3-sys` 0.39.1 bundles SQLite 3.54.1 (`sqlite3/sqlite3.h:149`),
    patched for `RUSTSEC-2026-0459` (read 2026-11-20 and 2026-12-16). Defaults:
    `PAGER_JOURNALMODE_DELETE = 0` and `SQLITE_DEFAULT_SYNCHRONOUS = 2`
    (`FULL`, `sqlite3/sqlite3.c:17039, 18662-18664, 63883`). In `DELETE` mode,
    `sqlite3OsDelete` syncs the parent directory only under `EXTRA`
    (`sqlite3.c:61115-61119, 62638-62650`). Its Unix VFS gives journal, WAL and
    `-shm` files the DB file's mode (`findCreateFileMode`,
    `unixOpenSharedMemory`, `sqlite3.c:45688, 47092`).
  - SQLite docs (`https://sqlite.org/pragma.html#pragma_synchronous`,
    2026-12-18): "FULL is atomic, consistent, isolated, and durable (ACID) in
    WAL mode ... FULL is not necessarily durable across a power loss in
    rollback mode, so if durability is desired, it is best to set the
    synchronous mode to EXTRA." "EXTRA is no different from FULL in WAL mode."
    `rust-lightning` (`lightning/src/ln/channelmanager.rs:2840-2848`) requires
    durable `ChannelMonitorUpdate` persistence before completing.
- **LDK Node builders, features, logger, runtime, event queue and payment
  lookup** (`cc477bc`):
  - Builders (`src/builder.rs`): `build` (`storage-sqlite`, `:774-790`),
    `build_with_postgres_store` (`storage-postgres`, `:825-848`),
    `build_with_fs_store` (`storage-filesystem`, `:857-866`; constructs
    `FilesystemStoreV2` internally and returns `Result<Node, BuildError>`
    without a `KVStore` handle), `build_with_vss_store*` (`storage-vss`,
    `:885-985`), and `build_with_store<S: PaginatedKVStore + Send + Sync +
    'static>` (`:988-994`). Features (`Cargo.toml:50-53`): `storage-sqlite =
    ["dep:sqlite-thin"]`, `storage-sqlite-bundled = ["storage-sqlite",
    "sqlite-thin/bundled"]`, `storage-filesystem = ["dep:lightning-persister"]`,
    `storage-vss = ["dep:vss-client", "dep:prost"]`. `sqlite-thin` 0.1.0 (LDK
    Node `666399f`) requires `libsqlite3-sys >= 0.28.0`.
  - `Builder::build_with_store` (`src/builder.rs:988-994, 1017-1022`) calls
    `setup_logger` (`:2828-2856`), defaulting `None` to
    `<storage_dir_path>/ldk_node.log` (`src/logger.rs:315-326`). `setup_runtime`
    (`src/builder.rs:996-1015`) rejects any runtime other than
    `RuntimeFlavor::MultiThread` on every builder path. BDK wallet sync
    defaults to 80 s (`src/config.rs:30`, `DEFAULT_BDK_WALLET_SYNC_INTERVAL_SECS`)
    and `persist_inner` (`src/wallet/persist.rs:180-184`) merges changes into
    `latest_change_set.tx_graph` and rewrites the whole `tx_graph` key on every
    non-empty `tx_graph` change.
  - `process_events_async` (`src/lib.rs:894-922`) panics on unrecoverable
    persistence failure (`:918-921`). `EventQueue::add_event` and
    `event_handled` (`src/event.rs:753-813`) mutated `self.queue` under a sync
    mutex and released it before awaiting `persist_queue` (upstream
    `lightningdevkit/ldk-node#1027`).
    `Event::PaymentReceived` (`src/event.rs:347-355, 1946-1947, 2037-2087`)
    carries the resolved `payment_id` after updating `payment_store`, returning
    `Err(ReplayEvent())` on store or queue failure. `resolve_inbound_payment_id`
    (`src/event.rs:1159-1184`) uses LDK's event-supplied `PaymentId` (differing
    from `PaymentId(payment_hash.0)`) and can return `ReplayEvent()` inside
    `PaymentClaimed` (`:1946-1947`). `PaymentClaimable` calls `claim_funds` at
    `:1908-1909` before `PaymentClaimed` (`:1936-2085`), after rejecting
    invalid TLVs (`:1503-1520`), outbound collisions (`:1522`), overcharges, or
    unknown preimages (`:1910-1934`).
  - At LDK Node `a7bb688` (read 2026-12-20): `f341db2` cherry-picks upstream
    `lightningdevkit/ldk-node#1050` (fixing `#1027`), serializing `add_event`
    and `event_handled` under one `operation_lock: tokio::sync::Mutex<()>`
    across computing the next snapshot, persisting it via `persist_queue`, and
    committing to `self.queue` (`src/event.rs:738-820`), with `FaultingStore`
    and tests for failed enqueue replay and failed ack retry
    (`src/event.rs:4300-4698`, failed enqueue/ack at `:4524-4599`). `a7bb688`
    adds a write gate to `FaultingStore` (`src/event.rs:4313-4314, 4323,
    4327-4333, 4433, 4450-4453`) and
    `event_queue_stale_write_does_not_overwrite_newer`
    (`src/event.rs:4700-4739`) verifying that an older held enqueue write cannot
    land after a newer acknowledgement.
  - At LDK Node `f6de704` (read 2026-12-20): `Config::storage_dir_path`
    (`src/config.rs:305, 444`, defaulting to `"/tmp/ldk_node"` at `:137`) is
    read only by `Builder::build` (`src/builder.rs:795-799`),
    `Builder::build_with_fs_store` (`src/builder.rs:879-882`), and
    `setup_logger` when the file logger has no path (`None` or
    `LogWriterConfig::File { log_file_path: None, .. }`,
    `src/builder.rs:2859-2879`). `Builder::build_with_store`
    (`src/builder.rs:1006-1012`) through `build_with_store_internal`
    (`src/builder.rs:1625-2818`) and `Node` never read `storage_dir_path`
    when the logger is `Log`, `Custom`, or `File` with an explicit path.
  - At LDK Node `f6de704` on rust-lightning `5db304c7b` (read 2026-12-20):
    `1487b44`, `f8012c7`, `079f322`, and `f6de704` add
    `InboundPaymentHashIndex` (`src/payment/inbound_hash_index.rs`),
    `InboundPaymentLookup::{Claimed { details }, ClaimInProgress { payment_id },
    None}`, `Node::inbound_payment_by_hash` (`src/lib.rs:3058-3066`),
    pre-`claim_funds` barrier persistence in `PaymentClaimable` and index
    confirmation in `PaymentClaimed` (`src/event.rs`), and one-time
    version-guarded startup backfill (`backfill_if_needed`, called in
    `build_with_store_internal` at `src/builder.rs:2772` under
    `inbound_payments_by_hash / meta / version`). `rust-lightning` `5db304c7b` adds
    `ChannelManager::has_pending_inbound_payment`
    (`lightning/src/ln/channelmanager.rs`), used by `lookup` to clear stale
    barriers only when no pending inbound HTLC, claim, or queued claim event
    remains.
  - Tender `7e5773b` (`crates/node/src/invoices.rs:181-220, 283-313`;
    `receive.rs:130-187`; `lib.rs:302-318`; `wait.rs:514-558`) scanned
    `Node::list_payments` (`src/lib.rs:3153-3162`, `src/data_store.rs:509-545`)
    for invoices and ran `open_deadlines` asynchronously. At `292823c`,
    `7f6fc24`, `5058b85` (re-verified at `e9961b6`, 2026-12-19): `292823c`
    (`crates/node/src/lib.rs:78-95, 233-260, 349-389` at `e9961b6`) switched
    `Wallet::start` to `storage-sqlite`, exposed `Wallet::start_with_fs_store`,
    and added `StartError::LegacyStore`, `StartError::NodeStoreCheck`, and
    `StartError::NodeStoreMode` (`0600` on DB and sidecars via
    `restrict_node_sqlite`). `7f6fc24` (`crates/node/src/invoices.rs:26-52,
    318-329, 416-447, 488-591`; `crates/node/src/receive.rs:176-242`;
    `crates/node/src/wait.rs:233-247, 514-563` at `e9961b6`) added an in-memory
    `PaymentIds` cache with legacy fallback and `list_payments` scan on miss
    (`find_arrival`), plus `expired_batch` / `apply_expiry_batch` returning
    `BatchExpiry { outcomes, error }` (applying resolved outcomes before
    surfacing `Unhandled::Expiry { payment_hashes, .. }` for every unresolved
    hash, with `Unhandled::ExpiryUnfinished` carrying the full `due` slice).
    `5058b85` (`crates/node/src/invoices.rs:145-168, 389-423` at `e9961b6`)
    bulk-loaded `store.all_invoices()` in `open_deadlines_with` and kept raw
    BOLT11 text on `Invoice`. Outbound `GET /payments/{payment_hash}` uses O(1)
    `Node::payment` (`crates/node/src/pay.rs:445-456` at `e9961b6`).
- **LDK Node and LDK KV namespaces**:
  - LDK Node `cc477bc` (re-verified at `c7cb3aa`, 2026-12-22;
    `src/io/mod.rs:23-137`, `src/payment/reservation.rs:40-41`,
    `src/payment/tombstone.rs:25-26`): `""` (`events`, `peers`, `node_metrics`,
    `vss_schema_version` at `src/io/vss_store.rs:81`,
    `external_pathfinding_scores_cache` at `src/io/utils.rs:54`), `payments`
    (carrying `emitted_claim_ids` at odd TLV `1_000_001` without an extra
    namespace), `inbound_payments_by_hash` (`""`, `meta`), `pending_payments`,
    `outbound_reservations`, `outbound_tombstones`, `channel_tx_facts`,
    `splice_watch` (`""`, `settled`), `forwarded_payments` (`details`,
    `replay_markers`, `channel_stats`, `channel_pair_stats`), `lsps2_leases`,
    `lsps2_cache_targets`, `bdk_wallet`, `static_invoices`. Later fork revisions
    added `input_owners` (`45974b5`, 2026-12-23) and `prepared_onchain_txs`
    (`815c1c3`, 2026-12-25; `src/io/mod.rs`).
  - rust-lightning `8653ce2e1` (re-verified at `9eddac4ff`, 2026-12-20;
    `lightning/src/util/persist.rs:58-121`;
    `lightning-liquidity/src/persist.rs:31`): `""` (`manager`, `network_graph`,
    `scorer`, `output_sweeper`), `monitors`, `monitor_updates`,
    `archived_monitor_updates`, `archived_monitors`,
    `lightning_liquidity_state`. None uses `tender`.
- **rust-lightning `KVStore`, `PaginatedKVStore` and `FilesystemStoreV2`**
  (`8653ce2e1`):
  - `lightning/src/util/persist.rs`: `KVSTORE_NAMESPACE_KEY_ALPHABET` (`:49-50`,
    ASCII letters, digits, `_`, `-`), `KVSTORE_NAMESPACE_KEY_MAX_LEN = 120`
    (`:53`), single-key `KVStore` (`:278-347`, synchronous call order defines
    total per-key order `:291-305, 318-330`; `remove` returns `Ok(())` on
    absent key `:333-335`; later `write` cancels/overwrites pending `lazy: true`
    removal `:313-330`; separate concerns by primary namespace first
    `:263-264`). `PaginatedKVStore` (`:534-562`, `:431-459`) returns keys
    newest-first by creation order (`:435-440`); blanket `Deref` impls exist
    for `KVStore` (`:349-377`) and `MigratableKVStore` (`:594-605`), not
    `PaginatedKVStore`.
  - `FilesystemStoreV2` (`lightning-persister/src/fs_store/v2.rs:141, 148-222`;
    `common.rs:266-325`) writes via temp file (`fs::File::create`, inheriting
    umask, `common.rs:295`), `sync_all`, `rename` and leaf-dir `sync_all`
    (ancestor dirs from `create_dir_all` at `:284` unsynced), preserves `mtime`,
    does not take a file lock, and implements `list_paginated` (`PAGE_SIZE =
    50`) by reading the full dir, `stat()`ing every file's millisecond `mtime`
    and sorting in RAM per page.
- **Rust `std` `File::try_lock`, crash ordering and `flock` semantics**:
  - `rustc 1.99.1` (`58cf8f9c3`, `library/std/src/sys/fs/unix.rs:1369-1402`):
    `File::try_lock` calls `libc::flock(fd, LOCK_EX | LOCK_NB)` on major Unix
    targets; other Unix targets including `espidf` return `Unsupported`.
  - Carried from spec 01 (2026-11-17, 2026-11-19, `5138502` 2026-11-26):
    LDK Node builds `ChainMonitor` deferred (`ChainMonitor::new_async_beta(...,
    true)`, `src/builder.rs:2159-2173` at `cc477bc`), so
    `lightning-background-processor` persists `ChannelManager` before flushing
    monitor updates (`chainmonitor.rs:405-421`,
    `lightning-background-processor/src/lib.rs:1133-1150`). `Node::stop`
    cancels monitor-write tasks (`src/lib.rs:1020` at `5138502`), while
    `spawn_blocking` writes outlive stop on the store's blocking pool
    (`common.rs:663-689`; `SqliteStore`'s `StoreRuntime` at `cc477bc`).
  - `flock(2)` (Linux man-pages 6.20, 2026-02-08): released when all fds to the
    open file description close. It is emulated with process-scoped `fcntl(2)`
    locks over NFS (`fcntl_locking(2)`). SQLite over NFS has unreliable locking
    (`https://sqlite.org/howtocorrupt.html`, 2026-12-18) and unsupported WAL
    (`https://sqlite.org/wal.html`, 2026-11-20).
- **Manual-claim path (`ldk-node` `a85058b` and `rust-lightning` `8653ce2e1`,
  read 2026-12-19)**:
  - `a85058b` `src/payment/bolt11.rs:389-430, 442-497`: `claim_for_id` and
    `fail_for_id` look up `payment_id` in `payment_store` (`:397, 448`) and
    then invoke `channel_manager.claim_funds(preimage)` (`:428`, returning `()`)
    or `channel_manager.fail_htlc_backwards(&payment_hash)` (`:495`) by
    `payment_hash` only (`rust-lightning` `8653ce2e1`
    `lightning/src/ln/channelmanager.rs:1451, 1475-1514, 9896-9911,
    10245-10279, 17458-17480`).
  - `a85058b` `src/event.rs:1137-1156, 1574-1633, 1677-1743, 2237-2265`:
    `LdkEvent::HTLCHandlingFailed` emits `Event::PaymentReceiveFailed` by
    `payment_hash` only without updating `payment_store` to `Failed` (leaving
    `Pending`), `Event::PaymentClaimable.claimable_amount_msat` is net of
    `counterparty_skimmed_fee_msat`, and
    `Config::manually_handle_unknown_bolt11_payments` (`src/config.rs:388-398`)
    warns that invoice holders can tie up inbound HTLC slots and grow the
    persisted event queue while unhandled.
  - `a85058b` `src/payment/bolt11.rs:116-145, 728-744` and
    `src/liquidity/client/lsps2/mod.rs:440-469, 1272-1288`:
    `receive_via_jit_channel_with_offer` hardcodes `payment_hash: None`.
  - `a85058b` `tests/integration_tests_rust.rs:9206-9229, 9949-9956,
    10018-10065`: manual zero-conf LSPS2 JIT receives hold funding transaction
    broadcast until `claim_for_id` releases the preimage.
  - `rust-lightning` `8653ce2e1` `lightning/src/events/mod.rs:1118-1120,
    2224-2235` and `lightning/src/ln/channelmanager.rs:9053, 9109,
    19302-19316, 19382-19396, 21558-21579, 21605-21779`: `ChannelManager`
    persists `claimable_payments` and unconsumed `PaymentClaimable` events but
    does not regenerate `PaymentClaimable` after consumption, and rejects
    duplicate HTLCs for a `pending_claiming_payments` hash with
    `HTLCHandlingFailed`.
- **LDK Node `TierStore` PR stack (`github.com/lightningdevkit/ldk-node`, read
  2026-12-19) and BOLT 2 `channel_reestablish` (`bkb_lookup_bolt 2`, read
  2026-12-19)**:
  - Open PR stack by `enigbe`: `#692` ("Support tiered data storage"), `#1074`
    ("Add cross-store ordering and recovery to tiered storage"), `#1073`
    (closes `#954`, "Backfill and resilver `TierStore` backup"), and `#871`
    ("Expose tiered storage over FFI and add integration tests").
  - **Backup tier types**: internally `TierStore::set_backup_store` takes any
    `Arc<DynStore>` (`#692` `src/io/tier_store.rs:67`; `#1074`
    `src/io/tier_store.rs:571`), whereas `Builder` exposes only
    `set_backup_storage_dir_path` and constructs a local `SqliteStore`
    (`SQLITE_BACKUP_DB_FILE_NAME`, `#1074` `src/builder.rs:731, 1042-1052`;
    `#1073` `src/builder.rs:733, 1096-1108`); as proposed, `Builder` accepts
    only local SQLite as the backup tier, not `VssStore`.
  - **`#692` review**: `TheBlueMatt` (2026-02-26) recommended a remote primary
    with a local backup requiring both writes in parallel (`spawn`s), noting the
    reverse case: "a primary local store and a remote secondary store. In that
    case, we indeed don't want to block primary persistence, but we also
    probably can't really tolerate having no ability to recover from secondary
    failures." On 2026-04-28, `TheBlueMatt` noted: "If we have a remote backup
    and writing to it fails, it otherwise wouldn't be obvious that restoring
    from the 'live backup' is suddenly unsafe ... absent a way to actually use
    it safely in really not convinced it's a great idea to ship it." `tnull`
    (same day) proposed hardcoding backups to local SQLite short term and
    treating backup write failures like primary failures. `TheBlueMatt` added
    that parallel writes remain sound while async writes complete only once both
    succeed. On 2026-06-19 and 2026-07-14, `tnull` (citing review) found that
    without call-time per-key versioning in `TierStore`, an older unpolled
    write/remove future awaited after a newer one overtakes newer state, and
    advancing the version only when both stores succeed lets a failed backup
    write allow an older future to overwrite newer primary state.
  - **`#1073` (`Backfill and resilver TierStore backup`, closes `#954`)**:
    runs during node construction (startup only) when a backup is first
    configured or returns after the node ran without it (detected via rotated
    primary generation and local index identity); recovers pending journal
    operations, enumerates primary via `MigratableKVStore` (excluding ephemeral
    data), copies durable values, deletes backup-only keys, and writes the
    backup completion record last so interrupted syncs retry on the next start.
  - **BOLT 2, *Message Retransmission*** (`bkb_lookup_bolt 2`, read
    2026-12-19): when `next_revocation_number` is greater than expected and
    `your_last_per_commitment_secret` is correct for
    `next_revocation_number - 1`, the fallen-behind node "MUST NOT broadcast
    its commitment transaction" and "SHOULD send an `error` to request the peer
    to fail the channel" (*Requirements*); "The `error` returned by the
    fallen-behind node should make the other node drop its current commitment
    transaction to the chain. The other node should wait for that `error` to
    give the fallen-behind node an opportunity to fix its state first (e.g by
    restarting with a different backup)" (*Rationale*).
  - **A store's visible state after a failed write** (checked 2026-12-22).
    Jonathan Corbet, "PostgreSQL's fsync() surprise", LWN, 2018-04-18,
    https://lwn.net/Articles/752063/, on hardware writeback failure on
    Linux: after a failed buffered write, filesystem "behavior usually
    includes discarding the data in the affected pages and marking them as
    being clean", "a read of the blocks that were just written will likely
    return something other than the data that was written", and an
    `fsync()` on a descriptor opened after the error "will return
    successfully". Craig Ringer reported it on pgsql-hackers at the end of
    March 2018. SQLite's recovery keeps the WAL up to "the last valid commit
    frame in WAL" (sqlite.org/walformat.html, §3), and its scan stops at the
    first invalid frame (bundled `libsqlite3-sys` 0.39.1,
    `sqlite3.c:68413-68428`), so it ignores the rest of that WAL; a commit
    writes its commit frame, then syncs the WAL (`sqlite3.c:71123-71171`).
    So a WAL sync that errors after the commit frame, or a write abandoned
    between frame and sync (LDK Node's SQLite write is a blocking job that
    runs on once its caller drops it, `c7cb3aa`
    `src/io/sqlite_store/mod.rs:250-275`), can leave a frame a restart
    recovers from the page cache and a later power loss or discard loses.
    That is possible, not demonstrated,
    and which writes are lost together is not established.
- **`SqliteStore`'s lazy removals** (LDK Node `66690f5`,
  `src/io/sqlite_store/mod.rs`, read 2026-12-24): a `lazy: true` removal is
  queued (`:235`) and one task deletes all queued keys in one transaction
  (`:707`, `:776`); non-lazy removals still finish before they return. A
  failed batch is rolled back and logged, and its keys stay. Dropping the
  store drops the queued removals and waits for the operation that holds the
  connection (`:274`). `TestSyncStore` no longer passes the flag on.
- **Pagination tokens and `InvalidData` / `InvalidInput`** (read 2026-12-25):
  - `rust-lightning` `b050555cf` (`lightning/src/util/persist.rs:379-396,
    435-458`): `PageToken` wraps a `String` scoped to one
    `(primary_namespace, secondary_namespace)` pair; the trait promises only
    reverse creation order and tokens valid "within a reasonable timeframe"
    across deleted entries, not across restarts.
  - LDK Node `4cd3712` `SqliteStore` (`src/io/sqlite_store/mod.rs:52,
    550-569, 651-658, 922-1024`): `PAGE_SIZE = 50`; `sort_order` initializes to
    `MAX(sort_order) + 1` on open; upserts update only `value` and preserve
    `sort_order`; tokens are `last_sort_order.to_string()` (decimal `i64`),
    queried with `sort_order < :token_sort_order ORDER BY sort_order DESC, key
    ASC LIMIT 51`; unparseable tokens return `io::ErrorKind::InvalidInput`.
  - LDK Node `4cd3712` `VssStore` (`src/io/vss_store.rs:78, 530-551, 554-590,
    698-725`): `PAGE_SIZE = 50`; `list_keys` maps
    `VssError::InvalidRequestError` (when a token was supplied) to
    `io::ErrorKind::InvalidInput` and filters empty `next_page_token` to
    `None`; `read_internal` maps `Storable::decode` failures to
    `io::ErrorKind::InvalidData`.
  - `vss-server` `4063706` (`impls/src/postgres/sql/v0_create_vss_db.sql:9`,
    `impls/src/postgres_store.rs:39-57, 391-397, 689-735`): `sort_order` is
    `BIGSERIAL NOT NULL UNIQUE`, untouched by upsert;
    `LIST_KEY_VERSIONS_MAX_PAGE_SIZE = 100`; tokens are `sort_order.to_string()`
    and `decode_page_token` rejects non-integers or negative values with
    `VssError::InvalidRequestError`.

## Open Questions

- **Upstream locks in `SqliteStore` and `FilesystemStoreV2`.** Carried from spec
  01: `wallet.lock` refuses a second Tender wallet, but not another program
  running LDK Node on the same directory. Settled by an exclusive lock inside
  LDK Node's `SqliteStore` and `lightning-persister`'s `FilesystemStoreV2` (once
  upstream MSRV reaches Rust 1.89's `File::try_lock`).
- **Starting again in one process.** Carried from spec 01: `wallet.lock` stays
  held until process exit because `SqliteStore`'s `StoreRuntime::Drop` calls
  `shutdown_background` (Evidence). Settled, when a surface needs it, by adding
  an explicit executor drain to `SqliteStore` and releasing the lock once
  in-flight writes finish and inner state drops.
- **Migrating between store backends.** Moving an existing wallet between SQLite
  and VSS (or another `PaginatedKVStore`) is not specified.
  `MigratableKVStore::list_all_keys` covers LDK's namespaces and `tender`, so an
  offline migration command can copy every key once needed. Copying keys
  replaces creation order with copy order and invalidates existing list cursors.
- **Whether to persist `network_graph` and `bdk_wallet` to the store.** An RGS
  sync at start may be fast enough to skip persisting `network_graph`.
  Persisting `bdk_wallet` likely avoids a long on-chain rescan, at the cost of
  rewriting the whole `tx_graph` key on every non-empty sync (default 80 s
  interval, Evidence). Settled by measuring cold-start time and write volume
  with and without persisting each, before changing LDK Node's persistence path.
- **Local-primary storage with VSS replication.** The most likely VSS rollback
  is an honest one: the VSS operator restores a backup after a disk failure,
  possibly missing records. Guarding against repeated rollbacks is not a goal
  unless it costs nothing. The direction is to keep the node's primary store
  locally and use VSS as a replica, so a host that holds the latest local state
  can re-sync VSS after a rollback or outage.
  - Synchronous replication is the default: it issues writes to the local
    primary and VSS in parallel and completes the write only when both confirm.
  - A later degraded mode runs without VSS and warns the user that the replica
    is behind. The user can then choose not to update channel state until it
    catches up (accepting local disk loss during replica lag as rare).

  It is built upstream on LDK Node's `TierStore` stack (Evidence), rather than
  as a Tender-only store. Open design questions:
  - *Synchronous replication and specs 05/06*: how local-primary plus VSS
    composes with spec 06 and spec 05. With spec 06 (`vss_freshness_manifest`
    and `FreshnessCell`), rollback detection on a host with authoritative local
    state becomes a re-sync of VSS from the local primary instead of a refused
    start. Spec 05 covers the server lease, and the node already rides out
    transient VSS outages on `RenewLease` without halting.
  - *Re-sync after rollback or outage*:
    - enforcing per-key write versions at call time, so older futures cannot
      overtake newer state (including after a failed replica write, `#692`
      Evidence);
    - writing a completion record last, so interrupted re-syncs retry cleanly
      (as in `#1073`, Evidence);
    - catching VSS up while the node is running rather than only at startup.
  - *Running without VSS*: how to surface the replica-lag warning, how to
    measure lag exactly via `vss_freshness_manifest`'s `freshness_seq` (spec
    06), and how to define "not updating channel state" until the replica
    catches up when the LSP can initiate updates (such as inbound HTLCs).
  - *Restoring from a lagging replica after local disk loss*: this loads stale
    channel state with BOLT 5 penalty risk (spec 06, Failure Modes row 3). It is
    open whether a start marked "possibly stale" must withhold holder commitment
    broadcasts until `channel_reestablish` completes (since `initialize_wallets`
    chain sync runs before peers connect, spec 06). It is also open what that
    asks of the LSP under BOLT 2 (*Message Retransmission*, Evidence): answering
    `channel_reestablish` with `your_last_per_commitment_secret`, and dropping
    its current commitment transaction to the chain on `error`.
  - *Upstream `TierStore` gap*: extending `Builder` to accept `VssStore` (or
    another remote `PaginatedKVStore`) as the backup tier alongside live
    re-sync, since `#1074` and `#1073` hardcode local SQLite on `Builder` and
    run resilver at startup only (Evidence).
