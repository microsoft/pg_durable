#!/bin/bash
# Copyright (c) Microsoft Corporation.
# Licensed under the PostgreSQL License.

# test-epoch-race.sh - Regression test for the extension epoch race that could
# certify a stale duroxide runtime across DROP/CREATE EXTENSION (GitHub issue #333).
#
# The background worker used to write its readiness record and epoch sentinel only
# after runtime initialization. If a DROP EXTENSION / CREATE EXTENSION replaced the
# provider objects mid-initialization, the sentinel landed in the NEW epoch's `df`
# schema, so the stale runtime — bound to provider objects that no longer existed —
# was incorrectly certified as current and never restarted. Readiness then timed out.
#
# This test makes the race deterministic with a test hook
# (PG_DURABLE_TEST_PAUSE_BEFORE_READY_MS, compiled in only under the `test-hooks`
# cargo feature) that pauses the worker between epoch capture / runtime
# initialization and epoch revalidation. The test waits for the hook's own log
# line before acting, so the DROP/CREATE is always issued inside the window, then
# verifies:
#   1. The worker tears down the stale runtime and reinitializes (log evidence).
#   2. The worker eventually becomes ready.
#   3. `_worker_ready` describes the CURRENT provider epoch (a durable function runs).
#   4. No stale runtime keeps polling provider objects that were dropped.
#   5. A failed sentinel insert preserves the old row and does not hide a replacement.
#   6. Resumed SQL can start a child before final epoch revalidation on upgrade.
#
# Usage: ./scripts/test-epoch-race.sh [options]
#
# Options:
#   --pg-version VER   PostgreSQL major version (default: 17)
#   --pause-ms MS      Worker init->ready pause window (default: 4000)
#   --verbose, -v      Show detailed output

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
PROJECT_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"

. "$SCRIPT_DIR/pg-common.sh"

PG_VERSION="${PG_VERSION:-17}"
PAUSE_MS=4000
VERBOSE=false

while [[ $# -gt 0 ]]; do
    case "$1" in
        --pg-version)
            PG_VERSION="$2"; shift 2 ;;
        --pause-ms)
            PAUSE_MS="$2"; shift 2 ;;
        --verbose|-v)
            VERBOSE=true; shift ;;
        --help|-h)
            sed -n '/^# Usage:/,/^[^#]/{ /^[^#]/d; s/^# \{0,1\}//; p; }' "$0"
            exit 0 ;;
        *)
            echo "Unknown option: $1"; exit 1 ;;
    esac
done

lock_local_postgres "$SCRIPT_DIR/test-epoch-race.sh"

PG_PORT="$((28800 + PG_VERSION))"
PGRX_HOME="$HOME/.pgrx"
LOG_FILE="$PGRX_HOME/$PG_VERSION.log"
DDL_LOG=/tmp/pg_durable-epoch-race-ddl.log

shopt -s nullglob
PGRX_CANDIDATES=("$PGRX_HOME"/"$PG_VERSION".*/pgrx-install/bin)
shopt -u nullglob
if [ "${#PGRX_CANDIDATES[@]}" -eq 0 ]; then
    echo "Error: pgrx PostgreSQL $PG_VERSION not installed (run: cargo pgrx init)"
    exit 1
fi

PGRX_BIN="${PGRX_CANDIDATES[0]}"
PSQL="$PGRX_BIN/psql"
PG_CTL="$PGRX_BIN/pg_ctl"
PG_ISREADY="$PGRX_BIN/pg_isready"
PG_CONFIG="$PGRX_BIN/pg_config"

RED='\033[0;31m'
GREEN='\033[0;32m'
CYAN='\033[0;36m'
NC='\033[0m'

PASS=0
FAIL=0

log()  { echo -e "$*"; }
info() { log "${CYAN}$*${NC}"; }
ok()   { log "${GREEN}[PASS]${NC} $*"; PASS=$((PASS + 1)); }
fail() { log "${RED}[FAIL]${NC} $*"; FAIL=$((FAIL + 1)); }

# ---------------------------------------------------------------------------
# Server helpers
# ---------------------------------------------------------------------------

init_cluster() {
    "$PGRX_BIN/initdb" -D "$DATA_DIR" -U postgres --no-locale -E UTF8 >/dev/null
    cat >> "$DATA_DIR/postgresql.conf" <<EOF
port = $PG_PORT
shared_preload_libraries = 'pg_durable'
pg_durable.worker_role = 'postgres'
pg_durable.database = 'postgres'
pg_durable.enable_superuser_instances = on
EOF
}

# Start the server. The worker's test pause is controlled via the
# PG_DURABLE_TEST_PAUSE_BEFORE_READY_MS environment variable, which the postmaster
# (and thus the background worker) inherits from this shell. Pass an empty value to
# disable the pause.
start_server() {
    local pause="${1:-}"
    if ! PG_DURABLE_TEST_PAUSE_BEFORE_READY_MS="$pause" \
            "$PG_CTL" -D "$DATA_DIR" -l "$LOG_FILE" start >/dev/null 2>&1; then
        echo "pg_ctl start failed; see $LOG_FILE"
        return 1
    fi
    local attempts=0
    until "$PG_ISREADY" -h localhost -p "$PG_PORT" -U postgres -q >/dev/null 2>&1; do
        attempts=$((attempts + 1))
        if [ "$attempts" -ge 60 ]; then
            echo "PostgreSQL did not become ready on port $PG_PORT"
            return 1
        fi
        sleep 0.5
    done
}

# Block until $1 appears in the log past line $2, or until $3 seconds elapse.
wait_for_log() {
    local pattern="$1" from_line="$2" timeout_s="${3:-30}"
    local attempts=0 max=$((timeout_s * 10))
    while [ "$attempts" -lt "$max" ]; do
        if log_since "$from_line" | grep -qF -- "$pattern"; then
            return 0
        fi
        sleep 0.1
        attempts=$((attempts + 1))
    done
    return 1
}

# Emit the portion of the server log written after line $1.
log_since() {
    tail -n +"$(($1 + 1))" "$LOG_FILE" 2>/dev/null || true
}

stop_server() {
    if [ -f "$DATA_DIR/postmaster.pid" ]; then
        "$PG_CTL" -D "$DATA_DIR" stop -m fast -t 20 >/dev/null 2>&1 || \
            "$PG_CTL" -D "$DATA_DIR" stop -m immediate >/dev/null
    fi
}

wait_for_worker() {
    local attempts=0
    local dx_schema ready
    while [ "$attempts" -lt 120 ]; do
        dx_schema=$("$PSQL" -h localhost -p "$PG_PORT" -U postgres -d postgres \
            -Atqc "SELECT df.duroxide_schema();" 2>/dev/null | tr -d ' \n' || echo "_duroxide")
        ready=$("$PSQL" -h localhost -p "$PG_PORT" -U postgres -d postgres \
            -Atqc "SELECT COALESCE((SELECT TRUE FROM ${dx_schema}._worker_ready WHERE schema_version >= 1), FALSE);" \
            2>/dev/null | tr -d ' \n' || echo "f")
        [ "$ready" = "t" ] && return 0
        sleep 0.5
        attempts=$((attempts + 1))
    done
    echo "Worker did not become ready within 60 s"
    return 1
}

replace_extension() {
    # lock_timeout keeps a blocked DROP from silently consuming the pause window:
    # the runtime started moments ago is actively querying the provider tables this
    # statement needs an AccessExclusiveLock on.
    "$PSQL" -h localhost -p "$PG_PORT" -U postgres -d postgres -v ON_ERROR_STOP=1 \
        >"$DDL_LOG" 2>&1 <<'SQL'
SET lock_timeout = '10s';
BEGIN;
DROP EXTENSION IF EXISTS pg_durable CASCADE;
CREATE EXTENSION pg_durable;
COMMIT;
SQL
}

# Run a durable function end-to-end. Success proves the worker's runtime is bound to
# the CURRENT provider epoch: the fetch_work_item / fetch_orchestration_item provider
# functions and their backing tables must exist and be the ones this runtime polls.
run_durable_function() {
    local inst status attempts=0
    inst=$("$PSQL" -h localhost -p "$PG_PORT" -U postgres -d postgres -Atqc \
        "SELECT df.start(df.sql('SELECT 42'), 'epoch-race-check');" 2>/dev/null | tr -d ' \n')
    [ -n "$inst" ] || return 1
    while [ "$attempts" -lt 300 ]; do
        status=$("$PSQL" -h localhost -p "$PG_PORT" -U postgres -d postgres -Atqc \
            "SELECT lower(s) FROM df.status('$inst') s;" 2>/dev/null | tr -d ' \n')
        case "$status" in
            completed) return 0 ;;
            failed|cancelled) return 1 ;;
        esac
        sleep 0.1
        attempts=$((attempts + 1))
    done
    return 1
}

cleanup() {
    if ! stop_server; then
        echo "Could not stop PostgreSQL; leaving $DATA_DIR in place" >&2
        exit 1
    fi
    rm -rf -- "${DATA_DIR:?}"
}

# ---------------------------------------------------------------------------
# Build
# ---------------------------------------------------------------------------

if "$PG_CTL" status -D "$PGRX_HOME/data-$PG_VERSION" >/dev/null 2>&1; then
    echo "Stop the shared PostgreSQL server before running this test" >&2
    exit 1
fi

info "Building pg_durable extension..."
cd "$PROJECT_DIR"
if ! cargo pgrx install --pg-config="$PG_CONFIG" \
        --features test-hooks \
        > /tmp/pg_durable-epoch-race-build.log 2>&1; then
    echo -e "${RED}Build failed:${NC}"
    cat /tmp/pg_durable-epoch-race-build.log
    exit 1
fi
info "Build complete"

# A previous test can leave the extension installed. Dropping it on startup
# can deadlock with the worker publishing readiness before the intended race.
DATA_DIR=$(mktemp -d "$PGRX_HOME/epoch-race.XXXXXX")
trap cleanup EXIT
init_cluster

# ---------------------------------------------------------------------------
# Scenario: DROP/CREATE EXTENSION during the worker's init->ready pause
# ---------------------------------------------------------------------------

info "=== Epoch race: drop/recreate extension during worker initialization ==="

# 1. Start without the pause and install the extension so the worker is healthy.
info "Starting server and installing extension..."
if ! start_server ""; then
    fail "Could not start PostgreSQL for the baseline"
    exit 1
fi
if ! "$PSQL" -h localhost -p "$PG_PORT" -U postgres -d postgres -v ON_ERROR_STOP=1 \
        -qc "CREATE EXTENSION pg_durable;"; then
    fail "Baseline CREATE EXTENSION failed"
    exit 1
fi
if ! wait_for_worker; then
    fail "Baseline worker readiness failed before the race scenario"
    stop_server
    exit 1
fi
ok "Baseline worker is ready"

# 2. Restart with the pause enabled. On restart the worker captures the current
#    epoch, initializes a runtime, then pauses before revalidating the epoch.
info "Restarting server with a ${PAUSE_MS}ms init->ready pause..."
stop_server
# Record where the current log ends so we only inspect messages from this restart.
LOG_MARK=$(wc -l < "$LOG_FILE" 2>/dev/null || echo 0)
if ! start_server "$PAUSE_MS"; then
    fail "Could not restart PostgreSQL with the test pause enabled"
    exit 1
fi

# 3. Replace the extension epoch while the worker sits in the pause. Waiting for
#    the hook's own log line — rather than sleeping a guessed amount — is what
#    makes the race deterministic: the DROP is issued only once the worker has
#    provably initialized a runtime and not yet revalidated its epoch.
if ! wait_for_log "TEST hook — pausing" "$LOG_MARK" 60; then
    fail "Worker never reached the init->ready pause (is the test-hooks feature enabled?)"
    stop_server
    exit 1
fi

info "Dropping and recreating the extension mid-initialization..."
RACE_START=$(date +%s%3N)
if ! replace_extension; then
    fail "DROP/CREATE EXTENSION failed during the pause window"
    cat "$DDL_LOG"
    stop_server
    exit 1
fi
RACE_ELAPSED_MS=$(($(date +%s%3N) - RACE_START))
if [ "$RACE_ELAPSED_MS" -ge "$PAUSE_MS" ]; then
    fail "DROP/CREATE took ${RACE_ELAPSED_MS}ms, exceeding the ${PAUSE_MS}ms pause — race not exercised"
    stop_server
    exit 1
fi

# 4. The worker must tear down the stale runtime and reinitialize against the new
#    epoch, then become ready.
info "Waiting for worker to recover and become ready..."
if wait_for_worker; then
    ok "Worker became ready after drop/recreate during initialization"
else
    fail "Worker did NOT become ready after drop/recreate (stale-runtime race)"
fi

# 5. Log evidence that the stale runtime was detected and torn down.
if log_since "$LOG_MARK" | grep -q "extension epoch changed"; then
    ok "Worker logged stale-runtime teardown ('extension epoch changed')"
else
    fail "Expected 'extension epoch changed' teardown log not found"
fi

# 6. Prove readiness describes the CURRENT epoch: a durable function must complete,
#    which requires the runtime to poll live provider functions/tables.
info "Running a durable function against the current epoch..."
if run_durable_function; then
    ok "Durable function completed — readiness reflects the current provider epoch"
else
    fail "Durable function did not complete — runtime not bound to current epoch"
fi

# 7. The stale runtime must be gone, not merely superseded: a runtime still bound to
#    the dropped epoch keeps polling provider objects that no longer exist. Sample a
#    fresh window so errors logged during the teardown itself are not counted.
info "Checking for a stale runtime still polling dropped provider objects..."
QUIET_MARK=$(wc -l < "$LOG_FILE" 2>/dev/null || echo 0)
sleep 5
STALE_POLLS=$(log_since "$QUIET_MARK" \
    | grep -cE 'fetch_work_item|fetch_orchestration_item|does not exist' || true)
if [ "$STALE_POLLS" -eq 0 ]; then
    ok "No provider-object errors after recovery — the stale runtime is gone"
else
    fail "$STALE_POLLS provider-object error(s) after recovery — a stale runtime is still polling"
    log_since "$QUIET_MARK" | grep -E 'fetch_work_item|fetch_orchestration_item|does not exist' | head -5
fi

if [ "$VERBOSE" = true ]; then
    info "--- Worker log (this restart) ---"
    log_since "$LOG_MARK" | grep "pg_durable:" || true
fi

info "=== Epoch fallback: replace the extension after a failed sentinel insert ==="
# Readiness and workflow dispatch both precede the pause before epoch revalidation.
if ! wait_for_log "epoch sentinel written" "$LOG_MARK" 60; then
    fail "Worker did not publish a sentinel before the failed insert test"
    exit 1
fi
PREVIOUS_EPOCH=$("$PSQL" -h localhost -p "$PG_PORT" -U postgres -d postgres -Atqc \
    "SELECT epoch_id FROM df._worker_epoch;")
"$PSQL" -h localhost -p "$PG_PORT" -U postgres -d postgres -v ON_ERROR_STOP=1 -q <<'SQL'
CREATE FUNCTION reject_epoch() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'test sentinel write failure';
END $$;
CREATE TRIGGER reject_epoch BEFORE INSERT ON df._worker_epoch
    FOR EACH ROW EXECUTE FUNCTION reject_epoch();
SQL
stop_server
LOG_MARK=$(wc -l < "$LOG_FILE")
start_server ""
if ! wait_for_log "failed to write epoch sentinel" "$LOG_MARK" ||
   ! wait_for_log "processing durable functions" "$LOG_MARK"; then
    fail "Worker did not enter the processing loop after a failed sentinel insert"
    exit 1
fi
CURRENT_EPOCH=$("$PSQL" -h localhost -p "$PG_PORT" -U postgres -d postgres -Atqc \
    "SELECT epoch_id FROM df._worker_epoch;")
if [ -n "$PREVIOUS_EPOCH" ] && [ "$CURRENT_EPOCH" = "$PREVIOUS_EPOCH" ]; then
    ok "Failed sentinel replacement preserved the old row"
else
    fail "Failed sentinel replacement lost the old row"
fi
# A deadlock with a provider poll rolls back the entire DROP/CREATE transaction.
RETRIES_LEFT=2
until replace_extension; do
    if [ "$RETRIES_LEFT" -eq 0 ] || ! grep -qF 'deadlock detected' "$DDL_LOG"; then
        fail "DROP/CREATE EXTENSION failed after a failed sentinel insert"
        cat "$DDL_LOG"
        exit 1
    fi
    info "DROP/CREATE EXTENSION deadlocked; retrying..."
    RETRIES_LEFT=$((RETRIES_LEFT - 1))
done
if wait_for_worker && run_durable_function; then
    ok "Worker recovered after replacement without a sentinel"
else
    fail "Worker missed replacement after a failed sentinel insert"
    cat "$DDL_LOG"
fi

stop_server

# ---------------------------------------------------------------------------
# Scenario: persisted SQL starts a child while an upgraded worker initializes
# ---------------------------------------------------------------------------

info "=== Upgrade readiness: resume a workflow that starts a child ==="
if ! start_server ""; then
    fail "Could not start PostgreSQL to prepare the persisted parent"
    exit 1
fi

DX_SCHEMA=$("$PSQL" -h localhost -p "$PG_PORT" -U postgres -d postgres -Atqc \
    "SELECT df.duroxide_schema();")
READY_VERSION=$("$PSQL" -h localhost -p "$PG_PORT" -U postgres -d postgres -Atqc \
    "SELECT schema_version FROM ${DX_SCHEMA}._worker_ready;")
NESTED_INSTANCE=$("$PSQL" -h localhost -p "$PG_PORT" -U postgres -d postgres \
    -v ON_ERROR_STOP=1 -qAt <<'SQL'
DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'epoch_race_nested_user') THEN
        CREATE ROLE epoch_race_nested_user LOGIN;
    END IF;
END $$;
SELECT df.grant_usage('epoch_race_nested_user');
SET ROLE epoch_race_nested_user;
SELECT df.start(
    df.sleep(10) ~> 'SELECT df.start(''SELECT 42'')',
    'epoch-race-nested-start'
);
SQL
)
NESTED_INSTANCE=$(printf '%s' "$NESTED_INSTANCE" | tr -d ' \n')
if [ -z "$NESTED_INSTANCE" ]; then
    fail "Could not persist the parent workflow"
    exit 1
fi
TIMER_WAITING="f"
for attempt in $(seq 1 50); do
    TIMER_WAITING=$("$PSQL" -h localhost -p "$PG_PORT" -U postgres -d postgres -Atqc \
        "SELECT EXISTS (SELECT 1 FROM ${DX_SCHEMA}.history
         WHERE instance_id = '$NESTED_INSTANCE'
           AND event_data::jsonb->>'type' = 'TimerCreated')
         AND NOT EXISTS (SELECT 1 FROM ${DX_SCHEMA}.history
         WHERE instance_id = '$NESTED_INSTANCE'
           AND event_data::jsonb->>'type' = 'TimerFired');")
    [ "$TIMER_WAITING" = "t" ] && break
    sleep 0.1
done
if [ "$TIMER_WAITING" != "t" ]; then
    fail "Parent did not persist its timer before shutdown"
    exit 1
fi

# The next boot must replace the old readiness version before resuming SQL.
"$PSQL" -h localhost -p "$PG_PORT" -U postgres -d postgres -v ON_ERROR_STOP=1 \
    -qc "UPDATE ${DX_SCHEMA}._worker_ready SET schema_version = schema_version - 1;"
stop_server
sleep 10
LOG_MARK=$(wc -l < "$LOG_FILE")
if ! start_server "$PAUSE_MS"; then
    fail "Could not restart PostgreSQL for the upgrade readiness scenario"
    exit 1
fi
if ! wait_for_log "TEST hook — pausing" "$LOG_MARK" 60; then
    fail "Upgraded worker never reached the post-dispatch test pause"
    exit 1
fi
CURRENT_VERSION=$("$PSQL" -h localhost -p "$PG_PORT" -U postgres -d postgres -Atqc \
    "SELECT schema_version FROM ${DX_SCHEMA}._worker_ready;")
if [ "$CURRENT_VERSION" = "$READY_VERSION" ]; then
    ok "Upgraded worker published compatible readiness before dispatch"
else
    fail "Expected readiness $READY_VERSION, found $CURRENT_VERSION"
fi

NESTED_STATUS=""
for attempt in $(seq 1 300); do
    NESTED_STATUS=$("$PSQL" -h localhost -p "$PG_PORT" -U postgres -d postgres -Atqc \
        "SELECT lower(status) FROM df.instances WHERE id = '$NESTED_INSTANCE';")
    case "$NESTED_STATUS" in
        completed|failed|cancelled) break ;;
    esac
    sleep 0.1
done
if [ "$NESTED_STATUS" = "completed" ]; then
    ok "Persisted parent started its child during upgraded worker initialization"
else
    fail "Persisted nested-start parent ended with status '$NESTED_STATUS'"
fi
"$PSQL" -h localhost -p "$PG_PORT" -U postgres -d postgres -v ON_ERROR_STOP=1 \
    -qc "DROP OWNED BY epoch_race_nested_user; DROP ROLE epoch_race_nested_user;"
stop_server

# ---------------------------------------------------------------------------
# Summary
# ---------------------------------------------------------------------------

echo
info "=== Summary ==="
log "  Passed: $PASS"
log "  Failed: $FAIL"

if [ "$FAIL" -gt 0 ]; then
    echo -e "${RED}EPOCH RACE TEST FAILED${NC}"
    exit 1
fi
echo -e "${GREEN}EPOCH RACE TEST PASSED${NC}"
