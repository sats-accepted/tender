# Spec 05: One running instance on a remote store

## Motivation

On a stateless VSS-backed wallet (spec 04), a device is only where the node
runs: moving to a new device on the same mnemonic and network is the design
working. Two devices running at once on the same remote store are two instances
of one node, which can advance channel state from a shared base, broadcast a
revoked commitment, and lose the channel balance under BOLT 5.

Write fencing alone stops a stale instance's future storage mutations, not its
in-memory `ChannelManager`, `ChannelMonitor`, or `TransactionBroadcaster`,
which can still sign and broadcast a revoked commitment on block timeout or
reconnect without first writing to storage (Evidence). Therefore, the server
enforces a monotonic `lease_epoch` on every write and delete, and a running
instance halts immediately on positive evidence that its epoch was superseded.
Because stateless and serverless hosts (frequent freezes and kills, no local
storage) cannot require manual intervention after every kill, how strictly
startup guards a held lease is a setting (`LeasePolicy`, following "Trust is a
setting"): `TakeoverOnStart` (default, serverless-safe), `DeviceId` (opt-in
same-device reclaim using small local storage), or `Strict` (opt-in explicit
`--force-takeover <epoch>` for every held lease).

### Choices and rejected alternatives

**Rejected: single-instance enforcement by convention.** Telling users or hosts
not to run two devices on one seed and VSS store does not stop a second
instance from racing the first. The remote store itself must fence stale writes
and deletes on `lease_epoch` and halt superseded instances on evidence.

**Rejected: relying on VSS's `global_version` or per-key versions alone without
a server-side `lease_epoch`.** At `cc477bc`, `VssStore` sends `version: -1` and
`global_version: None` on every `PutObjectRequest` and `version: -1` on every
`DeleteObjectRequest`, overwriting unconditionally (Evidence). Even with real
conditional per-key versions (spec 06), upstream `vss-server` checks
`global_version` only when a `PutObjectRequest` supplies it and accepts
unfenced `PutObjectRequest`s (`global_version: None`) and every
`DeleteObjectRequest` (which carries no `global_version` field, Evidence).
Server-side `lease_epoch` refuses all unfenced writes and deletes on a leased
store, lets unrelated non-money writes run concurrently without a global
`PutObject` lock (spec 06), and keeps liveness renewals (`RenewLease`, taking
`FOR NO KEY UPDATE`) decoupled from data writes, while `(lease_epoch, key_seq)`
idempotent-retry checks keep retries after lost HTTP responses from
self-conflicting with conditional per-key version checks.

**Rejected: automatic takeover on VSS lease TTL expiry.** Taking over a store
automatically when a server heartbeat TTL elapses uses a timer to guess that a
partitioned or suspended instance is dead (Evidence). Instead, startup takeover
behavior is governed explicitly by `LeasePolicy` (`TakeoverOnStart`,
`DeviceId`, or `Strict`), never by lease heartbeat age.

**Rejected: halting a running node on `RenewLease` timeout or transient VSS
outage.** Halting whenever renewals time out turns every transient network or
VSS server blip into a node crash (and under `Strict` strands the lease). A
running node instead rides out outages and halts only on positive evidence
(`LEASE_EPOCH_MISMATCH_EXCEPTION` from a fenced write, delete, or `RenewLease`
reply).

**Rejected: carrying `lease_epoch` in an HTTP header.** Putting transaction
fencing metadata in headers splits request semantics across headers and
protobuf payloads, forces `vss-server`'s `KvStore` trait to pass out-of-band
fields, and risks intermediaries stripping custom headers. Optional proto3
fields on `PutObjectRequest` and `DeleteObjectRequest` stay inside the typed
messages `KvStore::put` and `KvStore::delete` already handle.

**Rejected: user-configured VSS `store_id`, a plain hash of the seed, or a
random salt.** A user-configured `store_id` turns a typo on restore into a
second empty store that connects to the LSP with no channel state and triggers
a force-close (spec 02). A plain hash lacks domain separation and network
binding; a random salt cannot live on a stateless device. Deterministic
HMAC-SHA256 from `m/877'` and the canonical network name is stateless and
distinct per network.

**Rejected: returning a recoverable error on confirmed lease loss while keeping
the node running.** Once a fenced write, delete, or renewal proves the epoch
was superseded, another instance has taken ownership; keeping `ChannelManager`
alive risks broadcasting a revoked commitment, so the stale instance must halt
immediately.

**Rejected: reusing a persistent `device_id` as `owner_id`.** If a restarting
device reused the previous run's `owner_id`, `AcquireLease` idempotency would
return the old `lease_epoch` instead of bumping `E -> E + 1`, failing to fence
a lingering old process on the same device. Keeping `owner_id` random per boot
and `device_id` separate ensures every same-device reclaim still advances the
epoch.

**Rejected: a second VSS `store_id` for `tender` records.** VSS transactions,
`lease_epoch`, and optional server policies (Evidence) are scoped to one
`store_id`. A second `store_id` would split the single-instance boundary across
two keyspaces and double `VssStore` internal runtimes and connections.

## Behavior

### Store identity, authentication and empty-store creation

- A remote VSS store is uniquely identified by `(endpoint_url,
  authenticated_principal, store_id, network)`. One `(user_token, store_id)`
  holds both LDK Node's state and `tender` (spec 04), so one `lease_epoch`
  covers the whole node.
- **Deterministic `store_id`**: never user-configured. Derived from
  `vss_seed_bytes` (the 32-byte private key at BIP32 `m/877'` of the master
  key, matching LDK Node's `VssStoreBuilder`, Evidence) and canonical network
  name (`regtest`, `signet`, `bitcoin`) as
  `HMAC-SHA256(key = vss_seed_bytes, msg = "tender-vss-store-id-v1:" ||
  network)` encoded as 64 lowercase ASCII hex characters (within `vss-server`'s
  120-character `store_id` column limit, Evidence). Including `network` keeps
  networks distinct even though BIP32 master bytes do not vary by network
  (spec 02). The library derives it from the mnemonic and the network, so no
  embedder repeats the derivation.
- **Authentication**: the daemon authenticates with `SigsAuth` (`m/877'/139'`,
  secp256k1 signature header; `vss-server`'s `SignatureValidatingAuthorizer`
  sets `user_token` to the 66-hex compressed pubkey and requires client clock
  within 24 h of server time, Evidence), passing any operator access header as
  a fixed header. A host using `Wallet::start_with_store` with another
  `VssHeaderProvider` (such as LNURL-auth JWT) includes that credential in its
  recovery inputs and must resolve to the same `user_token` on restore.
- **Empty-store guard (`allow_create`)**: because `tenderd init` and
  `tenderd restore` leave identical files on disk (`mnemonic` alone, spec 02),
  opening VSS never guesses whether an empty store is expected:
  - `allow_create = true` is sent only when explicitly requested (`--init-vss`
    on the daemon, or `VssStartMode::InitializeEmpty` in the library, for
    first-time creation or deliberate seed-only recovery after VSS loss);
  - every normal start (including after `tenderd restore`, on a VSS-bound
    daemon, or stateless resume) sends `allow_create = false`: if the remote
    store has no lease row and no keys, `AcquireLease` refuses startup
    (`RemoteStoreNotFound`, naming endpoint and derived `store_id`) without
    creating a lease row, writing `store.mode` (spec 04), or starting an empty
    node.

### Server lease state and wire protocol (`vss.proto`)

- `vss-server` maintains two tables:
  - `vss_store_leases` keyed by `(user_token, store_id)`: `lease_epoch` (64-bit
    strictly increasing integer starting at `1`), `state` (`held` or
    `released`), `initialized` (boolean: `false` when created empty, promoted to
    `true` atomically when the first `PutObject` commits), `owner_id` (32
    bytes, random per startup), `device_id` (nullable 32 bytes, optional
    persistent device identifier updated on every acquisition), `acquired_at`,
    and `last_heartbeat_at`;
  - `vss_key_fences` keyed by `(user_token, store_id, key)`: `(lease_epoch,
    last_seq)` for every written or deleted key within the active epoch (acting
    as a delete tombstone on deletion; rows with `lease_epoch < current_epoch`
    may be pruned once a newer epoch is acquired).
- Wire additions to `vss.proto`:
  - `optional int64 lease_epoch = 5;` on `PutObjectRequest`, `optional int64
    lease_epoch = 3;` on `DeleteObjectRequest`, and `optional int64 key_seq =
    4;` on `KeyValue`;
  - four RPCs under `/vss`:
    - `POST /vss/getLease`: `GetLeaseRequest { string store_id = 1; }` ->
      `GetLeaseResponse { LeaseState state = 1; int64 lease_epoch = 2; optional
      int64 last_heartbeat_secs = 3; bool initialized = 4; }` where
      `LeaseState` is `EMPTY = 0`, `UNLEASED_NON_EMPTY = 1`, `HELD = 2`, or
      `RELEASED = 3`;
    - `POST /vss/acquireLease`: `AcquireLeaseRequest { string store_id = 1;
      bytes owner_id = 2; bool force_takeover = 3; bool allow_create = 4;
      LeaseState expected_state = 5; int64 expected_epoch = 6; optional bytes
      device_id = 7; }` -> `AcquireLeaseResponse { int64 lease_epoch = 1; bool
      initialized = 2; }`;
    - `POST /vss/renewLease`: `RenewLeaseRequest { string store_id = 1; bytes
      owner_id = 2; int64 lease_epoch = 3; }` -> `RenewLeaseResponse {}`;
    - `POST /vss/releaseLease`: `ReleaseLeaseRequest { string store_id = 1;
      bytes owner_id = 2; int64 lease_epoch = 3; }` -> `ReleaseLeaseResponse {}`;
  - two `ErrorCode` values: `LEASE_HELD_EXCEPTION = 6` (HTTP `409 Conflict`,
    mapped to `BuildError::KVStoreAlreadyInUse`) and
    `LEASE_EPOCH_MISMATCH_EXCEPTION = 7` (HTTP `409 Conflict`, fatal lease
    loss). An unpatched upstream `vss-server` lacks `/vss/getLease` and
    `/vss/acquireLease` and returns `400 Bad Request` (Evidence); `VssStore`
    refuses start (`UnsupportedServer`) rather than running unfenced.

### Acquisition, lease policy and handoff

- Each `VssStore` startup generates one random 32-byte `owner_id`, kept in
  memory for startup retries and the session's lifetime.
- **Lease protection setting (`LeasePolicy`)**: how startup handles a `HELD`
  (or `UNLEASED_NON_EMPTY`) lease is a single client-side library setting
  (configured on `tenderd` via `--vss-lease-policy takeover-on-start |
  device-id | strict`). Server-side `lease_epoch` enforces **at most one valid
  writer** at the store, not at most one running process: `DeviceId` and
  `Strict` constrain only the incoming starter's `AcquireLease` request (the
  server cannot disallow `force_takeover = true` without breaking manual
  recovery), so a running `Strict` or `DeviceId` instance can still be
  displaced if another client starts on the same store with default
  `TakeoverOnStart` (or `--force-takeover <epoch>`). All devices sharing a
  store must opt into `DeviceId` or `Strict` for those policies to block
  automatic takeover. On every normal start (all three policies), `VssStore`
  calls `GetLease` **once** to observe `(expected_state, expected_epoch)` and
  **never refreshes `GetLease` on retry**; every `AcquireLease` attempt
  (including retries with the same `owner_id`) stays bound to that single
  observed pair:
  1. **`TakeoverOnStart` (default, single-device and serverless-safe)**: needs
     no local storage (so serverless hosts with the seed in an environment
     variable and frequent freezes/kills work without stranding the lease). On
     normal start, `VssStore` sends `AcquireLease` bound to the single observed
     `(expected_state, expected_epoch)` with `force_takeover = true` and
     `device_id = None` (still respecting `allow_create = false` on `EMPTY`, so
     empty stores remain refused unless `--init-vss` / `InitializeEmpty` is
     requested). If two instances race on the same observed epoch, the loser
     receives `LEASE_HELD_EXCEPTION` and fails closed rather than looping. The
     server bumps `lease_epoch` (`E -> E + 1`), fencing any older instance so
     it halts on its next write, delete, or renewal (even if the incoming
     startup later fails `vss_schema_version` or `FreshnessMismatch`
     verification and releases `E + 1`, spec 06). **Protects against:** stale
     writes from frozen or killed instances (at most one valid writer).
     **Trusts:** that no second active or thawed instance broadcasts a revoked
     commitment before hitting a refused VSS write or renewal (spec 00, What
     the defaults trust).
  2. **`DeviceId(PersistentDeviceId)` (opt-in, requires small local storage)**:
     the host supplies a persistent 32-byte `device_id` (non-volatile storage
     on a microcontroller, app storage on mobile, or
     `<data_dir>/<network>/device.id` mode `0600` on the daemon) sent in
     `AcquireLeaseRequest.device_id`. On normal start, `VssStore` sends
     `AcquireLease` bound to the single observed `(expected_state,
     expected_epoch)` (never refreshing `GetLease` on retry) with
     `force_takeover = false` and `device_id = Some(id)`: if the store is
     `HELD` by the **same** `device_id`, the server automatically reclaims the
     lease and bumps `lease_epoch` (`E -> E + 1`, installing the new per-boot
     `owner_id` to fence any lingering process on that device); if `HELD` by a
     **different** (or absent) `device_id` or `UNLEASED_NON_EMPTY`, the server
     refuses with `LEASE_HELD_EXCEPTION`, requiring explicit `--force-takeover
     <epoch>`. **Protects against:** accidental takeover by another device that
     also runs with `DeviceId` or `Strict`, while surviving unclean crashes on
     the same device. **Trusts:** that all devices sharing the store opt into
     `DeviceId` or `Strict` (a second client running default `TakeoverOnStart`
     would still displace it), that the host does not run two concurrent
     processes with the same `device_id` (enforced locally by `wallet.lock` on
     disk, spec 04), and that a crashed process on the same device stopped
     before restart.
  3. **`Strict` (opt-in, maximum multi-device protection)**: if the single
     `GetLease` reports `HELD` at `E` or `UNLEASED_NON_EMPTY` at `0`, startup
     refuses immediately with `KVStoreAlreadyInUse` (reporting held
     `lease_epoch` and `last_heartbeat_secs`) without calling `AcquireLease`.
     Otherwise (`EMPTY` with `--init-vss`, or `RELEASED` at `E`), `VssStore`
     sends `AcquireLease` bound to that single observed `(expected_state,
     expected_epoch)` (never refreshing `GetLease` on retry) with
     `force_takeover = false` and `device_id = None`. Resuming after any
     unclean stop or handoff without `ReleaseLease` requires explicit
     `--force-takeover <epoch>`. **Protects against:** any automatic takeover
     of a held lease by clients that also run `Strict` (or `DeviceId` with a
     different ID). **Trusts:** that all devices sharing the store opt into
     `Strict` (or `DeviceId`), and on explicit force-takeover, the user's
     assertion that the old instance at `<epoch>` is stopped or wiped.
- **Explicit force-takeover (`--force-takeover <epoch>` /
  `VssStartMode::ForceTakeover { expected_epoch }`)**: available under any
  `LeasePolicy` (and required for held leases under `Strict` or cross-device
  under `DeviceId`). Binds directly to the caller-supplied `expected_epoch`
  (`0` for `UNLEASED_NON_EMPTY`, `E >= 1` for `HELD` at `E`), sends
  `force_takeover = true`, sends `device_id = Some(local_id)` when
  `LeasePolicy::DeviceId(local_id)` is configured (so the next same-device
  crash can reclaim automatically; `None` under `TakeoverOnStart` or `Strict`),
  and never calls `GetLease` to refresh the epoch. If a successor already took
  over at `E + 1`, `--force-takeover E` fails with `LEASE_HELD_EXCEPTION`
  rather than stealing the successor. `GetLease` only identifies which epoch
  holds the store; it cannot prove the old device is stopped. Once
  `AcquireLease` succeeds and bumps `E -> E + 1`, the old instance at `E` is
  already fenced even if startup later fails `vss_schema_version` or
  `FreshnessMismatch` verification and cleanly releases `E + 1`.
- Inside one PostgreSQL transaction, `AcquireLease` takes
  `pg_advisory_xact_lock` on `(user_token, store_id)` to serialize initial row
  creation against concurrent `AcquireLease` and legacy writes, then locks any
  existing lease row `FOR UPDATE` (using `INSERT ... ON CONFLICT DO NOTHING` +
  re-select `FOR UPDATE` so concurrent first inserts never 500):
  - **Idempotent retry**: `state = held`, `row.owner_id == req.owner_id`, and
    `row.lease_epoch == req.expected_epoch + 1` -> return `Ok(row.lease_epoch,
    row.initialized)` without advancing;
  - **Empty store** (no lease row, no `vss_db` rows): require `expected_state
    == EMPTY` and `expected_epoch == 0` (else `LEASE_HELD_EXCEPTION`); if
    `allow_create == true`, insert `(lease_epoch = 1, state = held, initialized
    = false, owner_id, device_id = req.device_id)` and return `(1, false)`; if
    `allow_create == false`, roll back and return `NO_SUCH_KEY_EXCEPTION`
    (`RemoteStoreNotFound`);
  - **Unleased non-empty store** (no lease row, `vss_db` rows exist): refuse
    with `LEASE_HELD_EXCEPTION` unless `force_takeover == true`,
    `expected_state == UNLEASED_NON_EMPTY`, and `expected_epoch == 0`, which
    inserts `(lease_epoch = 1, state = held, initialized = true, owner_id,
    device_id = req.device_id)` and locks out legacy unfenced clients;
  - **Cleanly released store** (`state = released` at `E`): require
    `expected_state == RELEASED` and `expected_epoch == E` (else
    `LEASE_HELD_EXCEPTION`), update to `(E + 1, held, owner_id, device_id =
    req.device_id)` keeping `initialized`, and return `(E + 1,
    row.initialized)`;
  - **Held store** (`state = held` at `E`, `row.owner_id != req.owner_id`):
    require `expected_state == HELD` and `expected_epoch == E` (else
    `LEASE_HELD_EXCEPTION`); allow update to `(E + 1, held, owner_id, device_id
    = req.device_id)` keeping `initialized` if and only if `req.force_takeover
    == true` **or** `(req.device_id.is_some() && row.device_id ==
    req.device_id)`; otherwise refuse with `LEASE_HELD_EXCEPTION` regardless of
    `last_heartbeat_at`.

### Bootstrap, schema check and setup errors

- When a `FreshnessCell` is attached, startup reads it **before any VSS network
  contact (including `GetLease`)** and enforces pre-`AcquireLease` checks
  (spec 06), then runs `AcquireLease` before reading or writing
  `vss_schema_version`.
- Present `vss_schema_version` must decrypt under `V1` AAD and decode as
  `VssSchemaVersion::V1`.
- Missing `vss_schema_version` checks `vss_db` key presence first:
  - any keys present (such as legacy `V0` without AAD, even after leasing an
    `UNLEASED_NON_EMPTY` store with `initialized = true`) -> refuse with
    `UnsupportedSchemaVersion` (never downgrade to `V0`);
  - `vss_db` empty and `AcquireLeaseResponse.initialized == true` (wiped
    initialized store) -> refuse with `MissingInitializedState` (never boot an
    empty node);
  - `vss_db` empty and `AcquireLeaseResponse.initialized == false` -> write
    `vss_schema_version = V1` and the initial `vss_freshness_manifest` at
    acquired `E_new` in one atomic conditional `PutObjectRequest` (spec 06),
    marking `vss_store_leases.initialized = true`.
- On a non-empty `V1` store, freshness verification and snapshot pinning run
  before `Builder::build_with_store` (spec 06).
- `VssStoreBuilder` and `BuildError` preserve distinct variants:
  `KVStoreAlreadyInUse` (reporting held `lease_epoch` and
  `last_heartbeat_secs`), `RemoteStoreNotFound`, `MissingInitializedState`,
  `MissingFreshnessManifest` (spec 06), `FreshnessMismatch` (spec 06),
  `FreshnessCellFailed` (spec 06), `UnsupportedServer`, `AuthFailed`,
  `UnsupportedSchemaVersion`, `TransportFailed`, `KeyDerivationFailed`, and
  `TlsCryptoProviderMissing`.

### Transaction fencing, per-key sequence and retry idempotency

- Every `PutObject` and `DeleteObject` executes `SELECT lease_epoch, state,
  initialized FROM vss_store_leases WHERE user_token = $1 AND store_id = $2 FOR
  KEY SHARE` before mutating `vss_db` (when no lease row exists on an unleased
  write, it acquires `pg_advisory_xact_lock` and re-checks so a legacy write
  cannot race initial lease creation).
- If a lease row exists, the server requires `state = 'held'`,
  `request.lease_epoch == Some(row.lease_epoch)`, and positive `key_seq` on
  every item (`LEASE_EPOCH_MISMATCH_EXCEPTION` on missing or mismatched epoch;
  `INVALID_REQUEST_EXCEPTION` on missing `key_seq`). If no lease row exists and
  `request.lease_epoch.is_some()`, return `LEASE_EPOCH_MISMATCH_EXCEPTION`.
- **Per-key sequence fencing and retry-before-CAS**: `VssStore` preserves
  synchronous call order per target key across both `PutObject` and `lazy:
  true` `DeleteObject` (matching spec 04, Contract for a host's own `KVStore`
  #4) and stamps every item with a strictly increasing `key_seq` (reused
  identically across retries of that call, never reused for different content).
  Unrelated non-money writes (`PutObject` with `global_version = None`, spec
  06) and standalone non-lazy `DeleteObject`s of non-money keys run
  **concurrently** across unrelated keys under per-key locks with their
  synchronously assigned per-key sequence (`next_version`). `lazy: true`
  removals run one at a time, on a client and so a connection of their own,
  so that a batch of them holds up no write to another key. Each waits its
  turn before it takes its key's lock and keeps the sequence assigned when it
  was asked for, so a later write to the key wins and the removal does
  nothing. It is tried briefly, then given up and logged (Evidence). Only
  money-state
  `PutObject`s (including money-state non-lazy removes) serialize through the
  money-state freshness lock so `vss_freshness_manifest`'s `key_seq` and
  conditional per-key `version`s advance in strict commit order while still
  honoring synchronous call order per target key (spec 06). Inside
  the server transaction, items lock `vss_key_fences` in sorted key order
  (`INSERT ... ON CONFLICT DO NOTHING` + `SELECT ... FOR UPDATE`) **before**
  checking conditional per-key `version`s (and `global_version`, if set):
  - any item with `fence.lease_epoch == E` and `item.key_seq < fence.last_seq`
    (delayed stale attempt) -> roll back without mutating `vss_db` and return
    `CONFLICT_EXCEPTION`;
  - **every** item with `fence.lease_epoch == E` and `item.key_seq ==
    fence.last_seq` (retry after lost reply) -> leave `vss_db` untouched and
    return `Ok` idempotently before conditional version checks can
    self-conflict;
  - mixed request (some equal, some greater) -> return `CONFLICT_EXCEPTION`;
  - all items new (`absent`, `fence.lease_epoch < E`, or `item.key_seq >
    fence.last_seq`) -> verify conditional per-key `version`s (and
    `global_version`, if set) **before** updating `vss_key_fences`. On
    standalone conditional `DeleteObject` (`version >= 0`), where upstream
    `DELETE ... WHERE version = $4` returns 0 rows for both absent keys and
    version mismatches (Evidence), the server distinguishes present-key
    mismatch (roll back without updating `vss_key_fences`, return
    `CONFLICT_EXCEPTION`) from absent key (upsert delete tombstone in
    `vss_key_fences`, return `Ok`). Once checks pass, upsert `vss_key_fences`
    to `(E, item.key_seq)` (keeping delete tombstones on `DeleteObject` and
    `PutObjectRequest.delete_items`), apply `vss_db` mutations, and if
    `PutObject` succeeds while `initialized == false`, promote `initialized =
    true` (`FOR NO KEY UPDATE`).
- `RenewLease` updates `last_heartbeat_at` where `state = 'held' AND
  lease_epoch = $3 AND owner_id = $2` (`FOR NO KEY UPDATE`, non-blocking
  against `FOR KEY SHARE` in concurrent data transactions), returning
  `LEASE_EPOCH_MISMATCH_EXCEPTION` if 0 rows match.
- `ReleaseLease` locks the lease row `FOR UPDATE`: matching `(lease_epoch,
  owner_id)` sets `state = 'released'` and returns `Ok` idempotently whether
  `held` or already `released`; otherwise returns
  `LEASE_EPOCH_MISMATCH_EXCEPTION`.
- `VssStore` never retries `LEASE_EPOCH_MISMATCH_EXCEPTION`,
  `LEASE_HELD_EXCEPTION`, `CONFLICT_EXCEPTION`, `AuthError`,
  `InvalidRequestError`, `NoSuchKeyError`, or `VSSVersionMismatchError`.

### Liveness heartbeat, halt on evidence only and quiescence-gated release

- A dedicated background task outside all data locks calls `RenewLease`
  periodically (default 10 s interval, dedicated 5 s per-request timeout, never
  `VssStore`'s 180 s data retry policy) to update `last_heartbeat_at` for
  operators and to surface positive evidence if another instance took over.
- **Halt on positive evidence only**: a running instance halts immediately
  without signing or broadcasting further channel state **only** when a fenced
  `PutObject`, `DeleteObject` (checked inside `VssStore`'s executor, including
  detached `lazy: true` removals), or `RenewLease` reply returns
  `LEASE_EPOCH_MISMATCH_EXCEPTION` (proving the epoch was superseded or
  released). It does **not** halt when `RenewLease` fails with a transport
  error or times out; transient VSS or network outages are logged and ridden
  out without crashing the node. Because a Rust library cannot impose a Cargo
  panic profile on its caller, terminating on lease loss is a **host
  obligation**: `VssStore` surfaces a distinct lease-loss error
  (`VssLeaseLost`, naming the superseded `lease_epoch`) and panics/aborts
  inside its executor, `tenderd` builds with `panic = "abort"` (matching LDK
  Node's `PostgresStore`, Evidence), and any embedder running on a leased
  remote store must either build with `panic = "abort"` or halt/reset the
  device immediately on `VssLeaseLost`.
- **Quiescence before `ReleaseLease` (clean shutdown and startup-failure
  cleanup)**:
  1. **before `Node::start`** (setup, schema, or freshness refusal): no LDK
     background tasks started -> skip node stop;
  2. **during `Node::start`** (chain source unavailable at `initialize_wallets`
     or bind failure): check LDK Node's internal partial-start `shutdown()`
     quiescence result (never calling `Node::stop()` on an unstarted node,
     Evidence);
  3. **after `Node::start` succeeded** (clean shutdown or post-start startup
     repair error): end Tender's event loop (if started) and call
     `Node::stop()`, confirming peer disconnects, all background tasks
     (broadcast and sync loops), and the background processor joined cleanly
     with no timeout or panic;
  4. **fail closed if quiescence is uncertain**: if any task timed out,
     panicked, or failed to stop, **do not call `ReleaseLease`**; leave the
     lease `held` and halt/abort;
  5. once quiescence is confirmed, stop `RenewLease`, drop every `lazy: true`
     removal still waiting its turn so that none takes it, and drain all
     in-flight writes and the one lazy removal in flight (refusing
     `ReleaseLease` if draining fails or times out, a limit that must outlast a
     lazy removal's tries), then call `ReleaseLease`. A dropped removal is
     never sent. Its key stays, which LDK allows for (Evidence). A request the
     store gave up on may still reach the server late, which refuses it as the
     lease is no longer `held`.
- If `ReleaseLease` fails with a transport error (reply may have dropped after
  server commit), log the ambiguity: under `Strict` (or cross-device
  `DeviceId`), the next start tries a normal start first and uses
  `--force-takeover <epoch>` only if `LEASE_HELD_EXCEPTION` names `<epoch>` and
  the user independently confirms no live instance holds it; under
  `TakeoverOnStart` (or same-device `DeviceId`), the next start reclaims the
  epoch directly.

## Boundaries

This spec owns remote VSS identity and `store_id` derivation, `SigsAuth` vs
custom `VssHeaderProvider`, `allow_create` empty-store refusal, server-side
`lease_epoch` and `vss_key_fences`, `LeasePolicy` (`TakeoverOnStart`,
`DeviceId`, `Strict`) and `--force-takeover <epoch>`, periodic `RenewLease` and
halt-on-evidence-only lease loss, and quiescence-gated `ReleaseLease`.

It does not own:
- Local store binding (`store.mode`), local `wallet.lock`, SQLite durability,
  or `tender` key layout/queries (spec 04).
- VSS conditional per-key versions, sealed `PlaintextBlob.version`,
  `vss_freshness_manifest`, and optional `FreshnessCell` rollback detection
  (spec 06).

Fork patches required by this spec (each offered upstream):
- **LDK Node**:
  - `Node::start` / `Node::stop` / `Node::shutdown`: report clean quiescence
    confirmation across all background tasks (broadcast/sync loops) and the
    background processor without timeout or panic across both clean shutdown
    and failed partial starts;
  - `VssStore`: server-epoch lease (`GetLease` on normal starts, `AcquireLease`
    with `LeasePolicy` (`TakeoverOnStart`, `DeviceId`, `Strict`) and optional
    `device_id` bound to `(expected_state, expected_epoch)` including
    caller-supplied epoch on force-takeover, periodic `RenewLease` with
    dedicated timeout outside data locks that rides out transient failures and
    halts only on `LEASE_EPOCH_MISMATCH_EXCEPTION`, quiescence-gated stop/drain
    before `ReleaseLease` that drops the lazy removals still waiting),
    `lease_epoch` and per-key `key_seq` on
    `PutObjectRequest` and `DeleteObjectRequest` keeping unrelated non-money
    writes concurrent, distinct lease-loss error (`VssLeaseLost`) and fatal
    halt on `LEASE_EPOCH_MISMATCH_EXCEPTION` inside the store executor
    (including detached `lazy: true` removals), lease acquisition before
    `vss_schema_version` check, key-presence distinction between legacy V0
    (`UnsupportedSchemaVersion`) and wiped initialized stores
    (`MissingInitializedState`), and distinct `VssStoreBuildError` /
    `BuildError` variants (including `MissingFreshnessManifest`, delivered
    together with spec 06's conditional per-key versioning).
- **`vss-client-ng`**: protobuf types, `VssClient` methods and error variants
  for `GetLease`, `AcquireLease` (`expected_state`, `expected_epoch`,
  `initialized`, optional `device_id`), `RenewLease`, `ReleaseLease`, optional
  `lease_epoch` on `PutObjectRequest`/`DeleteObjectRequest`, optional `key_seq`
  on `KeyValue`, and `LEASE_HELD_EXCEPTION` /
  `LEASE_EPOCH_MISMATCH_EXCEPTION`.
- **`vss-server`**: `vss_store_leases` (with `initialized` and nullable
  `device_id`) and `/vss/getLease`, `/vss/acquireLease`, `/vss/renewLease`,
  `/vss/releaseLease` RPCs with `allow_create`, `force_takeover`, same-device
  `device_id` reclaim, `(expected_state, expected_epoch)` binding, idempotent
  `owner_id`, and `pg_advisory_xact_lock`; `vss_key_fences` (with delete
  tombstones, prunable for older epochs), `lease_epoch` and `key_seq`, `FOR KEY
  SHARE` lease verification plus per-key `FOR UPDATE` sequence fencing
  evaluated before conditional per-key `version` (and optional
  `global_version`) checks (covering `transaction_items` and `delete_items`),
  distinguishing present-key version mismatch (`CONFLICT_EXCEPTION`, without
  updating `vss_key_fences`) from absent keys on standalone conditional
  `DeleteObject`, `FOR NO KEY UPDATE` on `RenewLease` and `initialized`
  promotion, and `LEASE_HELD_EXCEPTION` / `LEASE_EPOCH_MISMATCH_EXCEPTION`.

## Failure Modes

| Failure | What the user sees | Who holds the funds |
|---|---|---|
| Initialized VSS store (`vss_store_leases.initialized == true`) has empty `vss_db` (missing `vss_schema_version` and no keys) | Start refused (`MissingInitializedState`) and releases lease cleanly; never initializes a fresh V1 store or boots an empty node | Unaffected; nothing moved |
| Second instance starts under `TakeoverOnStart` (default) while an earlier instance is still alive, thawed from freeze, or partitioned (even if the earlier instance runs `DeviceId` or `Strict`, because `LeasePolicy` constrains the incoming client only) | New instance bumps `lease_epoch` automatically (concurrent cold starts racing one epoch fail the loser closed with `KVStoreAlreadyInUse`). Old instance's future VSS writes/deletes are refused and it halts once a write, delete, or `RenewLease` receives `LEASE_EPOCH_MISMATCH_EXCEPTION` (even if the incoming startup later fails `vss_schema_version` or `FreshnessMismatch` verification and releases `E + 1`, spec 06); until then (or while partitioned from VSS), its in-memory `ChannelMonitor` or broadcaster can still sign and broadcast a revoked commitment | At risk: if the older instance broadcasts a revoked commitment before halting on evidence, LSP claims the entire channel balance under BOLT 5 |
| Second device starts on a held VSS store under `DeviceId` (different `device_id`) or any instance starts on a held store under `Strict`, without `--force-takeover <epoch>` | Refused at start (`KVStoreAlreadyInUse`, reporting held `lease_epoch` and `last_heartbeat_secs`) before reading channel state, regardless of last heartbeat (protects the running node only when every device sharing the store opts into `DeviceId` or `Strict`; a second client running default `TakeoverOnStart` still displaces it) | Unaffected; nothing moved |
| Same device crashes and restarts under `DeviceId` (matching `device_id`) | Reclaims the held lease automatically by bumping `lease_epoch` (`E -> E + 1`) with a fresh `owner_id`, fencing any lingering old process on that device (even if startup later fails schema or freshness verification) | Unaffected if the crashed process stopped (or hits `LEASE_EPOCH_MISMATCH_EXCEPTION` before broadcasting); if two live processes share one `device_id`, BOLT 5 risk applies |
| Restored wallet, existing VSS daemon, or stateless resume points at an empty remote VSS store (mistyped URL, wrong auth principal, or wiped server) | Refused at start (`RemoteStoreNotFound`, naming endpoint and derived `store_id`); no lease row or empty node created | Unaffected; nothing moved (if server actually lost state, explicit `--init-vss` starts seed-only recovery per spec 02) |
| Tender points at an unpatched `vss-server` lacking `/vss/getLease` or `/vss/acquireLease`, or a legacy V0 / non-empty unversioned VSS store | Refused at start (`UnsupportedServer` or `UnsupportedSchemaVersion`, releasing lease cleanly if acquired); never falls back to unfenced writes or V0 without AAD | Unaffected; nothing moved |
| `SigsAuth` fails (wrong key or client clock more than 24 h off server time) | Refused at start (`AuthFailed`) | Unaffected; nothing moved |
| User invokes `--force-takeover <epoch>` while old VSS device at `<epoch>` is still alive or partitioned | Server bumps `lease_epoch`, rejecting future VSS writes from old device (even if the incoming startup later fails `vss_schema_version` or `FreshnessMismatch` verification and releases `E + 1`, spec 06); old device halts **only** when a write, delete, or `RenewLease` receives `LEASE_EPOCH_MISMATCH_EXCEPTION` (never on silent partition or timeout). Until halt, its in-memory `ChannelMonitor` or broadcaster can still sign and broadcast a revoked commitment (if another successor already advanced past `<epoch>`, `--force-takeover <epoch>` is refused rather than stealing the successor) | At risk: if old device broadcasts a revoked commitment before halting on evidence, LSP claims the entire channel balance under BOLT 5 |
| VSS server is unreachable while node runs | `RenewLease` failures and timeouts are logged without halting the node, so the node rides out transient outages (while `last_heartbeat_at` goes stale). Channel updates stall on remote writes (if persistence fails unrecoverably after `VssStore`'s retry policy, LDK panics/halts, spec 04). When VSS returns, the node continues on its held epoch unless a successor took over during the outage, in which case the next renewal or write returns `LEASE_EPOCH_MISMATCH_EXCEPTION` and halts the node | Unaffected during outage if no other instance took over, within `to_self_delay` (spec 01, Failure Modes); if a successor took over during the outage while this instance stayed alive, BOLT 5 risk applies |
| `ReleaseLease` fails with transport error on clean shutdown (reply may have dropped after commit) | Shutdown logs ambiguity; under `Strict` or cross-device `DeviceId`, next start tries normal start first and uses `--force-takeover <epoch>` only if `LEASE_HELD_EXCEPTION` names `<epoch>` and user confirms no live instance holds it; under `TakeoverOnStart` or same-device `DeviceId`, next start reclaims directly | Unaffected if no live successor holds the lease; blindly forcing takeover over a live successor risks BOLT 5 penalty |
| Node quiescence or store drain is uncertain during clean shutdown or startup-failure wind-down | `ReleaseLease` is not called and process halts/aborts, leaving lease `held`; under `Strict`, resuming requires verifying process stopped and running `--force-takeover <epoch>` | Unaffected: failing closed prevents leaving stale signing or broadcast work behind a cleanly released lease |
| Two instances run on a host-supplied `KVStore` without exclusive sessions or store-enforced fencing (including unpatched `VssStore` at `cc477bc` or cloned handle) | Nothing refuses the second instance; both overwrite keys unconditionally | At risk: two instances advance channel state from one base and can broadcast a revoked commitment (BOLT 5) |
| Stateless device (VSS only) is lost, mnemonic kept | New device on same mnemonic, network and VSS URL starts directly under `TakeoverOnStart`, or observes the held epoch and runs `--force-takeover <epoch>` under `DeviceId`/`Strict` to resume with full channel state | The wallet's |

## Constraints

- Single-writer fencing on VSS is a server-enforced store invariant
  (`lease_epoch`), never a convention and never automatic TTL expiry. It
  enforces **at most one valid writer** at the store, not at most one running
  process; `DeviceId` and `Strict` constrain the incoming client only, so every
  device sharing a store must opt into them for those protections to hold.
- `LeasePolicy::TakeoverOnStart` is the default so stateless and serverless
  hosts (no local storage, seed supplied as a value, frequent freezes/kills)
  work without local state; its trust is recorded in spec 00, What the defaults
  trust. `DeviceId` and `Strict` opt into stronger multi-device protection when
  configured on all clients sharing the store.
- A running node halts on positive evidence of lease loss (`VssLeaseLost` /
  `LEASE_EPOCH_MISMATCH_EXCEPTION`) only, never on `RenewLease` timeout or
  transient VSS outage. Because the library cannot impose a Cargo panic
  profile, this is a host obligation: `tenderd` builds with `panic = "abort"`
  (matching LDK Node's `PostgresStore`), and any embedder on a leased remote
  store must build with `panic = "abort"` or halt/reset the device immediately
  on `VssLeaseLost`.
- Nothing on the `Wallet::start_with_store` path requires local storage or a
  data directory.
- LDK Node's `VssStore` spawns an internal two-worker `StoreRuntime` plus a
  scoped setup thread (Evidence); a custom `PaginatedKVStore` can avoid
  `VssStore`'s extra threads, not LDK Node's multi-threaded Tokio requirement
  (spec 04).

## Evidence

Read on 2026-12-18: LDK Node fork `cc477bc` (branch `wallet-0.3`),
rust-lightning fork `8653ce2e1` (pinned by `cc477bc`), `vss-server`
`406370659b56dda44cf7c69faf6a0fb7582a731b`, and `vss-client-ng` 0.6.0 (git
`b8dc43ef`).

- **Write fencing does not fence in-memory signing or broadcasting**:
  - `rust-lightning` `8653ce2e1` (`lightning/src/chain/channelmonitor.rs:6039-6052,
    6481-6544`) decides on block processing
    (`should_broadcast_holder_commitment_txn`) whether HTLC timeouts require
    force-closing and queues the holder commitment from in-memory state without
    writing to storage (`:2376-2384` notes penalty risk for stale commitments).
  - LDK Node `cc477bc` (`src/tx_broadcaster.rs:38-71, 130-153`;
    `src/chain/mod.rs:625-660`) drains queued transactions in a background
    broadcast loop directly to the chain source without consulting the store.
- **LDK Node `VssStore` encryption, auth, retries, setup and errors**
  (`cc477bc`, `src/io/vss_store.rs`; `src/builder.rs`):
  - `write_internal` (`:583-599`) sends `version: -1`, `global_version: None`,
    one item; `remove_internal` (`:627-634`) sends `version: -1`; `remove` with
    `lazy: true` (`:284-288`) spawns a detached task discarding its result.
    `determine_and_write_schema_version` (`:825-935`) runs on a scoped OS
    thread (`:136-152`) and falls back to `VssSchemaVersion::V0` (empty AAD,
    unobfuscated namespaces, `:64-66, 565-567, 885-903`) if `bdk_wallet#` keys
    exist without `vss_schema_version`. `VssStoreBuilder::build_with_header_provider`
    (`:1130-1138`) collapses setup errors into `VssStoreBuildError::StoreSetupFailed`
    (`:957-967`) -> `BuildError::KVStoreSetupFailed` (`src/builder.rs:2817-2825`).
  - `VssSchemaVersion::V1` (`:68`) obfuscates `primary#secondary` and `key`
    (`:407-414`), passes obfuscated `store_key` as AAD (`:565-567, 586-589`),
    derives encryption and obfuscation keys via HMAC-SHA256 from `vss_seed`
    (`:114-116, 796-807`) at BIP32 `m/877'` (`VSS_HARDENED_CHILD_INDEX = 877`,
    `:79, 1013-1022, 1112-1123`), and `build_with_sigs_auth` (`:1008-1033`)
    derives `SigsAuthProvider` at `m/877'/139'` (`:80`).
  - `VssStore` spawns a two-worker `StoreRuntime` (`INTERNAL_RUNTIME_WORKERS =
    2`, `:85, 111-112`), paginates at `PAGE_SIZE = 50` (`:77, 697`), and
    retries errors other than `NoSuchKeyError`, `InvalidRequestError`,
    `ConflictError` and `VSSVersionMismatchError` up to 100 attempts / 180 s
    accumulated sleep delay (`:809-823`; `vss-client-ng` 0.6.0
    `src/util/retry.rs:190-208`). `VssClient::put_object` / `delete_object`
    (`src/client.rs:117-155`) resend request bodies without per-key sequence
    guards (`postgres_store.rs:391-415, 479-489`). Its doc comment (`:1002-1004`)
    warns unrecoverable persistence failure panics LDK.
- **The library's `store_id`** (read 2026-12-21, LDK Node `1567da0`):
  `VssStoreBuilder::build_with_header_provider` (`src/io/vss_store.rs:1108-1123`,
  as `:1012-1029` and `:1055-1072`) takes `vss_seed_bytes` from
  `Xpriv::new_master(network, node_entropy.to_seed_bytes())` derived at
  `m/877'`, and `NodeEntropy::to_seed_bytes` is `pub(crate)`
  (`src/entropy.rs:62`), so an embedder cannot read the seed back from a
  `NodeEntropy`. `tender_node::Mnemonic::vss_store_id` derives the id from the
  same BIP39 seed (no passphrase) that `Mnemonic::entropy` gives LDK Node. Its
  test pins the ids of BIP39's first English vector's mnemonic (`abandon` x11
  `about`) with an empty passphrase, not the vector's `TREZOR` seed:
  regtest `83b333550d9f63df8caef777aa8d6aa9de2fd9254e3607c28d73181bf23be360`,
  signet `547a72af3659bd1d06738373425c6c063f65415efb183be8e8fa2c4502388206`.
  They were computed apart from the code with Python's standard library
  (PBKDF2-HMAC-SHA512 for the seed; HMAC-SHA512 keyed `"Bitcoin seed"` and
  `(IL + k) mod n` for the master key and `m/877'`; then this section's
  HMAC-SHA256), whose BIP32 steps reproduce BIP 32 test vector 1's `m/0H`
  private key (`edb2e14f…a0afea`, from its `ext prv`; bkb
  `bkb_lookup_bip 32`).
- **LDK Node startup wind-down, quiescence, empty store and `PostgresStore`
  lease** (`cc477bc`):
  - `Node::start` (`src/lib.rs:319-329, 466-490, 595-601`) winds down partial
    starts via `self.shutdown()` (`:1068-1096`), `Node::stop` (`:1047-1060`)
    returns `Error::NotRunning` on an unstarted node, and
    `Runtime::wait_on_background_tasks` / `wait_on_background_processor_task`
    (`src/runtime.rs:197-267`) abort on timeout without returning quiescence
    status. When `ChannelManager` is `NotFound` (`src/builder.rs:2296-2305,
    2329-2335`), LDK Node constructs a fresh `ChannelManager` with no channels
    silently.
  - `PostgresStore` (`src/io/postgres_store/mod.rs:48-51, 134-142, 228-279,
    342-370, 651-685, 871-915, 933-980`; `src/builder.rs:808-817`) takes a 30 s
    lease (`BuildError::KVStoreAlreadyInUse` if held), renews every 10 s with
    10 s timeout, checks lease with `FOR KEY SHARE` on every write/remove,
    releases best-effort on drop, and panics on lease loss, requiring
    `panic = "abort"`.
- **`vss-server` API protos, Postgres backend and `SigsAuth`**
  (`406370659b56dda44cf7c69faf6a0fb7582a731b`, matching `vss-client-ng` 0.6.0):
  - `impls/src/postgres/sql/v0_create_vss_db.sql:1-11`: `PRIMARY KEY
    (user_token, store_id, key)`, `user_token` and `store_id` `varchar(120)`.
  - `server/src/vss_service.rs:93-140, 156-186, 219-245`: routes only
    `/getObject`, `/putObjects`, `/deleteObject`, `/listKeyVersions` under
    `/vss` (unknown paths return `400 Bad Request`, `:136-139`), and extracts
    `user_token` from `authorizer.verify(&headers_map)` (`:219`).
  - `auth-impls/src/signature.rs:24-85` (`vss-client-ng`
    `src/headers/sigs_auth.rs:15-78`): `SignatureValidatingAuthorizer` derives
    `user_token` as 66-hex compressed secp256k1 pubkey and rejects timestamps
    >24 h off server time (`:68-71`).
  - `api/src/proto/vss.proto:44-47`: optional per-`store_id` isolation,
    rate-limiting, authorization and billing.
  - `vss.proto:50-67, 75-109, 125-173` and `impls/src/postgres_store.rs:391-415,
    479-554, 575-720`: `PutObjectRequest` checks `global_version` only when
    `Some` (`:579-590`) and runs `transaction_items`, `delete_items` and
    `global_version` atomically; `version = -1` skips version checks (`:391-415`).
    `DeleteObjectRequest` (`vss.proto:142-168`, `postgres_store.rs:495-519,
    627-655`) has no `global_version` and its 0-row result does not distinguish
    an absent key from a present key with mismatched version (`:642-649`).

Read 2026-12-24, at LDK Node `0624eff`, rust-lightning `b050555cf` and
`vss-client-ng` 0.6.0:

- **Lazy removals** (`src/io/vss_store.rs`): a `lazy: true` `remove` waits for
  a store-wide permit, then its key's lock, and goes over a second `VssClient`
  (`:268-303, 391`). It is tried three times, 0.5 and 1.5 s apart with up to
  100 ms of jitter each (`:836-846`; `vss-client-ng` `src/util/retry.rs`),
  and a failure is logged (`:299`). The commit that adds this (`0624eff`)
  states that `VssClient` keeps one connection per server, on which a write
  waits for the answers to all earlier requests.
- `vss-client-ng` gives each request 10 s (`src/client.rs:20, 209`), and so
  each of the two requests of an LNURL-auth login
  (`src/headers/lnurl_auth_jwt.rs:93, 107`). Inference: a removal a server
  never answers holds the turn about 32 s, and under LNURL auth, where an
  attempt may first log in, at most about 92 s.
- **Lost lazy removals** (rust-lightning `lightning/src/util/persist.rs`):
  after a full monitor write the persister removes the last
  `maximum_pending_updates + 1` updates lazily (`:1837`), 101 with LDK Node's
  100 (`src/builder.rs:135`). Stale updates are "not a problem for data
  integrity, since updates are only read that are higher than the stored
  [`ChannelMonitor`]'s `update_id`" (`:951-952`, filtered at `:1493`). LDK
  Node does not call `cleanup_stale_updates`, so leftovers stay until the
  channel is archived. What is left under an archived monitor the next build
  removes non-lazily (`:1258-1259, 1683-1707`).

## Open Questions

None.
