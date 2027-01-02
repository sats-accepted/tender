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

Wallet records (invoices, Lightning payments, active splice-ins, sends on chain,
activity entries and checkpoint metadata) live in the same `PaginatedKVStore`
that LDK Node uses, under primary namespace `tender`. One store covers the whole
wallet: one backup boundary, one single-instance boundary, no `wallet.sqlite`,
and no unconditional `rusqlite` in `tender-node`. Every wallet record in spec 01
and spec 03 is small and keyed by one unique ID (`payment_hash`, `PaymentId`,
`user_splice_id` or client `id`), and every API read is a point lookup by ID.
SQLite transactions and indexes are replaced by four things: atomic writes of
one key or one batch, a small active `open_invoices` namespace, an authoritative
O(1) `payment_hashes` index, and `PaginatedKVStore::list_paginated`.

Rejected:

- **Keeping wallet records in a separate `wallet.sqlite`.** Fails on hosts
  without a local filesystem or `libsqlite3-sys`, and splits backups and
  single-instance locking across two backends.
- **Per-record files (`FilesystemStoreV2`) in the daemon or library.** The
  daemon initially used `FilesystemStoreV2` only while LDK Node pinned
  `rusqlite <0.40` (under `RUSTSEC-2026-0459`, spec 00, External evidence). LDK
  Node's move to `sqlite-thin` removed that constraint. `SqliteStore` is
  `tender-ldk-engine`'s default (`Builder::build`) and is exported publicly in
  `tender_ldk_engine::io` (re-exported by `tender_node::io`).
  It keeps one database instead of one file per key and serves `list_paginated`
  from a composite index in O(log N + page size), whereas `FilesystemStoreV2`
  walks the directory, `stat()`s every file and sorts in RAM for each page
  (External evidence). LDK Node keeps `fs_store` `pub(crate)`, does not
  re-export `lightning_persister`, and does not expose a `KVStore` handle from
  `Builder::build_with_fs_store` (External evidence). So `tender-node` has no
  `storage-filesystem` feature or filesystem wrapper; an embedder that wants a
  filesystem store passes its own `PaginatedKVStore` to
  `Wallet::start_with_store`.
- **`DELETE` + `FULL` (default) or `DELETE` + `EXTRA` for SQLite.** LDK
  Node's `SqliteStore` at `cc477bc` inherits SQLite's `DELETE` + `FULL` defaults
  (External evidence). Under `DELETE` + `FULL`, SQLite does not sync the parent
  directory after unlinking the rollback journal, so power loss after a commit
  can roll back the last committed `ChannelMonitor` update (External evidence).
  `DELETE` + `EXTRA` syncs journal, database and directory on every commit
  (three syncs per write). `WAL` + `FULL` is ACID and durable across power loss
  with one WAL sync per commit (External evidence), and fails closed on network
  filesystems where WAL is unsupported.
- **A wallet-owned store trait with SQLite and KV adapters.** A SQLite adapter
  beside LDK Node's `SqliteStore` or `VssStore` would keep `wallet.sqlite` and
  `rusqlite` in the daemon, and duplicate migrations, backup boundaries and
  tests.
- **The system's SQLite.** Host SQLite sits outside `Cargo.lock` and
  supply-chain audit. `storage-sqlite` bundles SQLite via LDK Node's
  `storage-sqlite-bundled` (External evidence).
- **A silent non-atomic fallback on `BatchKVStore`.** Both shipping backends
  in `crates/ldk-engine` execute atomic multi-key batches natively
  (`BEGIN IMMEDIATE` in `SqliteStore`, a single `PutObjectRequest` in
  `VssStore`). Requiring `BatchKVStore` with no default sequential
  implementation closes torn-write windows between related keys and cuts VSS
  round-trips and `FreshnessCell` writes without allowing a host's custom
  store to inherit silent non-atomicity.
- **Scanning every historical invoice on start, or every LDK payment on an
  invoice read.** Reading all `invoices` on start, or scanning all pages of
  `Node::list_payments` on `GET /invoices/{payment_hash}`, costs O(total
  history) reads. Tender keeps active deadlines in `open_invoices`, and LDK Node
  keeps an authoritative O(1) `payment_hashes` index, keeping startup O(open
  invoices) and every invoice read and expiry check O(1).
- **Keying Lightning payments by payment hash.** A BOLT 12 send has no hash
  until the payee's invoice arrives, and one hash can have both an inbound and
  an outbound payment. Payments are keyed by `PaymentId`, and the index maps a
  hash to both.
- **On-chain transaction records under `tender`.** Every key there advances the
  freshness manifest (spec 06), so each chain sync and confirmation would write
  the `FreshnessCell` for records the chain can rebuild.
- **The settled amount and fee in `invoices`.** A second copy of what `payments`
  holds can disagree with it.
- **Manual claim (`manually_handle_unknown_bolt11_payments` +
  `claim_for_id`).** Four reasons:
  - `claim_for_id` and `fail_for_id` look up `payment_id` in `payment_store` and
    then act on `ChannelManager` by `payment_hash` only, so a stale replay of a
    timed-out attempt can claim or fail a later retry on the same hash (External
    evidence).
  - Resolving a stuck `Claiming` record still requires the same authoritative
    LDK check anyway, because `claim_funds` returns `()` and
    `HTLCHandlingFailed` leaves `payment_store` `Pending`.
  - `receive_via_jit_channel_with_offer` does not take a caller `payment_hash`.
  - Inbound claims (plus LSPS2 zero-conf funding transaction broadcast, External
    evidence) become gated on Tender's event loop running continuously.
- **Multiple top-level primary namespaces, or the empty primary namespace.** One
  primary namespace, `tender`, follows `KVStore`'s guidance (External evidence),
  minimises the collision surface with upstream LDK, and groups wallet keys
  cleanly in `MigratableKVStore::list_all_keys`.
- **Migrating existing `wallet.sqlite` or `fs_store/` data.** Only regtest and
  signet data dirs exist (spec 00). A migrator would keep `rusqlite` in
  `tender-node` only for test-network records. Existing `wallet.sqlite` files
  are ignored. `store.mode` binding and `StartError::LegacyStore` prevent
  silently opening an empty store beside existing state, which would trigger an
  LSP force-close (spec 02).

## Behaviour

### Choosing a store

- `tender-node` does not compile any store unconditionally. Cargo features
  forward LDK Node's store features: `storage-sqlite` (default, bundled via
  `storage-sqlite-bundled`) and `storage-vss`.
- `Wallet::start_with_store` takes two arguments:
  - an owned, move-only `S: PaginatedKVStore + BatchKVStore + Send + Sync +
    'static`. It is one exclusive session, never a cloned `Arc` shared across
    starts. `tender-node` publicly re-exports `BatchKVStore`,
    `BatchKVStoreSync`, `BatchOp`, and `MAX_BATCH_OPS` alongside
    `PaginatedKVStore`.
  - an explicit `LogSink` (`Facade`, `Custom(Arc<dyn LogWriter>)`, or `File {
    path, max_level }`).

  It wraps `S` internally once for LDK Node and `tender`. It never falls back to
  `<storage_dir_path>/ldk_node.log` (External evidence), and it does not take or
  open any data dir, lock file or SQLite database.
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
    4. checks or initialises `tender / "" / schema_version`;
    5. promotes `store.mode` to `ready`;
  - it defaults the log sink to `<data_dir>/<network>/ldk_node.log`.
- **SQLite durability pragmas.** `SqliteStore` (`crates/ldk-engine`) sets `PRAGMA
  journal_mode = WAL` and `PRAGMA synchronous = FULL` on open and reads back
  both effective pragmas. It refuses to open if the effective `journal_mode` is
  not `wal` or the effective `synchronous` is below `FULL` (`2`).
- **Lazy removals on SQLite** (`crates/ldk-engine`). A `lazy: true` removal joins a
  queue, and the worker deletes each contiguous run of waiting removals in one
  transaction (intervening writes or other non-lazy operations split batches to
  preserve FIFO order). A batch that fails is rolled back, logged and dropped.
  Removals still waiting when the store is dropped or the process ends are lost.
  Losing them leaves stale keys behind and costs space (External evidence).
- **The data dir is on a local disk.** SQLite does not support `WAL` over a
  network filesystem, and its locking over NFS is unreliable (Failure modes,
  External evidence).
- **Daemon options.** `tenderd` selects SQLite (default) or VSS via flags or
  environment variables (`--vss-url`, `--init-vss`, `--vss-lease-policy`,
  `--force-takeover <epoch>` in spec 05; `--reset-freshness-cell` in spec 06).
- **Local store binding (`store.mode`) and cross-backend serialisation.** Every
  data-dir start (`Wallet::start`, and `tenderd` with VSS) first acquires
  `<data_dir>/<network>/wallet.lock`, which serialises SQLite and VSS starts on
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
    initialisation and promotes `store.mode` to `ready` once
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
  `KVSTORE_NAMESPACE_KEY_ALPHABET` (max 120 bytes; External evidence), and has a
  leading 1-byte format version, except `payments`, whose records are LDK TLV
  streams. Each namespace has its own:

  | Secondary namespace | Key | Value | Lifetime |
  |---|---|---|---|
  | `""` | `schema_version` | Version byte (`1`), schema version integer (`7`), canonical network name | Permanent |
  | `""` | `migration` | Version byte (`1`), `from_version` and `to_version` integers | Present only while migrating |
  | `activity` | `<activity_id>` (`ab_`, `cc_`, `lr_`, `ls_`, `od_`, `os_`, `si_`, or `un_` followed by fixed-width lowercase hex) | Version byte (`2`; version `1` remains readable and is not rewritten, and its `ls_` records hold only the payment hash, which is also their `PaymentId`), 1-byte kind tag (`0..=7`), 8-byte big-endian Unix timestamp (seconds), 1-byte finalised flag (`0` or `1`), and kind-specific big-endian binary payload (1-byte `0`/`1` option/bool tags, 8-byte big-endian UTF-8 lengths) | Folded into `checkpoint` once finalised (or failed for `ls_` sends) beyond cap |
  | `activity_meta` | `checkpoint` | Version byte (`1`), optional 16-byte big-endian signed `opening_balance`, 16-byte big-endian signed `checkpoint_balance`, 8-byte big-endian `checkpoint_count`, 8-byte big-endian `updated_at_secs`, 8-byte big-endian `pending_delete` count followed by each entry's 8-byte big-endian key byte length, `<activity_id>` UTF-8 key, and 16-byte big-endian signed folded delta | Permanent once written |
  | `activity_meta` | `close_txs_<channel_id_hex>` (64 lowercase hex) | Version byte (`1`), optional 32-byte raw closing `txid`, optional 4-byte big-endian `settled_at_height`, 8-byte big-endian confirmed tx count followed by each entry's 32-byte raw `txid`, 16-byte big-endian signed claimed msat, optional 8-byte big-endian fee msat, and 1-byte `is_coop_close` flag | Removed when `cc_<channel_id>` is folded into `checkpoint` |
  | `invoices` | `<payment_hash_hex>` (64 lowercase hex) | Version byte (`1`), 8-byte big-endian BOLT11 byte length, BOLT11 UTF-8 text, 1-byte failure tag (`0` absent, `1` present), optional UTF-8 latest failed-back reason (reason code, plus withheld and quoted msat for `lsp_overcharged`; spec 01, The API) | Permanent |
  | `open_invoices` | `<payment_hash_hex>` (64 lowercase hex) | Version byte (`2` for an invoice the wallet bought capacity for, else `1`), 8-byte big-endian Unix timestamp (seconds) of expiry deadline (`expires_at + 4 h`, spec 01) | Removed when paid or expired |
  | `payment_hashes` | `<payment_hash_hex>` (64 lowercase hex) | Version byte (`1`), then the inbound and the outbound `PaymentId`, each a 1-byte tag (`0` absent, `1` present) followed if present by 32 raw bytes; at least one is present. The inbound one is a BOLT 11 payment's | Permanent, except that an inbound barrier no claim stands behind is cleared (Queries and pagination) |
  | `payments` | `<payment_id_hex>` (64 lowercase hex) | LDK TLV stream of LDK Node's Lightning payment record: kind, hash, amount, fee, direction, status, attempt, failure reason and the ids of the claims already reported. No version byte | Permanent |
  | `splice_ins` | `<user_splice_id_hex>` (32 lowercase hex) | Version byte (`1` or `2`, written as `2`), 8-byte big-endian fee rate in sat/kWu (`>= 253`), 1-byte contribution tag (`0` absent, `1` present followed by 8-byte big-endian added satoshis and 8-byte big-endian estimated fee satoshis), 1-byte state tag (`0` negotiating, `1` signed). After `1`, version `1` holds one 32-byte raw txid; version `2` holds a 2-byte big-endian count (`>= 1`), then per candidate, oldest first and each txid once, the 32-byte raw txid and a contribution tag as above (spec 03, Records and restarts) | Removed once locked or failed |
  | `onchain_payments` | `<id_hex>` (64 lowercase hex) | Version byte (`4`; versions `1` to `3` remain readable on upgrade, `1` and `2` with empty bump metadata, and `1` with `next_direct_version = 0`), then with every count/amount/rate integer 8-byte big-endian and every option a 1-byte tag (`0` absent, `1` present): the immutable request (address byte length and UTF-8 text; optional amount in msat, absent for `all`; optional named fee rate in sat/kvB, `>= 100`, followed if present by 1-byte `below_estimate` and if absent by a 1-byte priority, `0` low, `1` medium or `2` high; versions `1` to `3` hold the named rate in sat/vB and no priority, so a request without a rate is medium), the attempt (estimate in sat/kWu, `>= 25`; 1-byte kind: `1` a splice-out followed by its 16-byte big-endian `user_splice_id`, or `2` a direct send followed by its 4-byte big-endian `version`; optional built amount and fee in satoshis), from version `2` a 4-byte big-endian `next_direct_version` (when kind is `2`: exactly `version + 1` while no amount is built, else strictly greater than `version`), the number of splice-out attempts that retries replaced and the 16-byte `user_splice_id` of each, oldest first, 1-byte state (`0` negotiating; `1` failed before signing, followed by the UTF-8 reason code; `2` signed, followed by the number of signed versions, at least 1, and each version, those of one funding oldest first (spec 03, Records and restarts): 32-byte raw txid, optional fee in satoshis and rate in sat/kWu (`>= 25`), absent if LDK no longer listed the round when it was recorded, and from version `3` the number of `bump_splices` and the 16-byte `user_splice_id` of each, optional 4-byte `pending_direct_bump` (exactly `next_direct_version - 1`), and optional 4-byte `latest_direct_bump`). The attempt's rate is the named one, else the estimate, which is that of the request's priority; with a named rate the estimate is the medium one | Permanent (idempotency ledger) |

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
      Node namespace (`manager`, `bdk_wallet`, `onchain_tx_records`, etc.) is
      non-empty,
      refuse start (`TenderNamespaceMissing`) rather than create an empty
      `tender` namespace. Resuming requires an explicit recovery action that
      acknowledges loss of the `onchain_payments` idempotency ledger (spec 03,
      Failure modes). A crash after `vss_schema_version` on first init, while
      `store.mode` is `initializing` and no LDK state exists, resumes cleanly.
      `MissingInitializedState` (spec 05) catches wiped VSS keys on an
      initialised store earlier;
    - otherwise the store is genuinely fresh: write `tender / "" /
      schema_version` (`7`, `network`).
- A wallet record is undecodable if it has version byte `0`, malformed bytes,
  trailing bytes, or a version byte greater than known. Reading that resource
  answers `500` naming the record and version. A collection read carries that
  `500` in the entry's `problem` and serves the rest of the page. Startup repair
  and event handling never overwrite or delete the record. A value the backend
  cannot decrypt or decode (`InvalidData` from a read) is isolated the same
  way. Any other read error is a store failure, which stops what was reading.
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
  can pass over, at a cost named in Failure modes, raises that namespace's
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
- Schema 6 adds version `4` `onchain_payments` records, whose request holds a
  priority or a rate in sat/kvB, and whose rates may be as low as 25 sat/kWu,
  as may LDK Node's `prepared_onchain_txs`. A build on schema 5 cannot decode a
  version `4` record and passes over it, acknowledging events without updating
  it. Existing records are read as before, so the step from 5 to 6 changes none
  and writes only `schema_version`.
- Schema 7 moves Lightning payments out of LDK Node's `payments` namespace into
  `tender / payments`, and its on-chain transaction records into
  `onchain_tx_records`. `tender / payment_hashes` replaces LDK Node's
  `inbound_payments_by_hash`, and the reasons in `tender / sends` move into the
  failed records they belong to. A build on schema 6 would find no payments, and
  could pay an invoice again. The step from 6 to 7:
  1. reads and decodes every old record, and holds them in memory, before it
     writes anything. A payment or an inbound pointer it cannot decode refuses
     the start and leaves the store on its old schema, because dropping either
     could pay or claim twice. So does a payment followed by other bytes, or
     one whose own id is not its key. A `sends` record it cannot decode is
     logged and passed over, and that send reads failed with no reason;
  2. writes `migration(6, 7)`, then the on-chain records, the payments and the
     index in batches of at most 400 operations. Payments are written oldest
     first, so pagination keeps their order. A resumed step writes only what the
     store lacks;
  3. writes `schema_version` (`7`) and removes `migration` in one batch;
  4. removes the old records, those in `tender / sends` lazily: on VSS, a failed
     durable removal there would freeze every later money-state write (spec 06).
     A failure or crash here is not taken up again: nothing reads what is left.
- A change to the format of an `onchain_payments` record moves `schema_version`
  too, for the same reason: an older build passes over a record it cannot read,
  and acknowledges that send's events without recording them. A new failure
  reason code is such a change, because an older build cannot decode it.
- Leftover `wallet.sqlite` files are neither read nor migrated.

### Atomicity, startup repair and crash recovery

- Single-key mutations to standalone records use `KVStore::write` or
  `KVStore::remove`; multi-key transitions across `invoices` /
  `open_invoices`, `onchain_payments` / `activity`, `splice_ins` / `activity`,
  `activity` / `activity_meta`, `payments` / `payment_hashes`, BDK wallet
  changesets, owned outpoint locks,
  payment reservations and tombstones, and splice watch updates commit
  atomically through `BatchKVStore::write_batch` (bounded by
  `MAX_BATCH_OPS = 999` per call). Persistence before LDK calls, per-`id`
  serialisation, and direct-send and splice-out state transitions follow spec
  03, Records and restarts.
  - On an ambiguous batch failure (transport/timeout error, `FreshnessCell`
    write failure after remote commit, or caller future cancellation after
    commit), callers invalidate affected in-memory caches, never broadcast an
    unacknowledged prepared transaction from the failed attempt, and hold
    retryable transition intents (`BroadcastPrepared`, `Confirmed`, `Failed`) in
    a separate marker released only once a retry reads durable state confirming
    the transition landed.
- **Creating an invoice.** Write `open_invoices/<h>` (when the invoice has a
  deadline) and `invoices/<h>` in one atomic `write_batch`, returning the
  invoice only after the batch succeeds. Startup repair still removes any
  legacy orphan `open_invoices/<h>` on an authoritative `NotFound` from
  `invoices/<h>`. A crash after the batch commits leaves an unseen open invoice
  that expires normally.
- **Recording a received payment.** On `PaymentReceived`, update `invoices/<h>`
  (clearing any recorded failure) and remove `open_invoices/<h>` in one atomic
  `write_batch`. Startup repair still heals any legacy mismatch via
  `Node::inbound_payment_by_hash`.
- **Expiring open invoices (three-phase batch).** For `due` invoices past their
  deadline:
  1. **Read-only evaluation.** For each `payment_hash` in `due`, read
     `invoices/<h>`, query `Node::inbound_payment_by_hash(&payment_hash)`
     (serialised with `PaymentClaimed`, with no `list_payments` scan), and use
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
     and report `Unhandled::Expiry` naming the failing invoice and unresolved
     `payment_hashes`. On a task join failure, report
     `Unhandled::ExpiryUnfinished` naming the full `due` slice.
  2. **Index removal.** Deduplicate the `Claimed`, `Missing` and `Expired`
     hashes and remove their `open_invoices/<h>` keys in atomic `write_batch`
     chunks of at most `MAX_BATCH_OPS` keys. On a chunk failure, stop
     immediately, emit zero `InvoiceExpired`, and report `Unhandled::Expiry`
     naming the first hash of the failing chunk and all remaining unremoved
     `payment_hashes` from the failing and subsequent chunks.
  3. **Event emission.** Once all Phase 2 removal chunks succeed, emit
     `InvoiceExpired` for each `Expired` item and re-add `Open(deadline)` items
     to memory.

  After an expiry error (or a crash between chunks in Phase 2):
  - on a transient error, Phase 2 restores every due deadline to memory and
    retries with backoff while keeping `/events` open;
  - on a permanent error, Phase 2 closes `/events` subscribers (`503`), drops
    only the failing invoice's deadline while restoring the remaining due
    deadlines, and stays alive for receives and broadcasts;
  - `Claimed` and `Expired` items from any earlier committed chunk still read
    `paid` or `expired` from the permanent `invoices/<h>` and
    `inbound_payment_by_hash`;
  - remaining entries re-evaluate on live retry or on the next startup repair
    (below);
  - live `/events` clients re-read state when the stream ends (spec 01, Invoices
    and sends).
- **Exclusive startup repair.** These steps complete before `Wallet::start` or
  `Wallet::start_with_store` returns a live `Wallet`: schema check and
  migration, `activity.resume_pending_delete`, one-shot drain of any legacy
  `("", "", "events")` key, `splice_ins` and `onchain_payments` reconciliation,
  `open_invoices` repair and deadline load, and `Reservations::reconcile` once
  inside `Node::start()` after `EventSink` is registered.
  - **One-shot legacy `("", "", "events")` drain.** Stores written by older
    builds may hold an unacknowledged `EventQueue` blob at `("", "", "events")`
    (the empty primary namespace stays in `LDK_NAMESPACES`). Startup decodes it
    in FIFO order, replays each event idempotently (deriving `lr_` `finalised`
    from `Node::is_claim_committed` so uncommitted legacy receives stay
    unfinalised until LDK replays `PaymentClaimed`), and removes
    `("", "", "events")` non-lazily only after every event replays cleanly. A
    `PaymentFailed` still queued there across the step to schema 7, for a send
    with no attempt number, leaves that send failed with no reason, because the
    `tender / sends` record that would have held it is gone.
  - **`open_invoices` repair** lists only `tender / open_invoices`, reads only
    the referenced `tender / invoices/<h>` keys (it never scans all historical
    `invoices` or rebuilds a cache via `list_payments`), and queries
    `Node::inbound_payment_by_hash`:
    - remove `open_invoices/<h>` (deduplicated and batched in chunks of at most
      `MAX_BATCH_OPS`, with no event raised, spec 01) only on an authoritative
      `ErrorKind::NotFound` from `invoices/<h>`, on `Claimed`, or on an
      authoritative `None` with `now > deadline`;
    - retain `open_invoices/<h>` untouched in these cases:
      - `invoices/<h>` fails to decode (repair passes over it so reads report
        `500`);
      - `inbound_payment_by_hash` reports `ClaimInProgress` (repair requeues
        its `deadline` into the in-memory deadline set, so expiry stays tracked
        if the claim fails back);
      - the invoice is unclaimed with `now <= deadline` (repair requeues its
        `deadline` into the in-memory deadline set);
    - on any backend or transport error, fail startup rather than drop index
      entries.
- **Direct `EventSink` delivery and Phase 1 / Phase 2 split.** LDK Node
  (`crates/ldk-engine`) delivers events directly to Tender's `EventSink` rather
  than persisting an intermediate `EventQueue` key:
  1. **Phase 1 (`EventSink::on_event`).** Runs synchronously before the engine
     producer advances its durable state (`payment_store` `emitted_claim_ids`,
     BDK changeset persistence, `ChannelManager` persistence, or tracker
     cleanup). Tender persists its own durable updates idempotently (writing
     newly settled `lr_<claim_id>`, `od_<payment_id>`, `ab_<txid>`, and
     `cc_<channel_id>` rows with `finalised: false`, co-writing
     `onchain_payments` / `splice_ins` with their activity rows in one atomic
     `write_batch`, fencing on-chain send failure reports, and capturing
     deferred direct-broadcast intents only after the batch commits) and returns
     a consuming `EventCommit`.
  2. **Engine commit and `EventCommit::release()`.** The engine producer
     commits its durable state (for `EventHandler`, after draining the current
     `ChannelManager` event batch; for `Wallet`, after `KVStoreWalletPersister`
     commits) and only then calls `EventCommit::release()`, which publishes
     fenced send reports and enqueues post-commit work into Phase 2.
  3. **Phase 2 (post-commit worker).** Serialises non-blocking follow-up work:
     flipping committed `lr_<claim_id>`, `od_<payment_id>`, `ab_<txid>`, and
     `cc_<channel_id>` rows to `finalised: true` (including post-scan startup
     finalisation of crash-left committed rows), removing paid invoice
     deadlines, broadcasting SSE events, executing deferred direct broadcasts,
     settling open on-chain sends, driving splice-ins, expiring due invoices,
     and running atomic activity checkpointing and reconciliation.
- **Atomic activity checkpointing and legacy `pending_delete` recovery.**
  Pruning of `tender / activity` runs in Phase 2 strictly after
  `EventCommit::release()`. It is serialised with upserts and reconciliation
  under one writer lock, and it never folds unfinalised entries (`Pending` or
  pre-commit `lr_`, `od_`, `ab_`, and `cc_` rows) or refuses writes.
  - Because `2 * PRUNE_BATCH < MAX_BATCH_OPS` (checked at compile time), every
    new prune removes up to `PRUNE_BATCH` (`50`) folded rows from `tender /
    activity`, removes any companion `tender / activity_meta /
    close_txs_<channel_id>` keys for folded `cc_` rows, and writes `tender /
    activity_meta / checkpoint` with the updated `checkpoint_balance`,
    `checkpoint_count`, and empty `pending_delete` in one atomic `write_batch`.
    The in-memory index applies the prune only after `write_batch` returns
    `Ok(())`.
  - Stores upgraded from older builds may hold a non-empty `pending_delete` in
    `checkpoint`. Startup and checkpoint steps resume legacy `pending_delete`
    recovery by chunking removals (keeping each `cc_<channel_id>` and its
    companion `close_txs_<channel_id>` delete in the same chunk, capping
    non-final chunks at `MAX_BATCH_OPS`, and writing the cleared `checkpoint` in
    the final chunk) without re-adding `checkpoint_balance`.
  - If a live upsert reuses a key still listed in a legacy `pending_delete` (for
    example, a retried `ls_` send or a late sweep updating a `cc_` close), the
    upsert folds the `checkpoint` update (reversing the key's folded delta and
    count if the old row is still on disk, or only removing the key from
    `pending_delete` if the old row was already deleted) into the same atomic
    `write_batch` as the reused row (and any updated `close_txs_<channel_id>`).
  - Any error or cancellation across a batch that touches `checkpoint`
    invalidates the cached `checkpoint` and resets the in-memory index to rescan
    from the store (`SuspendedScanPending` until the next `run_index_scan`
    completes); a batch touching only an activity row invalidates the in-memory
    index.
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

- **Payment-hash index and pre-`claim_funds` barrier** (`crates/ldk-engine`).
  `tender / payment_hashes / <payment_hash_hex>` names the inbound and the
  outbound payment of a hash. Where both change, an entry is written in one
  batch with the payment record it names, and lookups by hash are serialised
  with claims under a claim lock:
  - inside `LdkEvent::PaymentClaimable`, rejected payments (invalid TLV,
    outbound collision, overcharge, unknown preimage) fail backwards without
    writing the index, so the invoice stays `open` and retryable. Once checks
    pass, and immediately before `channel_manager.claim_funds(preimage)`, LDK
    Node durably writes the payment's record and its `inbound` id in the hash's
    entry, the barrier, in one batch. If that write fails, it returns
    `Err(ReplayEvent())` without calling `claim_funds`.
    `LdkEvent::PaymentClaimed` marks the record `Succeeded` and ensures the
    entry in one batch.
  - **Which record an inbound payment is.** The one under the event's
    `PaymentId`, else the one under `PaymentId(payment_hash.0)` if that is
    inbound, and never the one the index names: a second payment of a paid
    invoice has its own record and cannot change the first. An event without a
    `PaymentId` has only `PaymentId(payment_hash.0)`, and is refused if a send
    holds that id, failed or not. `PaymentClaimed` cannot be refused, as the
    funds are already claimed: it is logged and leaves the send's record alone,
    checked before the payment is reported and again before it is written.
  - **Which send the entry names.** Sends with different `PaymentId`s can share
    a hash, as when a BOLT 12 recipient reuses one, and the entry names one of
    them. A later send takes the place of a `Failed` one, and of a `Pending` one
    unless it has itself failed. It never takes the place of a `Succeeded` one.
    The step to schema 7 applies the same rule. A BOLT 11 send is refused as a
    duplicate while the entry names another id's send that is `Pending` or
    `Succeeded`. An entry that names the send of another hash is corrupt, and is
    never written over by a send.
  - **Circular payments.** An inbound payment is refused while the hash's
    outbound payment is `Pending` or `Succeeded`, checked under the lock that is
    held through `claim_funds`. A failed send does not block its invoice. A
    replayed claim that is already recorded is not refused, because its preimage
    may be out. A manual claim is checked when the payment arrives and again
    when it is claimed.
  - **Qualifying `Claimed` predicate**: `PaymentKind::Bolt11 { hash, .. }` with
    `hash == payment_hash`, `PaymentDirection::Inbound`, and
    `PaymentStatus::Succeeded` (never `Outbound`, `Pending`, `Failed`, or
    non-Bolt11).
  - **`Node::inbound_payment_by_hash(&payment_hash)` outcomes** (fail closed on
    uncertainty, with no `list_payments` fallback scan):
    - `Claimed { details: PaymentDetails }`: the hash's inbound id or the O(1)
      `PaymentId(payment_hash.0)` probe matches the qualifying predicate. The
      invoice reads `paid`.
    - `ClaimInProgress { payment_id: Option<PaymentId> }`: `tender / payments /
      <payment_id>` has not yet reached qualifying `Succeeded`, and either the
      durable barrier exists (with `Some(payment_id)`) or a pending inbound HTLC
      or claim arrived in `ChannelManager` before a barrier was written
      (`None`). `GET /invoices/{payment_hash}` answers `503` (never `expired`),
      and expiry and repair defer until `PaymentClaimed` completes. A crash
      between the barrier write and `ChannelManager` progress, or an attempt-A
      timeout followed by an attempt-B retry on the same hash, can leave the
      barrier behind. In those cases, expiry and repair defer until
      `ChannelManager` authoritatively reconciles current attempts and proves
      that no pending inbound HTLC or queued `PaymentClaimed` remains and that
      `tender / payments / <payment_id>` is not `Succeeded`. The single lookup
      that finds this clears the barrier, and a caller that stops waiting does
      not stop that write: on VSS an abandoned one would freeze every later
      money-state write (spec 06).
    - `None`: there is no barrier and no pending LDK claim, and that probe is
      absent or non-qualifying. This is an authoritative unclaimed miss.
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
  - Ordinary startups never scan `list_payments`: the step to schema 7 builds
    the index once.
- **Point lookups**:
  - `GET /invoices/{payment_hash}`: one `KVStore::read` of `tender / invoices /
    <payment_hash_hex>` and one O(1)
    `Node::inbound_payment_by_hash(&payment_hash)`;
  - `GET /payments/{payment_hash}`: one O(1)
    `Node::payment_by_hash(&payment_hash)`, whose outbound record holds the
    send's amount and why its latest attempt failed;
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
    order stays stable across updates, External evidence). `tender / activity`
    serves pages immediately, before the background index scan finishes. It
    skips keys that are listed in `pending_delete` or already removed by
    concurrent Phase 2 pruning. It surfaces corrupt or unreadable rows as
    entry-level problems without failing valid neighbours. It attaches
    `checkpoint` summary metadata on the final page only.

### Local single-instance lock

- Before opening a local store in `<data_dir>/<network>/`, the local store
  adapter takes a non-blocking exclusive OS file lock (`File::try_lock` /
  `flock(LOCK_EX | LOCK_NB)`) on `wallet.lock`.
- The lock and every store under it go through one path. Before the lock, a
  relative data dir is resolved against the working directory once, and the
  network's directory is canonicalised once. So neither a later change of
  working directory nor a link retargeted on the path puts another directory's
  store under this lock. A path that is not UTF-8 is refused, because LDK Node
  takes its storage dir as a string: the absolute path is refused before
  anything is created, and the canonical path is refused before the lock.
- Tender never removes `wallet.lock`. While the wallet runs, the host must not
  unlink or replace it, must not rename or replace any component of the
  canonical path, and must open the database only under this lock.
- A locked directory refuses start before reading wallet records or node state,
  naming `wallet.lock`. A start that fails releases the lock once the opened
  store (if any) finishes closing and drops. Once opened, `wallet.lock` is
  owned by `LockedStore<SqliteStore>` (wrapped inside `FaultyStore` when
  `fault-injection` is enabled), so `SqliteStore::drop` drains submitted
  non-lazy writes, closes SQLite, and checkpoints the WAL before
  `LockFile::drop` unlocks `wallet.lock`. On a clean `Wallet::stop`, the lock
  releases once the last `Arc` to `LockedStore` drops (after any disconnecting
  peer socket tasks release their node handles); on an unquiescent stop or
  fail-stop, it stays held until every in-flight store operation drops, or the
  process exits and the OS closes its descriptors.
- `Wallet::start_with_store` never touches `wallet.lock` or calls
  `File::try_lock` (which returns `Unsupported` on targets such as `espidf`,
  External evidence). Spec 05 specifies remote VSS single-instance enforcement.

### Contract for a host's own `KVStore`

A host that passes a custom `PaginatedKVStore + BatchKVStore` to
`Wallet::start_with_store` must uphold:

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
   removal (External evidence).
   After a `write` or `remove` reports an error or is abandoned, the store's
   visible state equals its durable state before the next build reads it, so a
   reader then sees only what survives a crash. A fail-stop's recovery rests on
   this (spec 01, Failure modes, which states what breaking it costs). On SQLite
   it is an assumption, not a proof (External evidence).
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
9. **Atomic multi-key batches (`BatchKVStore::write_batch`).** Every call
   applies all `BatchOp::Put` and `BatchOp::Remove` operations atomically in one
   durable transaction (all commit or none commit), with no silent sequential
   fallback:
   - an empty `ops` slice returns `Ok(())` without mutating storage;
   - `ops.len() > MAX_BATCH_OPS` (`999`) or duplicate `(primary, secondary,
     key)` triples return `ErrorKind::InvalidInput`;
   - namespace and key validity follow Contract #5;
   - per-key synchronous call order is preserved across single-key and batch
     calls (any op whose key already committed a strictly newer call is
     superseded without overwriting newer state);
   - `Put` items are applied in caller `ops` order so creation-order pagination
     (Contract #6) preserves caller order;
   - removing an absent key is a no-op and never rolls back sibling puts.

   On VSS deployments, callers must stay within both `MAX_BATCH_OPS` (`999`,
   leaving one slot for `vss_freshness_manifest` under `vss-server`'s
   `1000`-item `PutObjectRequest` limit) and the server's `maxRequestBodySize`
   HTTP limit (External evidence).

## Failure modes

| Failure | What the user sees | Who holds the funds |
|---|---|---|
| Local data dir holds `fs_store/` without `ldk_node_data.sqlite` on `Wallet::start` | Start refused (`StartError::LegacyStore` naming both paths and telling the user to move `fs_store/` aside) | Unaffected; nothing moved |
| Local data dir created before `store.mode` existed (holds `ldk_node_data.sqlite` with LDK state and no `tender` namespace) | Start refused (`TenderNamespaceMissing`) with no in-place adoption or recovery action; close its channel, then recreate the data dir | The wallet's, on chain once the channel closes; a channel left open when the dir is deleted returns to the wallet only after the LSP force-closes it |
| Configured backend or VSS endpoint disagrees with `store.mode`, `store.mode` is `ready` for SQLite with `ldk_node_data.sqlite` missing, or VSS starts on a dir holding local SQLite or `fs_store/` | Start refused naming mismatch or missing/existing store; nothing recreated or overwritten | Unaffected; nothing moved |
| SQLite effective `journal_mode` is not `wal` or effective `synchronous` is below `FULL` | Start refused naming effective pragma values | Unaffected; nothing moved |
| Local store cannot be opened, or wallet schema migration fails | Start refused naming store and cause; nothing recreated | Unaffected; nothing moved |
| Store holds newer `schema_version`, `migration` with `to_version > KNOWN`, cross-network `schema_version`, or orphan `tender` keys with no `schema_version` | Start refused naming versions, network or marker | Unaffected; nothing moved |
| Second local daemon starts on the same data dir and network | Refused before opening store, naming `wallet.lock` | Unaffected; nothing moved |
| Local data dir is on a network filesystem (NFS) | `WAL` fails closed where shared memory is unsupported; `flock` is emulated with `fcntl` locks, and SQLite locking over NFS is unreliable (External evidence) | At risk if a host bypasses WAL and runs two instances or corrupts SQLite on NFS |
| LDK Node's `onchain_tx_records` record of an on-chain payment is corrupt, is not among the 32 newest (a later row), and that payment's transaction changes state (known limitation) | LDK Node cannot write the change, so it persists no later on-chain sync and retires no lock until the record is repaired; on `bitcoind` RPC the blocks queued in memory meanwhile grow. Its transaction is not evicted from the wallet | The wallet's |
| Another program (not Tender) runs LDK Node on a local data dir while Tender does | Nothing refuses it until `SqliteStore` and `FilesystemStoreV2` take the lock upstream (Open questions) | At risk: two nodes overwrite each other's channel state (inference) |
| Local disk lost with no backup, mnemonic kept | Restore starts a fresh store; seed-only recovery applies (spec 02, Failure modes) | On-chain: wallet's. Channel balance: awaits LSP force-close and static `to_remote` sweep. Pending HTLCs: not wallet's |
| Crash between writing `open_invoices/<h>` and `invoices/<h>`, or between updating `invoices/<h>` and removing `open_invoices/<h>` | Nothing visible; exclusive startup repair heals before requests are served | Unaffected |
| Crash after both `open_invoices/<h>` and `invoices/<h>` succeed before create response reaches caller | Invoice sits open with no caller holding its string and expires normally | Unaffected; nothing moved |
| Daemon is killed, or quit with a second signal while starting or stopping | Next start resumes from what LDK Node last persisted (`ChannelManager` written before the `ChannelMonitor`s it changed, External evidence); on VSS, follow spec 05 lease recovery | Unaffected |
| `tender` namespace wiped while LDK state or a `ready` marker remains | Refused at start (`TenderNamespaceMissing`, releasing VSS lease cleanly per spec 05), blocking on-chain send retries until explicit recovery acknowledges ledger loss. Residual undetectable loss: selective deletion of individual `onchain_payments/<id>` keys while `schema_version` remains, or full store wipe + seed-only restore | Stopped while refused (subject to spec 01's `to_self_delay`). Once resumed, custody unaffected; **payment-safety failure**: reusing a prior `id` after `onchain_payments` loss risks duplicate on-chain sends (spec 03) |
| Shared store backend fails while running (disk full, I/O error, VSS down) | Both Tender and LDK persistence fail; LDK panics on unrecoverable persistence failure (External evidence); on VSS, transient outages without unrecoverable persistence failure are ridden out (spec 05) | Unaffected while stopped, within `to_self_delay` |
| A payment-store call on a send's path, or a write of the wallet's lock records (spec 03), has an unknown outcome (a write that returned an error or was abandoned) | The node fail-stops: every send answers `503 fail-stopped`, the node stops itself, receiving included, and `tenderd` exits 74 without draining, so every connection drops without a response (spec 01). A known limitation: one storage error stops the whole node until a restart. There is no sends-only mode, and the only recovery is the restart, which the deployment runs. A persistent fault, such as a full disk or a read-only filesystem, crash-loops the node until the operator fixes the store; the first exit is 74, a later one can fail earlier with 1 on Tender's own writes or 101 on the file logger. A backend that hangs hangs the call; LDK Node adds no deadline | As spec 01's fail-stop row. While it is down the node is offline like any stopped node: an inbound HTLC left unresolved near its expiry can make the LSP close the channel on chain, and a revoked commitment broadcast then goes unpunished if the outage outlasts `to_self_delay` |
| Phase 1 `EventSink::on_event` hits a transient KV I/O or node error | Returns `EventSinkError::Transient`: the engine producer backs off (waking immediately on shutdown) and replays without committing engine state or releasing `EventCommit`. A lasting `Transient` error blocks LDK's receive queue until the store recovers or the node stops, and settled-snapshot reconciliation may temporarily record a phantom `Unattributed` row if it observes settled funds ahead of the delayed `lr_` entry | Unaffected (shared-backend row applies if backend is down) |
| Phase 1 or Phase 2 hits a permanent event error (such as a corrupt payment record) | Subscriber channels close independently so `/events` answers `503` (spec 01), while Phase 2 stays alive to finish pending broadcasts and receive finalisations and inbound receives keep running (trade-off: live SSE stops until restart so payment receiving is not halted by an unrelated permanent error). For `PaymentClaimed`, LDK Node still completes its `Succeeded` and barrier writes so the paid invoice reads as paid | Unaffected |
| Batch expiry check or `open_invoices/<h>` removal fails in Phase 2 | Zero `InvoiceExpired` emitted. A transient error schedules Phase 2 backoff retry; a permanent error closes `/events` subscribers (`503`) while Phase 2 stays alive for receives and broadcasts. Evaluation or removal errors report `Unhandled::Expiry` naming the unresolved `payment_hashes`; join failure reports `Unhandled::ExpiryUnfinished` naming the full `due` slice. Already-removed items still read `paid`/`expired`. Remaining entries re-evaluate on retry or next startup repair (retaining corrupt, `ClaimInProgress`, and clock-rolled-back `Open`). Subscribers re-read on stream end (spec 01) | Unaffected (shared-backend row applies if backend is down) |
| Accepted inbound claim in flight (between pre-`claim_funds` barrier, `claim_funds`, `PaymentClaimed`/`ReplayEvent`, and `tender / payments` update to `Succeeded`, including across restarts) | `Node::inbound_payment_by_hash` returns `ClaimInProgress`: `GET /invoices/{payment_hash}` answers `503` (never `expired`) and expiry/repair defer until `Succeeded` (or `ChannelManager` proves no HTLC/`PaymentClaimed` remains after a pre-`claim_funds` crash) | Unaffected; never flips `expired` to `paid` |
| Single wallet record has version `0`, malformed bytes, or unknown future version (`payments` and `payment_hashes` have their own rows) | Reading that resource answers `500` naming record and version; collection reads carry that `500` in that entry's `problem` while serving the rest of the page; startup repair leaves it untouched; start, event loop and `/balance` pass over it; `onchain_payments/<id>` retry/bump answer `500` (spec 01, spec 03) | Custody unaffected; open-invoice payments still claim |
| A `splice_ins` record of version `1`, which names only the last `txid` signed, is read after an upgrade and an earlier candidate confirms | The splice-in fails as `conflicted` and its `si_` entry finalises so, although the splice succeeded | Unaffected; the splice pays the wallet's own channel whichever candidate confirms |
| A build on an older schema opens a store a newer build has started on | Start refused naming both schema versions, or the `migration` marker of an unfinished step, whether or not the store holds a payment; there is no way back to the older build | Unaffected; nothing moved |
| Legacy two-phase activity checkpoint interrupted after Phase 1 wrote `pending_delete` | Next startup or checkpoint attempt deletes remaining `pending_delete` keys in `MAX_BATCH_OPS` chunks and clears `pending_delete` without re-adding `checkpoint_balance`; reusing a key folds the `checkpoint` unpend into the same atomic batch as the row | Unaffected; activity totals stay exact |
| Transient KV I/O failure during background activity index scan | Index remains unready and reconciliation/pruning stay suspended until a retry completes the scan; paginated activity reads continue serving directly from `tender / activity` | Unaffected |
| A payment or inbound pointer of a store on schema `6` or older cannot be decoded at the step to schema `7` | Start refused naming its namespace and key, before anything is written. The older build still opens the store | Unaffected while stopped, within `to_self_delay` |
| The step to schema `7` is interrupted | Before the last batch, the next start finishes it. After it, old records still waiting to be removed stay for good: they cost space and nothing reads them | Unaffected; nothing moved |
| One of the 50 newest `tender / payments` records or the 32 newest `onchain_tx_records` is corrupt | Start refused, because LDK Node fills its caches from them: the error says the store could not be read, and the log names the kind of record but not its key. Every start is refused until the record is repaired | Unaffected while stopped, within `to_self_delay` |
| An older `tender / payments` record or a `tender / payment_hashes` record is corrupt, one turns so while the node runs, or an index entry names the send of another hash | Reads of that payment or invoice answer `500`, or the entry's `problem` in a page. An entry naming another hash's send leaves invoice reads alone, as they use only the inbound id. A send to its invoice is refused, and an activity event that needs the record suspends reconciliation until the next start. An incoming payment with that hash cannot be claimed, nor the end of a send recorded under an id the entry does not name: LDK's event replays and holds up those behind it until the record is repaired | An incoming payment stays in its HTLC, and the LSP can close the channel on chain if it is unresolved near its expiry. All else is the wallet's |
| A `PaymentClaimed` without a `PaymentId`, queued by an older LDK, finds a send under `PaymentId(payment_hash.0)` | The send's record stays as it was and the payment gets none, so its invoice never reads `paid`. It is reported only if the send was made while the report was under way. The log names the hash | The wallet's |
| The wallet pays its own BOLT 12 offer (known limitation) | The send has no payment hash while it is pending, so the circular-payment check cannot see it and the payment to itself settles | The wallet's, less the routing fee |

## Boundaries & constraints

This spec owns store selection and features, local data-dir binding
(`store.mode`), local single-instance locking (`wallet.lock`), SQLite
durability, the `tender` namespace layout, schema versioning, startup repair,
O(1) queries and pagination, and the custom `KVStore` contract.

It does not own:

- Remote VSS identity, authentication, server-side `lease_epoch` and handoff
  (spec 05).
- VSS conditional versioning, `vss_freshness_manifest`, and optional
  `FreshnessCell` rollback detection (spec 06).
- Domain record contents and state machines (spec 01 for invoices and
  Lightning sends; spec 03 for `splice_ins`/`onchain_payments` and direct-send
  operation IDs).
- Mnemonic storage and seed-only recovery (spec 02).
- Daemon directory layout `<data_dir>/<network>/` (spec 01, The data dir).

`tender-ldk-engine`, `rust-lightning` and `lightning-liquidity` own their KV
namespaces; Tender owns `tender`, where `tender-ldk-engine` reads and writes
only `payments` and `payment_hashes`. Every pin update rechecks their primary
namespaces to confirm that `tender` has no other use. The files to check are
`crates/ldk-engine/src/io/mod.rs`, `crates/ldk-engine/src/payment/migration.rs`,
`crates/ldk-engine/src/payment/reservation.rs`,
`crates/ldk-engine/src/payment/tombstone.rs`,
`crates/ldk-engine/src/wallet/static_remote_sweep.rs`,
`lightning/src/util/persist.rs`, and `lightning-liquidity/src/persist.rs`. The
wipe guard lists every one of those namespaces.

`crates/ldk-engine` (`tender-ldk-engine`) patches beyond upstream LDK Node
required by this spec (each offered upstream):

- **`SqliteStore`**:
  - set `PRAGMA journal_mode = WAL` and `PRAGMA synchronous = FULL`, verify the
    effective pragmas on open, and refuse incompatible settings;
  - delete lazy removals in one background transaction per contiguous run.
- **`EventSink`**: deliver engine events synchronously to `EventSink::on_event`
  before committing producer state, returning a consuming `EventCommit`
  released only after the producer commits; retain `decode_legacy_event_queue`
  and `("", "")` in `LDK_NAMESPACES` for one-shot upgrade drain of legacy
  `("", "", "events")` keys.
- **`PaymentStore` / `Node`**: Lightning payment records and on-chain
  transaction records in separate namespaces (`Node::payment_record` and
  `Node::onchain_tx_record`), and a durable index from payment hash to inbound
  and outbound `PaymentId`, which is also the pre-`claim_funds` barrier, with
  these properties:
  - written in one batch with the record it names: when a send is reserved, when
    an event settles it, when a payment is removed, immediately before
    `claim_funds` on an accepted `PaymentClaimable` (never on rejected
    payments), and in `PaymentClaimed`;
  - exposes the send of a hash via `Node::payment_by_hash`;
  - exposed via `Node::inbound_payment_by_hash` (single lookup serialised with
    claim processing) and `Node::inbound_payments_by_hash` (read-only batched
    lookup with per-entry corruption isolation);
  - returns `Claimed` (qualifying inbound Bolt11 `Succeeded` only),
    `ClaimInProgress`, or `None`.

Hard constraints:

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
  (`RuntimeFlavor::MultiThread`, External evidence) on every store path,
  including custom `PaginatedKVStore` backends.
- Every key and namespace under `tender` conforms to
  `KVSTORE_NAMESPACE_KEY_ALPHABET` and `KVSTORE_NAMESPACE_KEY_MAX_LEN`, and
  every value but those of `payments` starts with a 1-byte format version.
- Tests verify the `payment_hashes` pre-`claim_funds` barrier across
  an attempt-A timeout followed by an attempt-B retry on the same payment hash,
  and a crash between writing the barrier and `ChannelManager` progress.

## External evidence

### LDK Node

Wallet-engine references below are in `crates/ldk-engine` (extracted from
`amackillop/ldk-node` `6d3123f`, checked 2027-01-01).

- **Builders, features, runtime and logger**: `Builder` exposes `build`
  (`storage-sqlite`, `crates/ldk-engine/src/builder.rs:827`),
  `build_with_vss_store*` (`storage-vss`, `:870`), and `build_with_store<S:
  PaginatedKVStore + BatchKVStore + Send + Sync + 'static>` (`:1035`); our LDK Node fork
  (`6d3123f`, checked 2027-01-01; previously checked at `cc477bc` on
  2026-12-18) also had `build_with_postgres_store` (`storage-postgres`) and
  `build_with_fs_store` (`storage-filesystem`, returning
  `Result<Node, BuildError>` without a `KVStore` handle, with `fs_store`
  `pub(crate)` and `lightning_persister` not re-exported). Cargo features
  (`crates/ldk-engine/Cargo.toml:13-17`): `storage-sqlite =
  ["dep:sqlite-thin"]`, `storage-sqlite-bundled = ["storage-sqlite",
  "sqlite-thin/bundled"]`, `storage-vss = ["dep:vss-client", "dep:prost"]`.
  `sqlite_store` and `vss_store` are `pub mod`
  (`crates/ldk-engine/src/io/mod.rs:196, 209`). `setup_runtime`
  (`crates/ldk-engine/src/builder.rs:1045`) rejects any runtime other than
  `RuntimeFlavor::MultiThread` on every builder path.
  `Config::storage_dir_path` (`crates/ldk-engine/src/config.rs:268, 405`,
  default `"/tmp/ldk_node"` at `:131`) is read by `setup_logger`
  (`crates/ldk-engine/src/builder.rs:2227-2259`) when the logger is `None` or
  `LogWriterConfig::File { log_file_path: None, .. }`, which defaults to
  `<storage_dir_path>/ldk_node.log` (`DEFAULT_LOG_FILENAME`,
  `crates/ldk-engine/src/config.rs:128`), and is never read on
  `build_with_store` (`:1035`) when the logger is `Log`, `Custom`, or `File`
  with an explicit path.
- **SQLite durability, permissions, runtime, lazy removals and pagination**:
  our LDK Node fork `cc477bc` (checked 2026-12-18;
  `src/io/sqlite_store/mod.rs:34, 48, 53-80, 128-185, 246-340, 609-625`;
  `src/builder.rs:782`) previously inherited SQLite's `DELETE` + `FULL`
  defaults. In `crates/ldk-engine`, `Builder::build`
  (`crates/ldk-engine/src/builder.rs:827`) opens `SqliteStore` at
  `ldk_node_data.sqlite` (`SQLITE_DB_FILE_NAME`,
  `crates/ldk-engine/src/io/sqlite_store/mod.rs:38`) inside
  `create_dir_all_private` (`crates/ldk-engine/src/io/utils.rs:56`, `0o700` on
  newly created dirs only), creates new DB files mode `0600` on Unix without
  tightening existing ones (`crates/ldk-engine/src/io/sqlite_store/mod.rs:661`),
  and takes no OS file lock. On open it sets `PRAGMA main.journal_mode = 'wal'`
  and `PRAGMA main.synchronous = 'FULL'` before reading `user_version` or
  running migrations, reads both effective values back, and refuses to open
  with `DurabilityModeError` (`configure_durability`,
  `crates/ldk-engine/src/io/sqlite_store/mod.rs:61-182, 685`), which
  `Builder::build` maps to `BuildError::KVStoreDurabilityModeUnsupported`
  (`crates/ldk-engine/src/builder.rs:266, 2276-2306`). It owns one SQLite
  `Connection` and plain `next_sort_order: i64` on a single `"ldk-node-sqlite"`
  FIFO worker thread (`crates/ldk-engine/src/io/sqlite_store/mod.rs`),
  enqueuing every operation synchronously before returning its future and
  replying via non-blocking `oneshot` channels. Contiguous waiting `lazy: true`
  removals share one SQLite transaction, while intervening writes or other
  non-lazy operations split batches to preserve FIFO order; non-lazy removals
  still finish before they return. A failed batch is rolled back and logged and its keys stay, and a
  left-open transaction panics the worker so subsequent operations fail with
  `io::ErrorKind::BrokenPipe`. Dropping the store discards queued lazy
  removals, drains every already-submitted non-lazy operation, joins the worker
  so `Connection` drops (checkpointing and unlinking `-wal`/`-shm`), and logs
  if the worker panicked. `list_paginated` uses `PAGE_SIZE = 50` and
  `idx_*_paginated` (`ORDER BY sort_order DESC, key ASC LIMIT 51`);
  `sort_order` initialises to `MAX(sort_order) + 1`, upserts preserve
  `sort_order`, tokens are decimal `i64` strings, and unparseable tokens return
  `io::ErrorKind::InvalidInput`.
- **`VssStore` pagination and decode errors**
  (`crates/ldk-engine/src/io/vss_store.rs:91, 1119-1162, 1164-1214, 1789-1792`):
  `PAGE_SIZE = 50`; `list_keys` maps `VssError::InvalidRequestError` (when a
  token was supplied) to `io::ErrorKind::InvalidInput` (`:1141-1144`) and filters
  empty `next_page_token` to `None` (`:1160`); `read_internal` maps
  `Storable::decode` failures (`:1201`) to `io::ErrorKind::InvalidData`
  (`:1789-1792`).
- **Persistence failure, `ChainMonitor`, BDK sync and `EventSink`**:
  `process_events_async` panics on unrecoverable persistence failure
  (`crates/ldk-engine/src/lib.rs`). `ChainMonitor` is built deferred
  (`ChainMonitor::new_async_beta(..., true)`,
  `crates/ldk-engine/src/builder.rs`); `Node::stop` cancels monitor-write tasks
  at `5138502` (checked 2026-11-26, `src/lib.rs:1020`; `crates/ldk-engine` now
  waits on `PersisterSpawner` tasks in `wait_on_persister_tasks_async`,
  `crates/ldk-engine/src/runtime.rs`, `crates/ldk-engine/src/lib.rs`);
  `SqliteStore`'s worker drains every submitted non-lazy write synchronously on
  `Drop` (`crates/ldk-engine/src/io/sqlite_store/mod.rs`), while `VssStore`
  runs on the caller's Tokio runtime (`crates/ldk-engine/src/io/vss_store.rs`).
  BDK wallet sync defaults to 80 s (`crates/ldk-engine/src/config.rs`,
  `DEFAULT_BDK_WALLET_SYNC_INTERVAL_SECS`) and `persist_inner`
  (`crates/ldk-engine/src/wallet/persist.rs`) merges changes into
  `latest_change_set.tx_graph` and rewrites the whole `tx_graph` key on every
  non-empty `tx_graph` change. `EventHandler`, `Wallet`, `SpliceWatch`, and
  `Reservations::reconcile` deliver directly to `EventSink`
  (`crates/ldk-engine/src/event.rs`, `crates/ldk-engine/src/wallet/mod.rs`,
  `crates/ldk-engine/src/splice_watch.rs`,
  `crates/ldk-engine/src/payment/reservation.rs`), releasing `EventCommit`
  closures only after batch drain or `KVStoreWalletPersister` commit.
- **Payment-hash index and pre-`claim_funds` barrier** (checked 2027-01-02):
  LDK's events supply a `PaymentId` that differs from
  `PaymentId(payment_hash.0)`. `resolve_inbound_payment_id_stored`
  (`crates/ldk-engine/src/event.rs:1712`) looks a payment up by it, and
  `PaymentClaimed` (`:2977`) returns `Err(ReplayEvent())` on a store or sink
  failure. `PaymentHashIndex` (`crates/ldk-engine/src/payment/hash_index.rs`),
  `InboundPaymentLookup::{Claimed { details }, ClaimInProgress { payment_id },
  None}`, and `Node::{inbound_payment_by_hash, inbound_payments_by_hash,
  payment_by_hash}` (`crates/ldk-engine/src/lib.rs:3882, 3938, 3954`) expose the
  O(1) lookups. The `PaymentClaimable` handler
  (`crates/ldk-engine/src/event.rs:2414`) writes the record and the barrier in
  one batch immediately before it calls `claim_funds` (`:2954-2974`), after it
  has rejected invalid TLVs (`:2431`), over-limit withheld fees (`:2509`),
  unknown preimages and circular payments.
- **Manual-claim path**: `claim_for_id` and `fail_for_id`
  (`crates/ldk-engine/src/payment/bolt11.rs:507, 608`) look up `payment_id` in
  `payment_store` and then act on `ChannelManager` by `payment_hash` only.
  `HTLCHandlingFailed` emits `Event::PaymentReceiveFailed` by `payment_hash`
  without updating `payment_store` to `Failed` (leaving `Pending`,
  `crates/ldk-engine/src/event.rs:3642-3673`),
  `Event::PaymentClaimable.claimable_amount_msat` is net of
  `counterparty_skimmed_fee_msat`, and
  `Config::manually_handle_unknown_bolt11_payments`
  (`crates/ldk-engine/src/config.rs:366`) warns that invoice holders can tie up
  inbound HTLC slots and grow the persisted event queue while unhandled.
  `receive_via_jit_channel_with_offer`
  (`crates/ldk-engine/src/payment/bolt11.rs:931`) hardcodes `payment_hash:
  None` (`receive_inner`, `:115`). Manual zero-conf LSPS2 JIT receives
  hold funding transaction broadcast until `claim_for_id` releases the preimage
  (checked 2026-12-19 at fork `a85058b`, `tests/integration_tests_rust.rs:9206-9229`).
- **KV namespaces** (`crates/ldk-engine/src/io/mod.rs:213-320`,
  `crates/ldk-engine/src/payment/reservation.rs:40`,
  `crates/ldk-engine/src/payment/tombstone.rs:25`,
  `crates/ldk-engine/src/wallet/static_remote_sweep.rs:42`): `""` (`events`,
  `peers`, `node_metrics`, `vss_schema_version`,
  `external_pathfinding_scores_cache`), `onchain_tx_records`,
  `pending_payments`, `outbound_reservations`, `outbound_tombstones`,
  `channel_tx_facts`, `splice_watch` (`""`, `settled`), `lsps2_leases`,
  `lsps2_cache_targets`, `bdk_wallet`, `input_owners`, `prepared_onchain_txs`,
  and `static_remote_sweeps` (whose one key `pending` holds signed sweeps
  stored before broadcast). Two are in `tender`: `payments` (carrying
  `emitted_claim_ids` at odd TLV `1_000_001`) and `payment_hashes`
  (`crates/ldk-engine/src/payment/migration.rs:25-37`).
- **Upstream `TierStore` PR stack** (`github.com/lightningdevkit/ldk-node`
  `#692`, `#1074`, `#1073`, `#871`, checked 2026-12-19): internally
  `TierStore::set_backup_store` accepts any `Arc<DynStore>`, whereas `Builder`
  in `#1074`/`#1073` exposes only `set_backup_storage_dir_path` (hardcoded to
  local `SqliteStore`, not `VssStore`). In `#692` review, `TheBlueMatt`
  (2026-02-26, 2026-04-28) flagged the local-primary, remote-secondary case —
  not wanting to block primary persistence while also not tolerating an
  inability to recover from secondary failures, and warning that if a remote
  backup write fails it would not be obvious that restoring from the "live
  backup" is suddenly unsafe — leading `tnull` (2026-04-28) to propose
  hardcoding backups to local SQLite short term and treating backup write
  failures like primary failures. Review also noted that parallel writes to
  primary and backup remain sound while async writes complete only once both
  succeed, and require call-time per-key versioning so an older unpolled future
  or failed backup write cannot let older state overtake newer primary state.
  `#1073` backfills and resilvers the backup at startup only when a backup is
  first configured or returns after the node ran without it (detected via
  rotated primary generation and local index identity), enumerating primary via
  `MigratableKVStore` (excluding ephemeral data), copying durable values,
  deleting backup-only keys, and writing a completion record last so interrupted
  syncs retry on the next start.

### rust-lightning and lightning-liquidity

All at fork `1e8a300cc`, checked 2027-01-01.

- **`KVStore`, `PaginatedKVStore` and `PageToken`**
  (`lightning/src/util/persist.rs:49-53`): `KVSTORE_NAMESPACE_KEY_ALPHABET` is
  ASCII letters, digits, `_` and `-`; `KVSTORE_NAMESPACE_KEY_MAX_LEN = 120`.
  `KVStore` is single-key only; synchronous call order defines total per-key
  order, `remove` returns `Ok(())` on an absent key, a later `write` cancels or
  overwrites a pending `lazy: true` removal, and docs recommend separating
  concerns by primary namespace first. `PaginatedKVStore` returns keys
  newest-first by creation order; `PageToken` wraps a `String` scoped to one
  `(primary_namespace, secondary_namespace)` pair, with the trait promising
  validity across deleted entries "within a reasonable timeframe" (not across
  restarts). Blanket `Deref` impls exist for `KVStore` and `MigratableKVStore`,
  not `PaginatedKVStore`.
- **`FilesystemStoreV2`**
  (`lightning-persister/src/fs_store/v2.rs:141, 147-220`, `common.rs:284,
  295`): writes via temp file (`fs::File::create`, inheriting umask,
  `common.rs:295`), `sync_all`, `rename` and leaf-dir `sync_all` (ancestor dirs
  from `create_dir_all` at `:284` unsynced), preserves `mtime`, takes no file
  lock, and implements `list_paginated` (`PAGE_SIZE = 50`) by reading the full
  directory, `stat()`ing every file's millisecond `mtime` and sorting in RAM per
  page.
- **`ChannelManager` and persistence ordering**: `ChannelManager` requires
  durable `ChannelMonitorUpdate` persistence before completing
  (`lightning/src/ln/channelmanager.rs:2840-2848`), and
  `lightning-background-processor` persists `ChannelManager` before flushing
  deferred monitor updates (`lightning/src/chain/chainmonitor.rs:405-424`,
  `lightning-background-processor/src/lib.rs:1123-1150`). `claim_funds`
  (`lightning/src/ln/channelmanager.rs:10283`) and `fail_htlc_backwards`
  (`:9942`) key by `payment_hash` only; `ChannelManager` persists
  `claimable_payments` (`:19366`) and unconsumed `PaymentClaimable` events but
  does not regenerate `PaymentClaimable` after consumption and rejects
  duplicate HTLCs for a `pending_claiming_payments` hash with
  `HTLCHandlingFailed` (`:9108-9110`).
  `ChannelManager::has_pending_inbound_payment` (`:4496`) lets
  `PaymentHashIndex::lookup` clear stale barriers only when no pending
  inbound HTLC, claim, or queued claim event remains.
- **KV namespaces** (`lightning/src/util/persist.rs:58-85`;
  `lightning-liquidity/src/persist.rs:31`): `""` (`manager`, `network_graph`,
  `scorer`, `output_sweeper`), `monitors`, `monitor_updates`,
  `archived_monitor_updates`, `archived_monitors`, `lightning_liquidity_state`.
  None uses `tender`.

### SQLite, libsqlite3-sys and sqlite-thin

- **`sqlite-thin` 0.1.0** (LDK Node `666399f`, checked 2026-12-18): requires
  `libsqlite3-sys >= 0.28.0` (lifting the `rusqlite` version constraint) and
  sets a 5,000 ms busy timeout (`src/connection.rs:22`).
- **`libsqlite3-sys` 0.39.1** (checked 2026-12-16 and 2026-12-18): bundles
  SQLite 3.54.1 (`sqlite3/sqlite3.h:149`), patched for `RUSTSEC-2026-0459`.
  Defaults are `PAGER_JOURNALMODE_DELETE = 0` and `SQLITE_DEFAULT_SYNCHRONOUS =
  2` (`FULL`, `sqlite3/sqlite3.c:17039, 18662-18664, 63883`). In `DELETE` mode,
  `sqlite3OsDelete` syncs the parent directory only under `EXTRA`
  (`sqlite3.c:61115-61119, 62638-62650`). Its Unix VFS gives journal, WAL and
  `-shm` files the database file's mode (`findCreateFileMode`,
  `unixOpenSharedMemory`, `sqlite3.c:45688, 47092`).
- **SQLite durability, WAL recovery and NFS** (SQLite docs:
  `https://sqlite.org/pragma.html#pragma_synchronous`,
  `https://sqlite.org/howtocorrupt.html`, `https://sqlite.org/wal.html`,
  `https://sqlite.org/walformat.html` §3; checked 2026-11-20, 2026-12-18 and
  2026-12-22): "FULL is atomic, consistent, isolated, and durable (ACID) in WAL
  mode ... FULL is not necessarily durable across a power loss in rollback mode,
  so if durability is desired, it is best to set the synchronous mode to EXTRA."
  "EXTRA is no different from FULL in WAL mode." SQLite over NFS has unreliable
  locking and unsupported WAL. WAL recovery keeps the WAL up to "the last valid
  commit frame in WAL", stopping at the first invalid frame
  (`sqlite3.c:68413-68428`); a commit writes its commit frame and then syncs the
  WAL (`sqlite3.c:71123-71171`).

### vss-server

- **Pagination, batch limits, and token validation** (`6b123c1`, checked
  2027-01-01; `impls/src/postgres/sql/v0_create_vss_db.sql:9`,
  `impls/src/postgres_store.rs:39-87, 292, 391-397, 689-775, 829-1037`):
  `sort_order` is `BIGSERIAL NOT NULL UNIQUE`, untouched by upsert, and
  `transaction_items` are inserted in request order;
  `LIST_KEY_VERSIONS_MAX_PAGE_SIZE = 100`; `MAX_PUT_REQUEST_ITEM_COUNT = 1000`
  (bounding `MAX_BATCH_OPS` to `999` so `vss_freshness_manifest` fits in the
  same `PutObjectRequest`); duplicate keys across `transaction_items` and
  `delete_items`, empty leased requests, and oversized payloads (HTTP `413`
  against the server's `maxRequestBodySize`) are rejected; absent keys in
  `delete_items` roll back the transaction with `ConflictError`; tokens are
  decimal `sort_order` strings, and `decode_page_token` rejects non-integers or
  negative values with `VssError::InvalidRequestError`.

### BOLT 2

- ***Message Retransmission*** (`bkb_lookup_bolt 2`, checked 2026-12-19): when
  `next_revocation_number` is greater than expected and
  `your_last_per_commitment_secret` is correct for `next_revocation_number - 1`,
  the fallen-behind node "MUST NOT broadcast its commitment transaction" and
  "SHOULD send an `error` to request the peer to fail the channel"
  (*Requirements*); "The `error` returned by the fallen-behind node should make
  the other node drop its current commitment transaction to the chain. The
  other node should wait for that `error` to give the fallen-behind node an
  opportunity to fix its state first (e.g by restarting with a different
  backup)" (*Rationale*).

### Rust std and Linux OS semantics

- **`File::try_lock`** (`rustc 1.99.1`, `58cf8f9c3`, checked 2026-12-18;
  `library/std/src/sys/fs/unix.rs:1369-1402`): calls `libc::flock(fd, LOCK_EX |
  LOCK_NB)` on major Unix targets; other Unix targets including `espidf` return
  `Unsupported`.
- **`flock(2)` and NFS** (Linux man-pages 6.20, 2026-02-08; checked 2026-12-18):
  released when all file descriptors to the open file description close;
  emulated with process-scoped `fcntl(2)` locks over NFS (`fcntl_locking(2)`).
- **Page-cache state after a failed `fsync`** (Jonathan Corbet, "PostgreSQL's
  fsync() surprise", LWN, 2018-04-18, `https://lwn.net/Articles/752063/`,
  checked 2026-12-22): after a failed buffered writeback on Linux, filesystems
  typically discard affected pages and mark them clean, and a later `fsync()` on
  a newly opened descriptor returns success. Inference (not demonstrated): a
  SQLite WAL sync that errors after writing the commit frame, or an abandoned
  blocking write between frame and sync, can leave a frame that a restart
  recovers from the page cache and a later power loss or discard loses, and
  which writes are lost together is not established.

## Open questions

- **Upstream locks in `SqliteStore` and `FilesystemStoreV2`.** Carried from spec
  01: `wallet.lock` refuses a second Tender wallet, but not another program
  running LDK Node on the same directory. Settled by an exclusive lock inside
  LDK Node's `SqliteStore` and `lightning-persister`'s `FilesystemStoreV2` (once
  upstream MSRV reaches Rust 1.89's `File::try_lock`).
- **Migrating between store backends.** Moving an existing wallet between SQLite
  and VSS (or another `PaginatedKVStore`) is not specified.
  `MigratableKVStore::list_all_keys` covers LDK's namespaces and `tender`, so an
  offline migration command can copy every key once needed. Copying keys
  replaces creation order with copy order and invalidates existing list cursors.
- **Whether to persist `network_graph` and `bdk_wallet` to the store.** An RGS
  sync at start may be fast enough to skip persisting `network_graph`.
  Persisting `bdk_wallet` likely avoids a long on-chain rescan, at the cost of
  rewriting the whole `tx_graph` key on every non-empty sync (default 80 s
  interval, External evidence). Settled by measuring cold-start time and write
  volume with and without persisting each, before changing LDK Node's
  persistence path.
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

  It is built upstream on LDK Node's `TierStore` stack (External evidence),
  rather than as a Tender-only store. Open design questions:
  - *Synchronous replication and specs 05/06*: how local-primary plus VSS
    composes with spec 06 and spec 05. With spec 06 (`vss_freshness_manifest`
    and `FreshnessCell`), rollback detection on a host with authoritative local
    state becomes a re-sync of VSS from the local primary instead of a refused
    start. Spec 05 covers the server lease, and the node already rides out
    transient VSS outages on `RenewLease` without halting.
  - *Re-sync after rollback or outage*:
    - enforcing per-key write versions at call time, so older futures cannot
      overtake newer state (including after a failed replica write, `#692`
      External evidence);
    - writing a completion record last, so interrupted re-syncs retry cleanly
      (as in `#1073`, External evidence);
    - catching VSS up while the node is running rather than only at startup.
  - *Running without VSS*: how to surface the replica-lag warning, how to
    measure lag exactly via `vss_freshness_manifest`'s `freshness_seq` (spec
    06), and how to define "not updating channel state" until the replica
    catches up when the LSP can initiate updates (such as inbound HTLCs).
  - *Restoring from a lagging replica after local disk loss*: this loads stale
    channel state with BOLT 5 penalty risk (spec 06, Failure modes row 3). It is
    open whether a start marked "possibly stale" must withhold holder commitment
    broadcasts until `channel_reestablish` completes (since `initialize_wallets`
    chain sync runs before peers connect, spec 06). It is also open what that
    asks of the LSP under BOLT 2 (*Message Retransmission*, External evidence):
    answering `channel_reestablish` with `your_last_per_commitment_secret`, and
    dropping its current commitment transaction to the chain on `error`.
  - *Upstream `TierStore` gap*: extending `Builder` to accept `VssStore` (or
    another remote `PaginatedKVStore`) as the backup tier alongside live
    re-sync, since `#1074` and `#1073` hardcode local SQLite on `Builder` and
    run resilver at startup only (External evidence).
