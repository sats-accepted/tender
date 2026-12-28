# Spec 05: One running instance on a remote store

## Motivation

On a stateless VSS-backed wallet (spec 04), a device is only where the node
runs. Moving to a new device on the same mnemonic and network is the design
working. Two devices that run at once on the same remote store are two
instances of one node. They can advance channel state from a shared base,
broadcast a revoked commitment, and lose the channel balance under BOLT 5.

Write fencing alone stops a stale instance's future storage mutations. It does
not stop the stale instance's in-memory `ChannelManager`, `ChannelMonitor`, or
`TransactionBroadcaster`, which can still sign and broadcast a revoked
commitment on block timeout or reconnect without first writing to storage
(Evidence). Therefore, the server enforces a monotonic `lease_epoch` on every
write and delete, and a running instance halts immediately on positive
evidence that its epoch was superseded. Stateless and serverless hosts have no
local storage and are often frozen or killed, so they cannot require manual
intervention after every kill. For that reason, how strictly startup guards a
held lease is a setting (`LeasePolicy`, following "Trust is a setting"):

- `TakeoverOnStart` is the default and is safe for serverless hosts.
- `DeviceId` is an opt-in that lets the same device reclaim its lease, using a
  small amount of local storage.
- `Strict` is an opt-in that requires an explicit `--force-takeover <epoch>`
  for every held lease.

### Choices and rejected alternatives

**Rejected: single-instance enforcement by convention.** Telling users or
hosts not to run two devices on one seed and VSS store does not stop a second
instance from racing the first. The remote store itself must fence stale
writes and deletes on `lease_epoch` and halt superseded instances on evidence.

**Rejected: relying on VSS's `global_version` or per-key versions alone
without a server-side `lease_epoch`.** At `cc477bc`, `VssStore` sends
`version: -1` and `global_version: None` on every `PutObjectRequest` and
`version: -1` on every `DeleteObjectRequest`, so it overwrites unconditionally
(Evidence). Even with real conditional per-key versions (spec 06), upstream
`vss-server` checks `global_version` only when a `PutObjectRequest` supplies
it. It accepts unfenced `PutObjectRequest`s (`global_version: None`) and every
`DeleteObjectRequest`, which has no `global_version` field (Evidence). A
server-side `lease_epoch` has these properties:

- It refuses all unfenced writes and deletes on a leased store.
- It lets unrelated non-money writes run concurrently without a global
  `PutObject` lock (spec 06).
- It keeps liveness renewals (`RenewLease`, which takes `FOR NO KEY UPDATE`)
  decoupled from data writes.

In addition, `(lease_epoch, key_seq)` idempotent-retry checks stop a retry
after a lost HTTP response from conflicting with its own conditional per-key
version check.

**Rejected: automatic takeover on VSS lease TTL expiry.** An automatic
takeover when a server heartbeat TTL elapses uses a timer to guess that a
partitioned or suspended instance is dead (Evidence). Instead, `LeasePolicy`
(`TakeoverOnStart`, `DeviceId`, or `Strict`) explicitly governs startup
takeover, and lease heartbeat age never does.

**Rejected: halting a running node on `RenewLease` timeout or transient VSS
outage.** If a node halted whenever renewals timed out, every transient
network or VSS server blip would crash it, and under `Strict` would strand the
lease. Instead, a running node rides out outages and halts only on positive
evidence: `LEASE_EPOCH_MISMATCH_EXCEPTION` from a fenced write, delete, or
`RenewLease` reply.

**Rejected: carrying `lease_epoch` in an HTTP header.** Transaction fencing
metadata in headers splits request semantics across headers and protobuf
payloads. It also forces `vss-server`'s `KvStore` trait to pass out-of-band
fields, and intermediaries might strip custom headers. Optional proto3 fields
on `PutObjectRequest` and `DeleteObjectRequest` stay inside the typed messages
that `KvStore::put` and `KvStore::delete` already handle.

**Rejected: user-configured VSS `store_id`, a plain hash of the seed, or a
random salt.** With a user-configured `store_id`, a typo on restore creates a
second empty store that connects to the LSP with no channel state and triggers
a force-close (spec 02). A plain hash lacks domain separation and network
binding. A stateless device cannot keep a random salt. Deterministic
HMAC-SHA256 from `m/877'` and the canonical network name is stateless and
distinct per network.

**Rejected: returning a recoverable error on confirmed lease loss while
keeping the node running.** Once a fenced write, delete, or renewal proves
that the epoch was superseded, another instance has taken ownership. If the
stale instance keeps `ChannelManager` alive, it risks broadcasting a revoked
commitment, so it must halt immediately.

**Rejected: reusing a persistent `device_id` as `owner_id`.** If a restarting
device reused the previous run's `owner_id`, `AcquireLease` idempotency would
return the old `lease_epoch` instead of bumping `E -> E + 1`. That would fail
to fence a lingering old process on the same device. `owner_id` is random per
boot and separate from `device_id`, so every same-device reclaim still
advances the epoch.

**Rejected: a second VSS `store_id` for `tender` records.** VSS transactions,
`lease_epoch`, and optional server policies (Evidence) are scoped to one
`store_id`. A second `store_id` would split the single-instance boundary
across two keyspaces and double the internal runtimes and connections of
`VssStore`.

## Behavior

### Store identity, authentication and empty-store creation

- A remote VSS store is uniquely identified by
  `(endpoint_url, authenticated_principal, store_id, network)`. One
  `(user_token, store_id)` holds both LDK Node's state and `tender` (spec 04),
  so one `lease_epoch` covers the whole node.
- **Deterministic `store_id`**: never user-configured. It is derived from
  `vss_seed_bytes` and the canonical network name (`regtest`, `signet`,
  `bitcoin`). `vss_seed_bytes` is the 32-byte private key at BIP32 `m/877'` of
  the master key, matching LDK Node's `VssStoreBuilder` (Evidence). The
  derivation is
  `HMAC-SHA256(key = vss_seed_bytes, msg = "tender-vss-store-id-v1:" || network)`,
  encoded as 64 lowercase ASCII hex characters, which fits within
  `vss-server`'s 120-character `store_id` column limit (Evidence). BIP32
  master bytes do not vary by network (spec 02), so including `network` keeps
  networks distinct. The library derives the id from the mnemonic and the
  network, so no embedder repeats the derivation.
- **Authentication**: the daemon authenticates with `SigsAuth` (`m/877'/139'`,
  secp256k1 signature header) and passes any operator access header as a fixed
  header. `vss-server`'s `SignatureValidatingAuthorizer` sets `user_token` to
  the 66-hex compressed pubkey and requires the client clock to be within 24 h
  of server time (Evidence). A host that uses `Wallet::start_with_store` with
  another `VssHeaderProvider` (such as LNURL-auth JWT) includes that
  credential in its recovery inputs. The credential must resolve to the same
  `user_token` on restore.
- **Empty-store guard (`allow_create`)**: `tenderd init` and `tenderd restore`
  leave identical files on disk (`mnemonic` alone, spec 02), so opening VSS
  never guesses whether an empty store is expected:
  - `allow_create = true` is sent only on explicit request (`--init-vss` on
    the daemon, or `VssStartMode::InitializeEmpty` in the library), for
    first-time creation or deliberate seed-only recovery after VSS loss.
  - Every normal start sends `allow_create = false`, including a start after
    `tenderd restore`, a start on a VSS-bound daemon, and a stateless resume.
    If the remote store has no lease row and no keys, `AcquireLease` refuses
    startup (`RemoteStoreNotFound`, naming the endpoint and derived
    `store_id`). It does not create a lease row, write `store.mode` (spec 04),
    or start an empty node.

### Server lease state and wire protocol (`vss.proto`)

- `vss-server` maintains two tables:
  - `vss_store_leases`, keyed by `(user_token, store_id)`, has these columns:
    - `lease_epoch`: 64-bit strictly increasing integer that starts at `1`.
    - `state`: `held` or `released`.
    - `initialized`: boolean, `false` when the row is created empty and
      promoted to `true` atomically when the first `PutObject` commits.
    - `owner_id`: 32 bytes, random per startup.
    - `device_id`: nullable 32 bytes, an optional persistent device identifier
      updated on every acquisition.
    - `acquired_at` and `last_heartbeat_at`.
  - `vss_key_fences`, keyed by `(user_token, store_id, key)`, holds
    `(lease_epoch, last_seq)` for every key written or deleted within the
    active epoch. A row acts as a delete tombstone when its key is deleted.
    Rows with `lease_epoch < current_epoch` may be pruned once a newer epoch
    is acquired.
- Wire additions to `vss.proto`:
  - `optional int64 lease_epoch = 5;` on `PutObjectRequest`,
    `optional int64 lease_epoch = 3;` on `DeleteObjectRequest`, and
    `optional int64 key_seq = 4;` on `KeyValue`.
  - Four RPCs under `/vss`:
    - `POST /vss/getLease` takes `GetLeaseRequest { string store_id = 1; }`
      and returns
      `GetLeaseResponse { LeaseState state = 1; int64 lease_epoch = 2; optional int64 last_heartbeat_secs = 3; bool initialized = 4; }`,
      where `LeaseState` is `EMPTY = 0`, `UNLEASED_NON_EMPTY = 1`, `HELD = 2`,
      or `RELEASED = 3`.
    - `POST /vss/acquireLease` takes
      `AcquireLeaseRequest { string store_id = 1; bytes owner_id = 2; bool force_takeover = 3; bool allow_create = 4; LeaseState expected_state = 5; int64 expected_epoch = 6; optional bytes device_id = 7; }`
      and returns
      `AcquireLeaseResponse { int64 lease_epoch = 1; bool initialized = 2; }`.
    - `POST /vss/renewLease` takes
      `RenewLeaseRequest { string store_id = 1; bytes owner_id = 2; int64 lease_epoch = 3; }`
      and returns `RenewLeaseResponse {}`.
    - `POST /vss/releaseLease` takes
      `ReleaseLeaseRequest { string store_id = 1; bytes owner_id = 2; int64 lease_epoch = 3; }`
      and returns `ReleaseLeaseResponse {}`.
  - Two `ErrorCode` values:
    - `LEASE_HELD_EXCEPTION = 6` (HTTP `409 Conflict`), mapped to
      `BuildError::KVStoreAlreadyInUse`.
    - `LEASE_EPOCH_MISMATCH_EXCEPTION = 7` (HTTP `409 Conflict`), a fatal
      lease loss.
  - An unpatched upstream `vss-server` lacks `/vss/getLease` and
    `/vss/acquireLease` and returns `400 Bad Request` (Evidence). `VssStore`
    refuses to start (`UnsupportedServer`) rather than run unfenced.

### Acquisition, lease policy and handoff

- Each `VssStore` startup generates one random 32-byte `owner_id`, kept in
  memory for startup retries and for the lifetime of the session.
- **Lease protection setting (`LeasePolicy`)**: a single client-side library
  setting controls how startup handles a `HELD` (or `UNLEASED_NON_EMPTY`)
  lease. On `tenderd`, it is configured with
  `--vss-lease-policy takeover-on-start | device-id | strict`. Server-side
  `lease_epoch` enforces **at most one valid writer** at the store, not at
  most one running process. `DeviceId` and `Strict` constrain only the
  `AcquireLease` request of the incoming starter, because the server cannot
  disallow `force_takeover = true` without breaking manual recovery. So
  another client that starts on the same store with the default
  `TakeoverOnStart` (or `--force-takeover <epoch>`) can still displace a
  running `Strict` or `DeviceId` instance. All devices that share a store must
  opt into `DeviceId` or `Strict` for those policies to block automatic
  takeover. On every normal start under all three policies, `VssStore` calls
  `GetLease` **once** to observe `(expected_state, expected_epoch)` and
  **never refreshes `GetLease` on retry**. Every `AcquireLease` attempt,
  including retries with the same `owner_id`, stays bound to that single
  observed pair. The three policies are:
  1. **`TakeoverOnStart` (default, safe for single-device and serverless
     hosts)**: needs no local storage, so serverless hosts that have the seed
     in an environment variable and are often frozen or killed work without
     stranding the lease. On normal start, `VssStore` sends `AcquireLease`
     bound to the single observed `(expected_state, expected_epoch)` with
     `force_takeover = true` and `device_id = None`. It still respects
     `allow_create = false` on `EMPTY`, so empty stores remain refused unless
     `--init-vss` or `InitializeEmpty` is requested. If two instances race on
     the same observed epoch, the loser receives `LEASE_HELD_EXCEPTION` and
     fails closed rather than looping. The server bumps `lease_epoch`
     (`E -> E + 1`), which fences any older instance so that it halts on its
     next write, delete, or renewal. The older instance is fenced even if the
     incoming startup later fails `vss_schema_version` or `FreshnessMismatch`
     verification and releases `E + 1` (spec 06). **Protects against:** stale
     writes from frozen or killed instances (at most one valid writer).
     **Trusts:** that no second active or thawed instance broadcasts a revoked
     commitment before it hits a refused VSS write or renewal (spec 00, What
     the defaults trust).
  2. **`DeviceId(PersistentDeviceId)` (opt-in, requires small local
     storage)**: the host supplies a persistent 32-byte `device_id` and sends
     it in `AcquireLeaseRequest.device_id`. The id lives in non-volatile
     storage on a microcontroller, in app storage on mobile, or in
     `<data_dir>/<network>/device.id` with mode `0600` on the daemon. On
     normal start, `VssStore` sends `AcquireLease` bound to the single
     observed `(expected_state, expected_epoch)` with `force_takeover = false`
     and `device_id = Some(id)`, and never refreshes `GetLease` on retry. The
     server then handles a held or unleased store as follows:
     - If the store is `HELD` by the **same** `device_id`, the server
       automatically reclaims the lease and bumps `lease_epoch`
       (`E -> E + 1`). It installs the new per-boot `owner_id` to fence any
       lingering process on that device.
     - If the store is `HELD` by a **different** (or absent) `device_id`, or
       is `UNLEASED_NON_EMPTY`, the server refuses with `LEASE_HELD_EXCEPTION`
       and requires an explicit `--force-takeover <epoch>`.

     **Protects against:** accidental takeover by another device that also
     runs with `DeviceId` or `Strict`, while the same device survives unclean
     crashes. **Trusts:** all of the following:
     - All devices that share the store opt into `DeviceId` or `Strict`. A
       second client that runs the default `TakeoverOnStart` would still
       displace this one.
     - The host does not run two concurrent processes with the same
       `device_id`. `wallet.lock` on disk enforces this locally (spec 04).
     - A crashed process on the same device stopped before the restart.
  3. **`Strict` (opt-in, maximum multi-device protection)**: if the single
     `GetLease` reports `HELD` at `E` or `UNLEASED_NON_EMPTY` at `0`, startup
     refuses immediately with `KVStoreAlreadyInUse` (reporting the held
     `lease_epoch` and `last_heartbeat_secs`) without calling `AcquireLease`.
     Otherwise (`EMPTY` with `--init-vss`, or `RELEASED` at `E`), `VssStore`
     sends `AcquireLease` bound to that single observed
     `(expected_state, expected_epoch)` with `force_takeover = false` and
     `device_id = None`, and never refreshes `GetLease` on retry. To resume
     after any unclean stop, or after a handoff without `ReleaseLease`, the
     user must pass `--force-takeover <epoch>`. **Protects against:** any
     automatic takeover of a held lease by clients that also run `Strict` (or
     `DeviceId` with a different ID). **Trusts:** that all devices that share
     the store opt into `Strict` (or `DeviceId`), and, on explicit
     force-takeover, the user's assertion that the old instance at `<epoch>`
     is stopped or wiped.
- **Explicit force-takeover (`--force-takeover <epoch>` /
  `VssStartMode::ForceTakeover { expected_epoch }`)**: available under any
  `LeasePolicy`. It is required for held leases under `Strict`, and for leases
  held by another device under `DeviceId`. It behaves as follows:
  - It binds directly to the caller-supplied `expected_epoch` (`0` for
    `UNLEASED_NON_EMPTY`, `E >= 1` for `HELD` at `E`) and sends
    `force_takeover = true`.
  - It sends `device_id = Some(local_id)` when
    `LeasePolicy::DeviceId(local_id)` is configured, so that the next
    same-device crash can reclaim automatically. It sends `None` under
    `TakeoverOnStart` or `Strict`.
  - It never calls `GetLease` to refresh the epoch. If a successor already
    took over at `E + 1`, `--force-takeover E` fails with
    `LEASE_HELD_EXCEPTION` rather than stealing the successor.

  `GetLease` only identifies which epoch holds the store. It cannot prove that
  the old device is stopped. Once `AcquireLease` succeeds and bumps
  `E -> E + 1`, the old instance at `E` is already fenced, even if startup
  later fails `vss_schema_version` or `FreshnessMismatch` verification and
  cleanly releases `E + 1`.
- `AcquireLease` runs inside one PostgreSQL transaction. It first takes
  `pg_advisory_xact_lock` on `(user_token, store_id)` to serialize initial row
  creation against concurrent `AcquireLease` and legacy writes. It then locks
  any existing lease row `FOR UPDATE`, using
  `INSERT ... ON CONFLICT DO NOTHING` plus a re-select `FOR UPDATE`, so that
  concurrent first inserts never return 500. It handles these cases:
  - **Idempotent retry**: if `state = held`, `row.owner_id == req.owner_id`,
    and `row.lease_epoch == req.expected_epoch + 1`, return
    `Ok(row.lease_epoch, row.initialized)` without advancing.
  - **Empty store** (no lease row, no `vss_db` rows): require
    `expected_state == EMPTY` and `expected_epoch == 0` (else
    `LEASE_HELD_EXCEPTION`). If `allow_create == true`, insert
    `(lease_epoch = 1, state = held, initialized = false, owner_id, device_id = req.device_id)`
    and return `(1, false)`. If `allow_create == false`, roll back and return
    `NO_SUCH_KEY_EXCEPTION` (`RemoteStoreNotFound`).
  - **Unleased non-empty store** (no lease row, `vss_db` rows exist): refuse
    with `LEASE_HELD_EXCEPTION` unless `force_takeover == true`,
    `expected_state == UNLEASED_NON_EMPTY`, and `expected_epoch == 0`. When
    all three hold, insert
    `(lease_epoch = 1, state = held, initialized = true, owner_id, device_id = req.device_id)`,
    which locks out legacy unfenced clients.
  - **Cleanly released store** (`state = released` at `E`): require
    `expected_state == RELEASED` and `expected_epoch == E` (else
    `LEASE_HELD_EXCEPTION`). Update to
    `(E + 1, held, owner_id, device_id = req.device_id)`, keeping
    `initialized`, and return `(E + 1, row.initialized)`.
  - **Held store** (`state = held` at `E`, `row.owner_id != req.owner_id`):
    require `expected_state == HELD` and `expected_epoch == E` (else
    `LEASE_HELD_EXCEPTION`). Allow the update to
    `(E + 1, held, owner_id, device_id = req.device_id)`, keeping
    `initialized`, if and only if `req.force_takeover == true` **or**
    `(req.device_id.is_some() && row.device_id == req.device_id)`. Otherwise
    refuse with `LEASE_HELD_EXCEPTION`, regardless of `last_heartbeat_at`.

### Bootstrap, schema check and setup errors

- When a `FreshnessCell` is attached, startup reads it **before any VSS
  network contact (including `GetLease`)** and enforces the checks that
  precede `AcquireLease` (spec 06). It then runs `AcquireLease` before it
  reads or writes `vss_schema_version`.
- A present `vss_schema_version` must decrypt under `V1` AAD and decode as
  `VssSchemaVersion::V1`.
- A missing `vss_schema_version` leads startup to check `vss_db` key presence
  first:
  - If any keys are present, refuse with `UnsupportedSchemaVersion` and never
    downgrade to `V0`. This covers keys such as legacy `V0` without AAD, even
    after leasing an `UNLEASED_NON_EMPTY` store with `initialized = true`.
  - If `vss_db` is empty and `AcquireLeaseResponse.initialized == true` (a
    wiped initialized store), refuse with `MissingInitializedState` and never
    boot an empty node.
  - If `vss_db` is empty and `AcquireLeaseResponse.initialized == false`,
    write `vss_schema_version = V1` and the initial `vss_freshness_manifest`
    at the acquired `E_new` in one atomic conditional `PutObjectRequest` (spec
    06). That write marks `vss_store_leases.initialized = true`.
- On a non-empty `V1` store, freshness verification and snapshot pinning run
  before `Builder::build_with_store` (spec 06).
- `VssStoreBuilder` and `BuildError` preserve distinct variants:
  `KVStoreAlreadyInUse` (reporting the held `lease_epoch` and
  `last_heartbeat_secs`), `RemoteStoreNotFound`, `MissingInitializedState`,
  `MissingFreshnessManifest` (spec 06), `FreshnessMismatch` (spec 06),
  `FreshnessCellFailed` (spec 06), `UnsupportedServer`, `AuthFailed`,
  `UnsupportedSchemaVersion`, `TransportFailed`, `KeyDerivationFailed`, and
  `TlsCryptoProviderMissing`.

### Transaction fencing, per-key sequence and retry idempotency

- Every `PutObject` and `DeleteObject` executes
  `SELECT lease_epoch, state, initialized FROM vss_store_leases WHERE user_token = $1 AND store_id = $2 FOR KEY SHARE`
  before it mutates `vss_db`. When an unleased write finds no lease row, it
  acquires `pg_advisory_xact_lock` and checks again, so that a legacy write
  cannot race initial lease creation.
- If a lease row exists, the server requires `state = 'held'`,
  `request.lease_epoch == Some(row.lease_epoch)`, and a positive `key_seq` on
  every item. A missing or mismatched epoch returns
  `LEASE_EPOCH_MISMATCH_EXCEPTION`, and a missing `key_seq` returns
  `INVALID_REQUEST_EXCEPTION`. If no lease row exists and
  `request.lease_epoch.is_some()`, the server returns
  `LEASE_EPOCH_MISMATCH_EXCEPTION`.
- **Per-key sequence fencing and retry-before-CAS**:
  - `VssStore` preserves synchronous call order per target key across both
    `PutObject` and `lazy: true` `DeleteObject` (matching spec 04, Contract
    for a host's own `KVStore` #4). It stamps every item with a strictly
    increasing `key_seq`, reused identically across retries of that call and
    never reused for different content.
  - Unrelated non-money writes (`PutObject` with `global_version = None`,
    spec 06) and standalone non-lazy `DeleteObject`s of non-money keys run
    **concurrently** across unrelated keys, under per-key locks and with their
    synchronously assigned per-key sequence (`next_version`).
  - `lazy: true` removals run one at a time, on a client of their own and so
    on a connection of their own, so that a batch of them holds up no write to
    another key. Each removal waits its turn before it takes its key's lock.
    It keeps the sequence assigned when it was requested, so a later write to
    the key wins and the removal does nothing. A removal is tried briefly,
    then given up and logged (Evidence).
  - Only money-state `PutObject`s, including money-state non-lazy removes,
    serialize through the money-state freshness lock. This makes the `key_seq`
    of `vss_freshness_manifest` and the conditional per-key `version`s advance
    in strict commit order, while synchronous call order per target key is
    still honored (spec 06).
- Inside the server transaction, items lock `vss_key_fences` in sorted key
  order (`INSERT ... ON CONFLICT DO NOTHING` plus `SELECT ... FOR UPDATE`)
  **before** the server checks conditional per-key `version`s (and
  `global_version`, if set). The server then applies these rules:
  - If any item has `fence.lease_epoch == E` and
    `item.key_seq < fence.last_seq` (a delayed stale attempt), roll back
    without mutating `vss_db` and return `CONFLICT_EXCEPTION`.
  - If **every** item has `fence.lease_epoch == E` and
    `item.key_seq == fence.last_seq` (a retry after a lost reply), leave
    `vss_db` untouched and return `Ok` idempotently, before conditional
    version checks can conflict with the first attempt.
  - For a mixed request (some items equal, some greater), return
    `CONFLICT_EXCEPTION`.
  - If all items are new (`absent`, `fence.lease_epoch < E`, or
    `item.key_seq > fence.last_seq`), verify conditional per-key `version`s
    (and `global_version`, if set) **before** updating `vss_key_fences`.
    - On a standalone conditional `DeleteObject` (`version >= 0`), upstream
      `DELETE ... WHERE version = $4` returns 0 rows for both absent keys and
      version mismatches (Evidence), so the server distinguishes the two. For
      a present key with a mismatched version, it rolls back without updating
      `vss_key_fences` and returns `CONFLICT_EXCEPTION`. For an absent key, it
      upserts a delete tombstone in `vss_key_fences` and returns `Ok`.
    - Once the checks pass, upsert `vss_key_fences` to `(E, item.key_seq)`,
      keeping delete tombstones on `DeleteObject` and
      `PutObjectRequest.delete_items`, and apply the `vss_db` mutations. If
      `PutObject` succeeds while `initialized == false`, promote
      `initialized = true` (`FOR NO KEY UPDATE`).
- `RenewLease` updates `last_heartbeat_at` where
  `state = 'held' AND lease_epoch = $3 AND owner_id = $2`. It takes
  `FOR NO KEY UPDATE`, which does not block against `FOR KEY SHARE` in
  concurrent data transactions. If 0 rows match, it returns
  `LEASE_EPOCH_MISMATCH_EXCEPTION`.
- `ReleaseLease` locks the lease row `FOR UPDATE`. If
  `(lease_epoch, owner_id)` matches, it sets `state = 'released'` and returns
  `Ok` idempotently, whether the lease was `held` or already `released`.
  Otherwise it returns `LEASE_EPOCH_MISMATCH_EXCEPTION`.
- `VssStore` never retries `LEASE_EPOCH_MISMATCH_EXCEPTION`,
  `LEASE_HELD_EXCEPTION`, `CONFLICT_EXCEPTION`, `AuthError`,
  `InvalidRequestError`, `NoSuchKeyError`, or `VSSVersionMismatchError`.

### Liveness heartbeat, halt on evidence only and quiescence-gated release

- A dedicated background task outside all data locks calls `RenewLease`
  periodically to update `last_heartbeat_at` for operators and to surface
  positive evidence if another instance took over. The default interval is 10
  s, with a dedicated 5 s per-request timeout, never `VssStore`'s 180 s data
  retry policy.
- **Halt on positive evidence only**:
  - A running instance halts immediately, without signing or broadcasting
    further channel state, **only** when a reply to a fenced `PutObject`,
    `DeleteObject`, or `RenewLease` returns `LEASE_EPOCH_MISMATCH_EXCEPTION`,
    which proves that the epoch was superseded or released. `DeleteObject`
    replies are checked inside `VssStore`'s executor, including detached
    `lazy: true` removals.
  - The instance does **not** halt when `RenewLease` fails with a transport
    error or times out. It logs transient VSS or network outages and rides
    them out without crashing the node.
  - A Rust library cannot impose a Cargo panic profile on its caller, so
    termination on lease loss is a **host obligation**. `VssStore` surfaces a
    distinct lease-loss error (`VssLeaseLost`, naming the superseded
    `lease_epoch`) and panics or aborts inside its executor. `tenderd` builds
    with `panic = "abort"`, matching LDK Node's `PostgresStore` (Evidence).
    Any embedder that runs on a leased remote store must either build with
    `panic = "abort"` or halt or reset the device immediately on
    `VssLeaseLost`.
- **Quiescence before `ReleaseLease` (clean shutdown and startup-failure
  cleanup)**:
  1. **Before `Node::start`** (setup, schema, or freshness refusal), no LDK
     background tasks have started, so skip the node stop.
  2. **During `Node::start`** (chain source unavailable at
     `initialize_wallets`, or bind failure), check the quiescence result of
     LDK Node's internal partial-start `shutdown()`. Never call `Node::stop()`
     on an unstarted node (Evidence).
  3. **After `Node::start` succeeded** (clean shutdown, or a startup repair
     error after start), end Tender's event loop (if started) and call
     `Node::stop()`. Confirm that peer disconnects, all background tasks
     (broadcast and sync loops), and the background processor joined cleanly
     with no timeout or panic.
  4. **Fail closed if quiescence is uncertain.** If any task timed out,
     panicked, or failed to stop, **do not call `ReleaseLease`**. Leave the
     lease `held` and halt or abort.
  5. Once quiescence is confirmed, stop `RenewLease`, drop every `lazy: true`
     removal still waiting its turn so that none takes it, and drain all
     in-flight writes and the one lazy removal in flight. If draining fails or
     times out, refuse `ReleaseLease`. Otherwise, call `ReleaseLease`. The
     drain time limit must outlast the tries of a lazy removal. A dropped
     removal is never sent. Its key stays, which LDK allows for (Evidence). A
     request that the store gave up on may still reach the server late. The
     server refuses it, because the lease is no longer `held`.
- If `ReleaseLease` fails with a transport error (the reply may have dropped
  after the server commit), log the ambiguity. The next start depends on the
  policy:
  - Under `Strict`, or `DeviceId` from another device, the next start tries a
    normal start first. It uses `--force-takeover <epoch>` only if
    `LEASE_HELD_EXCEPTION` names `<epoch>` and the user independently confirms
    that no live instance holds it.
  - Under `TakeoverOnStart`, or `DeviceId` on the same device, the next start
    reclaims the epoch directly.

## Boundaries

This spec owns:
- Remote VSS identity and `store_id` derivation.
- `SigsAuth` vs custom `VssHeaderProvider`.
- `allow_create` empty-store refusal.
- Server-side `lease_epoch` and `vss_key_fences`.
- `LeasePolicy` (`TakeoverOnStart`, `DeviceId`, `Strict`) and
  `--force-takeover <epoch>`.
- Periodic `RenewLease` and lease loss that halts only on evidence.
- Quiescence-gated `ReleaseLease`.

It does not own:
- Local store binding (`store.mode`), local `wallet.lock`, SQLite durability,
  or `tender` key layout and queries (spec 04).
- VSS conditional per-key versions, sealed `PlaintextBlob.version`,
  `vss_freshness_manifest`, and optional `FreshnessCell` rollback detection
  (spec 06).

This spec requires these fork patches, each offered upstream:
- **LDK Node**:
  - `Node::start`, `Node::stop`, and `Node::shutdown`: report confirmation of
    clean quiescence, without timeout or panic, across all background tasks
    (broadcast and sync loops) and the background processor, for both clean
    shutdown and failed partial starts.
  - `VssStore`, server-epoch lease: `GetLease` on normal starts, and
    `AcquireLease` with `LeasePolicy` (`TakeoverOnStart`, `DeviceId`,
    `Strict`) and an optional `device_id`, bound to
    `(expected_state, expected_epoch)`, including the caller-supplied epoch on
    force-takeover.
  - `VssStore`, renewal and release: periodic `RenewLease` with a dedicated
    timeout, outside data locks, that rides out transient failures and halts
    only on `LEASE_EPOCH_MISMATCH_EXCEPTION`, and a quiescence-gated stop and
    drain before `ReleaseLease` that drops the lazy removals still waiting.
  - `VssStore`, fencing and halt: `lease_epoch` and per-key `key_seq` on
    `PutObjectRequest` and `DeleteObjectRequest`, keeping unrelated non-money
    writes concurrent, and a distinct lease-loss error (`VssLeaseLost`) with a
    fatal halt on `LEASE_EPOCH_MISMATCH_EXCEPTION` inside the store executor
    (including detached `lazy: true` removals).
  - `VssStore`, startup: lease acquisition before the `vss_schema_version`
    check, a key-presence distinction between legacy V0
    (`UnsupportedSchemaVersion`) and wiped initialized stores
    (`MissingInitializedState`), and distinct `VssStoreBuildError` and
    `BuildError` variants (including `MissingFreshnessManifest`, delivered
    together with spec 06's conditional per-key versioning).
- **`vss-client-ng`**: protobuf types, `VssClient` methods, and error variants
  for:
  - `GetLease`, `AcquireLease` (`expected_state`, `expected_epoch`,
    `initialized`, optional `device_id`), `RenewLease`, and `ReleaseLease`.
  - Optional `lease_epoch` on `PutObjectRequest` and `DeleteObjectRequest`,
    and optional `key_seq` on `KeyValue`.
  - `LEASE_HELD_EXCEPTION` and `LEASE_EPOCH_MISMATCH_EXCEPTION`.
- **`vss-server`**:
  - `vss_store_leases` (with `initialized` and nullable `device_id`).
  - The `/vss/getLease`, `/vss/acquireLease`, `/vss/renewLease`, and
    `/vss/releaseLease` RPCs with `allow_create`, `force_takeover`,
    same-device `device_id` reclaim, `(expected_state, expected_epoch)`
    binding, idempotent `owner_id`, and `pg_advisory_xact_lock`.
  - `vss_key_fences` (with delete tombstones, prunable for older epochs),
    `lease_epoch`, and `key_seq`.
  - `FOR KEY SHARE` lease verification plus per-key `FOR UPDATE` sequence
    fencing, evaluated before the conditional per-key `version` (and optional
    `global_version`) checks, covering `transaction_items` and `delete_items`.
  - On standalone conditional `DeleteObject`, a distinction between a
    present-key version mismatch (`CONFLICT_EXCEPTION`, without updating
    `vss_key_fences`) and an absent key.
  - `FOR NO KEY UPDATE` on `RenewLease` and on `initialized` promotion.
  - `LEASE_HELD_EXCEPTION` and `LEASE_EPOCH_MISMATCH_EXCEPTION`.

## Failure Modes

| Failure | What the user sees | Who holds the funds |
|---|---|---|
| Initialized VSS store (`vss_store_leases.initialized == true`) has an empty `vss_db` (missing `vss_schema_version` and no keys) | Start is refused (`MissingInitializedState`) and the lease is released cleanly. Tender never initializes a fresh V1 store or boots an empty node | Unaffected. Nothing moved |
| A second instance starts under `TakeoverOnStart` (default) while an earlier instance is still alive, thawed from a freeze, or partitioned. This applies even if the earlier instance runs `DeviceId` or `Strict`, because `LeasePolicy` constrains the incoming client only | The new instance bumps `lease_epoch` automatically. When concurrent cold starts race for one epoch, the loser fails closed with `KVStoreAlreadyInUse`. The old instance's future VSS writes and deletes are refused, and it halts once a write, delete, or `RenewLease` receives `LEASE_EPOCH_MISMATCH_EXCEPTION`. This holds even if the incoming startup later fails `vss_schema_version` or `FreshnessMismatch` verification and releases `E + 1` (spec 06). Until the halt (or while partitioned from VSS), its in-memory `ChannelMonitor` or broadcaster can still sign and broadcast a revoked commitment | At risk: if the older instance broadcasts a revoked commitment before it halts on evidence, the LSP claims the entire channel balance under BOLT 5 |
| Without `--force-takeover <epoch>`, a second device (different `device_id`) starts on a held VSS store under `DeviceId`, or any instance starts on a held store under `Strict` | Refused at start (`KVStoreAlreadyInUse`, reporting the held `lease_epoch` and `last_heartbeat_secs`) before channel state is read, regardless of the last heartbeat. This protects the running node only when every device that shares the store opts into `DeviceId` or `Strict`. A second client that runs the default `TakeoverOnStart` still displaces it | Unaffected. Nothing moved |
| The same device crashes and restarts under `DeviceId` (matching `device_id`) | Reclaims the held lease automatically by bumping `lease_epoch` (`E -> E + 1`) with a fresh `owner_id`, which fences any lingering old process on that device (even if startup later fails schema or freshness verification) | Unaffected if the crashed process stopped (or hits `LEASE_EPOCH_MISMATCH_EXCEPTION` before it broadcasts). If two live processes share one `device_id`, BOLT 5 risk applies |
| A restored wallet, existing VSS daemon, or stateless resume points at an empty remote VSS store (mistyped URL, wrong auth principal, or wiped server) | Refused at start (`RemoteStoreNotFound`, naming the endpoint and derived `store_id`). No lease row or empty node is created | Unaffected. Nothing moved. If the server actually lost state, an explicit `--init-vss` starts seed-only recovery per spec 02 |
| Tender points at an unpatched `vss-server` that lacks `/vss/getLease` or `/vss/acquireLease`, or at a legacy V0 or non-empty unversioned VSS store | Refused at start (`UnsupportedServer` or `UnsupportedSchemaVersion`, releasing the lease cleanly if acquired). Tender never falls back to unfenced writes or to V0 without AAD | Unaffected. Nothing moved |
| `SigsAuth` fails (wrong key, or client clock more than 24 h off server time) | Refused at start (`AuthFailed`) | Unaffected. Nothing moved |
| The user invokes `--force-takeover <epoch>` while the old VSS device at `<epoch>` is still alive or partitioned | The server bumps `lease_epoch` and rejects future VSS writes from the old device, even if the incoming startup later fails `vss_schema_version` or `FreshnessMismatch` verification and releases `E + 1` (spec 06). The old device halts **only** when a write, delete, or `RenewLease` receives `LEASE_EPOCH_MISMATCH_EXCEPTION`, never on a silent partition or timeout. Until it halts, its in-memory `ChannelMonitor` or broadcaster can still sign and broadcast a revoked commitment. If another successor already advanced past `<epoch>`, `--force-takeover <epoch>` is refused rather than stealing the successor | At risk: if the old device broadcasts a revoked commitment before it halts on evidence, the LSP claims the entire channel balance under BOLT 5 |
| The VSS server is unreachable while the node runs | `RenewLease` failures and timeouts are logged without halting the node, so the node rides out transient outages (while `last_heartbeat_at` goes stale). Channel updates stall on remote writes. If persistence fails unrecoverably after `VssStore`'s retry policy, LDK panics or halts (spec 04). When VSS returns, the node continues on its held epoch unless a successor took over during the outage. In that case the next renewal or write returns `LEASE_EPOCH_MISMATCH_EXCEPTION` and halts the node | Unaffected during the outage if no other instance took over, within `to_self_delay` (spec 01, Failure Modes). If a successor took over during the outage while this instance stayed alive, BOLT 5 risk applies |
| `ReleaseLease` fails with a transport error on clean shutdown (the reply may have dropped after commit) | Shutdown logs the ambiguity. Under `Strict`, or `DeviceId` from another device, the next start tries a normal start first and uses `--force-takeover <epoch>` only if `LEASE_HELD_EXCEPTION` names `<epoch>` and the user confirms that no live instance holds it. Under `TakeoverOnStart`, or `DeviceId` on the same device, the next start reclaims directly | Unaffected if no live successor holds the lease. A blind forced takeover over a live successor risks the BOLT 5 penalty |
| Node quiescence or store drain is uncertain during clean shutdown or startup-failure wind-down | `ReleaseLease` is not called and the process halts or aborts, leaving the lease `held`. Under `Strict`, the user must verify that the process stopped and run `--force-takeover <epoch>` to resume | Unaffected. Failing closed prevents stale signing or broadcast work from surviving behind a cleanly released lease |
| Two instances run on a host-supplied `KVStore` without exclusive sessions or store-enforced fencing (including unpatched `VssStore` at `cc477bc` or a cloned handle) | Nothing refuses the second instance. Both overwrite keys unconditionally | At risk: two instances advance channel state from one base and can broadcast a revoked commitment (BOLT 5) |
| A stateless device (VSS only) is lost, and the mnemonic is kept | To resume with full channel state, a new device on the same mnemonic, network and VSS URL starts directly under `TakeoverOnStart`, or, under `DeviceId` or `Strict`, observes the held epoch and runs `--force-takeover <epoch>` | The wallet's |

## Constraints

- Single-writer fencing on VSS is a store invariant that the server enforces
  (`lease_epoch`). It is never a convention and never automatic TTL expiry. It
  enforces **at most one valid writer** at the store, not at most one running
  process. `DeviceId` and `Strict` constrain the incoming client only, so
  every device that shares a store must opt into them for those protections to
  hold.
- `LeasePolicy::TakeoverOnStart` is the default so that stateless and
  serverless hosts (no local storage, seed supplied as a value, frequent
  freezes and kills) work without local state. Spec 00, What the defaults
  trust, records what this default trusts. `DeviceId` and `Strict` opt into
  stronger multi-device protection when all clients that share the store
  configure them.
- A running node halts only on positive evidence of lease loss (`VssLeaseLost`
  / `LEASE_EPOCH_MISMATCH_EXCEPTION`), never on a `RenewLease` timeout or a
  transient VSS outage. The library cannot impose a Cargo panic profile, so
  this is a host obligation. `tenderd` builds with `panic = "abort"` (matching
  LDK Node's `PostgresStore`), and any embedder on a leased remote store must
  build with `panic = "abort"` or halt or reset the device immediately on
  `VssLeaseLost`.
- Nothing on the `Wallet::start_with_store` path requires local storage or a
  data directory.
- LDK Node's `VssStore` spawns an internal two-worker `StoreRuntime` plus a
  scoped setup thread (Evidence). A custom `PaginatedKVStore` can avoid
  `VssStore`'s extra threads, but it cannot avoid LDK Node's requirement for
  multi-threaded Tokio (spec 04).

## Evidence

Read on 2026-12-18: LDK Node fork `cc477bc` (branch `wallet-0.3`),
rust-lightning fork `8653ce2e1` (pinned by `cc477bc`), `vss-server`
`406370659b56dda44cf7c69faf6a0fb7582a731b`, and `vss-client-ng` 0.6.0 (git
`b8dc43ef`).

- **Write fencing does not fence in-memory signing or broadcasting**:
  - `rust-lightning` `8653ce2e1`
    (`lightning/src/chain/channelmonitor.rs:6039-6052, 6481-6544`) decides on
    block processing (`should_broadcast_holder_commitment_txn`) whether HTLC
    timeouts require force-closing, and queues the holder commitment from
    in-memory state without writing to storage (`:2376-2384` notes penalty
    risk for stale commitments).
  - LDK Node `cc477bc` (`src/tx_broadcaster.rs:38-71, 130-153` and
    `src/chain/mod.rs:625-660`) drains queued transactions in a background
    broadcast loop directly to the chain source without consulting the store.
- **LDK Node `VssStore` encryption, auth, retries, setup and errors**
  (`cc477bc`, `src/io/vss_store.rs` and `src/builder.rs`):
  - `write_internal` (`:583-599`) sends `version: -1`, `global_version: None`,
    one item. `remove_internal` (`:627-634`) sends `version: -1`. `remove`
    with `lazy: true` (`:284-288`) spawns a detached task that discards its
    result. `determine_and_write_schema_version` (`:825-935`) runs on a scoped
    OS thread (`:136-152`) and falls back to `VssSchemaVersion::V0` (empty
    AAD, unobfuscated namespaces, `:64-66, 565-567, 885-903`) if `bdk_wallet#`
    keys exist without `vss_schema_version`.
    `VssStoreBuilder::build_with_header_provider` (`:1130-1138`) collapses
    setup errors into `VssStoreBuildError::StoreSetupFailed` (`:957-967`),
    which becomes `BuildError::KVStoreSetupFailed`
    (`src/builder.rs:2817-2825`).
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
    accumulated sleep delay (`:809-823` and `vss-client-ng` 0.6.0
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
  (PBKDF2-HMAC-SHA512 for the seed, HMAC-SHA512 keyed `"Bitcoin seed"` and
  `(IL + k) mod n` for the master key and `m/877'`, then this section's
  HMAC-SHA256), whose BIP32 steps reproduce BIP 32 test vector 1's `m/0H`
  private key (`edb2e14f…a0afea`, from its `ext prv`, bkb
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
    `global_version` atomically. `version = -1` skips version checks (`:391-415`).
    `DeleteObjectRequest` (`vss.proto:142-168`, `postgres_store.rs:495-519,
    627-655`) has no `global_version` and its 0-row result does not distinguish
    an absent key from a present key with mismatched version (`:642-649`).

Read 2026-12-24, at LDK Node `0624eff`, rust-lightning `b050555cf` and
`vss-client-ng` 0.6.0:

- **Lazy removals** (`src/io/vss_store.rs`): a `lazy: true` `remove` waits for
  a store-wide permit, then its key's lock, and goes over a second `VssClient`
  (`:268-303, 391`). It is tried three times, 0.5 and 1.5 s apart with up to
  100 ms of jitter each (`:836-846` and `vss-client-ng` `src/util/retry.rs`),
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
