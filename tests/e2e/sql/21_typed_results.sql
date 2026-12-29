-- Copyright (c) Microsoft Corporation.
-- Licensed under the PostgreSQL License.

-- Tests: Typed column result serialization (numeric, uuid, timestamptz, timestamp, date, jsonb,
--        int2, float4, float8, NULL handling, unsupported-type error, NaN/Inf → null).
--
-- Each SELECT query runs through execute_sql, which must encode each PostgreSQL type
-- into the result JSON correctly.  Tests verify the encoded JSON by reading the
-- raw result JSONB from df.nodes.
--
-- Pattern: df.start() must be called in a standalone statement (auto-committed) so the
-- background worker can read the new instance.  A DO block then polls for completion.

SET SESSION AUTHORIZATION df_e2e_user;

-- ===========================================================================
-- Test 1: numeric/decimal → JSON string (preserves scale)
-- ===========================================================================

CREATE TEMP TABLE _t1 (instance_id TEXT);
INSERT INTO _t1 SELECT df.start(
    df.as('SELECT 123456.78900000::numeric AS val', 'r'),
    'test-typed-numeric'
);

DO $$
DECLARE
    inst_id TEXT;
    status  TEXT;
    raw_res JSONB;
    val_str TEXT;
BEGIN
    SELECT instance_id INTO inst_id FROM _t1;
    SELECT df.await_instance(inst_id) INTO status;

    IF status != 'completed' THEN
        RAISE EXCEPTION 'TEST FAILED [typed-numeric]: status=%', status;
    END IF;

    SELECT result INTO raw_res FROM df.nodes
    WHERE instance_id = inst_id AND result_name = 'r' AND node_type = 'SQL';

    -- numeric must be a JSON string, not null and not a bare number
    val_str := raw_res->'rows'->0->>'val';

    IF val_str IS NULL THEN
        RAISE EXCEPTION 'TEST FAILED [typed-numeric]: numeric encoded as null. raw=%', raw_res;
    END IF;
    -- Must start with "123456"
    IF val_str NOT LIKE '123456%' THEN
        RAISE EXCEPTION 'TEST FAILED [typed-numeric]: unexpected value %. raw=%', val_str, raw_res;
    END IF;
    -- Must be a JSON string (i.e., NOT a bare JSON number) — raw JSON must quote it
    -- A JSON string looks like: "val":"123456..." whereas a number looks like "val":123456
    IF raw_res::text LIKE '%"val":1%' THEN
        RAISE EXCEPTION 'TEST FAILED [typed-numeric]: numeric stored as JSON number, expected string. raw=%', raw_res;
    END IF;

    RAISE NOTICE 'PASSED: numeric → JSON string (%)', val_str;
END $$;

DROP TABLE _t1;

-- ===========================================================================
-- Test 2: uuid → JSON string (canonical form)
-- ===========================================================================

CREATE TEMP TABLE _t2 (instance_id TEXT);
INSERT INTO _t2 SELECT df.start(
    df.as($$SELECT 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'::uuid AS val$$, 'r'),
    'test-typed-uuid'
);

DO $$
DECLARE
    inst_id TEXT;
    status  TEXT;
    raw_res JSONB;
    val_str TEXT;
BEGIN
    SELECT instance_id INTO inst_id FROM _t2;
    SELECT df.await_instance(inst_id) INTO status;

    IF status != 'completed' THEN
        RAISE EXCEPTION 'TEST FAILED [typed-uuid]: status=%', status;
    END IF;

    SELECT result INTO raw_res FROM df.nodes
    WHERE instance_id = inst_id AND result_name = 'r' AND node_type = 'SQL';

    val_str := raw_res->'rows'->0->>'val';

    IF val_str IS NULL THEN
        RAISE EXCEPTION 'TEST FAILED [typed-uuid]: uuid encoded as null. raw=%', raw_res;
    END IF;
    IF val_str != 'a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11' THEN
        RAISE EXCEPTION 'TEST FAILED [typed-uuid]: expected canonical uuid, got %. raw=%', val_str, raw_res;
    END IF;

    RAISE NOTICE 'PASSED: uuid → JSON string (%)', val_str;
END $$;

DROP TABLE _t2;

-- ===========================================================================
-- Test 3: timestamptz → JSON string (RFC3339)
-- ===========================================================================

CREATE TEMP TABLE _t3 (instance_id TEXT);
INSERT INTO _t3 SELECT df.start(
    df.as($$SELECT '2024-06-15 12:30:00+00'::timestamptz AS val$$, 'r'),
    'test-typed-tstz'
);

DO $$
DECLARE
    inst_id TEXT;
    status  TEXT;
    raw_res JSONB;
    val_str TEXT;
BEGIN
    SELECT instance_id INTO inst_id FROM _t3;
    SELECT df.await_instance(inst_id) INTO status;

    IF status != 'completed' THEN
        RAISE EXCEPTION 'TEST FAILED [typed-tstz]: status=%', status;
    END IF;

    SELECT result INTO raw_res FROM df.nodes
    WHERE instance_id = inst_id AND result_name = 'r' AND node_type = 'SQL';

    val_str := raw_res->'rows'->0->>'val';

    IF val_str IS NULL THEN
        RAISE EXCEPTION 'TEST FAILED [typed-tstz]: timestamptz encoded as null. raw=%', raw_res;
    END IF;
    -- RFC3339: must contain 'T' separator and start with expected date
    IF val_str NOT LIKE '2024-06-15T%' THEN
        RAISE EXCEPTION 'TEST FAILED [typed-tstz]: expected RFC3339 starting 2024-06-15T, got %. raw=%', val_str, raw_res;
    END IF;

    RAISE NOTICE 'PASSED: timestamptz → RFC3339 string (%)', val_str;
END $$;

DROP TABLE _t3;

-- ===========================================================================
-- Test 4: timestamp (no timezone) → JSON string
-- ===========================================================================

CREATE TEMP TABLE _t4 (instance_id TEXT);
INSERT INTO _t4 SELECT df.start(
    df.as($$SELECT '2024-06-15 12:30:00'::timestamp AS val$$, 'r'),
    'test-typed-ts'
);

DO $$
DECLARE
    inst_id TEXT;
    status  TEXT;
    raw_res JSONB;
    val_str TEXT;
BEGIN
    SELECT instance_id INTO inst_id FROM _t4;
    SELECT df.await_instance(inst_id) INTO status;

    IF status != 'completed' THEN
        RAISE EXCEPTION 'TEST FAILED [typed-ts]: status=%', status;
    END IF;

    SELECT result INTO raw_res FROM df.nodes
    WHERE instance_id = inst_id AND result_name = 'r' AND node_type = 'SQL';

    val_str := raw_res->'rows'->0->>'val';

    IF val_str IS NULL THEN
        RAISE EXCEPTION 'TEST FAILED [typed-ts]: timestamp encoded as null. raw=%', raw_res;
    END IF;
    IF val_str NOT LIKE '2024-06-15T%' THEN
        RAISE EXCEPTION 'TEST FAILED [typed-ts]: expected timestamp string starting 2024-06-15T, got %. raw=%', val_str, raw_res;
    END IF;

    RAISE NOTICE 'PASSED: timestamp → JSON string (%)', val_str;
END $$;

DROP TABLE _t4;

-- ===========================================================================
-- Test 5: date → JSON string (YYYY-MM-DD)
-- ===========================================================================

CREATE TEMP TABLE _t5 (instance_id TEXT);
INSERT INTO _t5 SELECT df.start(
    df.as($$SELECT '2024-06-15'::date AS val$$, 'r'),
    'test-typed-date'
);

DO $$
DECLARE
    inst_id TEXT;
    status  TEXT;
    raw_res JSONB;
    val_str TEXT;
BEGIN
    SELECT instance_id INTO inst_id FROM _t5;
    SELECT df.await_instance(inst_id) INTO status;

    IF status != 'completed' THEN
        RAISE EXCEPTION 'TEST FAILED [typed-date]: status=%', status;
    END IF;

    SELECT result INTO raw_res FROM df.nodes
    WHERE instance_id = inst_id AND result_name = 'r' AND node_type = 'SQL';

    val_str := raw_res->'rows'->0->>'val';

    IF val_str IS NULL THEN
        RAISE EXCEPTION 'TEST FAILED [typed-date]: date encoded as null. raw=%', raw_res;
    END IF;
    IF val_str != '2024-06-15' THEN
        RAISE EXCEPTION 'TEST FAILED [typed-date]: expected 2024-06-15, got %. raw=%', val_str, raw_res;
    END IF;

    RAISE NOTICE 'PASSED: date → JSON string (%)', val_str;
END $$;

DROP TABLE _t5;

-- ===========================================================================
-- Test 6: jsonb → native JSON value (not double-encoded as string)
-- ===========================================================================

CREATE TEMP TABLE _t6 (instance_id TEXT);
INSERT INTO _t6 SELECT df.start(
    df.as($$SELECT '{"key":"world","count":42}'::jsonb AS val$$, 'r'),
    'test-typed-jsonb'
);

DO $$
DECLARE
    inst_id TEXT;
    status  TEXT;
    raw_res JSONB;
    val_obj JSONB;
BEGIN
    SELECT instance_id INTO inst_id FROM _t6;
    SELECT df.await_instance(inst_id) INTO status;

    IF status != 'completed' THEN
        RAISE EXCEPTION 'TEST FAILED [typed-jsonb]: status=%', status;
    END IF;

    SELECT result INTO raw_res FROM df.nodes
    WHERE instance_id = inst_id AND result_name = 'r' AND node_type = 'SQL';

    -- jsonb should be a nested JSON object, not a JSON string (double-encoded)
    val_obj := raw_res->'rows'->0->'val';

    IF val_obj IS NULL THEN
        RAISE EXCEPTION 'TEST FAILED [typed-jsonb]: jsonb encoded as null. raw=%', raw_res;
    END IF;
    -- Must be a JSON object (jsonb_typeof returns 'object'), not a string
    IF jsonb_typeof(val_obj) != 'object' THEN
        RAISE EXCEPTION 'TEST FAILED [typed-jsonb]: expected object type, got %. raw=%', jsonb_typeof(val_obj), raw_res;
    END IF;
    IF val_obj->>'key' != 'world' OR (val_obj->>'count')::int != 42 THEN
        RAISE EXCEPTION 'TEST FAILED [typed-jsonb]: unexpected object contents. raw=%', raw_res;
    END IF;

    RAISE NOTICE 'PASSED: jsonb → native JSON object';
END $$;

DROP TABLE _t6;

-- ===========================================================================
-- Test 7: int2 (smallint) → JSON integer
-- ===========================================================================

CREATE TEMP TABLE _t7 (instance_id TEXT);
INSERT INTO _t7 SELECT df.start(
    df.as($$SELECT 32767::smallint AS val$$, 'r'),
    'test-typed-int2'
);

DO $$
DECLARE
    inst_id TEXT;
    status  TEXT;
    raw_res JSONB;
    val_n   JSONB;
BEGIN
    SELECT instance_id INTO inst_id FROM _t7;
    SELECT df.await_instance(inst_id) INTO status;

    IF status != 'completed' THEN
        RAISE EXCEPTION 'TEST FAILED [typed-int2]: status=%', status;
    END IF;

    SELECT result INTO raw_res FROM df.nodes
    WHERE instance_id = inst_id AND result_name = 'r' AND node_type = 'SQL';

    val_n := raw_res->'rows'->0->'val';

    IF val_n IS NULL THEN
        RAISE EXCEPTION 'TEST FAILED [typed-int2]: int2 encoded as null. raw=%', raw_res;
    END IF;
    IF jsonb_typeof(val_n) != 'number' THEN
        RAISE EXCEPTION 'TEST FAILED [typed-int2]: expected number type, got %. raw=%', jsonb_typeof(val_n), raw_res;
    END IF;
    IF (val_n::text)::int != 32767 THEN
        RAISE EXCEPTION 'TEST FAILED [typed-int2]: expected 32767, got %. raw=%', val_n, raw_res;
    END IF;

    RAISE NOTICE 'PASSED: int2 → JSON integer (%)', val_n;
END $$;

DROP TABLE _t7;

-- ===========================================================================
-- Test 8: float4 / float8 → JSON number
-- ===========================================================================

CREATE TEMP TABLE _t8 (instance_id TEXT);
INSERT INTO _t8 SELECT df.start(
    df.as($$SELECT 3.14::float4 AS f4, 2.718281828::float8 AS f8$$, 'r'),
    'test-typed-float'
);

DO $$
DECLARE
    inst_id TEXT;
    status  TEXT;
    raw_res JSONB;
    f4_val  JSONB;
    f8_val  JSONB;
BEGIN
    SELECT instance_id INTO inst_id FROM _t8;
    SELECT df.await_instance(inst_id) INTO status;

    IF status != 'completed' THEN
        RAISE EXCEPTION 'TEST FAILED [typed-float]: status=%', status;
    END IF;

    SELECT result INTO raw_res FROM df.nodes
    WHERE instance_id = inst_id AND result_name = 'r' AND node_type = 'SQL';

    f4_val := raw_res->'rows'->0->'f4';
    f8_val := raw_res->'rows'->0->'f8';

    IF f4_val IS NULL OR f8_val IS NULL THEN
        RAISE EXCEPTION 'TEST FAILED [typed-float]: float encoded as null. raw=%', raw_res;
    END IF;
    IF jsonb_typeof(f4_val) != 'number' OR jsonb_typeof(f8_val) != 'number' THEN
        RAISE EXCEPTION 'TEST FAILED [typed-float]: expected number type, got f4=%, f8=%. raw=%',
            jsonb_typeof(f4_val), jsonb_typeof(f8_val), raw_res;
    END IF;

    RAISE NOTICE 'PASSED: float4/float8 → JSON number (f4=%, f8=%)', f4_val, f8_val;
END $$;

DROP TABLE _t8;

-- ===========================================================================
-- Test 9: SQL NULL → JSON null for typed columns
-- ===========================================================================

CREATE TEMP TABLE _t9 (instance_id TEXT);
INSERT INTO _t9 SELECT df.start(
    df.as($$SELECT NULL::numeric AS n, NULL::uuid AS u,
                  NULL::timestamptz AS ts, NULL::jsonb AS j$$, 'r'),
    'test-typed-null'
);

DO $$
DECLARE
    inst_id TEXT;
    status  TEXT;
    raw_res JSONB;
    row0    JSONB;
BEGIN
    SELECT instance_id INTO inst_id FROM _t9;
    SELECT df.await_instance(inst_id) INTO status;

    IF status != 'completed' THEN
        RAISE EXCEPTION 'TEST FAILED [typed-null]: status=%', status;
    END IF;

    SELECT result INTO raw_res FROM df.nodes
    WHERE instance_id = inst_id AND result_name = 'r' AND node_type = 'SQL';

    row0 := raw_res->'rows'->0;

    -- Each NULL column must appear as JSON null (key present, value null)
    IF NOT (row0 ? 'n' AND row0->'n' = 'null'::jsonb) THEN
        RAISE EXCEPTION 'TEST FAILED [typed-null]: NULL numeric not null in JSON: row=%', row0;
    END IF;
    IF NOT (row0 ? 'u' AND row0->'u' = 'null'::jsonb) THEN
        RAISE EXCEPTION 'TEST FAILED [typed-null]: NULL uuid not null in JSON: row=%', row0;
    END IF;
    IF NOT (row0 ? 'ts' AND row0->'ts' = 'null'::jsonb) THEN
        RAISE EXCEPTION 'TEST FAILED [typed-null]: NULL timestamptz not null in JSON: row=%', row0;
    END IF;
    IF NOT (row0 ? 'j' AND row0->'j' = 'null'::jsonb) THEN
        RAISE EXCEPTION 'TEST FAILED [typed-null]: NULL jsonb not null in JSON: row=%', row0;
    END IF;

    RAISE NOTICE 'PASSED: SQL NULL → JSON null';
END $$;

DROP TABLE _t9;

-- ===========================================================================
-- Test 10: reject an unsupported RETURNING type before the DELETE can commit.
-- ===========================================================================

DROP TABLE IF EXISTS test_typed_queue;
CREATE TABLE test_typed_queue (payload bytea);
INSERT INTO test_typed_queue VALUES ('hello');
CREATE TEMP TABLE _t10 (instance_id TEXT);
INSERT INTO _t10 SELECT df.start(
    $$DELETE FROM test_typed_queue RETURNING payload$$,
    'test-typed-unsupported'
);

DO $$
DECLARE
    inst_id    TEXT;
    wf_status  TEXT;
    node_error TEXT;
BEGIN
    SELECT instance_id INTO inst_id FROM _t10;
    SELECT df.await_instance(inst_id) INTO wf_status;

    IF wf_status != 'failed' THEN
        RAISE EXCEPTION 'TEST FAILED [typed-unsupported]: expected failed, got %', wf_status;
    END IF;

    SELECT result::text INTO node_error FROM df.nodes
    WHERE instance_id = inst_id AND df.nodes.status = 'failed' LIMIT 1;

    IF node_error IS NULL OR node_error NOT LIKE '%Unsupported column type%' THEN
        RAISE EXCEPTION 'TEST FAILED [typed-unsupported]: expected unsupported-type error, got: %', node_error;
    END IF;
    IF (SELECT count(*) FROM test_typed_queue) <> 1 THEN
        RAISE EXCEPTION 'TEST FAILED [typed-unsupported]: DELETE committed';
    END IF;

    RAISE NOTICE 'PASSED: unsupported type (bytea) → explicit error';
END $$;

DROP TABLE _t10;

-- A column with an incompatible type must not silently replace a condition.
CREATE TEMP TABLE _duplicates AS
SELECT df.start(statement) AS id FROM (VALUES
    ('DELETE FROM test_typed_queue RETURNING false AS decision, 1 AS decision'),
    ('SELECT 1 AS decision, 2::bigint AS decision WHERE false')
) AS cases(statement);
DO $$
DECLARE
    inst_id text;
    state text;
BEGIN
    FOR inst_id IN SELECT id FROM _duplicates LOOP
        state := df.await_instance(inst_id);
        IF state IS DISTINCT FROM 'failed' OR NOT EXISTS (
            SELECT FROM df.instance_nodes(inst_id)
            WHERE status = 'failed' AND result LIKE '%Duplicate result column label%decision%'
        ) THEN
            RAISE EXCEPTION 'TEST FAILED [duplicate labels]: %', inst_id;
        END IF;
    END LOOP;
    IF (SELECT count(*) FROM test_typed_queue) <> 1 THEN
        RAISE EXCEPTION 'TEST FAILED [duplicate labels]: DELETE committed';
    END IF;
END $$;
DROP TABLE _duplicates;

CREATE TEMP TABLE _compatible_labels AS
SELECT df.start(statement) AS id, expected FROM (VALUES
    ('SELECT 1, 2, ''x''::char(3) AS padded',
     '{"rows":[{"?column?":2,"padded":"x  "}],"row_count":1}'::jsonb),
    ($sql$SELECT 'old'::text AS title, 'new'::varchar(50) AS title,
                 'old'::text AS owner, 'bob'::name AS owner,
                 '{}'::json AS meta, '{"version":2}'::jsonb AS meta$sql$,
     '{"rows":[{"title":"new","owner":"bob","meta":{"version":2}}],"row_count":1}'::jsonb),
    -- The first payload cannot be decoded, but its label keeps the first
    -- position for bare $deleted even though its value comes from column 3.
    (($sql$DELETE FROM test_typed_queue
           RETURNING '"\uD800"'::json AS payload, 7 AS marker, '{}'::jsonb AS payload$sql$ |=> 'deleted')
        ~> 'SELECT $deleted::jsonb AS first_value, $deleted.marker AS marker',
     '{"rows":[{"first_value":{},"marker":7}],"row_count":1}'::jsonb),
    ('SELECT 1 AS decision, 2 AS decision WHERE false',
     '{"rows":[],"row_count":0}'::jsonb)
) AS cases(statement, expected);
DO $$
DECLARE
    c record;
    state text;
BEGIN
    FOR c IN SELECT * FROM _compatible_labels LOOP
        state := df.await_instance(c.id);
        IF state IS DISTINCT FROM 'completed'
            OR df.result(c.id)::jsonb IS DISTINCT FROM c.expected THEN
            RAISE EXCEPTION 'TEST FAILED [compatible labels]: expected %, got %', c.expected, df.result(c.id);
        END IF;
    END LOOP;
    IF EXISTS (SELECT FROM test_typed_queue) THEN
        RAISE EXCEPTION 'TEST FAILED [compatible labels]: DELETE did not commit';
    END IF;
END $$;
DROP TABLE _compatible_labels, test_typed_queue;

-- ===========================================================================
-- Test 11: NaN / Infinity float → JSON null (column present, value null)
-- ===========================================================================

CREATE TEMP TABLE _t11 (instance_id TEXT);
INSERT INTO _t11 SELECT df.start(
    df.as($$SELECT 'NaN'::float8 AS nan_col, 'Infinity'::float8 AS inf_col, 1 AS normal$$, 'r'),
    'test-typed-nan'
);

DO $$
DECLARE
    inst_id    TEXT;
    wf_status  TEXT;
    raw_res    JSONB;
    row0       JSONB;
BEGIN
    SELECT instance_id INTO inst_id FROM _t11;
    SELECT df.await_instance(inst_id) INTO wf_status;

    IF wf_status != 'completed' THEN
        RAISE EXCEPTION 'TEST FAILED [typed-nan]: expected completed, got %', wf_status;
    END IF;

    SELECT result INTO raw_res FROM df.nodes
    WHERE instance_id = inst_id AND result_name = 'r' AND node_type = 'SQL';

    row0 := raw_res->'rows'->0;

    -- nan_col and inf_col must be present in the row (key exists) with a JSON null value
    IF NOT (row0 ? 'nan_col' AND row0->'nan_col' = 'null'::jsonb) THEN
        RAISE EXCEPTION 'TEST FAILED [typed-nan]: NaN not stored as null. row=%', row0;
    END IF;
    IF NOT (row0 ? 'inf_col' AND row0->'inf_col' = 'null'::jsonb) THEN
        RAISE EXCEPTION 'TEST FAILED [typed-nan]: Infinity not stored as null. row=%', row0;
    END IF;
    -- The finite column must still be a number
    IF jsonb_typeof(row0->'normal') != 'number' THEN
        RAISE EXCEPTION 'TEST FAILED [typed-nan]: finite column not a number. row=%', row0;
    END IF;

    RAISE NOTICE 'PASSED: NaN/Infinity float → JSON null';
END $$;

DROP TABLE _t11;

-- ===========================================================================
-- Test 12: End-to-end — numeric round-trip through variable substitution
-- Confirms: SELECT → result JSON (as string) → $var substitution → INSERT
-- ===========================================================================

DROP TABLE IF EXISTS test_typed_roundtrip;
CREATE TABLE test_typed_roundtrip (id SERIAL, val NUMERIC(20, 8));
INSERT INTO test_typed_roundtrip (val) VALUES (9876543.12345678);

CREATE TEMP TABLE _t12 (instance_id TEXT);
INSERT INTO _t12 SELECT df.start(
    $$SELECT val FROM test_typed_roundtrip ORDER BY id LIMIT 1$$ |=> 'n'
    ~> $$INSERT INTO test_typed_roundtrip (val) SELECT $n::numeric$$,
    'test-typed-roundtrip'
);

DO $$
DECLARE
    inst_id TEXT;
    status  TEXT;
    stored  NUMERIC;
BEGIN
    SELECT instance_id INTO inst_id FROM _t12;
    SELECT df.await_instance(inst_id) INTO status;

    IF status != 'completed' THEN
        RAISE EXCEPTION 'TEST FAILED [typed-roundtrip]: status=%', status;
    END IF;

    SELECT val INTO stored FROM test_typed_roundtrip ORDER BY id DESC LIMIT 1;

    IF stored IS NULL OR stored != 9876543.12345678 THEN
        RAISE EXCEPTION 'TEST FAILED [typed-roundtrip]: expected 9876543.12345678, got %', stored;
    END IF;

    RAISE NOTICE 'PASSED: numeric end-to-end round-trip (%)', stored;
END $$;

DROP TABLE _t12;
DROP TABLE test_typed_roundtrip;

-- Test 13: non-finite numeric and temporal values must survive RETURNING.
DROP TABLE IF EXISTS test_typed_special;
CREATE TABLE test_typed_special (id integer);
CREATE TEMP TABLE _t13 AS SELECT df.start(
    $$INSERT INTO test_typed_special VALUES (1)
      RETURNING 'NaN'::numeric AS n,
                'infinity'::date AS d, '-infinity'::date AS nd,
                'infinity'::timestamp AS ts, '-infinity'::timestamp AS nts,
                'infinity'::timestamptz AS tz, '-infinity'::timestamptz AS ntz$$,
    'test-typed-special'
) AS id;

DO $$
DECLARE
    inst_id text := (SELECT id FROM _t13);
    state text := df.await_instance(inst_id);
    row0 jsonb := df.result(inst_id)::jsonb #> '{rows,0}';
BEGIN
    IF state IS DISTINCT FROM 'completed' OR row0 IS DISTINCT FROM
        '{"n":"NaN","d":"infinity","nd":"-infinity","ts":"infinity",
          "nts":"-infinity","tz":"infinity","ntz":"-infinity"}'::jsonb
        OR (SELECT count(*) FROM test_typed_special) <> 1 THEN
        RAISE EXCEPTION 'TEST FAILED [typed-special]: status=%, row=%', state, row0;
    END IF;
END $$;

DROP TABLE _t13, test_typed_special;

-- PostgreSQL 14 added numeric infinities.
SELECT current_setting('server_version_num')::int >= 140000 AS has_numeric_infinity \gset
\if :has_numeric_infinity
CREATE TEMP TABLE _t14 AS SELECT df.start(
    $$SELECT 'Infinity'::numeric AS p, '-Infinity'::numeric AS n$$
) AS id;
DO $$
DECLARE
    inst_id text := (SELECT id FROM _t14);
BEGIN
    IF df.await_instance(inst_id) IS DISTINCT FROM 'completed' OR
        df.result(inst_id)::jsonb #> '{rows,0}' IS DISTINCT FROM
        '{"p":"Infinity","n":"-Infinity"}'::jsonb THEN
        RAISE EXCEPTION 'TEST FAILED [typed-numeric-infinity]: %', df.result(inst_id);
    END IF;
END $$;
DROP TABLE _t14;
\endif

RESET SESSION AUTHORIZATION;
SELECT 'TEST PASSED' AS result;
