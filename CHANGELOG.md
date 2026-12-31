# Changelog

All notable changes to this project are documented in this file. The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

Pre-1.0 note: while `pg_durable` is in major version `0`, minor releases may include breaking changes.

## [Unreleased]

### Added

- **Step delivery (#456):** [Durability](USER_GUIDE.md#durability) explains
  why SQL and HTTP steps can run more than once even though pg_durable does
  not automatically retry reported failures. It includes an example of
  making writes idempotent.
- **Workflow visibility (#456):** The guide explains when a start becomes
  visible and when to call [`df.await_instance()`](USER_GUIDE.md#waiting-for-completion).
- **Heartbeat interval (#444):** `pg_durable.heartbeat_interval` sets how often,
  in seconds, the background worker updates `df._worker_epoch.last_seen_at` and
  checks for `CREATE EXTENSION` and `DROP EXTENSION`. The default of `5` keeps
  the current behavior. A longer interval means fewer commits and less WAL on
  an idle server, but a coarser liveness signal and slower readiness after
  `CREATE EXTENSION`. Requires a restart.
- [Database usage statistics](USER_GUIDE.md#database-usage-statistics):
  `df.usage_stats` returns a local JSONB snapshot of retained workflows,
  recent starts, statuses, and node types. Existing installations need
  `ALTER EXTENSION pg_durable UPDATE` to add the view. Grant `SELECT` separately.
- [Backup and restore guidance](USER_GUIDE.md#backup-and-restore) (#456):
  Use physical backups to preserve workflows. The guide explains how to
  migrate application data without restoring engine queues from a logical dump.

### Fixed

- **`df.explain()`:** Long output, SQL, URL and `df.break()` previews no
  longer fail when the display limit falls inside a multibyte character.
- **Provider initialization:** Backends inherit the provider pool limit at
  preload. Only the worker overrides it, before starting Tokio. Creating or
  reconnecting a client no longer changes a running backend's environment.
- **Nested starts:** If another transaction by the same role in the same
  database keeps a nested `df.start()` waiting for the start lock for
  1.5 seconds (or a shorter nonzero `lock_timeout`), the call raises
  `55P03`. An uncaught timeout fails the SQL step without a retry. Keep
  transactions that call `df.start()` short and avoid starting many children
  from parallel branches in one long statement.
- **Unfinished nodes:** `df.instance_nodes()` and `df.explain()` now show
  unfinished nodes as `skipped` after the workflow is cancelled or fails.
  The stored node statuses and results are unchanged.
- **Workflow IDs:** `df.start()` retries a generated ID if the engine still
  has work or history for it, including starts from before submission
  accounting that left no local instance row.
- **PUBLIC privileges:** `df.grant_usage('PUBLIC')` and `df.revoke_usage('PUBLIC')`
  now target all roles unless a role named `"PUBLIC"` exists. Existing
  installations need `ALTER EXTENSION pg_durable UPDATE` for the uppercase
  spelling. Lowercase `'public'` targets all roles with helper definitions
  from 0.2.4 onward. See [Hardening Upgraded Installs](USER_GUIDE.md#hardening-upgraded-installs)
  for 0.2.2 and 0.2.3.
- **Instance listings:** `df.list_instances()` no longer drops rows before
  first dispatch or when the engine metadata lookup fails, including in a
  satellite that cannot resolve the control store. It preserves
  pagination and returns `NULL` for missing engine fields. A failed
  connection or query also emits a warning.
- **Retention after termination:** New failures and cancellations set
  `completed_at`, so retention measures age from termination rather than
  submission. A finished workflow repaired without a timestamp uses the repair
  time, not the engine's original completion time. On existing installations
  run `ALTER EXTENSION pg_durable UPDATE` to enable cancellation and repair
  timestamps. Existing rows are not backfilled.
- **Cancellation:** `df.cancel()` now raises an SQL error if the engine cannot
  accept the cancellation, instead of returning `Failed to cancel: …` as text.
  It locks the instance before deciding whether to send the request. A no-op
  now reports the existing terminal status instead of claiming cancellation.
  If the workflow has already failed in the engine while its row looks active,
  the call restores `failed` and returns `Instance <id> had already failed`.
  If the engine has already completed an apparently active instance, the
  call restores `completed` and returns `Instance <id> had already completed`.
- **Satellite reconciliation:** Orphan cleanup no longer opens satellite
  connections for pages of successful or running workflows. It still checks
  every root after confirming an installation was removed.
- **Signal documentation (#456):** `df.signal()` can return `OK` even
  when no wait receives the signal. The [guide](USER_GUIDE.md#signal-delivery)
  explains when that happens and when several parallel waits each get a copy.
- **Worker heartbeat:** A transient connection or query failure no longer causes the
  worker to rebuild a healthy runtime and risk repeating in-flight steps.
  Heartbeats now time out on lock waits and retry at the next interval.
  If the initial sentinel write fails, the worker still detects a drop and
  reinstall between polls by checking the installation OID.
- **Worker startup:** The postmaster retries the worker after an early
  initialization failure instead of leaving workflows pending until restart.
  A persistent configuration error still requires operator intervention.
- **Reconciliation:** Replacing the runtime no longer restarts the idle timer
  and postpones cleanup. When enabled, the first scan after worker startup
  is scheduled within 60 seconds.
- **Satellite graph loading:** Prolonged waits for an origin connection slot
  no longer exhaust the graph loader's retry budget and fail the workflow.
  The graph probe now yields its worker slot while a durable timer waits.
- **Graph loading:** The worker checks the submitting transaction before
  reading the workflow graph. Waiting for a metadata lock no longer uses up
  a start's retry budget for transient database failures.
- **SQL result decoding (#456):** SQL steps reject unsupported result column
  types before executing the statement, including when it would return no
  rows. Repeated labels with incompatible types also fail before execution.
  For compatible types such as `text` and `varchar` or `json` and `jsonb`,
  the last value still wins. `char(n)` results now work. Non-finite `numeric`
  values and infinite dates and timestamps produce strings instead of
  failing the step after the statement committed.
  **Upgrade:** A query with incompatible types under one label could
  previously succeed if it returned no rows, the last column with that
  label was `NULL` in every row, or a `void` column came first. Even a
  binary-only upgrade causes the step to fail the next time it runs, for
  example in an existing loop. Restart affected workflows with distinct
  aliases in `SELECT` or `RETURNING`.
- **JSON results (#456):** When a `json` key or string contains U+0000, the
  worker records the node's status, logs a warning and leaves its stored
  result `NULL`. The SQL step still succeeds. A later step that substitutes
  U+0000 into SQL fails before running its statement.
- **HTTP responses (#456):** If a response declared as text decodes to a
  string containing U+0000, the inline response now preserves the original
  bytes as base64 along with the status and headers.
- **Satellite workflows:** The worker retries transient failures in routing,
  SQL connection validation, HTTP privilege checks and node status writes
  without repeating the step's SQL or HTTP request. The worker can take up
  to about 25 seconds to notice cancellation at the next activity lock
  renewal. A step can still start after `df.cancel()` returns.
- **Named results (#456):** JOIN keeps the last assignment in branch order,
  even when it resets a name to the original value. An inherited copy cannot
  overwrite an assignment. JOIN also keeps sibling results when a branch
  calls `df.break()`. Root loops retain named results across iterations like
  nested loops. Workflows whose graphs were loaded before the upgrade keep
  their original behavior.
- **Abandoned SQL steps (#456):** On PostgreSQL 14 and later, workflow
  connections enable `client_connection_check_interval` at one second unless
  a faster check is already configured. The first check can still use an
  inherited interval of up to 30 seconds. PostgreSQL can then interrupt a
  statement after the worker drops the connection.
  This does not undo committed work or make cancellation immediate.
- **HTTP response sinks (#456):** Connection cleanup can no longer turn
  an acknowledged sink commit into a failed step.
- **Timer overflow (#456):** `df.sleep` rejects durations above 2,147,483,647
  seconds. `df.start` rejects invalid SIGNAL timeouts in raw graphs instead
  of treating them as an indefinite wait. The worker caps long timer delays
  without changing the operation sequence of existing graphs.
- **Control database retention:** Reconciliation skips locked instances and
  deletes engine history and `df` rows in the same transaction. A failed
  metadata delete no longer leaves an instance without its engine history.
  The worker removes unused timers first. Queued work or a claimed timer
  defers only the affected workflow tree. Large histories can finish deletion
  on a provider connection without tying up a management connection or
  locking other candidates for the duration.
- **Uncommitted starts:** Reconciliation no longer deletes the engine records
  of a workflow while the transaction that started it is still open. If the
  engine had already failed or cancelled the workflow and the transaction
  outlasted `pg_durable.retention_days`, the workflow stayed `pending` after
  the commit, with nothing left to repair it from.
- **Satellite retention:** The worker skips locked instances before deleting
  engine history and preserves local metadata for queued starts and cancellations.
  It removes unused timers separately and lets a history delete finish even
  when it takes longer than the satellite's maintenance slice, without keeping
  the satellite row locked or its connection open. It handles up to 1,000
  finished workflows at a time instead of one, so large backlogs clear faster.
- **Retention limits:** The worker keeps up to 10,000 terminal instances per
  submitting role, then the newest 100,000 survivors per database, instead of
  the newest 10,000 across all roles. One role's completions no longer push out
  another role's history below the database limit. The worker computes the
  cutoffs once per scan, and removes instances only by age if ranking times out.
- **Signals (#456):** `df.signal` now raises SQLSTATE `55000` instead of
  returning `OK` when the workflow has completed, failed or been cancelled. It
  also checks the engine, so a caller whose snapshot still shows the instance
  as `running` gets the same error. Its `FOR KEY SHARE` lock requires a
  read-write transaction and `UPDATE` on at least one column of `df.instances`
  (included in standard grants). The lock lasts until the transaction ends, but
  a workflow can still finish between the check and delivery. If another session
  keeps the engine's queue locked, the call fails after 30 seconds without
  sending anything.
- **Early signals (#456):** Newly loaded graphs queue signals by name.
  Matching parallel branches each receive a copy, but their parent does
  not also get a copy for a later wait. All copies are enqueued atomically.
  Children between loop iterations can receive signals. A `df.join()`,
  `df.join3()` or `df.race()` branch, a non-root loop or the body of a
  `continue_on_failure` loop misses signals sent before that child starts.
  Wait until the branch is running or send again then. If the recorded
  graph contains a matching wait but no active recipient can receive the
  signal, `df.signal()` warns and still returns `OK`.
  At a loop restart, each recipient keeps the oldest 100 unmatched signals
  across all names and discards the rest, even after `OK`. The same happens
  about every five minutes while a workflow waits to load.
  **Upgrade:** For newly loaded workflows, retries and signals that arrive
  after a timeout can satisfy later waits, including later loop iterations.
  Stop resending once the workflow passes the wait. Use a unique signal
  name per decision or check an identifier in the payload. Already loaded
  graphs retain their original delivery behavior.
- **Workflow status recovery:** Reconciliation repairs a `pending` or `running`
  instance when the engine has already finished it, including when a final
  status write failed or the transaction calling `df.cancel()` rolled back.
- **Periodic metrics queries:** The background worker no longer has duroxide
  refresh its metrics gauges every minute. pg_durable never reads them, and
  each refresh counted every row of the engine's instance, execution and
  history tables, so its cost grew with retained history.
- **Superuser submissions (#456):** The guide and `df.start()` error now
  explain that changing `pg_durable.enable_superuser_instances` requires
  a restart. The worker checks this policy when loading the graph, not
  before each step.
- **Worker configuration (#456):** The connection settings and startup
  message no longer describe a reserved listener connection. The guide
  distinguishes connection limits from shared activity slots and notes
  that the worker refuses to start with a provider pool of one.
- **Shutdown during worker startup:** A fast shutdown that arrived while the
  background worker was starting up could wait up to 30 seconds for the
  provider's connection attempts, or 5 seconds for each of the worker's own
  queries, before the server finished stopping. The worker now abandons that
  work as soon as shutdown is requested.
- **Node status (#456):** A late `running` update can no longer reopen a
  completed or failed node and erase its result for the same execution.
  This requires execution stamps, available on schemas from 0.2.4 onward.
- **`df.explain()` (#456):** Very long labels such as signal names no longer
  cause a formatting error. The tree keeps the full label and omits trailing
  padding when a line is too wide to align.

### Security

- **Variable grants:** `df.grant_usage()` no longer grants table-wide
  `UPDATE` or `DELETE` on `df.vars`. These privileges also allowed
  exclusive table locks that blocked workflow starts. Variable helpers
  keep their existing behavior. `ALTER EXTENSION pg_durable UPDATE` leaves
  existing grants unchanged. Record delegated grants before revoking:
  revocation cascades. Regrant each delegated administrator with
  `SELECT df.grant_usage('admin_role', with_grant => true);` before they
  call `df.grant_usage()` again. To [narrow an earlier grant](USER_GUIDE.md#privilege-grants),
  have the original grantor run `SELECT df.revoke_usage('app_role');`
  followed by `SELECT df.grant_usage('app_role');`. Add `include_http => true`
  to grants that should retain HTTP access.
- A [dedicated non-superuser worker](USER_GUIDE.md#dedicated-worker-role) can
  run with `LOGIN BYPASSRLS`, explicit metadata privileges, and ownership of the
  control provider objects. The default `postgres` worker is unchanged.
  **Upgrade:** the configured non-superuser worker is reserved for internal
  work. Finish workflows submitted as that role before upgrading the binary
  or switching worker identities; their user steps are rejected on resume.
  No new extension schema is required.
- **Start admission quotas (#139):** `df.max_concurrent_per_user` (default
  `100`) and `df.max_instances_per_user` (default `10000`) limit active and
  retained instances per submitting role and origin database. Both are
  superuser-settable; `0` disables a quota and superuser identities are exempt.
  Active accounting uses protected engine state, not caller-writable display
  status. Cancellation frees active capacity after the engine processes it.
  A protected ledger commits atomically with engine enqueue, so transaction
  and savepoint rollbacks cannot bypass quotas. Rolled-back submissions remain
  charged until the engine processes them and reconciliation removes their history.
  Starts serialize per role until the submitting transaction ends and reject
  over-quota work before insert/enqueue, including on older installed schemas.

> **Upgrade:** These defaults apply after a binary-only upgrade. Existing
> workflows whose SQL starts more workflows also encounter the quotas, and an
> over-quota SQL step can fail its enclosing workflow. Completed and cancelled
> instances still consume retained capacity. With the default 30-day retention,
> a role holding 10,000 recent instances may remain blocked until history ages
> out or an administrator changes policy; a reconciliation pass alone need not
> free capacity. See [Instance Limits](USER_GUIDE.md#instance-limits).
> Run `ALTER EXTENSION pg_durable UPDATE TO '0.2.10'` to add the owner-leading
> index used by quota checks. The new binary still enforces quotas on older
> schemas; without the update their local quota queries can scan other roles'
> history.

## [0.2.9] - 2026-10-07

> **Upgrade:** Install/restart the new binary and wait for the control runtime
> to become ready before creating satellites. Existing control schemas from
> 0.2.2 onward remain supported; run `ALTER EXTENSION pg_durable UPDATE TO '0.2.9'`
> to add the new SQL APIs. Reapply `df.grant_usage(role, include_http => true)`
> to enable typed HTTP endpoints for existing HTTP users.
> Installations previously built without HTTP support must set
> `pg_durable.http_security = 'disabled'` before restarting to keep HTTP blocked.
> See [upgrade guidance](docs/upgrade-testing.md#v028--v029).

> **Known limitations:** DROP is not a cancellation or quiescence acknowledgment.
> Already-admitted remote SQL and HTTP requests may finish after source removal;
> the final admission check and send are not atomic with DROP. Runtime task
> shutdown and confirmed PostgreSQL backend cancellation remain deferred.
> See [deferred guarantees](docs/multi-database-installation.md#release-blockers).

### Added

- **Multi-database installations (#401):** satellites share one control runtime
  while keeping local `df` APIs, metadata, grants, RLS, endpoints and credentials.
  SQL defaults to the submitting database unless explicitly targeted and retains
  autocommit. `pg_durable.max_origin_connections` bounds origin connections
  (default `12`); idle satellites retain no connection pool.
- **HTTP body policies (#397):** opt-in request and response byte caps,
  `inline`/`metadata`/`discard`/`sink` response modes, and response-header selection
  through `df.with_http_options`, for ordinary and multipart requests.
  Response limits are enforced while reading, including after decompression.
  Metadata, discard, and sink modes keep response bodies out of durable results
  and 5xx error previews. Table sinks store raw bytes under the submitting role's
  permissions in the origin database or the workflow's explicit database target;
  applications own sink-row retention.
- **HTTP endpoints and secrets (#383):** `df.endpoint(server, path)` and
  `df.secret(server, key)` use origin-local foreign servers and per-user mappings
  for endpoint authentication and explicit header/query/form secret bindings.
  Existing TEXT destinations remain URLs. General body secret interpolation is
  not supported. User mappings are plaintext and may appear in database dumps;
  `DROP EXTENSION ... CASCADE` removes dependent servers and mappings.
- **HTTP options helper (#380):** `df.with_http_options(fut, options)` configures
  a single HTTP or multipart node without changing existing HTTP signatures.
- **Configurable HTTP domains (#382):** `pg_durable.http_allowed_domains`
  replaces the restricted-mode allow-list with exact hosts and `*.domain`
  patterns. Defaults include Azure service subdomains and `api.github.com`;
  an explicit empty list denies all domains. Changes require a restart.

### Changed

- **Independent-start scope (#401):** `transaction_mode => 'new'` launches in the
  caller's database, with `max_new_transaction_starts` now enforced per database
  rather than cluster-wide.
- **Shared metrics (#401):** satellite `df.metrics()` exposes all-engine totals.
  Granting `with_grant => true` includes this access and local delegation.
- **HTTP startup policy (#402):** replaces the three HTTP Cargo features with
  the superuser-only, restart-required `pg_durable.http_security` setting:
  `disabled`, `restricted` (default), or development-only `unrestricted`.
  Restricted-mode SSRF defenses and HTTP privileges remain in effect.
  Invalid configuration prevents server startup rather than silently falling back.
- **HTTP connection reuse (#379):** HTTP and multipart activities share one
  process-wide client and connection pool, with timeouts applied per request.
  Client-construction errors are cached until the background worker restarts;
  ordinary request failures do not poison the shared client.
- **Dependencies (#390, #406):** updates `uuid` to 1.26.1, `reqwest` to
  0.13.5 and the direct `base64` dependency to 0.23.1. The pinned
  `duroxide` 0.1.30 / `duroxide-pg` 0.1.34 pair is unchanged.

### Security

- **SQL name-resolution hardening (#418):** extension-owned runtime SQL
  explicitly qualifies catalog objects, functions, types and operators to resist
  shadowing through caller or database `search_path` settings. User-authored SQL
  and its execution search path are unchanged; no schema migration is required.

### Documentation

- **PGXN documentation (#395):** publishes a compact landing page and indexes
  user-facing guides instead of internal development documents.
- **Upgrade compatibility (#407, #413):** documents the schema guarantees,
  real previous-binary replay coverage, and remaining coverage gaps.

## [0.2.8] - 2026-09-11

### Added

- **Failure-isolated loops (#377):** the unified
  `df.loop(body, condition DEFAULT NULL, continue_on_failure DEFAULT false)`
  signature supports resilient infinite and conditional loops. With
  `continue_on_failure => true`, a consumed typed body activity failure skips
  the condition and starts the next iteration; after a successful body, the
  condition is evaluated normally. All errors returned by body SQL, HTTP, and
  multipart activities are consumable, including query, authorization,
  connection, and network errors. Condition, graph, protocol, unknown child,
  and orchestration/runtime failures remain fatal. The
  `continue_on_failure` syntax is experimental and may change in future
  releases.
- **Workflow SQL logging control (#378):** the new
  `pg_durable.log_workflow_sql` postmaster setting controls whether the
  background worker writes fully substituted workflow SQL to PostgreSQL logs.
  It defaults to `on`; set it to `off` and restart PostgreSQL to omit statement
  text from worker traces.

### Changed

- **Loop lifetime (#377):** raises the loop-iteration backstop from 100,000 to
  8,388,608 (`2^23`), approximately 80 years at five-minute ticks.

> **Upgrade warning (#377):** A loop that already recorded the old
> terminal-failure path at iteration 100,000 cannot replay under 0.2.8. Drain
> such long-running loops before upgrading when continuity is required; see
> [Upgrade Testing](docs/upgrade-testing.md#028).

### Fixed

- **Caller-transaction handoff (#367):** `df.start()` now tracks the originating
  transaction until it commits or aborts, so legal caller transactions lasting
  more than five seconds no longer leave a `pending` `df.instances` row paired
  with a failed engine execution. Graph admission uses durable backoff and
  bounded-history compaction rather than holding a worker connection while it
  waits.
- **PGXN source installation (#370):** source builds now initialize cargo-pgrx
  from the supplied `PG_CONFIG` when its configuration is missing, while
  preserving existing cargo-pgrx configurations.

### Security

- **Secrets handling (#378):** URL user information, query parameter values,
  fragments, and URL-bearing HTTP client errors are redacted before reaching
  PostgreSQL logs, node errors, or durable execution history. Documentation now
  also describes the exposure model for `df.vars`.

### Documentation

- **PGXN installation and search (#373):** documented the PGXN source-install
  and uninstall procedure and excluded internal development documents from
  PGXN search indexing without removing them from release archives.

## [0.2.7] - 2026-08-31

### Added

- **`pg_durable.host` (#360):** a postmaster GUC that selects the PostgreSQL host used by every connection pg_durable creates. When empty or unset, `PGHOST` is used, falling back to `127.0.0.1`.

### Changed

- **Dependencies:** bumped `uuid` to 1.26.0 (#355, #366), `postgres-protocol` to 0.6.12 (#357), and `tokio-postgres` to 0.7.18 (#358).

### Fixed

- **Worker connection role names (#364):** catalog role names are now passed verbatim when opening workflow connections, preventing quote-wrapped names from being reinterpreted as a different role.
- **Restricted HTTP transport (#342, #363):** restricted allow-list builds now require HTTPS so credentials and request bodies cannot be sent over plaintext HTTP; development-only `http-allow-all` builds continue to permit HTTP.

### Security

- **HTTP allow-list URL parsing (#365):** request URLs are now parsed once and the same canonical URL is used for validation and transport, preventing parser differences from approving a different host than the request targets.

## [0.2.6] - 2026-08-23

### Added

- **PGXN source distribution (#344):** added PGXN metadata and a reproducible source archive for installing `pg_durable` through PGXN.

### Fixed

- **Variable substitution determinism (#320):** replacements are now resolved once from left to right, so placeholder-like text inside a variable value is not rescanned and cannot produce replay-dependent results.
- **Worker shutdown (#321, #326):** graceful PostgreSQL stops no longer hang on background-worker pool cleanup or pay the runtime's fixed no-drain delay.
- **Reconciler child classification (#323):** named sub-orchestrations are no longer mistaken for root instances, and failed children can no longer consume the reclaim batch limit and starve orphan cleanup.
- **Deep workflow composition (#331, #328):** deeply nested graphs no longer hit `serde_json`'s recursion limit, and malformed workflow envelopes now raise a clean error instead of silently becoming SQL nodes or panicking in `df.explain()`.
- **Extension recreation race (#336):** the worker now detects when `DROP EXTENSION` / `CREATE EXTENSION` replaces the extension while the runtime is initializing, preventing a stale runtime from being marked ready.
- **Source installation (#345, #349):** `make install` now builds before privilege escalation, supports conventional `pg_config` discovery and `DESTDIR`, and works on macOS without relying on GNU-only `readlink -f`.

### Changed

- **Independent-start admission control (#322):** concurrent `df.start(..., transaction_mode => 'new')` launches are cluster-wide limited to two by default. Configure the limit and wait time with `pg_durable.max_new_transaction_starts` and `pg_durable.new_transaction_start_timeout`; excess launches fail without leaving partial work.
- **Workflow graph materialization (#334, #335, #337):** nested graph configuration is represented as first-class children, flattened iteratively, and inserted in bounded batches. This removes parser-depth and recursive-traversal limits while reducing SPI round trips. The transient `Durofut` JSON envelope changes; persisted `df.nodes` rows and in-flight instances are unaffected.
- **PostgreSQL connection visibility (#347):** worker, workflow, monitoring, and internal backend connections now use stable `application_name` values for operational inspection.
- **HTTP allowlist preset (#341):** `http-allow-azure-domains` now permits `api.github.com`, which Azure services use for supported GitHub integrations.

### Removed

- **`df.ensure_durofut(text)` (#332):** removed this undocumented internal helper after conditional operators moved to `df.if()` normalization. The upgrade replaces built-in operator dependencies before dropping the helper with `RESTRICT`; change or remove customer-owned dependent objects before upgrading.

## [0.2.5] - 2026-07-30

### Added

- **`df.http_multipart()` (#302):** send `multipart/form-data` requests, gated by the same `include_http => true` grant as `df.http()`.
- **Binary HTTP response bodies:** `df.http()` and `df.http_multipart()` preserve non-text responses as base64 and identify the body format in the response envelope's `encoding` field.
- **Audio round-trip example:** demonstrates piping Azure OpenAI text-to-speech output directly into a Whisper transcription upload.
- **Independent starts (#285):** `df.start(..., transaction_mode => 'new')` commits the start on a separate session, allowing asynchronously started work to survive a caller rollback. The default `'caller'` mode retains the existing transaction behavior.

### Fixed

- **Cancellation/failure history event identifiers (#169):** terminal `OrchestrationFailed` events now carry the correct `instance_id`/`execution_id` in their history payload. Fixed upstream in duroxide (microsoft/duroxide#35) via the `duroxide` 0.1.30 bump (#305).
- **Unix-socket worker connections (#292):** workers can now connect when `PGHOST` names a Unix-socket directory.

### Changed

- **Loop execution (#228):** root and nested loops now share consistent execution, restart, and `df.break()` behavior.

  > **Upgrade warning:** in-flight JOIN/RACE branches will fail on replay after upgrading, and in-flight loops may fail. Drain in-flight work before upgrading when continuity is required; see `docs/upgrade-testing.md` for details.

- **HTTP result substitution:** HTTP response fields such as `$resp.body`, `$resp.status`, `$resp.ok`, and `$resp.encoding` are now directly addressable with dot notation.
- **Dependencies:** bumped `duroxide` to 0.1.30 (#305), `uuid` to 1.24.0 (#293), `serde_json` to 1.0.151, and `tokio` to 1.53.1 (#298).

### Documentation

- Documented how to detect signal, schedule, and timer waits with `df.instance_nodes()` (#300), and corrected the documented `result` and `status_details` column types and JSON-cast examples (#301).

## [0.2.4] - 2026-07-02

Provider-line note: v0.2.4 stays in the `duroxide-pg` provider compatibility line, so the upgrade source is v0.2.3 (`sql/pg_durable--0.2.3--0.2.4.sql`).

### Added

- **Instance retention/pruning (#265):** terminal instances are now pruned by a hard cap and a retention window, bounding unbounded growth of `df.instances`.
- **`df.list_instances()` pagination & filtering (#278):** added a `label_filter` and a paginated overload with keyset pagination (`after_cursor`/`next_cursor`) that also returns `created_at`/`completed_at` timestamps and a `next_cursor` column.

### Changed

- **`df.wait_for_schedule()` cron timing:** the next cron tick is now computed at execution time using duroxide's deterministic clock (`ctx.utc_now()`) inside the `execute_function_graph` orchestration, instead of being pre-computed at `df.start()` time. This makes recurring `@>` schedules and any start-to-execution delay target the correct upcoming tick (#130).

  > ⚠️ **Replay-breaking for in-flight `wait_for_schedule` instances.** This change adds a recorded `utc_now()` decision before the WAIT_SCHEDULE timer, altering the orchestration's history sequence. Any durable function that was started under a `<= 0.2.3` binary and is **mid-`wait_for_schedule`** (parked on its timer) when this `.so` is loaded will fail with a duroxide nondeterminism error on replay, because its recorded history no longer matches the new code. Drain or allow such in-flight `wait_for_schedule` instances to complete before upgrading. Instances that are not currently inside a `wait_for_schedule` node are unaffected. We accepted this break (rather than introducing orchestration versioning) given the early pre-1.0 stage of the project.

- **Instance/node ID collision hardening (#129):** `df.start()` now reserves IDs with `INSERT ... ON CONFLICT DO NOTHING RETURNING id` and re-rolls the random 8-hex value on collision — instances arbitrate on the `df.instances` primary key (`id`), nodes on the new composite `PRIMARY KEY (instance_id, id)` — replacing the previous `SELECT EXISTS` pre-check. Doing the conflict check at the index level (rather than a pre-check `SELECT`) closes a TOCTOU window and, for instances, an RLS blind spot where the pre-check could not see another role's rows. `df.nodes` now uses the composite `PRIMARY KEY (instance_id, id)` instead of a global single-column key, so the random 8-hex node ID is no longer the sole cross-instance collision guard. The `update-node-status` activity now scopes its `df.nodes` update by `instance_id` (a required activity-input field) and asserts it affects exactly one row. IDs stay `VARCHAR(8)` HEX; the `0.2.3 → 0.2.4` upgrade restructures the `df.nodes` keys in place (#238).
  - **Breaking for in-flight work:** the new activity-input shape changes the string duroxide records in orchestration history, and duroxide validates activity inputs by exact equality on replay, so any instance left **in flight across the 0.2.3 → 0.2.4 binary upgrade** cannot complete. Drain or cancel in-flight instances before deploying 0.2.4. The in-place `df.nodes` key restructure also takes an `ACCESS EXCLUSIVE` lock whose duration scales with table size — run the upgrade in a maintenance window. See the #129 section of `docs/upgrade-testing.md` for the full drain-before-upgrade contract.
- **`df.grant_usage()` / `df.revoke_usage()`:** dropped the explicit per-function `EXECUTE` allowlist. Schema `USAGE` on `df` is the real access gate for ordinary `df.*` functions, so the helpers now grant/revoke schema `USAGE`, the table privileges, and `EXECUTE` only on the sensitive functions (`df.http`, `df.grant_usage`, `df.revoke_usage`). Function signatures are unchanged and existing privileges are unaffected (#242).
- **`df.list_instances()` page-size cap is now a loud error (#146):** `df.list_instances()` previously truncated `limit_count` silently to a fixed ceiling of 10000. It now raises an error when `limit_count` exceeds the new `pg_durable.list_instances_max_limit` GUC (`SUSET` context, default `1000`, range `1`–`1000000`), so an over-cap request fails fast instead of returning a silently short page that is indistinguishable from "no more rows". Both the basic and paginated overloads enforce the cap; clients needing more rows should lower `limit_count` or use the paginated overload (`after_cursor`/`next_cursor`). A superuser can change the cap at runtime without a restart; by default an ordinary caller cannot.
- **Renamed `df.wait_for_completion()` (#164):** the function was renamed and hardened against unsafe use. **Breaking:** callers of the old name must update to the new name.
- **Node statuses derived from execution lineage (#263, #283):** node status is now derived from the durable engine's execution lineage, reconciling the `df` control-plane with the engine so reported statuses match actual execution.
- **`df.start()` fails fast on engine hand-off failure (#282):** if the hand-off to the durable engine fails, `df.start()` now returns an error immediately instead of leaving a stuck instance behind.
- **Dependencies:** bumped `reqwest` to 0.13.4 (#260) and `uuid` to 1.23.4 (#273).

### Fixed

- **`explain` race branches (#276):** race (`|`) branches now render correctly in `df.explain()` output.
- **Loop safety (#254):** `df.loop()` now enforces a max-iteration guard and detects malformed loop configuration instead of looping unboundedly or misbehaving.
- **`$name.*` expansion cap (#255):** a row-count limit (10,000) is now enforced when expanding `$name.*`, preventing unbounded expansion.
- **`df.http()` User-Agent (#270):** requests now send a default `User-Agent` header.
- **Connection reliability (#251, #252):** the client is now recoverable after a connection failure, and epoch/extension polling is isolated onto a dedicated connection pool so it can no longer contend with execution work.
- **`df.list_instances()` N+1 (#275):** instance-info lookups are now batched, removing an N+1 query pattern.
- **Indexes (#271):** added a `created_at` index and a composite status index on `df.instances` to speed up listing and status queries.

### Security

- **SSRF CGNAT range (#253):** the `100.64.0.0/10` CGNAT range is now blocked by SSRF protection in `df.http()`.
- **`df.metrics()` access (#184):** `df.metrics()` is now gated behind an explicit `EXECUTE` grant rather than being callable by default.

### Removed

- **`df.debug_connection()`:** removed from the SQL surface as non-security, surface-reduction cleanup (#110). The function returned the worker connection string (`postgres://role@host:port/db`) with no password or credential, and the worker role is already visible through native PostgreSQL channels (the world-readable `pg_durable.worker_role` GUC and `pg_stat_activity.usename`) — so issue #110 is reclassified from a security finding to cleanup. Fresh installs no longer create the function and the `0.2.3 → 0.2.4` upgrade drops it; a binary-compatibility shim retains the underlying C symbol so pre-0.2.4 schemas keep resolving the function until `ALTER EXTENSION pg_durable UPDATE` runs.

### Documentation

- Documented `SECURITY DEFINER df.start()` behavior (#185), corrected documentation examples (#257), and clarified that `df.status()`/`df.result()` take an `instance_id` rather than a label (#167).

## [0.2.3] - 2026-06-17

Provider-line note: v0.2.3 stays in the `duroxide-pg` provider compatibility line started in v0.2.2, so the upgrade source is v0.2.2 (`sql/pg_durable--0.2.2--0.2.3.sql`).

### Added

- **Debian release packages:** AMD64 `.deb` packages for PostgreSQL 17 and 18, built and validated by the Package Release workflow on tagged releases (#190, #203).
- **Public Docker images:** `ghcr.io/microsoft/pg_durable` images are published from the released `.deb` packages for PG 17 and 18. These images are for evaluating and learning pg_durable only - not for production (#218, #222, #223).

### Changed

- **duroxide provider schema:** fresh installs now use `_duroxide` as the duroxide-pg provider schema, while installations upgraded from earlier versions keep the legacy `duroxide` schema. The active schema is resolved at runtime via `df.duroxide_schema()`, so the change is transparent to existing deployments (#201).
- **Default worker role:** the background worker's default role is now `postgres` instead of `azuresu` (#206).
- **`df.break()` internals:** `df.break()` now carries its value as a typed `NodeError` instead of a JSON sentinel, with a compatibility fallback for envelopes written before #148 (#229).
- **JSON conversion:** internal SQL-to-JSON value conversion now goes through `try_from_json()` for more robust error handling (#235).
- **Dependencies:** bumped `reqwest` to 0.13 to match the lockfile (#237) and updated five crates in the cargo dependency group (#236). Added Dependabot for weekly cargo updates (#231).

### Fixed

- **Reliability audit:** fixed a set of correctness and safety bugs found during a reliability audit (#220):
  - `df.if()` / `df.loop()` conditions whose SQL returns zero rows now correctly evaluate as false instead of true (previously the empty result envelope was treated as truthy).
  - Graphs nested deeper than 256 levels are now rejected, preventing stack overflow from deeply nested operator chains.
  - Graphs with more than 10,000 nodes are now rejected, preventing unbounded INSERT storms and out-of-memory conditions.
  - Per-user SQL connections now have a 30-second connect timeout, so a stalled connection can no longer hold an execution slot indefinitely.
- **Non-finite floats:** SQL columns containing `NaN` or `Infinity` now map to JSON `null` instead of failing the workflow (#144).
- **Execution-history errors:** `df.instance_executions` now surfaces execution-history lookup failures instead of silently hiding them (#225, closes #168).

### Security

- **Docker/GHCR hardening:** hardened the published Docker image and the GHCR publish workflow, including least-privilege permissions and provenance/SBOM attestations on published images (#223).

### Documentation

- Clarified `df.http()` security scope versus SQL extension execution (#216).
- Corrected stale identity-model documentation and examples (#219, #224).
- Added the documentation website, refreshed the README, and standardized terminology to "durable functions" (#198, #204, #205, #207, #208, #211).
- Referenced the `pg_durable.database` GUC instead of the `PGDATABASE` environment variable (#200).

## [0.2.2] - 2026-05-28

First open-source release of `pg_durable` on GitHub under the PostgreSQL License.

### Open Source Release

- **License:** changed project licensing from MIT to PostgreSQL License (#187).
- **Repository:** moved to `github.com/microsoft/pg_durable` and updated crate metadata accordingly.
- **Community files:** added `CONTRIBUTING.md`, `CODE_OF_CONDUCT.md`, and `NOTICE` (direct third-party dependency inventory). `README.md` now includes Support, Code of Conduct, Security, Privacy & Telemetry (no telemetry), and Trademarks sections.
- **Source headers:** added PostgreSQL License headers to Microsoft-authored Rust, SQL, shell, Python, Makefile, Dockerfile, and config files; pre-existing notices preserved.
- **Sanitized internal references:** removed internal Azure Container Registry defaults from `Makefile`, `.env.example`, `scripts/deploy-acr.sh`, `docs/TESTING.md`, and release prompts; `ACR_REGISTRY` is now caller-provided.

### Breaking Changes

- **Provider compatibility boundary:** `pg_durable` now uses the crates.io `duroxide-pg` provider instead of the `duroxide-pg-opt` submodule. This is the first open-source release in the `duroxide-pg` provider line. Upgrade testing treats `v0.2.2` as the compatibility start for this line; Azure's fork owns upgrade compatibility for the earlier `duroxide-pg-opt` line (#158).
- **`df.join` / `df.join3` result shape:** join results are now a proper JSON array of objects instead of an array of double-encoded JSON strings. Consumers that previously unescaped each element, for example `(elem #>> '{}')::jsonb`, must now read the element directly (#143).

### Added

- **Typed SQL result decoding:** SQL node execution now preserves richer PostgreSQL column types in JSON results instead of treating all values as strings (#135).
- **Composite capture support:** `|=>` captures are now honored on composite THEN / IF / LOOP nodes (#163).

### Changed

- **Dependencies:** switched from `duroxide-pg-opt` to crates.io `duroxide-pg = 0.1.34` and bumped `duroxide` to `0.1.29` (#158).
- **Cancel status spelling:** status handling and documentation now consistently use `cancelled` (#145, #160).
- **Signal payloads:** `df.signal(text)` now accepts non-JSON text payloads as its SQL signature implies (#173).

### Fixed

- **JOIN/RACE branch state:** variables, labels, and named results now propagate correctly through JOIN/RACE subtrees (#137, #138).
- **Instance status transition:** instances are marked `running` before graph execution begins, so monitoring reflects active work promptly (#136).
- **Loop throttling:** `df.loop()` enforces a minimum iteration delay to avoid busy-spin behavior (#141).
- **Branch breaks:** `df.break()` is no longer silently ignored inside JOIN/RACE branches (#140).
- **Signals in sub-orchestrations:** `df.signal()` now propagates events to running sub-orchestrations spawned by `df.race`, `df.join`, and `df.join3`, so `df.wait_for_signal` inside a parallel branch wakes as expected. Known limitation: signals raised before the target sub-orchestration is in the `Running` state are not yet redelivered when it starts; a proper fix requires unmatched-event forwarding in duroxide (#154).
- **Quoted role names:** `df.start()`, RLS policies on `df.instances` / `df.nodes` / `df.vars`, and `df.vars` reads/writes no longer fail with `role "..." does not exist` when `current_user` requires quoting, such as mixed case, spaces, or embedded quotes. Schema upgrade DDL is in `sql/pg_durable--0.2.1--0.2.2.sql` (#161, #162).

### Security

- **Workflow composition hardening:** variable setup helpers are rejected inside workflow composition where they would mutate session state during graph construction (#153).
- **Dependency update:** bumped `openssl` from `0.10.78` to `0.10.80` (#176).

### Documentation

- Clarified that `df.break(value)` takes a literal value, not SQL (#157).
- Clarified text payload guidance for `df.signal(text)` (#174).

## v0.2.1 (Released)

- Dependency: upgrade duroxide `0.1.26→0.1.28` and duroxide-pg-opt `v0.1.23→v0.1.26`; adds cached-plan retryability, instance stats API, and error propagation fixes; switches TLS backend to `native-tls`, removing the `ring` crate entirely (#116)
- Dependency: `cargo update` to refresh transitive dependencies (#116)
- Security: harden `df.explain()` to reject non-DSL input before SPI evaluation (#112)
- Security: harden SPI queries against search_path poisoning (#114)
- Security: add annotations for raw variable substitution (#111)
- Fix: improvements and fixes to `df.grant_usage()` / `df.revoke_usage()` helpers (#109)
- Fix: enable `superuser_instances` GUC in Docker CI (#117)
- New: Azure HTTP domains validation example (#115)

## v0.2.0 (Released)

- Tag: [v0.2.0](https://github.com/microsoft/pg_durable/releases/tag/v0.2.0)
- Commit: `f5607fb`
- Breaking change: `df.vars` now uses per-user scoping via RLS. After upgrading from `v0.1.1`, all pre-existing variables are re-homed to the role that ran `ALTER EXTENSION pg_durable UPDATE`; other users will lose access to any variables they had set before the upgrade.
- Security: harden SQL execution against injection (#51)
- Fix: `is_truthy` now correctly treats "false", "no", and "f" as falsy (#57)
- Docs: add "Debugging Failed Workflows" section to User Guide (#71)
- New: Azure Functions integration example (#69)
- Named result substitution now supports dot-notation for column access (`$name.col`), null-safe variants (`$name?`, `$name.col?`), and row-set expansion (`$name.*`). Referencing a named result that returned no rows or a NULL value now fails the orchestration by default; append `?` to substitute `NULL` instead.
- New DSL function `df.if_rows()`: branches on whether a named result returned any rows, without executing a SQL condition query.
- New: Connection limits — four Postmaster-context GUCs (`max_management_connections`, `max_duroxide_connections`, `max_user_connections`, `execution_acquire_timeout`) control the background worker's connection budget. User-execution connections are gated by a semaphore with configurable backpressure timeout. The former polling and activity pools are consolidated into a single management pool. Backend provider pools reduced to 1 connection.
- Breaking change: simplified user isolation by dropping `login_role` from `df.instances` and `df.nodes`. User isolation now captures only `current_user` as `submitted_by`, and the background worker connects directly as `submitted_by` instead of connecting as `login_role` and running `SET ROLE`. `df.start()` now validates that `current_user` has the `LOGIN` attribute. The new binary remains compatible with the v0.1.1 schema shape, but any pending or running v0.1.1 instance whose `submitted_by` is a NOLOGIN role from the old `SET ROLE` workflow will fail after upgrade and must be recreated under the new model.
- Breaking change: fresh installs no longer grant `PUBLIC` access to the `df` schema. An administrator must explicitly grant privileges to each role that needs to use pg_durable (e.g., `GRANT USAGE ON SCHEMA df TO my_role; GRANT EXECUTE ON ALL FUNCTIONS IN SCHEMA df TO my_role;`). Existing v0.1.1 installations are not modified by the upgrade — their current permissions remain intact.

## v0.1.1 (Released)

- Tag: [v0.1.1](https://github.com/microsoft/pg_durable/releases/tag/v0.1.1)
- Commit: `b83dc78828b4f5a4d6fb03a6b97cc46fff834df9`