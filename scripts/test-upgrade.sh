#!/bin/bash
# Copyright (c) Microsoft Corporation.
# Licensed under the PostgreSQL License.

# test-upgrade.sh - Test extension upgrade paths
#
# Validates:
#   Scenario A:  Schema produced by ALTER EXTENSION UPDATE matches fresh CREATE EXTENSION
#   Scenario B1: New .so works correctly against all previous versions' schemas
#                (same major version — customers may never run ALTER EXTENSION UPDATE)
#   Scenario B2: Data created under the previous version remains accessible after upgrade
#
# Usage: ./scripts/test-upgrade.sh [options]
#
# Options:
#   --pg-version VER  PostgreSQL major version to use (default: 17)
#   --keep            Leave PostgreSQL running after tests for investigation
#   --verbose         Show SQL output and detailed diff
#   -v                Same as --verbose
#
# Prerequisites:
#   - cargo pgrx init (PostgreSQL installed)
#   - sql/pg_durable--<first>.sql (first version install SQL for current major) exists
#   - Python 3.11+ and the previous release tag (git fetch origin --tags)

set -e

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
PROJECT_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"

. "$SCRIPT_DIR/pg-common.sh"

# Defaults
PG_VERSION="17"
KEEP_RUNNING=false
VERBOSE=false

# Parse arguments
while [[ $# -gt 0 ]]; do
    case $1 in
        --pg-version)
            if ! [[ "${2:-}" =~ ^[0-9]+$ ]]; then
                echo "Error: --pg-version requires a numeric argument, got: ${2:-<missing>}"
                exit 1
            fi
            PG_VERSION="$2"
            shift 2
            ;;
        --keep)
            KEEP_RUNNING=true
            shift
            ;;
        --verbose|-v)
            VERBOSE=true
            shift
            ;;
        *)
            echo "Unknown option: $1"
            exit 1
            ;;
    esac
done

lock_local_postgres "$SCRIPT_DIR/test-upgrade.sh"

# pgrx settings
PGRX_HOME="$HOME/.pgrx"
PG_PORT="$((28800 + PG_VERSION))"

# Find pgrx binaries
PGRX_BIN=$(ls -d "$PGRX_HOME/$PG_VERSION."*/pgrx-install/bin 2>/dev/null | head -1)
if [ -z "$PGRX_BIN" ]; then
    echo "Error: pgrx PostgreSQL $PG_VERSION not installed"
    echo "Run: cargo pgrx init"
    exit 1
fi

PSQL="$PGRX_BIN/psql"
PG_CTL="$PGRX_BIN/pg_ctl"
PG_ISREADY="$PGRX_BIN/pg_isready"
PG_CONFIG="$PGRX_BIN/pg_config"
DATA_DIR="$PGRX_HOME/data-$PG_VERSION"
LOG_FILE="$PGRX_HOME/$PG_VERSION.log"
EXTENSION_DIR=$("$PG_CONFIG" --sharedir)/extension

# Version detection: read current version from Cargo.toml
CURRENT_VERSION=$(grep '^version' "$PROJECT_DIR/Cargo.toml" | head -1 | sed 's/.*"\(.*\)".*/\1/')
CURRENT_MAJOR=$(echo "$CURRENT_VERSION" | cut -d. -f1)

# First pg_durable version in the current provider compatibility line.
# Versions before this are not valid B1/B2 upgrade sources for this line.
# Keep this environment-overridable so downstream forks can reuse this script
# while testing their own provider lineage.
PROVIDER_COMPAT_START_VERSION="${PROVIDER_COMPAT_START_VERSION:-0.2.2}"

version_ge() {
    local left="$1"
    local right="$2"

    [ "$(printf '%s\n%s\n' "$right" "$left" | sort -V | head -1)" = "$right" ]
}

first_fixture_for_major() {
    local target_major="$1"
    local version=""

    for f in "$PROJECT_DIR"/sql/pg_durable--*.sql; do
        local fname
        fname=$(basename "$f")
        if [[ "$fname" =~ ^pg_durable--([0-9]+\.[0-9]+\.[0-9]+)\.sql$ ]]; then
            local candidate="${BASH_REMATCH[1]}"
            local candidate_major
            candidate_major=$(echo "$candidate" | cut -d. -f1)
            if [ "$candidate_major" = "$target_major" ]; then
                version+="$candidate"$'\n'
            fi
        fi
    done

    if [ -n "$version" ]; then
        printf '%s' "$version" | sort -V | head -1
    fi
}

# Selects the best checked-in install fixture to use as the base for
# reconstructing a target version: the highest install fixture (same major)
# that is <= the target version. This lets the harness install a version
# directly from its own fixture (e.g. 0.2.2) instead of always chaining from
# the major's first fixture (0.1.1), which would drag in the pre-provider
# legacy duroxide schema. Versions before PROVIDER_COMPAT_START_VERSION are
# never selected as a base for targets within the provider compatibility line.
base_fixture_for_version() {
    local target_version="$1"
    local target_major
    target_major=$(echo "$target_version" | cut -d. -f1)

    local best=""
    for f in "$PROJECT_DIR"/sql/pg_durable--*.sql; do
        local fname
        fname=$(basename "$f")
        if [[ "$fname" =~ ^pg_durable--([0-9]+\.[0-9]+\.[0-9]+)\.sql$ ]]; then
            local candidate="${BASH_REMATCH[1]}"
            local candidate_major
            candidate_major=$(echo "$candidate" | cut -d. -f1)
            [ "$candidate_major" = "$target_major" ] || continue
            # Skip fixtures newer than the target.
            version_ge "$target_version" "$candidate" || continue
            # When the target is within the provider compatibility line, never
            # base it on a fixture from before that line started.
            if version_ge "$target_version" "$PROVIDER_COMPAT_START_VERSION" \
               && ! version_ge "$candidate" "$PROVIDER_COMPAT_START_VERSION"; then
                continue
            fi
            if [ -z "$best" ] || version_ge "$candidate" "$best"; then
                best="$candidate"
            fi
        fi
    done

    printf '%s' "$best"
}

# Find the previous version by looking for upgrade SQL scripts
PREV_VERSION=$(for f in "$PROJECT_DIR"/sql/pg_durable--*--"${CURRENT_VERSION}".sql; do
    fname=$(basename "$f")
    if [[ "$fname" =~ ^pg_durable--([0-9]+\.[0-9]+\.[0-9]+)--${CURRENT_VERSION//./\.}\.sql$ ]]; then
        echo "${BASH_REMATCH[1]}"
    fi
done | sort -V | tail -1)

if [ -z "$PREV_VERSION" ]; then
    echo "No upgrade script found for version $CURRENT_VERSION"
    echo "Expected: sql/pg_durable--<prev>--${CURRENT_VERSION}.sql"
    exit 1
fi

FIRST_VERSION=$(first_fixture_for_major "$CURRENT_MAJOR")

if [ -z "$FIRST_VERSION" ]; then
    echo "No install SQL fixture found for major version $CURRENT_MAJOR"
    echo "Expected: sql/pg_durable--<first-version>.sql"
    exit 1
fi

# Discover all previous versions from upgrade scripts (for B1 generalized testing).
# Each upgrade script pg_durable--FROM--TO.sql tells us FROM is a previous version.
# B1 tests the current .so against all previous schemas in the current provider
# compatibility line, not just the immediately previous one.
ALL_PREV_VERSIONS=()
for f in "$PROJECT_DIR"/sql/pg_durable--*--*.sql; do
    fname=$(basename "$f")
    if [[ "$fname" =~ ^pg_durable--([0-9]+\.[0-9]+\.[0-9]+)--([0-9]+\.[0-9]+\.[0-9]+)\.sql$ ]]; then
        from_ver="${BASH_REMATCH[1]}"
        from_major=$(echo "$from_ver" | cut -d. -f1)
        if [ "$from_major" = "$CURRENT_MAJOR" ] && version_ge "$from_ver" "$PROVIDER_COMPAT_START_VERSION"; then
            ALL_PREV_VERSIONS+=("$from_ver")
        fi
    fi
done
IFS=$'\n' ALL_PREV_VERSIONS=($(sort -V -u <<< "${ALL_PREV_VERSIONS[*]}")); unset IFS

HAS_COMPAT_PREV=false
if version_ge "$PREV_VERSION" "$PROVIDER_COMPAT_START_VERSION"; then
    HAS_COMPAT_PREV=true
fi

# Test databases — must use the pg_durable.database (default: postgres)
# since the extension enforces it can only be created in that database.
# Tests run sequentially: create → snapshot → drop → next test.
PG_DB="postgres"

# Colors
RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[0;33m'
CYAN='\033[0;36m'
NC='\033[0m'

echo "================================================"
echo "pg_durable Upgrade Tests"
echo -e "PostgreSQL: ${CYAN}PG${PG_VERSION}${NC} (port ${PG_PORT})"
echo -e "First version (major ${CURRENT_MAJOR}): ${CYAN}${FIRST_VERSION}${NC}"
echo -e "Provider compat start: ${CYAN}${PROVIDER_COMPAT_START_VERSION}${NC}"
if [ "$HAS_COMPAT_PREV" = true ]; then
    echo -e "Scenario A upgrade path: ${CYAN}${PREV_VERSION} → ${CURRENT_VERSION}${NC}"
else
    echo -e "Scenario A upgrade path: ${YELLOW}(previous version ${PREV_VERSION} is before provider compat start; skipped)${NC}"
fi
if [ ${#ALL_PREV_VERSIONS[@]} -gt 0 ]; then
    echo -e "Scenario B1 compat versions: ${CYAN}${ALL_PREV_VERSIONS[*]}${NC}"
else
    echo -e "Scenario B1 compat versions: ${YELLOW}(none in provider compat line; B1 skipped)${NC}"
fi
echo "================================================"
echo ""

# ============================================================================
# Server lifecycle
# ============================================================================

stop_server() {
    if "$PG_ISREADY" -h localhost -p "$PG_PORT" -U postgres &>/dev/null; then
        if ! "$PG_CTL" -D "$DATA_DIR" stop -m fast -t 30 2>/dev/null; then
            echo -e "${RED}Fast stop timed out; falling back to immediate stop${NC}"
            "$PG_CTL" -D "$DATA_DIR" stop -m immediate 2>/dev/null || true
        fi
    fi
}

cleanup_databases() {
    "$PSQL" -h localhost -p "$PG_PORT" -U postgres -d "$PG_DB" \
        -c "DROP EXTENSION IF EXISTS pg_durable CASCADE;" 2>/dev/null || true
}

cleanup() {
    cleanup_databases
    if [ "$KEEP_RUNNING" = false ]; then
        stop_server
    else
        echo ""
        echo -e "${GREEN}PostgreSQL left running on port $PG_PORT${NC}"
        echo "Connect: $PSQL -h localhost -p $PG_PORT -d $PG_DB"
        echo "Stop:    ./scripts/pg-stop.sh"
        warn_unreserved_postgres
    fi
}
trap cleanup EXIT

# Build and install the current version
echo -e "${YELLOW}Building and installing extension (v${CURRENT_VERSION})...${NC}"
cd "$PROJECT_DIR"
cargo pgrx install --pg-config="$PG_CONFIG" >/dev/null 2>&1

# Copy checked-in install SQL fixtures to the extension directory so older
# schemas from previous majors can be reconstructed during upgrade tests.
for fixture in "$PROJECT_DIR"/sql/pg_durable--*.sql; do
    fixture_name=$(basename "$fixture")
    if [[ "$fixture_name" =~ ^pg_durable--([0-9]+\.[0-9]+\.[0-9]+)\.sql$ ]]; then
        cp "$fixture" "$EXTENSION_DIR/$fixture_name"
    fi
done

# Initialize data directory if needed
if [ ! -d "$DATA_DIR" ]; then
    "$PGRX_BIN/initdb" -D "$DATA_DIR" -U postgres --no-locale -E UTF8 >/dev/null 2>&1
fi

# Configure (shared_preload_libraries required — extension enforces it in _PG_init)
if [ -f "$DATA_DIR/postgresql.conf" ]; then
    if ! grep -q "^shared_preload_libraries.*pg_durable" "$DATA_DIR/postgresql.conf" 2>/dev/null; then
        sed -i.bak '/^#*shared_preload_libraries/d' "$DATA_DIR/postgresql.conf"
        echo "shared_preload_libraries = 'pg_durable'" >> "$DATA_DIR/postgresql.conf"
    fi
    if ! grep -q "^pg_durable.worker_role = 'postgres'" "$DATA_DIR/postgresql.conf" 2>/dev/null; then
        sed -i.bak '/^#*pg_durable.worker_role/d' "$DATA_DIR/postgresql.conf"
        echo "pg_durable.worker_role = 'postgres'" >> "$DATA_DIR/postgresql.conf"
    fi
    if ! grep -q "^pg_durable.database = 'postgres'" "$DATA_DIR/postgresql.conf" 2>/dev/null; then
        sed -i.bak '/^#*pg_durable.database/d' "$DATA_DIR/postgresql.conf"
        echo "pg_durable.database = 'postgres'" >> "$DATA_DIR/postgresql.conf"
    fi
    if ! grep -q "^port = $PG_PORT$" "$DATA_DIR/postgresql.conf" 2>/dev/null; then
        sed -i.bak '/^#*port = /d' "$DATA_DIR/postgresql.conf"
        echo "port = $PG_PORT" >> "$DATA_DIR/postgresql.conf"
    fi
    # Clear any per-phase GUCs that E2E test phases may have left in the shared
    # postgresql.conf. Without this, the connlimit-* phases' max_duroxide_connections=1
    # causes the BGW to refuse to start (breaking the B1 wait-for-readiness check),
    # and the reconcile phase's aggressive reconcile_interval/retention_days would
    # remove terminal instances mid-test and make df.result() flaky. HTTP phases
    # can leave a custom domain list or a non-default HTTP security mode, and the
    # heartbeat-interval phase a one-second heartbeat.
    sed -i.bak '/^[#[:space:]]*pg_durable\.max_/d; /^[#[:space:]]*pg_durable\.execution_/d; /^[#[:space:]]*pg_durable\.reconcile_/d; /^[#[:space:]]*pg_durable\.retention_/d; /^[#[:space:]]*pg_durable\.heartbeat_/d; /^[#[:space:]]*pg_durable\.http_allowed_domains[[:space:]]*=/d; /^[#[:space:]]*pg_durable\.http_security[[:space:]]*=/d' "$DATA_DIR/postgresql.conf"
    echo "pg_durable.http_security = 'restricted'" >> "$DATA_DIR/postgresql.conf"
fi

# If the server is already running, restart it so both the freshly installed
# shared_preload library binary and any config updates take effect.
if "$PG_ISREADY" -h localhost -p "$PG_PORT" -U postgres &>/dev/null; then
    echo -e "${YELLOW}Restarting PostgreSQL to reload extension and config...${NC}"
    stop_server
fi

echo -e "${YELLOW}Starting PostgreSQL...${NC}"
"$PG_CTL" -D "$DATA_DIR" -l "$LOG_FILE" start >/dev/null 2>&1
sleep 2

# Clean up any leftover test databases
cleanup_databases

PASSED=0
FAILED=0
TESTS_RUN=0

run_test() {
    local test_name="$1"
    shift
    TESTS_RUN=$((TESTS_RUN + 1))
    echo -n "  $test_name ... "
    if "$@"; then
        echo -e "${GREEN}PASSED${NC}"
        PASSED=$((PASSED + 1))
    else
        echo -e "${RED}FAILED${NC}"
        FAILED=$((FAILED + 1))
    fi
}

# ============================================================================
# Helpers
# ============================================================================

run_sql_capture() {
    local sql="$1"
    local result

    result=$("$PSQL" -h localhost -p "$PG_PORT" -U postgres -d "$PG_DB" \
        -t -A -v ON_ERROR_STOP=1 -c "$sql" 2>&1) || {
        echo ""
        echo "    SQL failed: $sql"
        echo "    Error: $result" | sed 's/^/    /'
        return 1
    }

    printf '%s' "$result"
}

assert_sql_equals() {
    local sql="$1"
    local expected="$2"
    local result

    result=$(run_sql_capture "$sql") || return 1
    if [ "$result" != "$expected" ]; then
        echo ""
        echo "    SQL: $sql"
        echo "    Expected: $expected"
        echo "    Got: $result"
        return 1
    fi
}

assert_sql_equals_ignoring_warnings() {
    local sql="$1"
    local expected="$2"
    local result

    result=$(run_sql_capture "$sql") || return 1
    result=$(printf '%s\n' "$result" | sed '/^WARNING:/d')
    if [ "$result" != "$expected" ]; then
        echo ""
        echo "    SQL: $sql"
        echo "    Expected: $expected"
        echo "    Got: $result"
        return 1
    fi
}

assert_sql_contains() {
    local sql="$1"
    local expected_fragment="$2"
    local result

    result=$(run_sql_capture "$sql") || return 1
    if [[ "$result" != *"$expected_fragment"* ]]; then
        echo ""
        echo "    SQL: $sql"
        echo "    Expected fragment: $expected_fragment"
        echo "    Got: $result"
        return 1
    fi
}

assert_sql_empty() {
    local sql="$1"
    local result

    result=$(run_sql_capture "$sql") || return 1
    if [ -n "$result" ]; then
        echo ""
        echo "    SQL: $sql"
        echo "    Expected no rows"
        echo "    Got: $result"
        return 1
    fi
}

setup_b1_tables() {
    run_sql_capture "DROP TABLE IF EXISTS test_upgrade_b1_log; CREATE TABLE test_upgrade_b1_log (id SERIAL PRIMARY KEY, msg TEXT);" >/dev/null
}

setup_b2_tables() {
    run_sql_capture "DROP TABLE IF EXISTS test_upgrade_b2_log; CREATE TABLE test_upgrade_b2_log (id SERIAL PRIMARY KEY, kind TEXT, msg TEXT);" >/dev/null
}

# Polls duroxide._worker_ready until the BGW has initialized the duroxide
# schema. Must be called after CREATE EXTENSION before any df.start() calls.
#
# For v0.2.0+ the BGW writes a row to duroxide._worker_ready after ApplyAll
# completes. For schemas that predate that table (v0.1.1 and earlier), falls
# back to polling df._worker_epoch — the BGW writes that sentinel only after
# PostgresProvider::new_with_config() completes.
wait_for_ready() {
    local attempts=0
    local has_worker_ready
    has_worker_ready=$(run_sql_capture "SELECT EXISTS(SELECT 1 FROM information_schema.tables WHERE table_schema = 'duroxide' AND table_name = '_worker_ready')") || true

    while [ $attempts -lt 60 ]; do
        if [ "$has_worker_ready" = "t" ]; then
            result=$(run_sql_capture "SELECT EXISTS(SELECT 1 FROM duroxide._worker_ready WHERE schema_version >= 1)") || return 1
        else
            # Old schemas (pre-0.2.0) don't have duroxide._worker_ready.
            # The BGW writes a row to df._worker_epoch after ApplyAll
            # completes, so a non-empty _worker_epoch means migrations
            # are done.
            result=$(run_sql_capture "SELECT EXISTS(SELECT 1 FROM df._worker_epoch)") || return 1
        fi
        [ "$result" = "t" ] && return 0
        sleep 0.5
        attempts=$((attempts + 1))
    done
    echo ""
    echo "    Timed out waiting for duroxide._worker_ready after 30s"
    return 1
}

# Creates the extension at a specific version by installing from the closest
# checked-in fixture at or below the target (see base_fixture_for_version) and
# chaining ALTER EXTENSION UPDATE if needed. This keeps reconstruction within
# the provider compatibility line and avoids chaining across the pre-0.2.2
# boundary, where the legacy in-extension duroxide schema is incompatible with
# the duroxide-pg provider.
create_extension_at_version() {
    local target_version="$1"
    local base_version

    base_version=$(base_fixture_for_version "$target_version")

    if [ -z "$base_version" ]; then
        echo "No install SQL fixture found at or below version $target_version"
        echo "Expected: sql/pg_durable--<version>.sql"
        return 1
    fi

    "$PSQL" -h localhost -p "$PG_PORT" -U postgres -d "$PG_DB" \
        -c "DROP EXTENSION IF EXISTS pg_durable CASCADE;" >/dev/null 2>&1
    "$PSQL" -h localhost -p "$PG_PORT" -U postgres -d "$PG_DB" \
        -v ON_ERROR_STOP=1 \
        -c "CREATE EXTENSION pg_durable VERSION '${base_version}';" >/dev/null 2>&1
    if [ "$target_version" != "$base_version" ]; then
        "$PSQL" -h localhost -p "$PG_PORT" -U postgres -d "$PG_DB" \
            -v ON_ERROR_STOP=1 \
            -c "ALTER EXTENSION pg_durable UPDATE TO '${target_version}';" >/dev/null 2>&1
    fi
}

# ============================================================================
# Schema snapshot query
# ============================================================================

# Captures the df schema structure in a deterministic, comparable format
# Note: ordinal_position is renumbered with ROW_NUMBER() so that columns
# dropped via ALTER TABLE DROP COLUMN (which leave gaps in the raw
# ordinal_position) don't cause spurious diffs between the upgrade and
# fresh-install snapshots.
SCHEMA_QUERY="
SELECT 'fdw' AS obj_type,
             wrapper.fdwname,
             pg_catalog.pg_get_userbyid(wrapper.fdwowner),
             wrapper.fdwhandler::pg_catalog.regprocedure::text,
             wrapper.fdwvalidator::pg_catalog.regprocedure::text,
             wrapper.fdwoptions::text,
             EXISTS (
                     SELECT 1 FROM pg_catalog.pg_depend dependency
                     JOIN pg_catalog.pg_extension extension ON extension.oid = dependency.refobjid
                     WHERE dependency.classid = 'pg_catalog.pg_foreign_data_wrapper'::pg_catalog.regclass
                         AND dependency.objid = wrapper.oid
                         AND dependency.refclassid = 'pg_catalog.pg_extension'::pg_catalog.regclass
                         AND dependency.deptype = 'e' AND extension.extname = 'pg_durable'
             )::text
FROM pg_catalog.pg_foreign_data_wrapper wrapper
WHERE wrapper.fdwname = 'pg_durable_fdw';

SELECT 'grant_fdw', wrapper.fdwname,
             CASE WHEN privilege.grantee = 0 THEN 'PUBLIC' ELSE pg_catalog.pg_get_userbyid(privilege.grantee) END,
             privilege.privilege_type, privilege.is_grantable::text,
             pg_catalog.pg_get_userbyid(privilege.grantor), ''
FROM pg_catalog.pg_foreign_data_wrapper wrapper
CROSS JOIN LATERAL pg_catalog.aclexplode(COALESCE(wrapper.fdwacl, pg_catalog.acldefault('F', wrapper.fdwowner))) privilege
WHERE wrapper.fdwname = 'pg_durable_fdw'
ORDER BY 2, 3, 4, 6;

SELECT 'endpoint_server', server.srvname,
             pg_catalog.pg_get_userbyid(server.srvowner),
             server.srvtype, server.srvversion,
             ARRAY(SELECT option_name || '=' || option_value FROM pg_catalog.pg_options_to_table(server.srvoptions) ORDER BY option_name)::text, ''
FROM pg_catalog.pg_foreign_server server
JOIN pg_catalog.pg_foreign_data_wrapper wrapper ON wrapper.oid = server.srvfdw
WHERE wrapper.fdwname = 'pg_durable_fdw'
ORDER BY server.srvname;

SELECT 'grant_endpoint_server', server.srvname,
             CASE WHEN privilege.grantee = 0 THEN 'PUBLIC' ELSE pg_catalog.pg_get_userbyid(privilege.grantee) END,
             privilege.privilege_type, privilege.is_grantable::text,
             pg_catalog.pg_get_userbyid(privilege.grantor), ''
FROM pg_catalog.pg_foreign_server server
JOIN pg_catalog.pg_foreign_data_wrapper wrapper ON wrapper.oid = server.srvfdw
CROSS JOIN LATERAL pg_catalog.aclexplode(COALESCE(server.srvacl, pg_catalog.acldefault('S', server.srvowner))) privilege
WHERE wrapper.fdwname = 'pg_durable_fdw'
ORDER BY 2, 3, 4, 6;

SELECT 'endpoint_mapping', server.srvname,
             CASE WHEN mapping.umuser = 0 THEN 'PUBLIC' ELSE pg_catalog.pg_get_userbyid(mapping.umuser) END,
             ARRAY(SELECT option_name FROM pg_catalog.pg_options_to_table(mapping.umoptions) ORDER BY option_name)::text,
             '', '', ''
FROM pg_catalog.pg_user_mapping mapping
JOIN pg_catalog.pg_foreign_server server ON server.oid = mapping.umserver
JOIN pg_catalog.pg_foreign_data_wrapper wrapper ON wrapper.oid = server.srvfdw
WHERE wrapper.fdwname = 'pg_durable_fdw'
ORDER BY 2, 3;

-- Tables and columns (ordinal_position renumbered to avoid dropped-column gaps)
SELECT 'column' AS obj_type,
       c.table_name,
       c.column_name,
       c.data_type,
       c.column_default,
       c.is_nullable,
       ROW_NUMBER() OVER (PARTITION BY c.table_name ORDER BY c.ordinal_position)::text AS ordinal_position
FROM information_schema.columns c
WHERE c.table_schema = 'df'
ORDER BY c.table_name, c.ordinal_position;

-- A JSON view can change its entire payload without changing any columns.
SELECT 'view', c.relname, pg_catalog.pg_get_viewdef(c.oid), c.reloptions::text
FROM pg_catalog.pg_class c
JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
WHERE n.nspname = 'df' AND c.relkind = 'v'
ORDER BY c.relname;

-- Types (excluding implicit row types for tables)
SELECT 'type' AS obj_type,
             t.typname AS type_name,
             CASE t.typtype
                     WHEN 'd' THEN 'domain'
                     WHEN 'e' THEN 'enum'
                     WHEN 'r' THEN 'range'
                     WHEN 'c' THEN 'composite'
                     ELSE t.typtype::text
             END AS type_kind,
             COALESCE(pg_catalog.format_type(t.typbasetype, t.typtypmod), '') AS base_type,
             COALESCE(string_agg(e.enumlabel, ', ' ORDER BY e.enumsortorder), '') AS labels,
             '' AS extra1,
             '' AS extra2
FROM pg_type t
JOIN pg_namespace n ON t.typnamespace = n.oid
LEFT JOIN pg_enum e ON e.enumtypid = t.oid
WHERE n.nspname = 'df'
    AND t.typtype IN ('c', 'd', 'e', 'r')
    AND NOT EXISTS (
            SELECT 1
            FROM pg_class c
            WHERE c.reltype = t.oid AND c.relkind <> 'c'
    )
GROUP BY t.typname, t.typtype, t.typbasetype, t.typtypmod
ORDER BY t.typname;

SELECT 'composite_field', t.typname, a.attname,
       pg_catalog.format_type(a.atttypid, a.atttypmod), a.attnum::text
FROM pg_catalog.pg_type t
JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace
JOIN pg_catalog.pg_class c ON c.oid = t.typrelid AND c.relkind = 'c'
JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid
WHERE n.nspname = 'df' AND a.attnum > 0 AND NOT a.attisdropped
ORDER BY t.typname, a.attnum;

-- Constraints
--
-- Read from pg_constraint so CHECK bodies (pg_get_constraintdef) and the
-- validated/NOT VALID state (convalidated) are compared, not just key columns.
--
-- Exclude NOT NULL constraints (contype = 'n'): on PG18+ these are first-class
-- pg_constraint rows, but on PG17 they are not (they live in
-- pg_attribute.attnotnull), so including them would make this snapshot
-- PG-version-dependent. Per-column nullability is already captured by the
-- 'column' section above via is_nullable, and the auto-generated NOT NULL
-- constraint names add noise without extra coverage.
SELECT 'constraint' AS obj_type,
       rel.relname AS table_name,
       con.conname AS constraint_name,
       con.contype::text AS constraint_type,
       pg_get_constraintdef(con.oid) AS definition,
       con.convalidated::text AS validated,
       '' AS extra2
FROM pg_constraint con
JOIN pg_class rel ON rel.oid = con.conrelid
JOIN pg_namespace n ON n.oid = rel.relnamespace
WHERE n.nspname = 'df'
  AND con.contype <> 'n'
ORDER BY rel.relname, con.conname;

-- RLS policies
SELECT 'policy' AS obj_type,
       p.tablename AS table_name,
       p.policyname AS policy_name,
       p.cmd AS command,
       p.qual AS using_expr,
       p.with_check AS check_expr,
       p.permissive
FROM pg_policies p
WHERE p.schemaname = 'df'
ORDER BY p.tablename, p.policyname;

-- RLS enabled status
SELECT 'rls_enabled' AS obj_type,
       c.relname AS table_name,
       CASE WHEN c.relrowsecurity THEN 'enabled' ELSE 'disabled' END AS status,
       '' AS col3,
       '' AS col4,
       '' AS col5,
       '' AS col6
FROM pg_class c
JOIN pg_namespace n ON c.relnamespace = n.oid
WHERE n.nspname = 'df' AND c.relkind = 'r'
ORDER BY c.relname;

-- Indexes
SELECT 'index' AS obj_type,
       tab.relname AS table_name,
       idx.relname AS index_name,
       pg_get_indexdef(i.indexrelid) AS index_def,
       CASE WHEN i.indisunique THEN 'unique' ELSE 'nonunique' END AS uniqueness,
       '' AS extra1,
       '' AS extra2
FROM pg_index i
JOIN pg_class idx ON idx.oid = i.indexrelid
JOIN pg_class tab ON tab.oid = i.indrelid
JOIN pg_namespace n ON tab.relnamespace = n.oid
WHERE n.nspname = 'df'
ORDER BY tab.relname, idx.relname;

-- Table grants
SELECT 'grant_table' AS obj_type,
       g.table_name,
       g.grantee,
       g.privilege_type,
       g.is_grantable,
       '' AS extra1,
       '' AS extra2
FROM information_schema.role_table_grants g
WHERE g.table_schema = 'df'
ORDER BY g.table_name, g.grantee, g.privilege_type;

-- Routine grants
SELECT 'grant_routine' AS obj_type,
       p.proname AS routine_name,
       pg_get_function_identity_arguments(p.oid) AS arguments,
       CASE WHEN a.grantee = 0 THEN 'PUBLIC' ELSE grantee.rolname END AS grantee,
       a.privilege_type,
       CASE WHEN a.is_grantable THEN 'YES' ELSE 'NO' END AS is_grantable,
       grantor.rolname AS grantor
FROM pg_proc p
JOIN pg_namespace n ON p.pronamespace = n.oid
CROSS JOIN LATERAL aclexplode(COALESCE(p.proacl, acldefault('f', p.proowner))) a
LEFT JOIN pg_roles grantee ON grantee.oid = a.grantee
JOIN pg_roles grantor ON grantor.oid = a.grantor
WHERE n.nspname = 'df'
ORDER BY p.proname,
         pg_get_function_identity_arguments(p.oid),
         CASE WHEN a.grantee = 0 THEN 'PUBLIC' ELSE grantee.rolname END,
         a.privilege_type,
         grantor.rolname;

-- Schema grants
SELECT 'grant_schema' AS obj_type,
       n.nspname AS schema_name,
    CASE WHEN a.grantee = 0 THEN 'PUBLIC' ELSE grantee.rolname END AS grantee,
       a.privilege_type,
       CASE WHEN a.is_grantable THEN 'YES' ELSE 'NO' END AS is_grantable,
       grantor.rolname AS grantor,
       '' AS extra2
FROM pg_namespace n
CROSS JOIN LATERAL aclexplode(COALESCE(n.nspacl, acldefault('n', n.nspowner))) a
LEFT JOIN pg_roles grantee ON grantee.oid = a.grantee
JOIN pg_roles grantor ON grantor.oid = a.grantor
WHERE n.nspname = 'df'
ORDER BY grantee.rolname, a.privilege_type, grantor.rolname;

-- Functions (name and argument types — not the body, which may differ due to OID references)
SELECT 'function' AS obj_type,
       p.proname AS func_name,
       pg_get_function_arguments(p.oid) AS arguments,
       pg_get_function_result(p.oid) AS return_type,
       '' AS extra1,
       '' AS extra2,
       '' AS extra3
FROM pg_proc p
JOIN pg_namespace n ON p.pronamespace = n.oid
WHERE n.nspname = 'df'
ORDER BY p.proname, pg_get_function_arguments(p.oid);
"

snapshot_schema() {
    local outfile="$1"
    "$PSQL" -h localhost -p "$PG_PORT" -U postgres -d "$PG_DB" \
        -t -A -F '|' -c "$SCHEMA_QUERY" > "$outfile" 2>/dev/null
}

# ============================================================================
# Scenario A: Schema upgrade correctness
# ============================================================================

echo ""
echo -e "${CYAN}Scenario A: Schema Upgrade Correctness${NC}"
if [ "$HAS_COMPAT_PREV" = true ]; then
    echo "  Testing: CREATE EXTENSION VERSION '$PREV_VERSION' + ALTER EXTENSION UPDATE = fresh CREATE EXTENSION"
else
    echo "  Skipping: previous version $PREV_VERSION is before provider compatibility start $PROVIDER_COMPAT_START_VERSION"
fi
echo ""

test_schema_upgrade() {
    local tmpdir
    tmpdir=$(mktemp -d)

    # Step 1: Upgrade path — create at previous version, upgrade to current
    create_extension_at_version "$PREV_VERSION"
    if ! "$PSQL" -h localhost -p "$PG_PORT" -U postgres -d "$PG_DB" \
        -v ON_ERROR_STOP=1 \
        -c "ALTER EXTENSION pg_durable UPDATE TO '${CURRENT_VERSION}';" >/dev/null 2>&1; then
        echo ""
        echo -e "    ${RED}ALTER EXTENSION UPDATE failed${NC}"
        rm -rf "$tmpdir"
        return 1
    fi
    snapshot_schema "$tmpdir/upgraded.txt"

    # Step 2: Fresh install at current version
    "$PSQL" -h localhost -p "$PG_PORT" -U postgres -d "$PG_DB" \
        -c "DROP EXTENSION IF EXISTS pg_durable CASCADE;" >/dev/null 2>&1
    "$PSQL" -h localhost -p "$PG_PORT" -U postgres -d "$PG_DB" \
        -v ON_ERROR_STOP=1 \
        -c "CREATE EXTENSION pg_durable;" >/dev/null 2>&1
    snapshot_schema "$tmpdir/fresh.txt"

    # Clean up
    "$PSQL" -h localhost -p "$PG_PORT" -U postgres -d "$PG_DB" \
        -c "DROP EXTENSION IF EXISTS pg_durable CASCADE;" >/dev/null 2>&1

    # Filter out PUBLIC grant rows (grant_table, grant_routine, grant_schema)
    # from both snapshots before comparison. Grants to PUBLIC intentionally
    # differ between fresh installs (no PUBLIC grants) and upgrades (legacy
    # PUBLIC grants preserved because no REVOKE is added to upgrade scripts).
    # Non-PUBLIC grants are still compared to catch regressions.
    # See docs/upgrade-testing.md.
    grep -v '^grant_.*|PUBLIC|' "$tmpdir/fresh.txt"    > "$tmpdir/fresh_no_grants.txt"    || true
    grep -v '^grant_.*|PUBLIC|' "$tmpdir/upgraded.txt" > "$tmpdir/upgraded_no_grants.txt" || true

    # Compare (excluding PUBLIC grants)
    if diff -u "$tmpdir/fresh_no_grants.txt" "$tmpdir/upgraded_no_grants.txt" > "$tmpdir/diff.txt" 2>&1; then
        rm -rf "$tmpdir"
        return 0
    else
        echo ""
        echo -e "    ${RED}Schema mismatch between fresh install and upgrade:${NC}"
        # Show a concise diff
        head -40 "$tmpdir/diff.txt" | sed 's/^/    /'
        if [ "$VERBOSE" = true ]; then
            echo ""
            echo "    Full diff:"
            cat "$tmpdir/diff.txt" | sed 's/^/    /'
        fi
        rm -rf "$tmpdir"
        return 1
    fi
}

if [ "$HAS_COMPAT_PREV" = true ]; then
    run_test "Schema comparison (upgrade vs fresh install)" test_schema_upgrade
fi

# ============================================================================
# Scenario B1: Binary backward compatibility
# ============================================================================

# --- B1 test functions ---

B1_INSTANCE_ID=""

test_b1_setvar() {
    assert_sql_equals "SELECT df.setvar('test_key', 'test_value');" "OK"
}

test_b1_getvar() {
    assert_sql_equals "SELECT df.getvar('test_key');" "test_value"
}

test_b1_unsetvar() {
    assert_sql_equals "SELECT df.unsetvar('test_key');" "OK" &&
    assert_sql_empty "SELECT df.getvar('test_key');"
}

test_b1_clearvars() {
    assert_sql_equals "SELECT df.setvar('clear_key', 'clear_value');" "OK" &&
    assert_sql_equals "SELECT df.clearvars();" "OK" &&
    assert_sql_empty "SELECT df.getvar('clear_key');"
}

test_b1_version() {
    assert_sql_contains "SELECT df.version();" "$CURRENT_VERSION"
}

test_b1_dsl_construction() {
    assert_sql_contains "SELECT df.sql('SELECT 1');" '"node_type":"SQL"'
}

test_b1_conditional_loop() {
    assert_sql_contains "SELECT df.loop('SELECT 1', 'SELECT false');" '"node_type":"LOOP"'
}

test_b1_http_construction() {
    assert_sql_contains "SELECT df.http('https://api.github.com/');" '"node_type":"HTTP"' &&
    assert_sql_equals \
        "SELECT (df.http('https://api.github.com/', 'GET', NULL, NULL, 7)::jsonb->>'query')::jsonb->>'timeout_seconds';" \
        "7"
}

test_b1_http_options_absent() {
    assert_sql_equals "SELECT to_regprocedure('df.with_http_options(text,jsonb)') IS NULL;" "t"
}

test_b1_dsl_chain() {
    assert_sql_contains "SELECT df.sql('SELECT 1') ~> df.sql('SELECT 2');" '"node_type":"THEN"'
}

test_b1_conditional_operators() {
    assert_sql_contains "SELECT ('SELECT true' ?> 'SELECT 1') !> 'SELECT 0';" '"node_type":"IF"'
}

# Verify that release_extension_owned_duroxide_objects de-registered all
# duroxide objects from the extension.  On a fresh install there are none;
# on a v0.1.1-schema upgrade the BGW must have removed them before this runs.
test_b1_no_extension_owned_duroxide_objects() {
    assert_sql_equals \
        "SELECT COUNT(*)::int = 0
           FROM (
             -- extension-owned tables in duroxide schema
             SELECT 1
               FROM pg_class c
               JOIN pg_namespace n  ON n.oid = c.relnamespace
               JOIN pg_depend d     ON d.objid = c.oid
                                   AND d.classid = 'pg_class'::regclass
                                   AND d.deptype = 'e'
               JOIN pg_extension e  ON e.oid = d.refobjid
                                   AND e.extname = 'pg_durable'
              WHERE n.nspname = 'duroxide' AND c.relkind = 'r'
             UNION ALL
             -- extension-owned indexes in duroxide schema
             SELECT 1
               FROM pg_class c
               JOIN pg_namespace n  ON n.oid = c.relnamespace
               JOIN pg_depend d     ON d.objid = c.oid
                                   AND d.classid = 'pg_class'::regclass
                                   AND d.deptype = 'e'
               JOIN pg_extension e  ON e.oid = d.refobjid
                                   AND e.extname = 'pg_durable'
              WHERE n.nspname = 'duroxide' AND c.relkind = 'i'
             UNION ALL
             -- extension-owned sequences in duroxide schema
             SELECT 1
               FROM pg_class c
               JOIN pg_namespace n  ON n.oid = c.relnamespace
               JOIN pg_depend d     ON d.objid = c.oid
                                   AND d.classid = 'pg_class'::regclass
                                   AND d.deptype = 'e'
               JOIN pg_extension e  ON e.oid = d.refobjid
                                   AND e.extname = 'pg_durable'
              WHERE n.nspname = 'duroxide' AND c.relkind = 'S'
             UNION ALL
             -- extension-owned functions in duroxide schema
             SELECT 1
               FROM pg_proc p
               JOIN pg_namespace n  ON n.oid = p.pronamespace
               JOIN pg_depend d     ON d.objid = p.oid
                                   AND d.classid = 'pg_proc'::regclass
                                   AND d.deptype = 'e'
               JOIN pg_extension e  ON e.oid = d.refobjid
                                   AND e.extname = 'pg_durable'
              WHERE n.nspname = 'duroxide'
             UNION ALL
             -- extension-owned triggers in duroxide schema
             SELECT 1
               FROM pg_trigger t
               JOIN pg_class c      ON c.oid = t.tgrelid
               JOIN pg_namespace n  ON n.oid = c.relnamespace
               JOIN pg_depend d     ON d.objid = t.oid
                                   AND d.classid = 'pg_trigger'::regclass
                                   AND d.deptype = 'e'
               JOIN pg_extension e  ON e.oid = d.refobjid
                                   AND e.extname = 'pg_durable'
              WHERE n.nspname = 'duroxide'
           ) owned;" \
        "t"
}

test_b1_start_and_complete() {
    B1_INSTANCE_ID=$(run_sql_capture "SELECT df.start('INSERT INTO test_upgrade_b1_log (msg) VALUES (''{test_key}'') RETURNING msg', 'b1-var-capture');") || return 1

    if [ -z "$B1_INSTANCE_ID" ]; then
        echo ""
        echo "    df.start() returned an empty instance id"
        return 1
    fi

    assert_sql_equals_ignoring_warnings "SELECT df.wait_for_completion('${B1_INSTANCE_ID}', 30);" "completed" &&
    assert_sql_equals "SELECT msg FROM test_upgrade_b1_log ORDER BY id DESC LIMIT 1;" "test_value"
}

test_b1_status_instance() {
    assert_sql_equals "SELECT df.status('${B1_INSTANCE_ID}');" "completed"
}

test_b1_start_limits() {
    run_sql_capture "
        BEGIN;
        CREATE ROLE upgrade_start_limits LOGIN;
        SELECT df.grant_usage('upgrade_start_limits');
        SET LOCAL df.max_concurrent_per_user = 1;
        SET LOCAL df.max_instances_per_user = 0;
        SET LOCAL ROLE upgrade_start_limits;
        DO \$\$
        BEGIN
            PERFORM df.start('SELECT 1');
            UPDATE df.instances SET status = 'completed';
            BEGIN
                PERFORM df.start('SELECT 1');
                RAISE EXCEPTION 'legacy df.start bypassed concurrency quota';
            EXCEPTION WHEN configuration_limit_exceeded THEN
                IF SQLERRM NOT LIKE '%has 1 active instances (limit 1)%' THEN
                    RAISE;
                END IF;
            END;
        END \$\$;
        RESET ROLE;
        SET LOCAL df.max_concurrent_per_user = 0;
        SET LOCAL df.max_instances_per_user = 2;
        SET LOCAL ROLE upgrade_start_limits;
        SAVEPOINT quota_rollback;
        SELECT df.start('SELECT 1');
        ROLLBACK TO quota_rollback;
        DO \$\$
        BEGIN
            BEGIN
                PERFORM df.start('SELECT 1');
                RAISE EXCEPTION 'legacy df.start bypassed retained quota after savepoint rollback';
            EXCEPTION WHEN configuration_limit_exceeded THEN
                IF SQLERRM NOT LIKE '%has 2 retained instances (limit 2)%' THEN
                    RAISE;
                END IF;
            END;
        END \$\$;
        ROLLBACK;
    " >/dev/null
}

test_b1_result() {
    assert_sql_contains "SELECT df.result('${B1_INSTANCE_ID}');" "test_value"
}

test_b1_status_nonexistent() {
    assert_sql_empty "SELECT df.status('nonexistent-id');"
}

test_b1_list_instances() {
    assert_sql_equals "SELECT EXISTS (SELECT 1 FROM df.list_instances() WHERE instance_id = '${B1_INSTANCE_ID}');" "t"
}

test_b1_instance_info() {
    assert_sql_equals "SELECT lower(status) FROM df.instance_info('${B1_INSTANCE_ID}');" "completed"
}

test_b1_mixed_version_multidb() (
    local control_db="$PG_DB"
    local satellite_db="_upgrade_multidb_test"
    local satellite_created=false
    local control_table_created=false
    local control_id satellite_id satellite_engine_id
    local sql_client=("$PSQL" -X -h localhost -p "$PG_PORT" -U postgres -qAt -v ON_ERROR_STOP=1)
    export PGCONNECT_TIMEOUT=3
    export PGOPTIONS="${PGOPTIONS:+$PGOPTIONS }-c statement_timeout=8000"

    trap '
        status=$?
        if [[ "$satellite_created" == true ]]; then
            "${sql_client[@]}" -d "$control_db" \
                -c "DROP DATABASE IF EXISTS _upgrade_multidb_test WITH (FORCE);" >/dev/null || status=1
        fi
        if [[ "$control_table_created" == true ]]; then
            "${sql_client[@]}" -d "$control_db" \
                -c "DROP TABLE IF EXISTS public._upgrade_multidb_log;" >/dev/null || status=1
        fi
        exit "$status"
    ' EXIT

    assert_sql_equals "SELECT current_database() = df.target_database()
        AND (SELECT extversion FROM pg_extension WHERE extname = 'pg_durable') = '${B1_VERSION}'
        AND NOT EXISTS (SELECT 1 FROM pg_database WHERE datname = '_upgrade_multidb_test');" "t" || return 1
    case "$B1_VERSION" in
        0.2.[2-8])
            assert_sql_equals "SELECT to_regclass('df._installation') IS NULL;" "t" || return 1
            ;;
    esac
    if [[ "$B1_VERSION" == "0.2.2" ]]; then
        assert_sql_equals "SELECT to_regprocedure('df.duroxide_schema()') IS NULL;" "t" || return 1
    else
        assert_sql_equals "SELECT df.duroxide_schema();" "duroxide" || return 1
    fi
    assert_sql_equals "SELECT to_regnamespace('_duroxide') IS NULL
        AND EXISTS (SELECT 1 FROM duroxide._worker_ready WHERE schema_version >= 2);" "t" || return 1

    run_sql_capture "DO \$\$ BEGIN
        IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'df_e2e_user') THEN
            CREATE ROLE df_e2e_user LOGIN;
        END IF;
        IF NOT EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'df_e2e_user'
            AND rolcanlogin AND NOT rolsuper AND NOT rolbypassrls) THEN
            RAISE EXCEPTION 'df_e2e_user must be a non-superuser login without BYPASSRLS';
        END IF;
    END \$\$;" >/dev/null || return 1
    run_sql_capture "CREATE TABLE public._upgrade_multidb_log (
        marker TEXT PRIMARY KEY, database_name TEXT NOT NULL, role_name TEXT NOT NULL);" >/dev/null || return 1
    control_table_created=true
    run_sql_capture "SELECT df.grant_usage('df_e2e_user');
        GRANT SELECT, INSERT ON public._upgrade_multidb_log TO df_e2e_user;" >/dev/null || return 1
    run_sql_capture "CREATE DATABASE _upgrade_multidb_test TEMPLATE template0;" >/dev/null || return 1
    satellite_created=true
    PG_DB="$satellite_db" run_sql_capture "CREATE EXTENSION pg_durable VERSION '${CURRENT_VERSION}';
        SELECT df.grant_usage('df_e2e_user');
        GRANT CONNECT ON DATABASE _upgrade_multidb_test TO df_e2e_user;
        CREATE TABLE public._upgrade_multidb_log (
            marker TEXT PRIMARY KEY, database_name TEXT NOT NULL, role_name TEXT NOT NULL);
        GRANT SELECT, INSERT ON public._upgrade_multidb_log TO df_e2e_user;" >/dev/null || return 1
    PG_DB="$satellite_db" assert_sql_equals "SELECT
        (SELECT extversion FROM pg_extension WHERE extname = 'pg_durable') = '${CURRENT_VERSION}'
        AND (SELECT count(*) FROM df._installation WHERE singleton) = 1
        AND df.duroxide_schema() = '_duroxide'
        AND to_regnamespace('duroxide') IS NULL AND to_regnamespace('_duroxide') IS NULL;" "t" || return 1

    control_id=$("${sql_client[@]}" -d "$control_db" -c "SET SESSION AUTHORIZATION df_e2e_user;" \
        -c "SELECT df.start(df.wait_for_signal('b1-multidb-release') ~> 'INSERT INTO public._upgrade_multidb_log
            SELECT ''control'', current_database()::text, current_user::text RETURNING database_name',
            'b1-multidb-control');") || return 1
    [[ "$control_id" =~ ^[0-9a-f]{8}$ ]] || return 1
    # The deadline must stay below the 8-second statement_timeout set above.
    run_sql_capture "DO \$\$
    DECLARE
        deadline TIMESTAMPTZ := clock_timestamp() + interval '6 seconds';
    BEGIN
        LOOP
            IF EXISTS (SELECT 1 FROM duroxide.history h JOIN duroxide.instances i
                ON i.instance_id = h.instance_id AND i.current_execution_id = h.execution_id
                WHERE h.instance_id = '${control_id}' AND h.event_data::jsonb->>'type' = 'ExternalSubscribedPersistent'
                    AND h.event_data::jsonb->>'name' = 'b1-multidb-release')
                AND EXISTS (SELECT 1 FROM duroxide.get_instance_info('${control_id}') WHERE status = 'Running') THEN
                RETURN;
            END IF;
            EXIT WHEN clock_timestamp() >= deadline;
            PERFORM pg_sleep(0.01);
        END LOOP;
        RAISE EXCEPTION 'Legacy control root did not enter its signal wait';
    END \$\$;" >/dev/null || return 1
    satellite_id=$("${sql_client[@]}" -d "$satellite_db" -c "SET SESSION AUTHORIZATION df_e2e_user;" \
        -c "SELECT df.start('WITH written AS (INSERT INTO public._upgrade_multidb_log
            SELECT ''satellite'', current_database()::text, current_user::text RETURNING database_name)
            SELECT database_name FROM written', 'b1-multidb-satellite');") || return 1
    [[ "$satellite_id" =~ ^[0-9a-f]{8}$ ]] || return 1

    PG_DB="$satellite_db" assert_sql_equals_ignoring_warnings \
        "SELECT df.wait_for_completion('${satellite_id}', 5);" "completed" || return 1
    assert_sql_equals "SELECT df.status('${control_id}') = 'running'
        AND EXISTS (SELECT 1 FROM duroxide.get_instance_info('${control_id}') WHERE status = 'Running');" "t" || return 1
    run_sql_capture "SELECT df.signal('${control_id}', 'b1-multidb-release');" >/dev/null || return 1
    assert_sql_equals_ignoring_warnings \
        "SELECT df.wait_for_completion('${control_id}', 5);" "completed" || return 1
    assert_sql_equals "SELECT count(*) = 1 AND bool_and(marker = 'control'
        AND database_name = current_database() AND role_name = 'df_e2e_user')
        FROM public._upgrade_multidb_log;" "t" || return 1
    PG_DB="$satellite_db" assert_sql_equals "SELECT count(*) = 1 AND bool_and(marker = 'satellite'
        AND database_name = current_database() AND role_name = 'df_e2e_user')
        FROM public._upgrade_multidb_log;" "t" || return 1
    assert_sql_equals "SELECT EXISTS (SELECT 1 FROM df.instance_info('${control_id}') WHERE status = 'completed')
        AND EXISTS (SELECT 1 FROM df.instances WHERE id = '${control_id}'
            AND database IS NULL AND submitted_by = 'df_e2e_user'::regrole)
        AND NOT EXISTS (SELECT 1 FROM df.instances WHERE label = 'b1-multidb-satellite');" "t" || return 1
    PG_DB="$satellite_db" assert_sql_equals "SELECT
        EXISTS (SELECT 1 FROM df.instance_info('${satellite_id}') WHERE status = 'completed')
        AND EXISTS (SELECT 1 FROM df.instances WHERE id = '${satellite_id}'
            AND database IS NULL AND submitted_by = 'df_e2e_user'::regrole)
        AND NOT EXISTS (SELECT 1 FROM df.instances WHERE label = 'b1-multidb-control')
        AND to_regnamespace('duroxide') IS NULL AND to_regnamespace('_duroxide') IS NULL;" "t" || return 1
    satellite_engine_id=$(PG_DB="$satellite_db" run_sql_capture "SELECT 'pgdf-' ||
        (SELECT oid::text FROM pg_database WHERE datname = current_database()) || '-' ||
        replace(id::text, '-', '') || '-${satellite_id}' FROM df._installation WHERE singleton;") || return 1
    [[ "$satellite_engine_id" =~ ^pgdf-[0-9]+-[0-9a-f]{32}-${satellite_id}$ ]] || return 1
    # df.wait_for_completion() observes df.instances before the provider commits
    # its terminal orchestration state.
    "${sql_client[@]}" -d "$control_db" -c "DO \$\$
        DECLARE
            control_status TEXT;
            satellite_status TEXT;
            deadline TIMESTAMPTZ := clock_timestamp() + interval '5 seconds';
        BEGIN
            LOOP
                SELECT status INTO control_status FROM duroxide.get_instance_info('${control_id}');
                SELECT status INTO satellite_status FROM duroxide.get_instance_info('${satellite_engine_id}');
                IF control_status = 'Completed' AND satellite_status = 'Completed' THEN
                    RETURN;
                END IF;
                EXIT WHEN clock_timestamp() >= deadline;
                PERFORM pg_sleep(0.01);
            END LOOP;
            RAISE EXCEPTION 'Timed out waiting for provider completion: control % (status %), satellite % (status %)',
                '${control_id}', coalesce(control_status, 'missing'),
                '${satellite_engine_id}', coalesce(satellite_status, 'missing');
        END \$\$;" || return 1
    assert_sql_equals "SELECT extversion FROM pg_extension WHERE extname = 'pg_durable';" "$B1_VERSION" || return 1
    case "$B1_VERSION" in
        0.2.[2-8])
            assert_sql_equals "SELECT to_regclass('df._installation') IS NULL;" "t" || return 1
            ;;
    esac
)

# Run B1 tests against each previous version's schema
if [ ${#ALL_PREV_VERSIONS[@]} -eq 0 ]; then
    echo ""
    echo -e "${CYAN}Scenario B1: Binary Backward Compatibility${NC}"
    echo "  No previous versions in provider compatibility line ${PROVIDER_COMPAT_START_VERSION}+; skipping direct-contact compatibility checks"
else
    for B1_VERSION in "${ALL_PREV_VERSIONS[@]}"; do
        echo ""
        echo -e "${CYAN}Scenario B1: Binary Backward Compatibility (v${B1_VERSION} schema)${NC}"
        echo "  Testing: v${CURRENT_VERSION} .so against v${B1_VERSION} schema (no ALTER EXTENSION UPDATE)"
        echo ""

        # Reconstruct old schema: install the target major's first version, then chain upgrades to target
        create_extension_at_version "$B1_VERSION"
        setup_b1_tables
        run_test "B1 [v${B1_VERSION}]: Wait for BGW readiness" wait_for_ready
        run_test "B1 [v${B1_VERSION}]: No extension-owned duroxide objects" test_b1_no_extension_owned_duroxide_objects
        B1_INSTANCE_ID=""

        run_test "B1 [v${B1_VERSION}]: df.setvar()" test_b1_setvar
        run_test "B1 [v${B1_VERSION}]: df.getvar()" test_b1_getvar
        run_test "B1 [v${B1_VERSION}]: df.version()" test_b1_version
        run_test "B1 [v${B1_VERSION}]: df.sql() construction" test_b1_dsl_construction
        run_test "B1 [v${B1_VERSION}]: df.loop(body, condition)" test_b1_conditional_loop
        run_test "B1 [v${B1_VERSION}]: df.http() construction" test_b1_http_construction
        if ! version_ge "$B1_VERSION" "0.2.9"; then
            run_test "B1 [v${B1_VERSION}]: new HTTP options helper remains absent" test_b1_http_options_absent
        fi
        run_test "B1 [v${B1_VERSION}]: DSL chain (~>)" test_b1_dsl_chain
        run_test "B1 [v${B1_VERSION}]: conditional operators (?>/!>)" test_b1_conditional_operators
        run_test "B1 [v${B1_VERSION}]: df.start()/wait_for_completion()" test_b1_start_and_complete
        run_test "B1 [v${B1_VERSION}]: df.start() admission limits" test_b1_start_limits
        run_test "B1 [v${B1_VERSION}]: df.status() on real instance" test_b1_status_instance
        run_test "B1 [v${B1_VERSION}]: df.result()" test_b1_result
        run_test "B1 [v${B1_VERSION}]: df.list_instances()" test_b1_list_instances
        run_test "B1 [v${B1_VERSION}]: df.instance_info()" test_b1_instance_info
        run_test "B1 [v${B1_VERSION}]: df.status() on nonexistent" test_b1_status_nonexistent
        run_test "B1 [v${B1_VERSION}]: df.unsetvar()" test_b1_unsetvar
        run_test "B1 [v${B1_VERSION}]: df.clearvars()" test_b1_clearvars
        run_test "B1 [v${B1_VERSION}]: Current satellite + legacy control overlap" test_b1_mixed_version_multidb
    done
fi

# ============================================================================
# Scenario B2: Data compatibility after upgrade
# ============================================================================

echo ""
echo -e "${CYAN}Scenario B2: Data Compatibility After Upgrade${NC}"
if [ "$HAS_COMPAT_PREV" = true ]; then
    echo "  Testing: data created under v${PREV_VERSION} remains accessible after ALTER EXTENSION UPDATE"
else
    echo "  Skipping: previous version $PREV_VERSION is before provider compatibility start $PROVIDER_COMPAT_START_VERSION"
fi
echo ""

B2_PRE_INSTANCE_ID=""
B2_INFLIGHT_INSTANCE_ID=""
B2_POST_INSTANCE_ID=""

test_b2_data_survives_upgrade() {
    # Step 1: Install previous version and create test data
    create_extension_at_version "$PREV_VERSION"
    setup_b2_tables || return 1
    wait_for_ready || return 1

    assert_sql_equals "SELECT df.clearvars();" "OK" || return 1
    assert_sql_equals "SELECT df.setvar('b2_key', 'b2_value');" "OK" || return 1
    run_sql_capture "CREATE VIEW test_loop_upgrade_dependency AS SELECT df.loop('SELECT 1', NULL::text) AS graph;" >/dev/null || return 1

    B2_PRE_INSTANCE_ID=$(run_sql_capture "SELECT df.start('INSERT INTO test_upgrade_b2_log (kind, msg) VALUES (''pre'', ''{b2_key}'') RETURNING msg', 'b2-pre-upgrade');") || return 1
    B2_INFLIGHT_INSTANCE_ID=$(run_sql_capture "SELECT df.start(df.sleep(2) ~> 'SELECT ''b2-running'' AS value', 'b2-inflight');") || return 1

    assert_sql_equals_ignoring_warnings "SELECT df.wait_for_completion('${B2_PRE_INSTANCE_ID}', 30);" "completed" || return 1

    # Step 2: Upgrade
    if ! "$PSQL" -h localhost -p "$PG_PORT" -U postgres -d "$PG_DB" \
        -v ON_ERROR_STOP=1 \
        -c "ALTER EXTENSION pg_durable UPDATE TO '${CURRENT_VERSION}';" >/dev/null 2>&1; then
        if [ "$VERBOSE" = true ]; then
            echo ""
            echo "    ALTER EXTENSION UPDATE failed"
        fi
        return 1
    fi

    # Step 3: Verify pre-upgrade data is still accessible under the new schema
    assert_sql_equals "SELECT df.getvar('b2_key');" "b2_value" &&
    assert_sql_equals "SELECT owner::text FROM df.vars WHERE name = 'b2_key';" "postgres" &&
    assert_sql_equals "SELECT msg FROM test_upgrade_b2_log WHERE kind = 'pre' ORDER BY id DESC LIMIT 1;" "b2_value"
}

test_b2_pre_upgrade_instance_after_upgrade() {
    assert_sql_equals "SELECT stats #>> '{instances,retained}', stats #>> '{node_types,SQL,instances}' FROM df.usage_stats;" "2|2" &&
    assert_sql_equals "SELECT df.status('${B2_PRE_INSTANCE_ID}');" "completed" &&
    assert_sql_contains "SELECT df.result('${B2_PRE_INSTANCE_ID}');" "b2_value" &&
    assert_sql_equals "SELECT lower(status) FROM df.instance_info('${B2_PRE_INSTANCE_ID}');" "completed" &&
    assert_sql_equals "SELECT EXISTS (SELECT 1 FROM df.list_instances() WHERE instance_id = '${B2_PRE_INSTANCE_ID}');" "t"
}

test_b2_inflight_work_after_upgrade() {
    assert_sql_equals_ignoring_warnings "SELECT df.wait_for_completion('${B2_INFLIGHT_INSTANCE_ID}', 30);" "completed" &&
    assert_sql_contains "SELECT df.result('${B2_INFLIGHT_INSTANCE_ID}');" "b2-running"
}

test_b2_loop_dependency_survives_upgrade() {
    assert_sql_equals "SELECT graph LIKE '%\"node_type\":\"LOOP\"%' FROM test_loop_upgrade_dependency;" "t" &&
    assert_sql_equals "SELECT to_regprocedure('df._loop_legacy(text,text)') IS NOT NULL;" "t" &&
    assert_sql_equals "SELECT to_regprocedure('df.loop(text,text,boolean)') IS NOT NULL;" "t" &&
    assert_sql_equals "SELECT (df.loop('SELECT 1', 'SELECT false', continue_on_failure => true)::jsonb ->> 'query') LIKE '%\"continue_on_failure\":true%';" "t"
}

test_b2_new_data_after_upgrade() {
    assert_sql_equals "SELECT df.setvar('b2_new_key', 'new_value');" "OK" || return 1
    assert_sql_equals "SELECT df.getvar('b2_new_key');" "new_value" || return 1

    B2_POST_INSTANCE_ID=$(run_sql_capture "SELECT df.start('INSERT INTO test_upgrade_b2_log (kind, msg) VALUES (''post'', ''{b2_new_key}'') RETURNING msg', 'b2-post-upgrade');") || return 1

    assert_sql_equals_ignoring_warnings "SELECT df.wait_for_completion('${B2_POST_INSTANCE_ID}', 30);" "completed" &&
    assert_sql_equals "SELECT msg FROM test_upgrade_b2_log WHERE kind = 'post' ORDER BY id DESC LIMIT 1;" "new_value"
}

test_b2_grant_usage_after_upgrade() {
    # Regression guard for #110: after ALTER EXTENSION UPDATE, df.debug_connection()
    # must be gone from the catalog. Scenario A only compares function name/args/
    # result (not bodies), and the other B2 tests never exercise df.grant_usage(),
    # so this test independently confirms (a) the upgrade dropped the function and
    # (b) the simplified df.grant_usage() (the per-function allowlist was removed in
    # #242) still runs cleanly against the upgraded schema and actually grants a
    # privilege.
    local probe_role="durable_b2_grant_probe"
    local out

    # Idempotent pre-clean (DROP OWNED errors harmlessly if the role is absent).
    run_sql_capture "DROP OWNED BY ${probe_role};" >/dev/null 2>&1 || true
    run_sql_capture "DROP ROLE IF EXISTS ${probe_role};" >/dev/null 2>&1 || true
    out=$(run_sql_capture "CREATE ROLE ${probe_role} LOGIN;") || { echo "$out"; return 1; }

    # The dropped function is absent from the catalog after upgrade.
    assert_sql_equals "SELECT to_regprocedure('df.debug_connection()') IS NULL;" "t" || return 1

    # Include the table-wide variable grant from 0.1.1, without exposing it
    # to other sessions.
    out=$(run_sql_capture "BEGIN;
        GRANT SELECT, INSERT, UPDATE, DELETE ON df.vars TO PUBLIC;
        DO \$\$ BEGIN
            PERFORM df.grant_usage('PUBLIC');
            IF NOT has_schema_privilege('${probe_role}', 'df', 'USAGE') THEN
                RAISE EXCEPTION 'PUBLIC grant did not reach the probe role';
            END IF;
            PERFORM df.revoke_usage('PUBLIC');
            IF has_schema_privilege('${probe_role}', 'df', 'USAGE')
               OR has_table_privilege('${probe_role}', 'df.vars', 'SELECT, INSERT, UPDATE, DELETE') THEN
                RAISE EXCEPTION 'PUBLIC revoke left the probe role with access';
            END IF;
        END \$\$;
        ROLLBACK;") || { echo "$out"; return 1; }

    # The rewritten grant_usage() runs against the upgraded schema and grants
    # schema USAGE (plus the table privileges) without error.
    out=$(run_sql_capture "SELECT df.grant_usage('${probe_role}');") || { echo "$out"; return 1; }

    # ... and grants ordinary usage but not database-wide statistics.
    assert_sql_equals "SELECT has_function_privilege('${probe_role}', 'df.start(text, text, text, text)', 'EXECUTE');" "t" || return 1
    assert_sql_equals "SELECT has_table_privilege('${probe_role}', 'df.usage_stats', 'SELECT');" "f" || return 1
    assert_sql_equals "SELECT has_table_privilege('${probe_role}', 'df.vars', 'UPDATE, DELETE');" "f" || return 1
    # The view owner's DELETE can bypass RLS. Give the grantor a variable
    # with the same name to exercise the upgraded rule's CURRENT_USER filter.
    assert_sql_equals "SELECT df.setvar('upgrade_variable', 'grantor');" "OK" || return 1
    out=$(run_sql_capture "SET ROLE ${probe_role};
        SELECT df.setvar('upgrade_variable', 'first');
        SELECT df.setvar('upgrade_variable', 'second');
        SELECT df.unsetvar('upgrade_variable');") || { echo "$out"; return 1; }
    assert_sql_equals "SELECT count(*) FROM df.vars WHERE owner = '${probe_role}'::regrole;" "0" || return 1
    assert_sql_equals "SELECT df.getvar('upgrade_variable');" "grantor" || return 1
    out=$(run_sql_capture "SET ROLE ${probe_role};
        SELECT df.setvar('upgrade_variable', 'third');
        SELECT df.clearvars();") || { echo "$out"; return 1; }
    assert_sql_equals "SELECT count(*) FROM df.vars WHERE owner = '${probe_role}'::regrole;" "0" || return 1
    assert_sql_equals "SELECT df.getvar('upgrade_variable');" "grantor" || return 1
    assert_sql_equals "SELECT df.unsetvar('upgrade_variable');" "OK" || return 1

    # Clean up the probe role.
    run_sql_capture "DROP OWNED BY ${probe_role}; DROP ROLE IF EXISTS ${probe_role};" >/dev/null 2>&1 || true
}

test_b2_http_api_after_upgrade() {
    create_extension_at_version "$PREV_VERSION"

    local output
    output=$(run_sql_capture "
        CREATE ROLE durable_b2_http_probe;
        GRANT EXECUTE ON FUNCTION df.http(text,text,text,jsonb,integer),
            df.http_multipart(text,text,jsonb,jsonb,integer)
            TO durable_b2_http_probe WITH GRANT OPTION;

        CREATE TEMP TABLE http_api_before AS
            SELECT oid, proacl FROM pg_proc
            WHERE oid IN (
                'df.http(text,text,text,jsonb,integer)'::regprocedure,
                'df.http_multipart(text,text,jsonb,jsonb,integer)'::regprocedure
            );
        CREATE TEMP VIEW http_calls_before AS
            SELECT df.http('https://api.github.com/') AS http_node,
                df.http_multipart('https://api.github.com/',
                    parts => '[{\"name\":\"field\",\"data_b64\":\"aGk=\"}]'::jsonb) AS multipart_node;

        ALTER EXTENSION pg_durable UPDATE TO '${CURRENT_VERSION}';

        DO \$verify\$
        BEGIN
            IF (SELECT count(*) FROM http_api_before) <> 2 OR EXISTS (
                SELECT 1 FROM http_api_before AS previous
                LEFT JOIN pg_proc AS current ON current.oid = previous.oid
                WHERE current.oid IS NULL OR current.proacl IS DISTINCT FROM previous.proacl
            ) THEN
                RAISE EXCEPTION 'HTTP function OIDs or ACLs changed during upgrade';
            END IF;
            IF NOT EXISTS (
                SELECT 1 FROM http_calls_before
                WHERE http_node::jsonb->>'node_type' = 'HTTP'
                  AND multipart_node::jsonb->>'node_type' = 'HTTP_MULTIPART'
                  AND df.with_http_options(http_node, '{}'::jsonb) = http_node
                  AND df.with_http_options(multipart_node, NULL) = multipart_node
            ) THEN
                RAISE EXCEPTION 'Legacy HTTP calls or the additive helper failed after upgrade';
            END IF;
        END
        \$verify\$;

        DO \$verify\$
        DECLARE
            signature text;
        BEGIN
            IF pg_catalog.pg_typeof(df.endpoint('missing_server', '/')) <> 'df.http_endpoint'::regtype THEN
                RAISE EXCEPTION 'Endpoint type was not installed';
            END IF;
            FOREACH signature IN ARRAY ARRAY[
                'df.http(df.http_endpoint,text,text,jsonb,integer)',
                'df.http_multipart(df.http_endpoint,text,jsonb,jsonb,integer)'
            ] LOOP
                IF pg_catalog.has_function_privilege('durable_b2_http_probe', signature, 'EXECUTE') THEN
                    RAISE EXCEPTION 'Upgrade implicitly granted endpoint HTTP';
                END IF;
            END LOOP;
        END
        \$verify\$;
        SELECT df.grant_usage('durable_b2_http_probe', include_http => true);
        SET ROLE durable_b2_http_probe;
        SELECT df.http(df.endpoint('missing_server', '/'), 'GET');
        SELECT df.http_multipart(df.endpoint('missing_server', '/'), parts => '[{\"name\":\"field\",\"data_b64\":\"aGk=\"}]');
        RESET ROLE;
        SELECT df.revoke_usage('durable_b2_http_probe');
        DO \$verify\$
        DECLARE
            signature text;
        BEGIN
            FOREACH signature IN ARRAY ARRAY[
                'df.http(text,text,text,jsonb,integer)',
                'df.http(df.http_endpoint,text,text,jsonb,integer)',
                'df.http_multipart(text,text,jsonb,jsonb,integer)',
                'df.http_multipart(df.http_endpoint,text,jsonb,jsonb,integer)'
            ] LOOP
                IF pg_catalog.has_function_privilege('durable_b2_http_probe', signature, 'EXECUTE') THEN
                    RAISE EXCEPTION 'HTTP permission remains after revoke_usage: %', signature;
                END IF;
            END LOOP;
        END
        \$verify\$;

        DROP OWNED BY durable_b2_http_probe;
        DROP ROLE durable_b2_http_probe;
    ") || { echo "$output"; return 1; }
}

test_b2_endpoint_catalog_after_upgrade() {
    run_sql_capture "CREATE ROLE durable_b2_endpoint_probe LOGIN;
        SELECT df.grant_usage('durable_b2_endpoint_probe');" >/dev/null || return 1
    assert_sql_equals "SELECT pg_catalog.has_foreign_data_wrapper_privilege('durable_b2_endpoint_probe', 'pg_durable_fdw', 'USAGE');" "f" || return 1
    run_sql_capture "GRANT USAGE ON FOREIGN DATA WRAPPER pg_durable_fdw TO durable_b2_endpoint_probe;
        SET ROLE durable_b2_endpoint_probe;
        CREATE SERVER durable_b2_endpoint FOREIGN DATA WRAPPER pg_durable_fdw
            OPTIONS (base_url 'https://api.github.com', auth_scheme 'bearer');
        CREATE USER MAPPING FOR CURRENT_USER SERVER durable_b2_endpoint OPTIONS (token 'UPGRADE_SENTINEL');
        ALTER USER MAPPING FOR CURRENT_USER SERVER durable_b2_endpoint OPTIONS (SET token 'ROTATED_SENTINEL');" >/dev/null || return 1
    assert_sql_equals "SELECT fdwhandler = 0 AND fdwvalidator = pg_catalog.to_regprocedure('df.endpoint_option_validator(text[],oid)')::oid FROM pg_catalog.pg_foreign_data_wrapper WHERE fdwname = 'pg_durable_fdw';" "t" || return 1
    assert_sql_equals "SELECT umoptions = ARRAY['token=ROTATED_SENTINEL'] FROM pg_catalog.pg_user_mappings WHERE srvname = 'durable_b2_endpoint';" "t" || return 1
    run_sql_capture "ALTER USER MAPPING FOR durable_b2_endpoint_probe SERVER durable_b2_endpoint OPTIONS (ADD \"secret.key\" 'NAMED_SENTINEL', ADD \"secret.other\" 'UNCHANGED');
        ALTER USER MAPPING FOR durable_b2_endpoint_probe SERVER durable_b2_endpoint OPTIONS (SET \"secret.key\" 'ROTATED_NAMED_SENTINEL');" >/dev/null || return 1
    assert_sql_equals "SELECT umoptions @> ARRAY['token=ROTATED_SENTINEL', 'secret.key=ROTATED_NAMED_SENTINEL', 'secret.other=UNCHANGED'] FROM pg_catalog.pg_user_mappings WHERE srvname = 'durable_b2_endpoint';" "t" || return 1
    run_sql_capture "ALTER USER MAPPING FOR durable_b2_endpoint_probe SERVER durable_b2_endpoint OPTIONS (DROP \"secret.other\");" >/dev/null || return 1
    assert_sql_equals "SELECT umoptions @> ARRAY['token=ROTATED_SENTINEL', 'secret.key=ROTATED_NAMED_SENTINEL'] AND NOT (umoptions @> ARRAY['secret.other=UNCHANGED']) FROM pg_catalog.pg_user_mappings WHERE srvname = 'durable_b2_endpoint';" "t" || return 1
    run_sql_capture "SET ROLE durable_b2_endpoint_probe;
        CREATE SERVER durable_b2_secrets FOREIGN DATA WRAPPER pg_durable_fdw OPTIONS (auth_scheme 'none');
        CREATE USER MAPPING FOR CURRENT_USER SERVER durable_b2_secrets OPTIONS (\"secret.key\" 'NAME_ONLY_SENTINEL');
        ALTER SERVER durable_b2_endpoint OPTIONS (SET auth_scheme 'none', DROP base_url);" >/dev/null || return 1
    assert_sql_equals "SELECT count(*) = 2 FROM pg_catalog.pg_foreign_server WHERE srvname IN ('durable_b2_secrets', 'durable_b2_endpoint') AND srvoptions = ARRAY['auth_scheme=none'];" "t" || return 1
    assert_sql_equals "SELECT umoptions = ARRAY['secret.key=NAME_ONLY_SENTINEL'] FROM pg_catalog.pg_user_mappings WHERE srvname = 'durable_b2_secrets';" "t" || return 1
    assert_sql_equals "SELECT df.secret('durable_b2_endpoint', 'key') = jsonb_build_object('server', 'durable_b2_endpoint', 'key', 'key');" "t" || return 1
    assert_sql_equals "SELECT ((df.with_http_options(
        df.http('https://api.github.com/', 'POST'),
        jsonb_build_object('secret_bindings', jsonb_build_object('form', jsonb_build_object('password', df.secret('durable_b2_endpoint', 'key'))),
            'form_fields', jsonb_build_object('ordinary', 'literal'))
        )::jsonb->>'query')::jsonb->'secret_bindings'->'form'->'password'->>'key') = 'key';" "t" || return 1
    run_sql_capture "DROP SERVER durable_b2_endpoint, durable_b2_secrets CASCADE;
        DROP OWNED BY durable_b2_endpoint_probe;
        DROP ROLE durable_b2_endpoint_probe;" >/dev/null
}

test_previous_binary_lifecycle() {
    python3 "$SCRIPT_DIR/upgrade_lifecycle.py" --pg-config "$PG_CONFIG" \
        --previous-version "$PREV_VERSION" "$@"
}

if [ "$HAS_COMPAT_PREV" = true ]; then
    run_test "B2: Pre-upgrade data survives ALTER EXTENSION UPDATE" test_b2_data_survives_upgrade
    run_test "B2: Pre-upgrade instance remains queryable" test_b2_pre_upgrade_instance_after_upgrade
    run_test "B2: In-flight work completes after upgrade" test_b2_inflight_work_after_upgrade
    run_test "B2: Loop dependency and unified API survive upgrade" test_b2_loop_dependency_survives_upgrade
    run_test "B2: New data and execution after upgrade" test_b2_new_data_after_upgrade
    run_test "B2: df.grant_usage() works and df.debug_connection() is gone after upgrade" test_b2_grant_usage_after_upgrade
    run_test "B2: HTTP OIDs, grants and dependent views survive upgrade" test_b2_http_api_after_upgrade
    run_test "B2: Endpoint FDW, validator and delegated catalog DDL work after upgrade" test_b2_endpoint_catalog_after_upgrade
    run_test "B1/B2: Real previous-binary instances survive both upgrade stages" test_previous_binary_lifecycle
    run_test "B1/B2: Previous-binary instances survive worker role conversion" \
        test_previous_binary_lifecycle --non-superuser-worker
fi

# ============================================================================
# Results
# ============================================================================

echo ""
echo "================================================"
if [ "$FAILED" -gt 0 ]; then
    echo -e "${RED}UPGRADE TESTS: $PASSED passed, $FAILED failed (of $TESTS_RUN)${NC}"
    echo "================================================"
    echo ""
    echo "Tip: run with --verbose for detailed output, --keep to investigate"
    exit 1
else
    echo -e "${GREEN}UPGRADE TESTS: All $PASSED tests passed${NC}"
    echo "================================================"
fi
