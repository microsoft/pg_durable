-- Copyright (c) Microsoft Corporation.
-- Licensed under the PostgreSQL License.

SET SESSION AUTHORIZATION df_e2e_user;

-- Hold the SQL prefix so neither wait can subscribe before both sends.
SELECT pg_advisory_lock(456, 7);
CREATE TEMP TABLE _early AS SELECT df.start(
    'SELECT pg_advisory_xact_lock(456, 7)'
    ~> (df.wait_for_signal('next', 5) |=> 'first')
    ~> (df.wait_for_signal('next') |=> 'second')
    ~> 'SELECT ($first::jsonb->>''data'')::int AS a, ($second::jsonb->>''data'')::int AS b'
) AS id;
SELECT df.signal(id, 'next', '1') FROM _early;
SELECT df.signal(id, 'next', '2') FROM _early;
SELECT pg_advisory_unlock(456, 7);

DO $$
DECLARE
    instance text := (SELECT id FROM _early);
    state text := df.await_instance(instance, 30);
BEGIN
    IF state IS DISTINCT FROM 'completed' OR
       df.result(instance)::jsonb #> '{rows,0}' IS DISTINCT FROM '{"a":1,"b":2}'::jsonb THEN
        RAISE EXCEPTION 'TEST FAILED [early signals]: status %, result %', state, df.result(instance);
    END IF;
END $$;

-- A root loop consumes one message per generation, not both on the first wait.
CREATE TABLE test_signal_iterations (iteration serial PRIMARY KEY, item int NOT NULL);
SELECT pg_advisory_lock(456, 7);
CREATE TEMP TABLE _loop AS SELECT df.start(df.loop(
    'SELECT pg_advisory_xact_lock(456, 7)'
    ~> (df.wait_for_signal('item', 5) |=> 'item')
    ~> 'INSERT INTO test_signal_iterations(item) VALUES (($item::jsonb->>''data'')::int)',
    'SELECT count(*) < 2 FROM test_signal_iterations'
)) AS id;
SELECT df.signal(id, 'item', '3') FROM _loop;
SELECT df.signal(id, 'item', '4') FROM _loop;
SELECT pg_advisory_unlock(456, 7);

DO $$
DECLARE
    instance text := (SELECT id FROM _loop);
    state text := df.await_instance(instance, 30);
BEGIN
    IF state IS DISTINCT FROM 'completed' OR
       (SELECT array_agg(item ORDER BY iteration) FROM test_signal_iterations)
            IS DISTINCT FROM ARRAY[3,4] THEN
        RAISE EXCEPTION 'TEST FAILED [loop signals]: status %, result %', state, df.result(instance);
    END IF;
END $$;

-- Each existing branch gets its own copy of a matching signal.
CREATE TEMP TABLE _parallel AS SELECT df.start(
    df.wait_for_signal('both', 15) & df.wait_for_signal('both', 15)
) AS id;
DO $$
DECLARE
    instance text := (SELECT id FROM _parallel);
    state text;
    result jsonb;
BEGIN
    FOR attempt IN 1..100 LOOP
        EXIT WHEN (SELECT count(*) FROM df.nodes WHERE instance_id = instance
            AND node_type = 'SIGNAL' AND status = 'running') = 2;
        PERFORM pg_sleep(0.1);
    END LOOP;
    PERFORM df.signal(instance, 'both', '5');
    state := df.await_instance(instance, 30);
    result := df.result(instance)::jsonb;
    IF state IS DISTINCT FROM 'completed' OR result #>> '{0,data}' IS DISTINCT FROM '5'
        OR result #>> '{1,data}' IS DISTINCT FROM '5' THEN
        RAISE EXCEPTION 'TEST FAILED [broadcast]: status %, result %', state, result;
    END IF;
END $$;

DROP TABLE _early, _loop, _parallel, test_signal_iterations;
RESET SESSION AUTHORIZATION;
SELECT 'TEST PASSED' AS result;
