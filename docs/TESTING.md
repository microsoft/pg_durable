# pg_durable Testing Guide

This guide covers all testing scenarios for pg_durable.

## Quick Reference

| What | Command |
|------|---------|
| Unit tests | `./scripts/test-unit.sh` |
| pg_regress tests | `make test-regress` |
| E2E tests (local) | `./scripts/test-e2e-local.sh` |
| E2E tests (Docker) | `./scripts/test-e2e-docker.sh` |
| Worker lifecycle regressions | `./scripts/test-shutdown.sh`, `./scripts/test-epoch-race.sh` |
| Stop PostgreSQL | `./scripts/pg-stop.sh` |
| Deploy to ACR | `./scripts/deploy-acr.sh` |

## Concurrent local runs

Local test runners require Python 3 (standard library only) and the system `ps`
command, available on Linux and macOS. They automatically
take an exclusive file lock at `~/.pgrx/pg_durable-test.lock` before using the
shared PostgreSQL installation. You can start tests from several worktrees at
once: competing commands print a waiting message and queue instead of replacing
each other's extension binaries or resetting each other's databases.

The lock covers installation, tests, and cleanup. Unit, local E2E, upgrade,
coverage, worker lifecycle, and aggregate runners use it, as do `make test-unit`,
`make test-regress`, `make pg-install`, and the local start/stop/reset
scripts. Nested runners share the outer command's lock. All PostgreSQL versions
share one lock because some diagnostic files are also shared across versions.
Build/check-only commands and Docker tests do not take this local lock.

This is cooperative locking: every participating worktree must contain the
updated runners. Direct `cargo pgrx` commands, `make installcheck`, and manual
database access do not automatically coordinate. Wrap such commands when they
use the shared local installation:

```bash
python3 scripts/with-pg-lock.py cargo pgrx test pg17
```

The wrapper supports **non-interactive commands only**, including `bash -c`.
Group checks and non-interactive diagnostics into one command to keep the lock
between them:

```bash
python3 scripts/with-pg-lock.py bash -e -c \
  './scripts/test-unit.sh; ./scripts/test-e2e-local.sh'
```

`--keep` still exits after the tests and leaves PostgreSQL running, but it does
**not** reserve that server. A queued command may immediately stop or reset it.
Coordinate with other worktrees before investigating interactively. `make run`
starts an unprotected interactive session; interactive shells and database
clients are not supported inside the wrapper.

The supervisor forwards SIGHUP, SIGINT, and SIGTERM to the command's process
group and holds the lock until every live process in that group exits, including
cleanup after the command itself exits. Work that ignores cancellation keeps the
lock until it finishes; there is no automatic forced-kill timeout. Use these
signals rather than killing only the supervisor with SIGKILL, which bypasses
cleanup.

PostgreSQL started by `pg_ctl` creates a separate session, so a kept server does
not retain the lock. Other work that deliberately leaves the supervised process
group is outside this protection: do not detach tasks that use the shared
installation. If process monitoring fails, the supervisor reports the error and
keeps the lock until monitoring recovers and confirms that the work has stopped.
The empty lock file stays on disk; do not delete it to unblock a waiter, since
that would let two commands lock different files at the same path.

## Test Suites Overview

pg_durable has **three test suites**:

1. **Unit Tests** — Rust tests using pgrx (`#[pg_test]`)
2. **pg_regress Tests** — Standard PostgreSQL regression tests (deterministic, fast)
3. **E2E Tests** — Comprehensive scenario tests with Docker (complex scenarios)

### When to Use Each Suite

| Suite | Use For | Characteristics |
|-------|---------|-----------------|
| Unit | Testing individual Rust functions | Fast, isolated |
| pg_regress | Core DSL operators/functions | Deterministic, standard PostgreSQL testing |
| E2E | Complex scenarios, HTTP, timing | Comprehensive, may include variable timing |

---

## 1. Unit Tests (pgrx)

Runs Rust unit tests using `cargo pgrx test`. These test individual functions in isolation.

```bash
# Run all unit tests
./scripts/test-unit.sh

# Run tests matching a pattern
./scripts/test-unit.sh simple
```

**What it does:**
- Compiles the extension
- Starts a temporary PostgreSQL instance
- Runs `#[pg_test]` annotated functions
- Cleans up automatically

---

## 2. pg_regress Tests

Standard PostgreSQL regression tests for core DSL functionality. These tests are fast, deterministic, and use PostgreSQL's industry-standard testing framework.

```bash
# Recommended: lock the local cluster, reset, rebuild/install, and run all tests
make test-regress

# Run against an already-running disposable test cluster
PGHOST=localhost \
PGPORT=28817 \
PGUSER=postgres \
PG_CONFIG=/path/to/pg_config \
CONTRIB_TESTDB=contrib_regression \
make installcheck

# Run specific test
make installcheck REGRESS=simple

# View test output
cat regression.out

# View diffs (on failure)
cat regression.diffs
```

Direct `make installcheck` uses PGXS against an installed PostgreSQL server. By
default, `pg_regress` drops and recreates `CONTRIB_TESTDB`; never point it at a
database containing valuable data. The server must already have the current
pg_durable artifacts installed, `shared_preload_libraries = 'pg_durable'`, and
`pg_durable.database` set to the same database as `CONTRIB_TESTDB`, followed by
a restart. The test user must be able to create databases, roles, and
extensions. Use `make test-regress` for the managed local test cluster.

**What it tests:**
- Core DSL operators: `~>`, `|=>`, `&`, `?>`, `!>`
- DSL functions: `df.sql()`, `df.seq()`, `df.as()`, `df.join()`, `df.if()`
- Helper functions: `df.await_instance()`

**Key features:**
- Deterministic output (no UUIDs, timestamps, or variable timing)
- Fast feedback (< 10 seconds for all tests)
- Standard PostgreSQL testing approach
- Familiar to PostgreSQL developers

Test SQL files are in `sql/`, expected output in `expected/`, and PGXS is configured in the root `Makefile`.

---

## 3. E2E Tests

End-to-end tests that exercise the full system including the background worker.

### 3a. Local E2E Tests

Fast iteration using local pgrx PostgreSQL. Best for development.

```bash
# Run all tests (starts/stops server automatically)
./scripts/test-e2e-local.sh

# Run specific test
./scripts/test-e2e-local.sh 04_parallel

# Run only the phases that share the standard build artifact
./scripts/test-e2e-local.sh --default-build-phases

# Run test multiple times (stability check)
./scripts/test-e2e-local.sh 04_parallel 5

# Keep server running after tests (for investigation)
./scripts/test-e2e-local.sh --keep

# Start fresh (wipe database)
./scripts/test-e2e-local.sh --clean

# Run the fixed DSL nesting matrix (requires Python 3, no generation step)
./scripts/test-e2e-local.sh --include-shapes gen-

# Run fixed named-result / variable semantics or metamorphic pairs
./scripts/test-e2e-local.sh --include-shapes sem-
./scripts/test-e2e-local.sh --include-shapes meta-
```

The fixed corpus has 154 topology cases, 24 result/variable cases, and seven
metamorphic pairs. Exact marker counts, 225 committed causal edges, typed JSON
observations, and pairwise multiset equality provide complementary assertions.
The corpus, its provenance, and its oracle limitations are
documented in [the matrix README](../tests/e2e/shapes/README.md). The runner
reads the committed definitions and expectations without recalculating either;
the harness creates and removes temporary SQL wrappers automatically, including
with `--keep`. Without a filter, `--include-shapes` includes all three families
alongside the handwritten E2E suite. Existing CI runner checks and live E2E jobs
cover all families without any generator or new CI job.

**Investigation mode (`--keep`):**

The lock is released when the runner exits. When sharing PostgreSQL with other
worktrees, coordinate any interactive investigation before starting another run.
Non-interactive diagnostics can be included in the
[same locked command](#concurrent-local-runs) as the tests.

```bash
# Run tests, keep server running
./scripts/test-e2e-local.sh --keep 04_parallel

# Connect to database
~/.pgrx/17.*/pgrx-install/bin/psql -h localhost -p 28817 -d postgres

# View logs
tail -f ~/.pgrx/17.log

# When done, stop server
./scripts/pg-stop.sh
```

### 3b. Docker E2E Tests

Tests in a linux/amd64 container. Runs all the local e2e tests that don't require special settings.

```bash
# Run all tests (builds image if needed)
./scripts/test-e2e-docker.sh

# Run specific test
./scripts/test-e2e-docker.sh 04_parallel

# Run test multiple times
./scripts/test-e2e-docker.sh 04_parallel 5

# Keep container running after tests
./scripts/test-e2e-docker.sh --keep

# Force rebuild image
./scripts/test-e2e-docker.sh --rebuild
```

> ⚠️ **Important**: If you change Rust code (`src/`), you must use `--rebuild` to rebuild the Docker image. Test SQL file changes are picked up automatically.

Docker intentionally skips `00_requires_shared_preload.sql` and connection-limit tests `44` through `46`. Use `./scripts/test-e2e-local.sh` for the full phased SQL E2E coverage.

**Investigation mode (`--keep`):**
```bash
# Run tests, keep container running
./scripts/test-e2e-docker.sh --keep

# Connect to database
docker exec -it pg_durable_e2e psql -U postgres

# View logs
docker logs -f pg_durable_e2e

# When done, stop container
./scripts/pg-stop.sh --docker
```

---

## 4. Worker Lifecycle Regression Tests

Two standalone scripts cover background-worker behaviour that the SQL suites cannot
express, because they need to control the postmaster itself. Both run in CI.
The epoch test uses a fresh temporary data directory across all its restarts,
but both scripts share the PostgreSQL installation, port and log. Stop any
server you started with `--keep` first.

```bash
# Graceful shutdown: SIGTERM latency, stale postmaster.pid (issue #308), and a
# stop during worker initialization or a heartbeat
./scripts/test-shutdown.sh

# Extension epoch race: DROP/CREATE EXTENSION during worker init (issue #333)
./scripts/test-epoch-race.sh
```

Both scripts build with the `test-hooks` cargo feature. Never enable it in a
shipped build. `test-shutdown.sh` requests a fast stop at four points:

| Pause | Environment variable |
|---|---|
| Before the first worker pool connection | `PG_DURABLE_TEST_PAUSE_BEFORE_POOL_MS` |
| Before provider construction | `PG_DURABLE_TEST_PAUSE_BEFORE_PROVIDER_MS` |
| Before epoch revalidation | `PG_DURABLE_TEST_PAUSE_BEFORE_READY_MS` |
| Before the heartbeat acquires its polling connection | `PG_DURABLE_TEST_PAUSE_BEFORE_HEARTBEAT_MS` |

The pauses end on shutdown. The heartbeat case checks that the worker exits
within the same three-second limit without logging a failed health check.
`test-epoch-race.sh` uses the pause before epoch revalidation to make the
drop/recreate race reproducible.

Both scripts accept `--pg-version` and `--verbose`.

---

## Stopping Servers

```bash
# Stop local PostgreSQL
./scripts/pg-stop.sh

# Stop Docker container
./scripts/pg-stop.sh --docker

# Stop both
./scripts/pg-stop.sh --all
```

---

## Deploying to ACR

After running Docker E2E tests, deploy the same image to Azure Container Registry:

```bash
# Login to ACR (one time)
az acr login --name ${ACR_REGISTRY%%.*}

# Deploy existing image (fast - no rebuild)
./scripts/deploy-acr.sh

# Deploy with specific tag
./scripts/deploy-acr.sh --tag v0.1.0

# Force rebuild and deploy
./scripts/deploy-acr.sh --rebuild
```

---

## Test Files

Tests are in `tests/e2e/sql/`:

| File | Description |
|------|-------------|
| `00_setup_playground.sql` | Creates test schema and data |
| `01_simple_sql.sql` | Basic SQL execution |
| `02_sequence.sql` | Sequential execution (`~>`) |
| `03_variables.sql` | Variable substitution (`\|=>`) |
| `04_parallel_join.sql` | Parallel execution (`durable.join`) |
| `05_conditional_true.sql` | Conditional (true branch) |
| `06_conditional_false.sql` | Conditional (false branch) |
| `07_sleep.sql` | Timer/delay |
| `08_loop_cancel.sql` | Loop and cancellation |
| `09_monitoring.sql` | Monitoring functions |
| `10_explain.sql` | Visualization |
| `11-16_scenario_*.sql` | User guide scenarios |

---

## Writing New Tests

Create a new `.sql` file in `tests/e2e/sql/`:

```sql
-- Test: Description
-- Expected: What should happen

-- Start function (auto-commits, visible to background worker)
SELECT durable.start(
    'SELECT 42',
    'test-label'
);

-- Wait for completion
SELECT pg_sleep(2);

-- Verify result
DO $$
DECLARE
    inst_status TEXT;
BEGIN
    SELECT status INTO inst_status 
    FROM durable.instances 
    WHERE label = 'test-label';
    
    IF lower(inst_status) != 'completed' THEN
        RAISE EXCEPTION 'TEST FAILED: status = %', inst_status;
    END IF;
    
    RAISE NOTICE 'TEST PASSED';
END $$;

SELECT 'TEST PASSED' AS result;
```

**Important:** `durable.start()` must be a standalone SELECT (not inside DO block) so it auto-commits and the background worker can see the instance.

---

## Troubleshooting

### Tests stuck in "pending"

The instance wasn't committed before the background worker looked for it. Make sure `durable.start()` is outside any DO block.

### Can't see duroxide logs

Restart with logging:
```bash
~/.pgrx/17.*/pgrx-install/bin/pg_ctl -D ~/.pgrx/data-17 -l ~/.pgrx/17.log restart
```

### Extension changes not taking effect

Rebuild and restart:
```bash
cargo pgrx install --pg-config=$(ls ~/.pgrx/17.*/pgrx-install/bin/pg_config)
~/.pgrx/17.*/pgrx-install/bin/pg_ctl -D ~/.pgrx/data-17 restart
```

### Docker build fails

Check Docker is running and has enough resources. Try:
```bash
docker system prune -f
./scripts/test-e2e-docker.sh --rebuild
```
