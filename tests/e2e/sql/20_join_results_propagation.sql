-- Copyright (c) Microsoft Corporation.
-- Licensed under the PostgreSQL License.

-- Tests: named results from JOIN branches are propagated to the parent orchestration
-- Covers the bug where $left_val / $right_val were not accessible after a JOIN.
SET SESSION AUTHORIZATION df_e2e_user;

-- === Test 1: named results from JOIN branches are accessible in subsequent steps ===

DROP TABLE IF EXISTS test_join_propagation;
CREATE TABLE test_join_propagation (id SERIAL, got_left INT, got_right INT);

CREATE TEMP TABLE _test_join_prop (instance_id TEXT);

INSERT INTO _test_join_prop SELECT df.start(
    (('SELECT 100 AS amount' |=> 'left_val') & ('SELECT 200 AS amount' |=> 'right_val'))
    ~> $$INSERT INTO test_join_propagation (got_left, got_right)
          VALUES ($left_val::int, $right_val::int)$$,
    'test-join-results-propagation'
);

DO $$
DECLARE
    inst_id TEXT;
    status  TEXT;
    r_left  INT;
    r_right INT;
BEGIN
    SELECT instance_id INTO inst_id FROM _test_join_prop;
    RAISE NOTICE 'Testing join results propagation: %', inst_id;

    SELECT df.await_instance(inst_id) INTO status;

    IF status != 'completed' THEN
        RAISE EXCEPTION 'TEST FAILED: status = %', status;
    END IF;

    SELECT got_left, got_right INTO r_left, r_right
    FROM test_join_propagation ORDER BY id DESC LIMIT 1;

    IF r_left != 100 OR r_right != 200 THEN
        RAISE EXCEPTION 'TEST FAILED: expected (100, 200), got (%, %)', r_left, r_right;
    END IF;

    RAISE NOTICE 'PASSED: join results propagation (left=%, right=%)', r_left, r_right;
END $$;

DROP TABLE _test_join_prop;
DROP TABLE test_join_propagation;

-- === Test 2: named result on the JOIN node itself is also accessible ===

DROP TABLE IF EXISTS test_join_named;
CREATE TABLE test_join_named (id SERIAL, combined TEXT);

CREATE TEMP TABLE _test_join_named (instance_id TEXT);

INSERT INTO _test_join_named SELECT df.start(
    ('SELECT 1 AS x' & 'SELECT 2 AS x') |=> 'pair'
    ~> $$INSERT INTO test_join_named (combined) VALUES ($pair)$$,
    'test-join-named-result'
);

DO $$
DECLARE
    inst_id TEXT;
    status  TEXT;
    r_combined TEXT;
BEGIN
    SELECT instance_id INTO inst_id FROM _test_join_named;
    RAISE NOTICE 'Testing named JOIN result: %', inst_id;

    SELECT df.await_instance(inst_id) INTO status;

    IF status != 'completed' THEN
        RAISE EXCEPTION 'TEST FAILED: status = %', status;
    END IF;

    SELECT combined INTO r_combined FROM test_join_named ORDER BY id DESC LIMIT 1;

    IF r_combined IS NULL THEN
        RAISE EXCEPTION 'TEST FAILED: combined result is NULL';
    END IF;

    RAISE NOTICE 'PASSED: named JOIN result stored (combined=%)', r_combined;
END $$;

DROP TABLE _test_join_named;
DROP TABLE test_join_named;

CREATE TEMP TABLE _named_results (scenario text, instance_id text, expected int);

-- All branches read 1. The last changed value wins, not the last inherited copy.
INSERT INTO _named_results SELECT 'rebind', df.start(
    ('SELECT 1' |=> 'cursor')
    ~> df.join3(
        'SELECT $cursor + 1' |=> 'cursor',
        'SELECT $cursor + 2' |=> 'cursor',
        'SELECT $cursor'
    )
    ~> 'SELECT $cursor AS actual'
), 3;

INSERT INTO _named_results SELECT 'break', df.start(
    df.loop(df.break('"done"') & ('SELECT 4' |=> 'sibling'))
    ~> 'SELECT $sibling AS actual'
), 4;

CREATE SEQUENCE test_named_iteration;
INSERT INTO _named_results SELECT 'root loop', df.start(
    df.loop(
        df.if(
            $$SELECT nextval('test_named_iteration') = 1$$,
            'SELECT 4' |=> 'seed',
            'SELECT $seed + 1 AS actual'
        ),
        'SELECT last_value = 1 FROM test_named_iteration'
    )
), 5;

DO $$
DECLARE
    t record;
    state text;
    actual int;
BEGIN
    FOR t IN SELECT * FROM _named_results LOOP
        state := df.await_instance(t.instance_id, 30);
        actual := (df.result(t.instance_id)::jsonb #>> '{rows,0,actual}')::int;
        IF state IS DISTINCT FROM 'completed' OR actual IS DISTINCT FROM t.expected THEN
            RAISE EXCEPTION 'TEST FAILED [%]: expected %, got % (status %)',
                t.scenario, t.expected, actual, state;
        END IF;
    END LOOP;
END $$;

DROP SEQUENCE test_named_iteration;
DROP TABLE _named_results;
RESET SESSION AUTHORIZATION;
SELECT 'TEST PASSED' AS result;
