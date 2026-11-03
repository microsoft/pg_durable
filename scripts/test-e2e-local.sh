#!/bin/bash
# Copyright (c) Microsoft Corporation.
# Licensed under the PostgreSQL License.

# BEGIN_USAGE
# test-e2e-local.sh - Run local E2E tests across all required PostgreSQL modes.
#
# Usage: ./scripts/test-e2e-local.sh [options] [test_filter] [repeat_count]
#
# Options:
#   --keep                    Leave PostgreSQL running after tests for investigation
#   --clean                   Start with a fresh database cluster
#   --verbose, -v             Show NOTICE messages and full test output
#   --include-shapes          Also run fixed shape, semantic, and relation cases (Python 3)
#   --pg-version VER          PostgreSQL major version to use (default: 17)
#   --default-build-phases    Run standard phases, excluding disabled/unrestricted HTTP
#   --http-disabled           Run only the explicitly HTTP-disabled startup phase
#   --http-allow-all          Run only the unrestricted HTTP startup phase
#   --help, -h                Show this help
#
# Examples:
#   ./scripts/test-e2e-local.sh
#   ./scripts/test-e2e-local.sh 04_parallel
#   ./scripts/test-e2e-local.sh 04_parallel 5
#   ./scripts/test-e2e-local.sh --keep
#   ./scripts/test-e2e-local.sh --clean --pg-version 18
#   ./scripts/test-e2e-local.sh --default-build-phases
#   ./scripts/test-e2e-local.sh 00_requires_shared_preload
#   ./scripts/test-e2e-local.sh 45_connection_limit_timeout
#   ./scripts/test-e2e-local.sh http_allowed_domains
#   ./scripts/test-e2e-local.sh --http-disabled 47_http_dsl_disabled
#   ./scripts/test-e2e-local.sh --http-allow-all
#   ./scripts/test-e2e-local.sh --include-shapes gen-
#   ./scripts/test-e2e-local.sh --include-shapes sem-
#   ./scripts/test-e2e-local.sh --include-shapes meta-
# END_USAGE

set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
PROJECT_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
SQL_DIR="$PROJECT_DIR/tests/e2e/sql"
MATRIX_RUNNER="$PROJECT_DIR/tests/e2e/shapes/runner.py"
MATRIX_SQL_DIR=""

. "$SCRIPT_DIR/pg-common.sh"

KEEP_RUNNING=false
CLEAN_START=false
VERBOSE=false
INCLUDE_SHAPES=false
TEST_FILTER=""
REPEAT_COUNT=1
PG_VERSION="17"
EXPLICIT_PHASES=false
SETUP_PLAYGROUND_APPLIED=false
E2E_ROLE_ENSURED=false
VERSION_SHOWN=false
PHASE_LOG_MARK=0

declare -a REQUESTED_PHASES=()
declare -a MATCHED_TESTS=()
declare -a ACTIVE_PHASES=()

DEFAULT_BUILD_PHASES=(
    "no-preload"
    "standard"
    "host-guc"
    "superuser-guc-off"
    "connlimit-backpressure"
    "force-drop"
    "connlimit-timeout"
    "new-start-limit"
    "connlimit-startup"
    "reconcile"
    "maintenance-backlog"
    "heartbeat-interval"
    "http-custom-domains"
    "http-empty-domains"
)

ALL_PHASES=(
    "no-preload"
    "standard"
    "host-guc"
    "superuser-guc-off"
    "connlimit-backpressure"
    "force-drop"
    "connlimit-timeout"
    "new-start-limit"
    "connlimit-startup"
    "reconcile"
    "maintenance-backlog"
    "heartbeat-interval"
    "http-custom-domains"
    "http-empty-domains"
    "http-disabled"
    "http-allow-all"
    "http-concurrency"
)

PGRX_HOME="$HOME/.pgrx"
PG_USER="postgres"
PG_DB="postgres"
E2E_USER="df_e2e_user"
NO_PRELOAD_TEST="00_requires_shared_preload"
SETUP_TEST="00_setup_playground"

RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[0;33m'
CYAN='\033[0;36m'
NC='\033[0m'

print_usage() {
    sed -n '/^# BEGIN_USAGE/,/^# END_USAGE/{ /^# BEGIN_USAGE/d; /^# END_USAGE/d; s/^# \{0,1\}//; p; }' "$0"
}

contains_value() {
    local wanted="$1"
    shift || true
    local value

    for value in "$@"; do
        if [ "$value" = "$wanted" ]; then
            return 0
        fi
    done

    return 1
}

add_requested_phase() {
    local phase="$1"

    if ! contains_value "$phase" "${ALL_PHASES[@]}"; then
        echo "Error: unsupported phase '$phase'"
        exit 1
    fi

    if ! contains_value "$phase" "${REQUESTED_PHASES[@]}"; then
        REQUESTED_PHASES+=("$phase")
    fi
}

add_requested_phases() {
    local phase

    for phase in "$@"; do
        add_requested_phase "$phase"
    done
}

phase_label() {
    case "$1" in
        no-preload)
            echo "shared_preload_libraries enforcement"
            ;;
        standard)
            echo "standard suite"
            ;;
        host-guc)
            echo "pg_durable.host precedence"
            ;;
        connlimit-backpressure)
            echo "connection limit backpressure"
            ;;
        force-drop)
            echo "force-drop execution fence"
            ;;
        connlimit-timeout)
            echo "connection limit timeout"
            ;;
        new-start-limit)
            echo "new-transaction launch admission control"
            ;;
        connlimit-startup)
            echo "connection limit startup validation"
            ;;
        reconcile)
            echo "reconcile orphans"
            ;;
        heartbeat-interval)
            echo "worker heartbeat interval"
            ;;
        http-custom-domains)
            echo "HTTP custom domain allowlist"
            ;;
        http-empty-domains)
            echo "HTTP empty domain allowlist (deny all)"
            ;;
        http-disabled)
            echo "HTTP disabled (explicit startup policy)"
            ;;
        http-allow-all)
            echo "HTTP unrestricted startup policy"
            ;;
        http-concurrency)
            echo "HTTP concurrency and nonblocking admission"
            ;;
        *)
            echo "$1"
            ;;
    esac
}

phase_for_test() {
    case "$1" in
        "$NO_PRELOAD_TEST")
            echo "no-preload"
            ;;
        17_superuser_guc)
            echo "superuser-guc-off"
            ;;
        67_host_guc)
            echo "host-guc"
            ;;
        44_connection_limit_backpressure)
            echo "connlimit-backpressure"
            ;;
        78_multi_database_force_drop|79_multi_database_remote_origin|82_multi_database_ddl_cycle|83_multi_database_same_oid|84_multi_database_metadata_fence|86_multi_database_untrusted_origin)
            echo "force-drop"
            ;;
        45_connection_limit_timeout)
            echo "connlimit-timeout"
            ;;
        66_new_transaction_launch_limit)
            echo "new-start-limit"
            ;;
        46_connection_limit_startup_validation)
            echo "connlimit-startup"
            ;;
        54_reconcile_orphans|76_multi_database_reconcile|95_start_limits_rollback_cleanup|96_start_limits_failed_metadata_cleanup)
            echo "reconcile"
            ;;
        88_multi_database_maintenance_backlog)
            echo "maintenance-backlog"
            ;;
        99_heartbeat_interval)
            echo "heartbeat-interval"
            ;;
        69_http_allowed_domains)
            echo "http-custom-domains"
            ;;
        70_http_allowed_domains_empty)
            echo "http-empty-domains"
            ;;
        47_http_dsl_disabled)
            echo "http-disabled"
            ;;
        48_http_allow_all|80_multi_database_http_origin|85_multi_database_http_admission)
            echo "http-allow-all"
            ;;
        90_http_concurrency|91_http_policies|92_http_restart|93_http_admission_progress)
            echo "http-concurrency"
            ;;
        *)
            echo "standard"
            ;;
    esac
}

while [[ $# -gt 0 ]]; do
    case "$1" in
        --keep)
            KEEP_RUNNING=true
            shift
            ;;
        --clean)
            CLEAN_START=true
            shift
            ;;
        --verbose|-v)
            VERBOSE=true
            shift
            ;;
        --include-shapes)
            INCLUDE_SHAPES=true
            shift
            ;;
        --pg-version)
            if [ $# -lt 2 ] || ! [[ "$2" =~ ^[0-9]+$ ]]; then
                echo "Error: --pg-version requires a numeric argument"
                exit 1
            fi
            PG_VERSION="$2"
            shift 2
            ;;
        --default-build-phases)
            EXPLICIT_PHASES=true
            add_requested_phases "${DEFAULT_BUILD_PHASES[@]}"
            shift
            ;;
        --http-disabled)
            EXPLICIT_PHASES=true
            add_requested_phase "http-disabled"
            shift
            ;;
        --http-allow-all)
            EXPLICIT_PHASES=true
            add_requested_phase "http-allow-all"
            shift
            ;;
        --help|-h)
            print_usage
            exit 0
            ;;
        --*)
            echo "Error: unknown option '$1'"
            exit 1
            ;;
        *)
            if [ -z "$TEST_FILTER" ]; then
                TEST_FILTER="$1"
            elif [ "$REPEAT_COUNT" = "1" ]; then
                REPEAT_COUNT="$1"
            else
                echo "Error: unexpected argument '$1'"
                exit 1
            fi
            shift
            ;;
    esac
done

if ! [[ "$REPEAT_COUNT" =~ ^[0-9]+$ ]] || [ "$REPEAT_COUNT" -lt 1 ]; then
    echo "Error: repeat_count must be a positive integer"
    exit 1
fi

lock_local_postgres "$SCRIPT_DIR/test-e2e-local.sh"

PG_PORT="$((28800 + PG_VERSION))"
DATA_DIR="$PGRX_HOME/data-$PG_VERSION"
LOG_FILE="$PGRX_HOME/$PG_VERSION.log"
CONF_FILE="$DATA_DIR/postgresql.conf"

shopt -s nullglob
PGRX_CANDIDATES=("$PGRX_HOME"/"$PG_VERSION".*/pgrx-install/bin)
shopt -u nullglob
if [ "${#PGRX_CANDIDATES[@]}" -eq 0 ]; then
    echo "Error: pgrx PostgreSQL $PG_VERSION not installed"
    echo "Run: cargo pgrx init"
    exit 1
fi

PGRX_BIN="${PGRX_CANDIDATES[0]}"
PSQL="$PGRX_BIN/psql"
PG_CTL="$PGRX_BIN/pg_ctl"
PG_ISREADY="$PGRX_BIN/pg_isready"
PG_CONFIG="$PGRX_BIN/pg_config"

stop_server() {
    if [ -d "$DATA_DIR" ] && "$PG_CTL" status -D "$DATA_DIR" >/dev/null 2>&1; then
        echo -e "${YELLOW}Stopping PostgreSQL...${NC}"
        # Attempt a graceful fast stop (30 s timeout). If it does not complete
        # in time (e.g. a stuck pg_durable_worker), fall back to immediate mode
        # so the next start is not blocked by a stale postmaster.pid.
        if ! "$PG_CTL" -D "$DATA_DIR" stop -m fast -t 30 >/dev/null 2>&1; then
            echo -e "${RED}Fast stop timed out; falling back to immediate stop${NC}"
            "$PG_CTL" -D "$DATA_DIR" stop -m immediate >/dev/null 2>&1 || true
        fi
        sleep 1
    fi
}

cleanup() {
    if [ -n "$MATRIX_SQL_DIR" ]; then
        rm -f -- "$MATRIX_SQL_DIR"/gen-*.sql "$MATRIX_SQL_DIR"/sem-*.sql "$MATRIX_SQL_DIR"/meta-*.sql
        rmdir -- "$MATRIX_SQL_DIR"
    fi

    if [ "$KEEP_RUNNING" = false ]; then
        stop_server
        return
    fi

    echo ""
    echo -e "${GREEN}PostgreSQL left running on port $PG_PORT${NC}"
    echo "Connect: $PSQL -h localhost -p $PG_PORT -d $PG_DB"
    echo "Logs:    tail -f $LOG_FILE"
    echo "Stop:    ./scripts/pg-stop.sh"
    warn_unreserved_postgres
}

trap cleanup EXIT

remove_conf_key() {
    local key="$1"
    local escaped_key="${key//./\\.}"
    sed -i.bak "/^[#[:space:]]*${escaped_key}[[:space:]]*=/d" "$CONF_FILE"
}

set_conf_line() {
    remove_conf_key "$1"
    echo "$1 = $2" >> "$CONF_FILE"
}

clear_connlimit_gucs() {
    sed -i.bak '/^[#[:space:]]*pg_durable\.max_/d; /^[#[:space:]]*pg_durable\.execution_/d; /^[#[:space:]]*pg_durable\.new_transaction_/d; /^[#[:space:]]*pg_durable\.reconcile_/d; /^[#[:space:]]*pg_durable\.retention_/d; /^[#[:space:]]*pg_durable\.heartbeat_/d' "$CONF_FILE"
}

ensure_data_dir() {
    if [ ! -d "$DATA_DIR" ]; then
        echo "Initializing database..."
        "$PGRX_BIN/initdb" -D "$DATA_DIR" -U postgres --no-locale -E UTF8 >/dev/null 2>&1
    fi
}

wait_for_server() {
    local attempts=0

    until "$PG_ISREADY" -h localhost -p "$PG_PORT" -U "$PG_USER" -q >/dev/null 2>&1; do
        attempts=$((attempts + 1))
        if [ "$attempts" -ge 60 ]; then
            echo "PostgreSQL did not become ready on port $PG_PORT"
            exit 1
        fi
        sleep 0.5
    done
}

restart_server() {
    stop_server
    echo -e "${YELLOW}Starting PostgreSQL...${NC}"
    if [ -n "${SERVER_PGHOST:-}" ]; then
        PGHOST="$SERVER_PGHOST" "$PG_CTL" -D "$DATA_DIR" -l "$LOG_FILE" start >/dev/null 2>&1
    else
        "$PG_CTL" -D "$DATA_DIR" -l "$LOG_FILE" start >/dev/null 2>&1
    fi
    wait_for_server
}

assert_http_startup_rejected() (
    parameter="$1"
    invalid_value="$2"
    # Scope the restoration trap to this probe, leaving the runner's EXIT trap intact.
    config_backup=$(mktemp "$DATA_DIR/http-startup.XXXXXX") || exit 1
    if ! cp "$CONF_FILE" "$config_backup"; then
        rm -f -- "$config_backup"
        exit 1
    fi
    startup_log="$config_backup.log"

    restore_startup_config() {
        result=$?
        stop_server
        if "$PG_CTL" status -D "$DATA_DIR" >/dev/null 2>&1; then
            echo "TEST FAILED: could not stop PostgreSQL after the invalid-config probe"
            result=1
        fi
        if ! cp "$config_backup" "$CONF_FILE"; then
            echo "TEST FAILED: could not restore $CONF_FILE; backup retained at $config_backup"
            exit 1
        fi
        rm -f -- "$config_backup" "$startup_log" || result=1
        exit "$result"
    }

    trap restore_startup_config EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM

    stop_server
    if "$PG_CTL" status -D "$DATA_DIR" >/dev/null 2>&1; then
        echo "TEST FAILED: PostgreSQL must be stopped before the invalid-config probe"
        exit 1
    fi

    # The last assignment wins. This must reach preload validation rather
    # than ALTER SYSTEM validation or a postgresql.conf syntax error.
    printf "\n%s = '%s'\n" "$parameter" "$invalid_value" >> "$CONF_FILE" || exit 1

    failed=false
    if startup_output=$("$PG_CTL" -D "$DATA_DIR" -l "$startup_log" -w -t 15 start 2>&1); then
        echo "TEST FAILED: PostgreSQL accepted an invalid startup value for $parameter"
        failed=true
    fi
    if "$PG_CTL" status -D "$DATA_DIR" >/dev/null 2>&1; then
        echo "TEST FAILED: PostgreSQL is still running after the invalid-config startup"
        failed=true
    fi
    if ! grep -Eq "(ERROR|FATAL):[[:space:]]+invalid value for parameter \"${parameter//./[.]}\"" "$startup_log"; then
        echo "TEST FAILED: startup did not report the expected $parameter error"
        failed=true
    fi

    if [ "$failed" = true ] || [ "$VERBOSE" = true ]; then
        printf '%s\n' "$startup_output"
        if [ -f "$startup_log" ]; then
            tail -40 "$startup_log"
        fi
    fi
    [ "$failed" = false ]
)

build_extension() {
    echo "Building and installing extension..."
    cd "$PROJECT_DIR"
    cargo pgrx install --pg-config="$PG_CONFIG" --no-default-features --features "pg${PG_VERSION}" >/dev/null 2>&1
}

show_version_once() {
    if [ "$VERSION_SHOWN" = false ]; then
        echo -n "pg_durable version: "
        "$PSQL" -h localhost -p "$PG_PORT" -U "$PG_USER" -d "$PG_DB" -t -c "SELECT df.version();" 2>/dev/null | tr -d ' \n'
        echo ""
        VERSION_SHOWN=true
    fi
}

grant_e2e_df_usage() {
    "$PSQL" -h localhost -p "$PG_PORT" -U "$PG_USER" -d "$PG_DB" \
        -c "SELECT df.grant_usage('$E2E_USER', include_http => true);" >/dev/null 2>&1
}

ensure_e2e_role() {
    if [ "$E2E_ROLE_ENSURED" = false ]; then
        "$PSQL" -h localhost -p "$PG_PORT" -U "$PG_USER" -d "$PG_DB" <<'SQL' >/dev/null
DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'df_e2e_user') THEN
        CREATE ROLE df_e2e_user LOGIN;
    END IF;
END $$;
GRANT USAGE, CREATE ON SCHEMA public TO df_e2e_user;
GRANT ALL ON ALL TABLES IN SCHEMA public TO df_e2e_user;
ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT ALL ON TABLES TO df_e2e_user;
SQL

        E2E_ROLE_ENSURED=true
    fi

    grant_e2e_df_usage
}

wait_for_worker_ready() {
    local ready="f"
    local attempts=0
    local dx_schema=""

    while [ "$attempts" -lt 120 ]; do
        # Resolve the duroxide provider schema via df.duroxide_schema().
        # Falls back to the legacy 'duroxide' schema when the helper is absent
        # (extension not yet created, or installs predating the helper).
        dx_schema=$("$PSQL" -h localhost -p "$PG_PORT" -U "$PG_USER" -d "$PG_DB" -Atqc "SELECT df.duroxide_schema();" 2>/dev/null | tr -d ' \n' || true)
        if [ -z "$dx_schema" ]; then
            dx_schema="duroxide"
        fi
        ready=$("$PSQL" -h localhost -p "$PG_PORT" -U "$PG_USER" -d "$PG_DB" -Atqc "SELECT CASE WHEN EXISTS (SELECT 1 FROM information_schema.tables WHERE table_schema = '$dx_schema' AND table_name = '_worker_ready') THEN EXISTS(SELECT 1 FROM $dx_schema._worker_ready WHERE schema_version >= 1) ELSE FALSE END;" 2>/dev/null | tr -d ' \n' || true)
        if [ "$ready" = "t" ]; then
            return
        fi
        sleep 0.5
        attempts=$((attempts + 1))
    done

    echo "Background worker did not become ready. Check server logs."
    exit 1
}

recreate_extension() {
    # Run DROP and CREATE in one transaction so the BGW's migration runner
    # cannot race between them. The migration runner creates
    # "CREATE SCHEMA IF NOT EXISTS duroxide" independently, which would cause
    # CREATE EXTENSION to fail with "schema already exists" if there is any gap.
    #
    # Note: prepare_phase drops the extension *before* the server restart so
    # the BGW boots into a clean database and does not start processing before
    # this function runs.  That means the DROP here is always a no-op in normal
    # usage.  It is kept so that recreate_extension remains self-contained and
    # safe to call independently (e.g. from a future caller that skips the
    # pre-restart drop).
    "$PSQL" -h localhost -p "$PG_PORT" -U "$PG_USER" -d "$PG_DB" <<'SQL' >/dev/null 2>&1
BEGIN;
DROP EXTENSION IF EXISTS pg_durable CASCADE;
CREATE EXTENSION pg_durable;
COMMIT;
SQL
}

configure_phase() {
    local phase="$1"

    ensure_data_dir
    SERVER_PGHOST=""
    # Clear stale ALTER SYSTEM overrides from prior phases/runs.
    : > "$DATA_DIR/postgresql.auto.conf"
    set_conf_line "port" "$PG_PORT"
    clear_connlimit_gucs
    remove_conf_key "log_connections"
    remove_conf_key "pg_durable.host"
    remove_conf_key "pg_durable.http_allowed_domains"
    remove_conf_key "pg_durable.http_security"
    set_conf_line "pg_durable.http_allowed_domains" "'$PG_DURABLE_TEST_HTTP_DOMAINS'"
    # Match scripts/pg-common.sh so the shared pgrx cluster keeps a usable socket
    # directory for `make installcheck` after an E2E run.
    set_conf_line "unix_socket_directories" "'$PGRX_HOME'"

    case "$phase" in
        no-preload)
            remove_conf_key "shared_preload_libraries"
            ;;
        standard)
            set_conf_line "shared_preload_libraries" "'pg_durable'"
            set_conf_line "pg_durable.worker_role" "'postgres'"
            set_conf_line "pg_durable.database" "'postgres'"
            set_conf_line "pg_durable.enable_superuser_instances" "on"
            set_conf_line "log_connections" "on"
            ;;
        host-guc)
            set_conf_line "shared_preload_libraries" "'pg_durable'"
            set_conf_line "pg_durable.worker_role" "'postgres'"
            set_conf_line "pg_durable.database" "'postgres'"
            set_conf_line "pg_durable.host" "'$PGRX_HOME'"
            set_conf_line "pg_durable.enable_superuser_instances" "on"
            SERVER_PGHOST="does-not-resolve.invalid"
            ;;
        superuser-guc-off)
            set_conf_line "shared_preload_libraries" "'pg_durable'"
            set_conf_line "pg_durable.worker_role" "'postgres'"
            set_conf_line "pg_durable.database" "'postgres'"
            # Remove any previous override so the GUC defaults to off
            remove_conf_key "pg_durable.enable_superuser_instances"
            ;;
        connlimit-backpressure)
            set_conf_line "shared_preload_libraries" "'pg_durable'"
            set_conf_line "pg_durable.worker_role" "'postgres'"
            set_conf_line "pg_durable.database" "'postgres'"
            set_conf_line "pg_durable.enable_superuser_instances" "on"
            set_conf_line "pg_durable.max_user_connections" "2"
            ;;
        force-drop|connlimit-timeout)
            set_conf_line "shared_preload_libraries" "'pg_durable'"
            set_conf_line "pg_durable.worker_role" "'postgres'"
            set_conf_line "pg_durable.database" "'postgres'"
            set_conf_line "pg_durable.enable_superuser_instances" "on"
            set_conf_line "pg_durable.max_user_connections" "1"
            if [ "$phase" = "connlimit-timeout" ]; then
                set_conf_line "pg_durable.execution_acquire_timeout" "2"
            else
                set_conf_line "pg_durable.reconcile_interval" "0"
            fi
            ;;
        new-start-limit)
            set_conf_line "shared_preload_libraries" "'pg_durable'"
            set_conf_line "pg_durable.worker_role" "'postgres'"
            set_conf_line "pg_durable.database" "'postgres'"
            set_conf_line "pg_durable.enable_superuser_instances" "on"
            set_conf_line "pg_durable.max_new_transaction_starts" "2"
            set_conf_line "pg_durable.new_transaction_start_timeout" "2"
            ;;
        connlimit-startup)
            set_conf_line "shared_preload_libraries" "'pg_durable'"
            set_conf_line "pg_durable.worker_role" "'postgres'"
            set_conf_line "pg_durable.database" "'postgres'"
            set_conf_line "pg_durable.enable_superuser_instances" "on"
            set_conf_line "pg_durable.max_duroxide_connections" "1"
            ;;
        reconcile|maintenance-backlog)
            set_conf_line "shared_preload_libraries" "'pg_durable'"
            set_conf_line "pg_durable.worker_role" "'postgres'"
            set_conf_line "pg_durable.database" "'postgres'"
            set_conf_line "pg_durable.enable_superuser_instances" "on"
            # Short reconcile cadence and zero retention so a pass acts within the
            # test window instead of the conservative production defaults
            # (retention_days=0 makes an aged-out orphan eligible at once).
            if [ "$phase" = "maintenance-backlog" ]; then
                set_conf_line "pg_durable.reconcile_interval" "60"
                set_conf_line "pg_durable.retention_days" "30"
            else
                set_conf_line "pg_durable.reconcile_interval" "2"
                set_conf_line "pg_durable.retention_days" "0"
            fi
            ;;
        heartbeat-interval)
            set_conf_line "shared_preload_libraries" "'pg_durable'"
            set_conf_line "pg_durable.worker_role" "'postgres'"
            set_conf_line "pg_durable.database" "'postgres'"
            set_conf_line "pg_durable.enable_superuser_instances" "on"
            set_conf_line "pg_durable.heartbeat_interval" "1"
            ;;
        http-custom-domains|http-disabled)
            set_conf_line "shared_preload_libraries" "'pg_durable'"
            set_conf_line "pg_durable.worker_role" "'postgres'"
            set_conf_line "pg_durable.database" "'postgres'"
            set_conf_line "pg_durable.enable_superuser_instances" "on"
            set_conf_line "pg_durable.http_allowed_domains" "'example.com'"
            ;;
        http-empty-domains|http-allow-all|http-concurrency)
            set_conf_line "shared_preload_libraries" "'pg_durable'"
            set_conf_line "pg_durable.worker_role" "'postgres'"
            set_conf_line "pg_durable.database" "'postgres'"
            set_conf_line "pg_durable.enable_superuser_instances" "on"
            set_conf_line "pg_durable.http_allowed_domains" "''"
            if [ "$phase" = "http-allow-all" ]; then
                set_conf_line "pg_durable.max_user_connections" "1"
                set_conf_line "pg_durable.reconcile_interval" "0"
            elif [ "$phase" = "http-concurrency" ]; then
                set_conf_line "pg_durable.max_activity_concurrency" "4"
                set_conf_line "pg_durable.max_http_concurrency" "1"
                set_conf_line "pg_durable.reconcile_interval" "0"
            fi
            ;;
    esac

    case "$phase" in
        http-disabled)
            set_conf_line "pg_durable.http_security" "'disabled'"
            ;;
        http-allow-all|http-concurrency)
            set_conf_line "pg_durable.http_security" "'unrestricted'"
            ;;
    esac
}

prepare_phase() {
    local phase="$1"

    configure_phase "$phase"

    # Drop the extension (and its owned duroxide schema) *before* restarting so
    # the BGW cannot find a pre-existing pg_durable extension on the next boot
    # and race past its "waiting for CREATE EXTENSION" poll loop before
    # recreate_extension runs.  This is intentionally done here rather than
    # inside recreate_extension: by the time that function runs the server is
    # already up and the BGW is live, so there would be a window for the race.
    # recreate_extension's own DROP is therefore always a no-op in practice —
    # see the comment there for details.  The || true makes this a no-op when
    # the server is not yet running (e.g. first phase on a clean data dir).
    "$PSQL" -h localhost -p "$PG_PORT" -U "$PG_USER" -d "$PG_DB" \
        -c "DROP EXTENSION IF EXISTS pg_durable CASCADE; DROP SCHEMA IF EXISTS duroxide CASCADE;" \
        >/dev/null 2>&1 || true

    if [ "$phase" = "http-custom-domains" ]; then
        echo "Checking invalid HTTP startup setting rejection..."
        assert_http_startup_rejected "pg_durable.http_allowed_domains" "example.com,https://api.github.com" || exit 1
        assert_http_startup_rejected "pg_durable.http_security" "disable" || exit 1
    fi

    if [ -f "$LOG_FILE" ]; then
        PHASE_LOG_MARK=$(wc -l < "$LOG_FILE")
    else
        PHASE_LOG_MARK=0
    fi

    restart_server

    if [ "$phase" = "no-preload" ]; then
        "$PSQL" -h localhost -p "$PG_PORT" -U "$PG_USER" -d "$PG_DB" -c "DROP EXTENSION IF EXISTS pg_durable CASCADE;" >/dev/null 2>&1
        return
    fi

    recreate_extension
    show_version_once

    case "$phase" in
        standard)
            if [ "$SETUP_PLAYGROUND_APPLIED" = false ]; then
                "$PSQL" -h localhost -p "$PG_PORT" -U "$PG_USER" -d "$PG_DB" -v ON_ERROR_STOP=1 -f "$SQL_DIR/$SETUP_TEST.sql" >/dev/null
                SETUP_PLAYGROUND_APPLIED=true
                E2E_ROLE_ENSURED=true
            else
                ensure_e2e_role
                wait_for_worker_ready
            fi
            ;;
        host-guc|connlimit-backpressure|force-drop|connlimit-timeout)
            ensure_e2e_role
            wait_for_worker_ready
            ;;
        new-start-limit)
            if [ "$SETUP_PLAYGROUND_APPLIED" = false ]; then
                "$PSQL" -h localhost -p "$PG_PORT" -U "$PG_USER" -d "$PG_DB" -v ON_ERROR_STOP=1 -f "$SQL_DIR/$SETUP_TEST.sql" >/dev/null
                SETUP_PLAYGROUND_APPLIED=true
                E2E_ROLE_ENSURED=true
            else
                ensure_e2e_role
                wait_for_worker_ready
            fi
            ;;
        superuser-guc-off)
            ensure_e2e_role
            wait_for_worker_ready
            ;;
        connlimit-startup)
            ;;
        reconcile|maintenance-backlog|heartbeat-interval)
            wait_for_worker_ready
            ;;
        http-custom-domains|http-empty-domains|http-disabled|http-allow-all|http-concurrency)
            ensure_e2e_role
            wait_for_worker_ready
            ;;
    esac
}

collect_matched_tests() {
    local test_file
    local test_name

    MATCHED_TESTS=()

    for test_file in "$SQL_DIR"/*.sql; do
        [ -f "$test_file" ] || continue
        test_name=$(basename "$test_file" .sql)

        if [ "$test_name" = "$SETUP_TEST" ]; then
            continue
        fi

        if [ -n "$TEST_FILTER" ] && [[ "$test_name" != *"$TEST_FILTER"* ]]; then
            continue
        fi

        MATCHED_TESTS+=("$test_file")
    done

    if [ "$INCLUDE_SHAPES" = true ]; then
        MATRIX_SQL_DIR=$(mktemp -d "${TMPDIR:-/tmp}/pg-durable-matrix.XXXXXX")
        python3 "$MATRIX_RUNNER" --out "$MATRIX_SQL_DIR"

        for test_file in "$MATRIX_SQL_DIR"/*.sql; do
            [ -f "$test_file" ] || continue
            test_name=$(basename "$test_file" .sql)

            if [ -n "$TEST_FILTER" ] && [[ "$test_name" != *"$TEST_FILTER"* ]]; then
                continue
            fi

            MATCHED_TESTS+=("$test_file")
        done
    fi

    if [ "${#MATCHED_TESTS[@]}" -eq 0 ]; then
        echo "Error: no E2E tests matched the current selection"
        exit 1
    fi
}

phase_has_tests() {
    local phase="$1"
    local test_file
    local test_name

    for test_file in "${MATCHED_TESTS[@]}"; do
        test_name=$(basename "$test_file" .sql)
        if [ "$(phase_for_test "$test_name")" = "$phase" ]; then
            return 0
        fi
    done

    return 1
}

select_active_phases() {
    local phase

    ACTIVE_PHASES=()

    for phase in "${ALL_PHASES[@]}"; do
        if [ "$EXPLICIT_PHASES" = true ]; then
            if contains_value "$phase" "${REQUESTED_PHASES[@]}" && phase_has_tests "$phase"; then
                ACTIVE_PHASES+=("$phase")
            fi
        else
            if phase_has_tests "$phase"; then
                ACTIVE_PHASES+=("$phase")
            fi
        fi
    done

    if [ "${#ACTIVE_PHASES[@]}" -eq 0 ]; then
        echo "Error: selected phases contain no matching tests"
        exit 1
    fi
}

print_failure_excerpt() {
    local output="$1"
    local excerpt

    excerpt=$(printf '%s\n' "$output" | grep -E "(NOTICE|ERROR|TEST FAILED)" | tail -15 || true)
    if [ -n "$excerpt" ]; then
        printf '%s\n' "$excerpt"
    else
        printf '%s\n' "$output" | tail -15
    fi
}

check_expected_warning_fragments() {
    local test_file="$1"
    local output="$2"
    local fragment

    while IFS= read -r fragment; do
        [ -n "$fragment" ] || continue
        if [[ "$output" != *"$fragment"* ]]; then
            echo "    Missing expected warning fragment: $fragment"
            return 1
        fi
    done < <(sed -n 's/^-- EXPECT WARNING: //p' "$test_file")

    return 0
}

assert_application_names_logged() {
    local expected_names=(
        "pg_durable:worker:management"
        "pg_durable:worker:poll"
        "pg_durable:worker:duroxide"
        "pg_durable:worker:workflow-sql"
        "pg_durable:backend:duroxide"
        "pg_durable:backend:monitoring"
        "pg_durable:backend:new-transaction"
    )
    local missing_names=()
    local application_name
    local needle

    for application_name in "${expected_names[@]}"; do
        needle="application_name=$application_name"
        if ! awk -v start="$PHASE_LOG_MARK" -v needle="$needle" \
            'NR > start && index($0, needle) { found = 1 } END { exit(found ? 0 : 1) }' \
            "$LOG_FILE"; then
            missing_names+=("$application_name")
        fi
    done

    if [ "${#missing_names[@]}" -eq 0 ]; then
        return 0
    fi

    echo ""
    echo "    Missing connection log application names:"
    printf '      %s\n' "${missing_names[@]}"
    echo "    pg_durable connection authorization entries for this phase:"
    awk -v start="$PHASE_LOG_MARK" \
        'NR > start && /connection authorized:/ && /application_name=pg_durable:/ { print "      " $0 }' \
        "$LOG_FILE" | tail -20
    return 1
}

run_http_origin_test() (
    local work_dir mock_pid attempt
    local previous_ssl_cert_file="${SSL_CERT_FILE-}"
    work_dir=$(mktemp -d)
    openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj /CN=127.0.0.1 \
        -addext 'subjectAltName=IP:127.0.0.1' \
        -keyout "$work_dir/key.pem" -out "$work_dir/cert.pem" >"$work_dir/cert.log" 2>&1 || {
        cat "$work_dir/cert.log"
        rm -f -- "$work_dir/key.pem" "$work_dir/cert.pem" "$work_dir/cert.log"
        rmdir -- "$work_dir"
        return 1
    }
    python3 "$PROJECT_DIR/tests/e2e/http_origin_server.py" \
        "$work_dir/port" "$work_dir/cert.pem" "$work_dir/key.pem" >"$work_dir/server.log" 2>&1 &
    mock_pid=$!
    cleanup_origin_mock() {
        local result=$?
        stop_server
        kill "$mock_pid" 2>/dev/null || true
        wait "$mock_pid" 2>/dev/null || true
        rm -f -- "$work_dir/port" "$work_dir/server.log" "$work_dir/key.pem" "$work_dir/cert.pem" "$work_dir/cert.log" "$work_dir/requests.json" "$work_dir/requests.tmp" "$work_dir/capacity-release" "$work_dir/cancel-release"
        rmdir -- "$work_dir"
        if [ -n "$previous_ssl_cert_file" ]; then
            export SSL_CERT_FILE="$previous_ssl_cert_file"
        else
            unset SSL_CERT_FILE
        fi
        restart_server
        wait_for_worker_ready
        exit "$result"
    }
    trap cleanup_origin_mock EXIT
    for attempt in $(seq 1 100); do
        if [ -s "$work_dir/port" ]; then
            export PGDURABLE_TEST_HTTP_PORT
            PGDURABLE_TEST_HTTP_PORT=$(cat "$work_dir/port")
            export PGDURABLE_TEST_SERVER_LOG="$LOG_FILE"
            export PGDURABLE_TEST_HTTP_COUNTS="$work_dir/requests.json"
            export PGDURABLE_TEST_HTTP_RELEASE="$work_dir/capacity-release"
            export PGDURABLE_TEST_HTTP_CANCEL_RELEASE="$work_dir/cancel-release"
            export PGDURABLE_TEST_HTTP_RESTARTED=false
            export SSL_CERT_FILE="$work_dir/cert.pem"
            restart_server
            wait_for_worker_ready
            run_test_file "$1" || return $?
            if [ "$(basename "$1" .sql)" = "92_http_restart" ]; then
                stop_server
                printf 'release\n' > "$work_dir/capacity-release"
                python3 - "$PGDURABLE_TEST_HTTP_PORT" "$work_dir/cert.pem" "$work_dir/capacity-release" <<'PY' || return $?
import http.client
import pathlib
import ssl
import sys
import time

context = ssl.create_default_context(cafile=sys.argv[2])
deadline = time.monotonic() + 10
while True:
    connection = http.client.HTTPSConnection("127.0.0.1", int(sys.argv[1]), context=context, timeout=5)
    try:
        connection.request("POST", "/reset-capacity", body=b"")
        response = connection.getresponse()
        response.read()
        status = response.status
    finally:
        connection.close()
    if status == 204:
        pathlib.Path(sys.argv[3]).unlink()
        break
    if status != 409 or time.monotonic() >= deadline:
        raise SystemExit(f"TEST FAILED: old HTTP fixture requests did not drain (status {status})")
    time.sleep(0.025)
PY
                restart_server
                wait_for_worker_ready
                export PGDURABLE_TEST_HTTP_RESTARTED=true
                run_test_file "$1" || return $?
            fi
            return 0
        fi
        if ! kill -0 "$mock_pid" 2>/dev/null; then
            cat "$work_dir/server.log"
            echo "TEST FAILED: HTTP origin mock exited before readiness"
            return 1
        fi
        sleep 0.05
    done
    echo "TEST FAILED: HTTP origin mock readiness timed out"
    return 1
)

run_test_file() {
    local test_file="$1"
    local test_name
    local output

    test_name=$(basename "$test_file" .sql)

    if [ "$test_name" = "93_http_admission_progress" ] && [ -z "${PGDURABLE_TEST_HTTP_PORT:-}" ]; then
        set_conf_line "pg_durable.max_activity_concurrency" "2"
        set_conf_line "pg_durable.max_http_concurrency" "1"
        run_http_origin_test "$test_file"
        return $?
    fi

    if [[ "$test_name" = "91_http_policies" || "$test_name" = "92_http_restart" ]] && [ -z "${PGDURABLE_TEST_HTTP_PORT:-}" ]; then
        set_conf_line "pg_durable.max_activity_concurrency" "6"
        if [ "$test_name" = "91_http_policies" ]; then
            set_conf_line "pg_durable.max_http_concurrency" "4"
        else
            set_conf_line "pg_durable.max_http_concurrency" "3"
        fi
        run_http_origin_test "$test_file"
        return $?
    fi

    if [ "$test_name" = "90_http_concurrency" ] && [ -z "${PGDURABLE_TEST_HTTP_PORT:-}" ]; then
        local http_limit
        for http_limit in 1 2; do
            echo "  Testing HTTP ceiling $http_limit with four activity slots"
            set_conf_line "pg_durable.max_http_concurrency" "$http_limit"
            run_http_origin_test "$test_file" || return $?
        done
        return 0
    fi

    if [[ "$test_name" = "80_multi_database_http_origin" || "$test_name" = "85_multi_database_http_admission" ]] && [ -z "${PGDURABLE_TEST_HTTP_PORT:-}" ]; then
        run_http_origin_test "$test_file"
        return $?
    fi

    printf "  %-45s ... " "$test_name"

    if [ "$VERBOSE" = true ]; then
        echo ""
        if output=$("$PSQL" -h localhost -p "$PG_PORT" -U "$PG_USER" -d "$PG_DB" -v ON_ERROR_STOP=1 -v client_min_messages=notice -f "$test_file" 2>&1); then
            printf '%s\n' "$output"
            if ! check_expected_warning_fragments "$test_file" "$output"; then
                echo -e "  ${RED}FAIL${NC}"
                return 1
            fi
            echo -e "  ${GREEN}PASS${NC}"
            return 0
        fi

        printf '%s\n' "$output"
        echo -e "  ${RED}FAIL${NC}"
        return 1
    fi

    if output=$("$PSQL" -h localhost -p "$PG_PORT" -U "$PG_USER" -d "$PG_DB" -v ON_ERROR_STOP=1 -f "$test_file" 2>&1); then
        if printf '%s\n' "$output" | grep -q "TEST FAILED"; then
            echo -e "${RED}FAIL${NC}"
            print_failure_excerpt "$output"
            return 1
        fi

        if ! check_expected_warning_fragments "$test_file" "$output"; then
            echo -e "${RED}FAIL${NC}"
            print_failure_excerpt "$output"
            return 1
        fi

        echo -e "${GREEN}PASS${NC}"
        return 0
    fi

    echo -e "${RED}FAIL${NC}"
    print_failure_excerpt "$output"
    return 1
}

run_phase() {
    local phase="$1"
    local phase_passed=0
    local phase_failed=0
    local test_file
    local test_name
    local phase_tests=()

    for test_file in "${MATCHED_TESTS[@]}"; do
        test_name=$(basename "$test_file" .sql)
        if [ "$(phase_for_test "$test_name")" = "$phase" ]; then
            phase_tests+=("$test_file")
        fi
    done

    if [ "${#phase_tests[@]}" -eq 0 ]; then
        return
    fi

    echo ""
    echo -e "${CYAN}=== $(phase_label "$phase") ===${NC}"
    prepare_phase "$phase"

    for test_file in "${phase_tests[@]}"; do
        if run_test_file "$test_file"; then
            phase_passed=$((phase_passed + 1))
        else
            phase_failed=$((phase_failed + 1))
        fi
    done

    if [ "$phase" = "standard" ] && [ -z "$TEST_FILTER" ]; then
        printf "  %-45s ... " "application_name_connection_logs"
        if assert_application_names_logged; then
            echo -e "${GREEN}PASS${NC}"
            phase_passed=$((phase_passed + 1))
        else
            echo -e "${RED}FAIL${NC}"
            phase_failed=$((phase_failed + 1))
        fi
    fi

    TOTAL_PASSED=$((TOTAL_PASSED + phase_passed))
    TOTAL_FAILED=$((TOTAL_FAILED + phase_failed))

    echo -e "  Phase result: ${GREEN}${phase_passed} passed${NC}, ${RED}${phase_failed} failed${NC}"
}

restore_keep_running_state() {
    if [ "$KEEP_RUNNING" = true ] && [ "${#ACTIVE_PHASES[@]}" -gt 1 ]; then
        echo ""
        echo -e "${YELLOW}Restoring standard PostgreSQL state for investigation...${NC}"
        prepare_phase "standard"
    fi
}

collect_matched_tests
select_active_phases

echo "================================================"
echo "pg_durable E2E Tests (Local)"
echo -e "PostgreSQL: ${CYAN}PG${PG_VERSION}${NC} (port ${PG_PORT})"
if [ -n "$TEST_FILTER" ]; then
    echo -e "Filter: ${CYAN}$TEST_FILTER${NC}"
fi
if [ "$REPEAT_COUNT" -gt 1 ]; then
    echo -e "Repeat: ${CYAN}$REPEAT_COUNT times${NC}"
fi
echo -e "Phases: ${CYAN}${ACTIVE_PHASES[*]}${NC}"
if [ "$KEEP_RUNNING" = true ]; then
    echo -e "Mode: ${YELLOW}Keep server running after tests${NC}"
fi
if [ "$VERBOSE" = true ]; then
    echo -e "Mode: ${YELLOW}Verbose output${NC}"
fi
echo "================================================"
echo ""

if [ "$CLEAN_START" = true ] && [ -d "$DATA_DIR" ]; then
    stop_server
    echo "Removing old data directory..."
    rm -rf "$DATA_DIR"
fi

build_extension
ensure_data_dir

TOTAL_PASSED=0
TOTAL_FAILED=0

for run in $(seq 1 "$REPEAT_COUNT"); do
    if [ "$REPEAT_COUNT" -gt 1 ]; then
        echo -e "${CYAN}=== Run $run of $REPEAT_COUNT ===${NC}"
    fi

    for phase in "${ACTIVE_PHASES[@]}"; do
        run_phase "$phase"
    done

    if [ -z "$TEST_FILTER" ] && contains_value "standard" "${ACTIVE_PHASES[@]}"; then
        echo -e "${CYAN}=== non-superuser worker lifecycle ===${NC}"
        if python3 "$SCRIPT_DIR/worker_role_lifecycle.py" --pg-config "$PG_CONFIG"; then
            TOTAL_PASSED=$((TOTAL_PASSED + 1))
        else
            TOTAL_FAILED=$((TOTAL_FAILED + 1))
        fi
    fi

    if [ "$REPEAT_COUNT" -gt 1 ]; then
        echo ""
    fi
done

restore_keep_running_state

echo "================================================"
if [ "$REPEAT_COUNT" -gt 1 ]; then
    echo "Total Results ($REPEAT_COUNT runs):"
fi
echo -e "Results: ${GREEN}$TOTAL_PASSED passed${NC}, ${RED}$TOTAL_FAILED failed${NC}"
echo "================================================"

[ "$TOTAL_FAILED" -eq 0 ]
