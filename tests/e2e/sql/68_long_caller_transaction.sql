-- Copyright (c) Microsoft Corporation.
-- Licensed under the PostgreSQL License.

-- A caller-mode df.start() persists its graph in the caller's transaction but
-- hands the orchestration to duroxide on a separate committed connection. The
-- worker must follow the originating transaction rather than treating a legal
-- transaction lasting more than five seconds as a rollback.

CREATE TEMP TABLE _long_tx_state (instance_id TEXT, scenario TEXT);
DROP TABLE IF EXISTS long_tx_effects;
CREATE TABLE long_tx_effects (
    instance_id TEXT NOT NULL,
    scenario TEXT NOT NULL,
    PRIMARY KEY (instance_id, scenario)
);

CREATE OR REPLACE FUNCTION pg_temp.engine_info(p_instance_id TEXT)
RETURNS TABLE(status TEXT, output TEXT)
LANGUAGE plpgsql
AS $$
DECLARE
    provider_schema TEXT := df.duroxide_schema();
BEGIN
    RETURN QUERY EXECUTE format(
        'SELECT i.status, i.output FROM %I.get_instance_info($1) i',
        provider_schema
    ) USING p_instance_id;
END
$$;

-- A long transaction that commits must still execute exactly once.
BEGIN;
INSERT INTO _long_tx_state
SELECT df.start(
    'INSERT INTO long_tx_effects(instance_id, scenario)
     VALUES (''{sys_instance_id}'', ''committed'')',
    'long-caller-transaction'
), 'committed';

DO $$
DECLARE
    v_instance_id TEXT;
    engine_status TEXT;
    attempts INT := 0;
BEGIN
    SELECT s.instance_id INTO v_instance_id
    FROM _long_tx_state s
    WHERE s.scenario = 'committed';
    LOOP
        SELECT i.status INTO engine_status
        FROM pg_temp.engine_info(v_instance_id) i;
        EXIT WHEN lower(COALESCE(engine_status, '')) = 'running' OR attempts >= 300;
        PERFORM pg_sleep(0.1);
        attempts := attempts + 1;
    END LOOP;

    IF lower(COALESCE(engine_status, '')) != 'running' THEN
        RAISE EXCEPTION
            'TEST FAILED [long commit]: engine did not start while caller transaction was open (status=%)',
            engine_status;
    END IF;

    -- Exceed the legacy fixed graph-visibility timeout after the engine is
    -- definitely running.
    PERFORM pg_sleep(6);
END
$$;
COMMIT;

DO $$
DECLARE
    v_instance_id TEXT;
    final_status TEXT;
    effect_count INT;
BEGIN
    SELECT s.instance_id INTO v_instance_id
    FROM _long_tx_state s
    WHERE s.scenario = 'committed';
    SELECT df.await_instance(v_instance_id, 30) INTO final_status;
    SELECT count(*) INTO effect_count
    FROM long_tx_effects e
    WHERE e.instance_id = v_instance_id
      AND e.scenario = 'committed';

    IF final_status IS DISTINCT FROM 'completed' OR effect_count != 1 THEN
        RAISE EXCEPTION
            'TEST FAILED [long commit]: status=%, effects=% (expected completed/1)',
            final_status, effect_count;
    END IF;
END
$$;

-- Keep the graph locked across commit. A connection failure must use the
-- transient retry budget, but waiting for the transaction or lock must not.
CREATE EXTENSION IF NOT EXISTS dblink;
SELECT dblink_connect('graph_ddl', format('host=localhost dbname=%L port=%s user=postgres application_name=graph_ddl',
    current_database(), current_setting('port')));
SELECT dblink_exec('graph_ddl', 'BEGIN');
BEGIN;
LOCK TABLE df.instances IN ACCESS EXCLUSIVE MODE;
INSERT INTO _long_tx_state
SELECT df.start(
    'INSERT INTO long_tx_effects(instance_id, scenario)
     VALUES (''{sys_instance_id}'', ''transient-retry'')',
    'graph-probe-transient-retry'
), 'transient-retry';

SELECT dblink_send_query('graph_ddl', 'LOCK TABLE df.instances IN ACCESS EXCLUSIVE MODE');
DO $$
DECLARE
    waiting BOOLEAN;
    id TEXT := (SELECT instance_id FROM _long_tx_state WHERE scenario = 'transient-retry');
BEGIN
    FOR attempt IN 1..300 LOOP
        PERFORM pg_stat_clear_snapshot();
        EXECUTE format('SELECT EXISTS (SELECT FROM %I.history
            WHERE instance_id = $1 AND event_data::jsonb->>''type'' = ''ActivityCompleted''
              AND event_data::jsonb->>''result'' LIKE ''%%in_progress%%'')', df.duroxide_schema())
            INTO waiting USING id;
        IF waiting AND EXISTS (SELECT FROM pg_stat_activity
            WHERE application_name = 'graph_ddl' AND pg_backend_pid() = ANY(pg_blocking_pids(pid))) THEN
            RETURN;
        END IF;
        PERFORM pg_sleep(0.1);
    END LOOP;
    RAISE EXCEPTION 'TEST FAILED: no caller wait observed with DDL queued';
END $$;
COMMIT;
SELECT * FROM dblink_get_result('graph_ddl') AS ddl(status text);
SELECT * FROM dblink_get_result('graph_ddl') AS ddl(status text);

DO $$
DECLARE
    v_instance_id TEXT;
    engine_status TEXT;
    probe_pid INT;
    probe_start TIMESTAMPTZ;
    terminated_at TIMESTAMPTZ;
    retry_before BIGINT;
    retry_id BIGINT;
    wait_id BIGINT;
    deadline TIMESTAMPTZ;
    probe_event TEXT := format($query$
        SELECT max(event_id) FROM %I.history
        WHERE instance_id = $1 AND event_data::jsonb->>'type' = 'ActivityCompleted'
          AND (event_data::jsonb->>'result')::jsonb->>'state' = $2
    $query$, df.duroxide_schema());
    attempts INT := 0;
BEGIN
    SELECT s.instance_id INTO v_instance_id
    FROM _long_tx_state s
    WHERE s.scenario = 'transient-retry';

    LOOP
        SELECT i.status INTO engine_status
        FROM pg_temp.engine_info(v_instance_id) i;
        EXIT WHEN lower(COALESCE(engine_status, '')) = 'running' OR attempts >= 300;
        PERFORM pg_sleep(0.1);
        attempts := attempts + 1;
    END LOOP;
    IF lower(COALESCE(engine_status, '')) != 'running' THEN
        RAISE EXCEPTION
            'TEST FAILED [transient retry]: engine did not start (status=%)',
            engine_status;
    END IF;

    -- The short lock timeout can beat pg_terminate_backend. Target only
    -- graph reads, not other management queries blocked by the same DDL.
    EXECUTE probe_event INTO retry_before USING v_instance_id, 'retry';
    deadline := clock_timestamp() + interval '30 seconds';
    LOOP
        IF terminated_at IS NOT NULL THEN
            EXECUTE probe_event INTO retry_id USING v_instance_id, 'retry';
            EXIT WHEN retry_id > COALESCE(retry_before, -1);
        END IF;
        IF clock_timestamp() > deadline THEN
            RAISE EXCEPTION 'TEST FAILED: no retry recorded after disconnecting a graph probe';
        END IF;
        PERFORM pg_stat_clear_snapshot();
        SELECT pid, query_start INTO probe_pid, probe_start
        FROM pg_stat_activity
        WHERE application_name = 'pg_durable:worker:management'
          AND datname = current_database()
          AND state = 'active'
          AND query ILIKE 'SELECT root_node,%submitted_by%FROM df.instances%'
          AND (terminated_at IS NULL OR query_start > terminated_at)
        ORDER BY query_start
        LIMIT 1;
        IF probe_pid IS NOT NULL AND pg_terminate_backend(probe_pid) THEN
            terminated_at := probe_start;
        END IF;
        PERFORM pg_sleep(0.025);
    END LOOP;

    -- A later lock wait must not consume another retry. Intermediate
    -- attempts can be missed by the observer or reuse the same connection.
    deadline := clock_timestamp() + interval '20 seconds';
    LOOP
        EXECUTE probe_event INTO wait_id USING v_instance_id, 'in_progress';
        EXIT WHEN wait_id > retry_id;
        IF clock_timestamp() > deadline THEN
            RAISE EXCEPTION 'TEST FAILED: no lock wait recorded after retry event %', retry_id;
        END IF;
        PERFORM pg_stat_clear_snapshot();
        IF EXISTS (SELECT FROM pg_stat_activity
                   WHERE application_name = 'pg_durable:worker:management'
                     AND datname = current_database() AND state = 'active'
                     AND query ILIKE 'SELECT root_node,%submitted_by%FROM df.instances%'
                     AND clock_timestamp() - query_start > interval '750 ms') THEN
            RAISE EXCEPTION 'TEST FAILED: blocked graph probe held a worker slot too long';
        END IF;
        PERFORM pg_sleep(0.05);
    END LOOP;
END
$$;
SELECT dblink_exec('graph_ddl', 'ROLLBACK');

DO $$
DECLARE
    v_instance_id TEXT;
    final_status TEXT;
    effect_count INT;
BEGIN
    SELECT s.instance_id INTO v_instance_id
    FROM _long_tx_state s
    WHERE s.scenario = 'transient-retry';
    SELECT df.await_instance(v_instance_id, 30) INTO final_status;
    SELECT count(*) INTO effect_count
    FROM long_tx_effects e
    WHERE e.instance_id = v_instance_id
      AND e.scenario = 'transient-retry';

    IF final_status IS DISTINCT FROM 'completed' OR effect_count != 1 THEN
        RAISE EXCEPTION
            'TEST FAILED [transient retry]: status=%, effects=% (expected completed/1)',
            final_status, effect_count;
    END IF;
END
$$;

-- A whole-transaction rollback has an aborted originating xid. It must fail
-- without running SQL and without leaving a df.instances row.
SELECT dblink_exec('graph_ddl', 'BEGIN');
BEGIN;
INSERT INTO _long_tx_state
SELECT df.start(
    'INSERT INTO long_tx_effects(instance_id, scenario)
     VALUES (''{sys_instance_id}'', ''whole-rollback'')',
    'whole-transaction-rollback'
) AS instance_id, 'whole-rollback-open'
RETURNING instance_id AS whole_rollback_id \gset

DO $$
DECLARE
    v_instance_id TEXT;
    engine_status TEXT;
    attempts INT := 0;
BEGIN
    SELECT s.instance_id INTO v_instance_id
    FROM _long_tx_state s
    WHERE s.scenario = 'whole-rollback-open';

    LOOP
        SELECT i.status INTO engine_status
        FROM pg_temp.engine_info(v_instance_id) i;
        EXIT WHEN lower(COALESCE(engine_status, '')) = 'running' OR attempts >= 300;
        PERFORM pg_sleep(0.1);
        attempts := attempts + 1;
    END LOOP;

    IF lower(COALESCE(engine_status, '')) != 'running' THEN
        RAISE EXCEPTION
            'TEST FAILED [whole rollback]: engine did not start while caller transaction was open (status=%)',
            engine_status;
    END IF;

    -- The transaction remains legal and in progress past the old timeout. The
    -- transaction-aware path must keep waiting until the rollback below.
    PERFORM pg_sleep(6);
END
$$;
SELECT dblink_send_query('graph_ddl', 'LOCK TABLE df.instances IN ACCESS EXCLUSIVE MODE');
DO $$
BEGIN
    FOR attempt IN 1..300 LOOP
        PERFORM pg_stat_clear_snapshot();
        IF EXISTS (SELECT FROM pg_stat_activity WHERE application_name = 'graph_ddl'
                   AND pg_backend_pid() = ANY(pg_blocking_pids(pid))) THEN
            RETURN;
        END IF;
        PERFORM pg_sleep(0.05);
    END LOOP;
    RAISE EXCEPTION 'TEST FAILED: rollback test did not queue DDL';
END $$;
ROLLBACK;

SELECT * FROM dblink_get_result('graph_ddl') AS ddl(status text);
SELECT * FROM dblink_get_result('graph_ddl') AS ddl(status text);
INSERT INTO _long_tx_state VALUES (:'whole_rollback_id', 'whole-rollback');

-- Finalization itself may need the table. Observe the probe outcome before
-- releasing the lock so a graph-first probe cannot pass by waiting it out.
DO $$
DECLARE
    aborted BOOLEAN;
    id TEXT := (SELECT instance_id FROM _long_tx_state WHERE scenario = 'whole-rollback');
BEGIN
    FOR attempt IN 1..300 LOOP
        EXECUTE format('SELECT EXISTS (SELECT FROM %I.history
            WHERE instance_id = $1 AND event_data::jsonb->>''type'' = ''ActivityCompleted''
              AND (event_data::jsonb->>''result'')::jsonb->>''state'' = ''aborted'')', df.duroxide_schema())
            INTO aborted USING id;
        EXIT WHEN aborted;
        PERFORM pg_sleep(0.05);
    END LOOP;
    IF NOT aborted THEN
        RAISE EXCEPTION 'TEST FAILED: graph lock concealed an aborted transaction';
    END IF;
END $$;
SELECT dblink_exec('graph_ddl', 'ROLLBACK');
SELECT dblink_disconnect('graph_ddl');

DO $$
DECLARE
    v_instance_id TEXT;
    engine_status TEXT;
    engine_output TEXT;
    attempts INT := 0;
BEGIN
    SELECT s.instance_id INTO v_instance_id
    FROM _long_tx_state s
    WHERE s.scenario = 'whole-rollback';

    LOOP
        SELECT i.status, i.output INTO engine_status, engine_output
        FROM pg_temp.engine_info(v_instance_id) i;
        EXIT WHEN lower(COALESCE(engine_status, '')) = 'failed' OR attempts >= 300;
        PERFORM pg_sleep(0.1);
        attempts := attempts + 1;
    END LOOP;

    IF lower(COALESCE(engine_status, '')) != 'failed'
       OR engine_output IS NULL
       OR engine_output NOT LIKE '%origin transaction%aborted%' THEN
        RAISE EXCEPTION
            'TEST FAILED [whole rollback]: engine status=%, output=%',
            engine_status, engine_output;
    END IF;
    IF EXISTS (SELECT 1 FROM df.instances i WHERE i.id = v_instance_id)
       OR EXISTS (SELECT 1 FROM long_tx_effects e WHERE e.instance_id = v_instance_id) THEN
        RAISE EXCEPTION
            'TEST FAILED [whole rollback]: rolled-back df row or side effect exists for %',
            v_instance_id;
    END IF;
END
$$;

-- Rolling back only the start's savepoint leaves the top-level xid committed
-- but the graph absent. This must be distinguished from an in-progress commit.
BEGIN;
SAVEPOINT before_start;
SELECT df.start(
    'INSERT INTO long_tx_effects(instance_id, scenario)
     VALUES (''{sys_instance_id}'', ''savepoint-rollback'')',
    'savepoint-rollback'
) AS savepoint_rollback_id \gset
ROLLBACK TO SAVEPOINT before_start;
COMMIT;

INSERT INTO _long_tx_state VALUES (:'savepoint_rollback_id', 'savepoint-rollback');

DO $$
DECLARE
    v_instance_id TEXT;
    engine_status TEXT;
    engine_output TEXT;
    attempts INT := 0;
BEGIN
    SELECT s.instance_id INTO v_instance_id
    FROM _long_tx_state s
    WHERE s.scenario = 'savepoint-rollback';

    LOOP
        SELECT i.status, i.output INTO engine_status, engine_output
        FROM pg_temp.engine_info(v_instance_id) i;
        EXIT WHEN lower(COALESCE(engine_status, '')) = 'failed' OR attempts >= 300;
        PERFORM pg_sleep(0.1);
        attempts := attempts + 1;
    END LOOP;

    IF lower(COALESCE(engine_status, '')) != 'failed'
       OR engine_output IS NULL
       OR engine_output NOT LIKE '%committed%graph%absent%' THEN
        RAISE EXCEPTION
            'TEST FAILED [savepoint rollback]: engine status=%, output=%',
            engine_status, engine_output;
    END IF;
    IF EXISTS (SELECT 1 FROM df.instances i WHERE i.id = v_instance_id)
       OR EXISTS (SELECT 1 FROM long_tx_effects e WHERE e.instance_id = v_instance_id) THEN
        RAISE EXCEPTION
            'TEST FAILED [savepoint rollback]: rolled-back df row or side effect exists for %',
            v_instance_id;
    END IF;
END
$$;

DROP TABLE _long_tx_state;
DROP TABLE long_tx_effects;
SELECT 'TEST PASSED: long caller transaction handoff' AS result;
