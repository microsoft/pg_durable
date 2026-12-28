# pg_durable Extension Lifecycle and Background Worker

**Status:** Implemented  
**Last Updated:** 2026-12-23\
**Dependencies:** duroxide-pg (crates.io)

> **Note:** This document describes the extension lifecycle management, background worker behavior, and duroxide-pg schema integration in pg_durable.

## Problem Statement

Historically (before the implementation described below), pg_durable was intrusive when it was included in `shared_preload_libraries` and `CREATE EXTENSION pg_durable` had not been executed:

1. **Background worker creates duroxide schema immediately** on startup via `PostgresProvider::new_with_schema()`, even if `CREATE EXTENSION pg_durable` has never been run
2. **Two SQL connection pools are created immediately** on startup (one internal to `PostgresProvider`, and one explicit `sqlx::PgPool` for activities), regardless of extension existence
3. **df functions can trigger duroxide schema creation** if called before the background worker initializes (race condition)
4. **No mechanism to detect extension drop** - background worker continues running even if `DROP EXTENSION pg_durable` is executed
5. **Schema lifecycle not managed by extension system** - duroxide schema is created imperatively rather than declaratively via CREATE EXTENSION/ALTER EXTENSION UPDATE

This creates confusion for users who include pg_durable in `shared_preload_libraries` for future use but haven't created the extension yet, and violates PostgreSQL best practices for extension schema management.

## Goals

1. **Minimize footprint when extension not created**: Background worker should do minimal work until `CREATE EXTENSION pg_durable` is executed
2. **Proper extension lifecycle management**: Schema creation/deletion should be managed by PostgreSQL's extension system
3. **Handle extension drop gracefully**: Background worker should detect when extension is dropped and return to waiting state
4. **Prevent race conditions**: df functions should not trigger duroxide schema creation
5. **Follow PostgreSQL best practices**: Per PostgreSQL expert guidance:
   - Schemas should be managed by CREATE EXTENSION/ALTER EXTENSION UPDATE
   - Background worker should use SPI to check extension existence (deferred)
   - Use processUtility hooks to catch extension create/drop events (deferred)

## Previous Architecture (pre-fix)

### Background Worker Initialization (src/worker.rs)

```rust
#[pg_guard]
#[no_mangle]
pub extern "C-unwind" fn duroxide_worker_main(_arg: pg_sys::Datum) {
    // ...
    rt.block_on(async {
        // Immediately tries to create PostgresProvider (and duroxide schema).
        // NOTE: PostgresProvider initialization also creates its own internal sqlx pool.
        let store = loop {
            match PostgresProvider::new_with_schema(&pg_conn_str, Some(DUROXIDE_SCHEMA)).await {
                Ok(s) => break Arc::new(s),
                Err(e) => {
                    // Retries every 5 seconds forever
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }

        
        // Creates a *second* connection pool immediately (used by activities)
        let pg_pool = loop {
            match PgPoolOptions::new().max_connections(5).connect(&pg_conn_str).await {
                Ok(pool) => break Arc::new(pool),
                // ...
            }
        };
        
        // Starts duroxide runtime
        let duroxide_runtime = runtime::Runtime::start_with_store(store, activities, orchestrations).await;
        // ...
    });
}
```

**Issues:**
- No check for extension existence before initialization
- Two connection pools created eagerly (provider pool + activities pool)
- No mechanism to detect extension drop

### df Functions Using PostgresProvider (src/client.rs, src/monitoring.rs, src/explain.rs)

```rust
// src/client.rs - get_duroxide_client()
fn get_duroxide_client() -> Result<&'static Client, String> {
    rt.block_on(async {
        let store = Arc::new(
            PostgresProvider::new_with_schema(&pg_conn_str, Some(DUROXIDE_SCHEMA))
                .await
                .map_err(|e| format!("Failed to connect to duroxide store: {e}"))?,
        );
        // ...
    })
}
```

**Issues:**
- Can be called before background worker initializes
- May create duroxide schema before background worker does
- No coordination with background worker lifecycle

## Architecture

### 1. Extension-Managed Schema, BGW-Managed DDL (implemented)

`CREATE EXTENSION pg_durable` creates the `df` schema in the database where
you run it.
Only the [control installation](multi-database-installation.md#1-explicit-control-installation)
also creates an empty provider schema (`_duroxide` on fresh installs,
`duroxide` on legacy installs). The extension owns this schema. Installation
fails rather than adopting an existing schema of the same name.

The background worker (BGW) creates the provider tables, functions, indexes
and triggers **after** the control installation commits. These objects are
not extension members. This separates provider migrations from extension DDL:

- duroxide-pg dependency upgrades require no changes to extension SQL or upgrade scripts — the BGW applies new migrations automatically.
- The duroxide schema can evolve independently of pg_durable releases.
- Swapping the duroxide provider only requires changes to BGW initialization code, not extension DDL.

Once the worker has populated the provider schema, dropping the control
extension requires `CASCADE` to remove the objects inside it. This destroys
the shared engine state for **all** satellites. See
[Control Drop](multi-database-installation.md#control-drop).

See [bgw-applies-migrations.md](bgw-applies-migrations.md) for the full design.

### 2. Background Worker: `MigrationPolicy::ApplyAll`

duroxide-pg provides `MigrationPolicy::ApplyAll` which:
- Applies pending migrations from the embedded migration files
- Creates the schema tables if they don't yet exist
- Records applied migrations in `_duroxide_migrations`
- Unconditionally rejects unknown migrations via `check_no_unknown_migrations()` (schema ahead of code — indicates a downgrade scenario)

The BGW verifies that the provider schema belongs to the `pg_durable`
extension (via `pg_depend`) before calling `PostgresProvider::new_with_config`.
This prevents it from migrating a schema not created by `CREATE EXTENSION`.

Backend sessions that open a provider use `MigrationPolicy::VerifyOnly`.
They do not apply provider migrations.

### 3. Background Worker Lifecycle State Machine (implemented, MVP polling)

**Change:** Background worker should wait for extension creation before initializing the duroxide runtime.

#### State Machine

```
┌─────────────────────────────────────────────────────────────────────────┐
│                         BACKGROUND WORKER STATES                        │
├─────────────────────────────────────────────────────────────────────────┤
│                                                                         │
│  [STARTING] ──────────────────────────────────────────┐                │
│      │                                                 │                │
│      │ Check extension exists                          │                │
│      │                                                 │                │
│      ├──── No ────> [WAITING_FOR_EXTENSION]           │                │
│      │                     │                           │                │
│      │                     │ Poll each heartbeat       │                │
│      │                     │ Check: SELECT oid         │                │
│      │                     │        FROM pg_extension  │                │
│      │                     │        WHERE extname =    │                │
│      │                     │        'pg_durable'       │                │
│      │                     │                           │                │
│      │                     └──── Yes ───────────┐      │                │
│      │                                          │      │                │
│      └──── Yes ─────────────────> [CHECKING_SCHEMA_OWNERSHIP]         │
│                                                  │                      │
│                                     Check pg_depend: is provider        │
│                                     schema owned by pg_durable ext?     │
│                                                  │                      │
│                  Not owned ──────────────────────┤                      │
│                 (retry with backoff, 1 s to 60 s)│                      │
│                                                  │ Owned                │
│                                                  ▼                      │
│                                            [INITIALIZING]               │
│                                                  │                      │
│                                     Apply pending migrations (ApplyAll) │
│                                     Publish schema readiness            │
│                                     Start duroxide runtime              │
│                                     Try to write the epoch sentinel     │
│                                                  │                      │
│                                                  ▼                      │
│                                            [RUNNING]                    │
│                                                  │                      │
│                                    Check worker role and installation   │
│                                    Update sentinel, or compare the OID  │
│                                    if the initial sentinel write failed │
│                                                  │                      │
│                 Valid or transient error ────────┤                      │
│                                                  │                      │
│                 Lost access or changed epoch ────┴────> [SHUTTING_DOWN] │
│                                                              │          │
│                                              Shutdown duroxide runtime │
│                                              Close connections         │
│                                                              │          │
│                                                              ▼          │
│                                                    [WAITING_FOR_        │
│                                                     EXTENSION]          │
│                                                              │          │
│                                                  (cycle repeats)        │
│                                                                         │
└─────────────────────────────────────────────────────────────────────────┘
```

#### Implementation

See `src/worker.rs` for the full implementation. The main loop in `run_duroxide_runtime()` drives the state machine:

1. `wait_for_extension_creation()` polls `pg_extension` via a reusable `sqlx::PgPool` (max 1 connection) every `pg_durable.heartbeat_interval` seconds (default 5).
2. `capture_extension_epoch()` records `pg_extension.oid` before anything reads the extension's objects. Every step below describes that one epoch (see "Epoch identity" below).
3. `initialize_duroxide_runtime()` verifies that the control provider schema (`_duroxide` on fresh installs, `duroxide` on legacy installs) belongs to the extension. It releases legacy provider objects from extension ownership and creates a `PostgresProvider` with `ApplyAll` to apply pending migrations. The provider rejects unknown migrations.
   If initialization fails, the worker waits one second before retrying and
   doubles the delay after each failure, up to 60 seconds.
4. Before starting the runtime, the worker writes a **readiness record** in the provider's `_worker_ready` table with the current `WORKER_SCHEMA_VERSION`. This records schema readiness, not worker liveness. After starting the runtime, it tries to write an **epoch sentinel** (`df._worker_epoch`) with a fresh UUID.
5. `run_until_extension_dropped_or_shutdown()` checks for shutdown every second and checks the installation every `pg_durable.heartbeat_interval` seconds via the shared polling pool.

#### Epoch sentinel: detecting drop+recreate

The worker tries to replace the previous `df._worker_epoch` row with a fresh
UUID in one statement. Each heartbeat verifies the worker's identity and
checks the control installation in the same transaction, with a 1.5-second
lock timeout and a 5-second statement timeout.

- **Sentinel written:** The worker updates `last_seen_at` for its UUID.
  The runtime stops if that update finds no matching row, table or schema,
  or if PostgreSQL denies permission for the update. Initialization checks
  the required grants again.
- **Sentinel write failed:** The worker compares the current extension OID
  with the OID captured before initialization on every heartbeat. A missing
  or different OID stops the runtime. This detects a drop and recreation
  between polls even though the heartbeat timestamp can be missing or stale.

A rejected worker identity also stops the runtime. A connection failure,
timeout or other transient query error does not: the worker logs the error
and tries again on the next heartbeat. A missing table or schema during
login or identity lookup is not evidence that the sentinel disappeared.

#### Epoch identity: the sentinel alone is not enough

The sentinel is written *after* initialization, so it identifies whichever epoch exists when the write lands — not necessarily the epoch the runtime was built against. A DROP/CREATE completing mid-initialization therefore used to route a *stale* runtime's sentinel into the *new* epoch's `df` schema, where the running-state poll read it as valid and never restarted (issue #333).

`pg_extension.oid` closes that gap. It is a fresh value for every `CREATE EXTENSION`, so it distinguishes epochs even when the extension appears continuously present:

- The OID is captured before schema resolution and runtime construction.
- The worker checks the OID in the transaction that publishes readiness and again before and after writing the sentinel. The final check catches a replacement whose sentinel would otherwise look valid.
- A mismatch tears the just-built runtime down and retries against the current epoch, paced so a persistent mismatch cannot spin on initialization.
- If an OID recheck before or after the sentinel write fails, the worker assumes the installation is unchanged. Subsequent heartbeats check the sentinel UUID or, if the write failed, the captured OID.

Regression coverage: `scripts/test-epoch-race.sh`.

Key design choices vs. the original sketch:
- **Installation identity**: Both the sentinel UUID and the fallback extension OID distinguish successive installations.
- **Reusable polling pool**: A single `PgPool(max_connections=1)` is created once and shared across all polling calls, avoiding the overhead of opening/closing a TCP connection on every poll.
- **Direct shutdown check**: The idle worker checks for shutdown every second. During a heartbeat, `wait_for_shutdown()` checks every 100 ms so the worker can stop without waiting out the polling pool's 5-second connection timeout.
- **Config helpers**: `worker_provider_config()`, `backend_provider_config()`, and `new_backend_provider()` in `src/types.rs` centralize provider construction and lifecycle policy choices.

### 4. Prevent df Functions from Triggering Schema Creation

**Change:** df functions should fail gracefully if called before the extension has been created, and must never create schema/tables implicitly.

**Implemented:** backend sessions never apply provider migrations. The background
worker owns that DDL.

#### Client Functions (src/client.rs)

`new_backend_provider()` in `src/types.rs` sets `MigrationPolicy::VerifyOnly`.
The provider verifies migrations without creating schemas or tables and
rejects unknown migrations.

Before creating or reusing a cached client, `with_backend_client()` checks the
control installation. It resolves the provider schema with `df.duroxide_schema()`
(falling back to `duroxide` on older installations without the helper) and
checks that `_worker_ready.schema_version` is at least `WORKER_SCHEMA_VERSION`.
Control sessions use SPI; satellite sessions query the control database over SQLx.
If the readiness record is missing or too old, the client reports:

```text
pg_durable control background worker not yet initialized - try again in a moment
```

The backend discards the cached client if the control lookup fails or the
worker schema is not ready. It also replaces the client when the connection
string, extension OID or provider schema changes, including after a drop and
recreation in a long-lived session.

#### Monitoring Functions (src/monitoring.rs, src/explain.rs)

Monitoring and explain functions that construct a provider also use
`new_backend_provider()`. `df.list_instances()` reads engine metadata
directly over SQLx. A failed lookup can return no rows; see
[Monitoring](../USER_GUIDE.md#monitoring) for the behavior of each API.

### 5. Extension Lifecycle Detection: sqlx polling (now) vs utility hooks (later)

**Per PostgreSQL expert guidance:** A reactive approach would use utility hooks to catch `CREATE/DROP EXTENSION`.

#### Current Approach (MVP): sqlx polling

The worker uses `sqlx` to poll for installation and then perform the
[heartbeat checks](#epoch-sentinel-detecting-droprecreate) described above.
`pg_durable.heartbeat_interval` defaults to 5 seconds.

**Advantages:**
- Simple to implement with pgrx
- Works with current pgrx API
- Avoids introducing hooks in the MVP

**Disadvantages:**
- Detection can take more than one polling interval if a heartbeat encounters a transient error
- Requires periodic wake-ups even when idle
- Not the PostgreSQL "best practice" approach

#### Considered for later: utility hooks

**processUtility hooks** would allow reactive detection of CREATE/DROP EXTENSION:

**Advantages:**
- Immediate response to extension lifecycle events
- No polling overhead
- Follows PostgreSQL expert guidance
- More architecturally correct

**Challenges:**
- Need to investigate if pgrx exposes processUtility hooks
- If not exposed, may need to use unsafe FFI to register hooks
- More complex implementation
- Hook registration must happen in `_PG_init()` before extension is created

**Research needed (later):**
- Whether pgrx exposes utility hooks safely (or we need unsafe FFI)
- How to coordinate hook callbacks with the async BGW loop
- Whether hooks materially improve UX vs polling for this extension

## Installation and recovery

- Follow the [preload requirements](../USER_GUIDE.md#prerequisites) and
  [install in the control database first](multi-database-installation.md#1-explicit-control-installation).
  Satellites check control readiness rather than starting their own workers.
- A successful `CREATE EXTENSION` does not mean the worker has finished
  [initializing the provider](#implementation). If initialization fails,
  check the server log and [worker privileges](../USER_GUIDE.md#dedicated-worker-role).
- Dropping and recreating the extension is **not** a repair procedure.
  Review the effects of [satellite removal](multi-database-installation.md#satellite-drop)
  and [control removal](multi-database-installation.md#control-drop) before
  uninstalling.

## Testing Strategy

### Unit Tests

1. **ProviderConfig integration**
   - Test that `MigrationPolicy::VerifyOnly` correctly errors when schema missing
   - Test that `MigrationPolicy::VerifyOnly` succeeds when schema exists and is current

### E2E Tests

- [Shared preload](../tests/e2e/sql/00_requires_shared_preload.sql) checks
  that installation fails without the preloaded library.
- [Extension lifecycle](../tests/e2e/sql/12_extension_lifecycle.sql) covers
  creation, removal and reinitialization of the control installation.
- [Multi-database tests](multi-database-installation.md#verification) cover
  satellite isolation, replacement and routing.

## PostgreSQL Best Practices Alignment

### Where this aligns

See [schema ownership](#1-extension-managed-schema-bgw-managed-ddl-implemented)
for the distinction between the provider schema and the objects inside it,
and [backend checks](#4-prevent-df-functions-from-triggering-schema-creation)
for how `VerifyOnly` keeps provider DDL out of client sessions.

### Where this is intentionally non-idiomatic (trade-off)

- Duroxide provider DDL is applied by the BGW at startup (`ApplyAll`) rather than embedded in extension SQL. This decouples the duroxide schema lifecycle from `ALTER EXTENSION UPDATE`, allowing duroxide-pg upgrades without extension upgrade scripts.

### Rationale for Polling in MVP

While processUtility hooks are the "correct" PostgreSQL approach, polling is acceptable for MVP because:
- Extensions are created/dropped rarely (not a hot path)
- 5 second detection latency is tolerable
- Simpler implementation = faster time to value
- Can be upgraded to hooks post-MVP without changing client-facing behavior

## Compatibility Considerations

One control worker serves multiple databases. See
[Multi-Database Support](../USER_GUIDE.md#multi-database-support) for the
roles of control, origin and execution databases. The
[mixed-version rules](multi-database-installation.md#mixed-versions) describe
which installations can share that worker. The
[upgrade model](upgrade-testing.md#deployment-model) distinguishes binary
updates from per-database extension upgrades.

## Open Questions

1. **Should background worker use utility hooks instead of polling?**
    - Expert guidance recommends hooks for reactive detection
    - **For MVP:** Use polling (simpler, proven)
    - **Later:** Implement utility hooks if pgrx supports them
    - **Trade-off:** Simplicity vs 5 second detection latency

2. **Should we support pg_durable.enabled GUC to disable background worker?**
   - Allow users to keep in shared_preload_libraries but disable worker
   - **Proposed:** Future enhancement, not in initial implementation

## Success Criteria

- [Installation prerequisites and order](#installation-and-recovery) are
  enforced for control and satellite installations.
- The [worker applies provider migrations](#2-background-worker-migrationpolicyapplyall)
  only after verifying the control schema's extension membership.
- [Backend clients](#client-functions-srcclientrs) check readiness and never
  apply provider migrations.

## References

- PostgreSQL Extension Documentation: https://www.postgresql.org/docs/current/extend-extensions.html
- pgrx Background Worker Documentation: https://github.com/pgcentralfoundation/pgrx/blob/develop/pgrx-examples/bgworker/src/lib.rs
- duroxide-pg: https://github.com/microsoft/duroxide-pg
- pg_durable current architecture: [ARCHITECTURE.md](ARCHITECTURE.md)
