-- Copyright (c) Microsoft Corporation.
-- Licensed under the PostgreSQL License.

-- Tests: folded node status for ~> chains. Each SQL activity marks its node, and the
-- THEN nodes it starts, running; each SQL completion also completes the THEN nodes it
-- finishes. A chain must record the same statuses as before, with far fewer status
-- activities.
-- Requires superuser: reads the provider's history to count status activities, and
-- locks a node row from a second session.

CREATE EXTENSION IF NOT EXISTS dblink;
DROP TABLE IF EXISTS public._fold_effects;
CREATE TABLE public._fold_effects (v INT);

CREATE TEMP TABLE _fold_state (instance_id TEXT, variant TEXT);
INSERT INTO _fold_state SELECT df.start(
    'SELECT 1 AS a' ~> 'SELECT pg_sleep(1.5)::text AS slept, 2 AS b' ~> 'SELECT 3 AS c',
    'node-status-folding-chain'
), 'chain';
INSERT INTO _fold_state SELECT df.start(
    'SELECT 1 AS a' ~> 'SELECT 1 / 0 AS b' ~> 'SELECT 3 AS c',
    'node-status-folding-failure'
), 'failure';
INSERT INTO _fold_state SELECT df.start(
    df.join('SELECT 1 AS a' ~> 'SELECT 2 AS b', 'SELECT 3 AS c' ~> 'SELECT 4 AS d'),
    'node-status-folding-join'
), 'join';

CREATE TEMP TABLE _fold_nodes (variant TEXT, root TEXT, t1 TEXT, a TEXT, b TEXT, c TEXT);
INSERT INTO _fold_nodes
SELECT s.variant, r.id, t1.id, t1.left_node, t1.right_node, r.right_node
  FROM _fold_state s
  JOIN df.instances i ON i.id = s.instance_id
  JOIN df.nodes r ON r.instance_id = i.id AND r.id = i.root_node
  JOIN df.nodes t1 ON t1.instance_id = i.id AND t1.id = r.left_node
 WHERE s.variant IN ('chain', 'failure');

CREATE FUNCTION pg_temp.fold_statuses(p_variant TEXT)
RETURNS TABLE (sa TEXT, sb TEXT, sc TEXT, st1 TEXT, sroot TEXT)
LANGUAGE sql AS $$
    SELECT max(n.status) FILTER (WHERE n.id = f.a),
           max(n.status) FILTER (WHERE n.id = f.b),
           max(n.status) FILTER (WHERE n.id = f.c),
           max(n.status) FILTER (WHERE n.id = f.t1),
           max(n.status) FILTER (WHERE n.id = f.root)
      FROM _fold_state s
      JOIN _fold_nodes f ON f.variant = s.variant
      JOIN df.nodes n ON n.instance_id = s.instance_id
     WHERE s.variant = p_variant
$$;

-- Counts status activities scheduled by an instance and its child orchestrations.
CREATE FUNCTION pg_temp.fold_status_activities(p_variant TEXT) RETURNS BIGINT
LANGUAGE plpgsql AS $$
DECLARE
    n BIGINT;
BEGIN
    EXECUTE format(
        'SELECT count(*) FROM %I.history h
           JOIN _fold_state s ON h.instance_id = s.instance_id
                              OR h.instance_id LIKE s.instance_id || ''::%%''
          WHERE s.variant = $1
            AND h.event_data LIKE ''%%"type":"ActivityScheduled"%%''
            AND h.event_data LIKE ''%%"name":"pg_durable::activity::update-node-status"%%''',
        df.duroxide_schema())
    INTO n USING p_variant;
    RETURN n;
END $$;

-- While the middle statement sleeps: the first statement is done, the sleeping
-- statement and both THEN nodes are running, and the last statement hasn't started.
DO $$
DECLARE
    st RECORD;
    attempts INT := 0;
BEGIN
    LOOP
        SELECT * INTO st FROM pg_temp.fold_statuses('chain');
        IF st.sb = 'running' THEN
            IF st.sa IS DISTINCT FROM 'completed' OR st.st1 IS DISTINCT FROM 'running'
               OR st.sroot IS DISTINCT FROM 'running' OR st.sc IS DISTINCT FROM 'pending' THEN
                RAISE EXCEPTION 'TEST FAILED: while b runs got a=%, t1=%, root=%, c=%',
                    st.sa, st.st1, st.sroot, st.sc;
            END IF;
            EXIT;
        END IF;
        IF st.sb IN ('completed', 'failed') OR attempts > 1000 THEN
            RAISE EXCEPTION 'TEST FAILED: never saw the sleeping statement running (b=%)', st.sb;
        END IF;
        PERFORM pg_sleep(0.02);
        attempts := attempts + 1;
    END LOOP;
END $$;

-- Every instance reaches its terminal state.
DO $$
DECLARE
    v TEXT;
    status TEXT;
    attempts INT;
BEGIN
    FOR v IN SELECT variant FROM _fold_state LOOP
        attempts := 0;
        LOOP
            SELECT df.status(instance_id) INTO status FROM _fold_state WHERE variant = v;
            EXIT WHEN lower(status) IN ('completed', 'failed', 'cancelled') OR attempts > 300;
            PERFORM pg_sleep(0.1);
            attempts := attempts + 1;
        END LOOP;
        IF lower(status) IS DISTINCT FROM (CASE v WHEN 'failure' THEN 'failed' ELSE 'completed' END) THEN
            RAISE EXCEPTION 'TEST FAILED: % instance ended %', v, status;
        END IF;
    END LOOP;
END $$;

-- The completed chain: every node completed, each THEN carries its last step's
-- result, df.result() returns the root's, and only the three SQL completions
-- scheduled status activities (legacy graphs schedule ten).
DO $$
DECLARE
    st RECORD;
    f RECORD;
    inst TEXT;
    mismatches INT;
    activities BIGINT;
BEGIN
    SELECT * INTO st FROM pg_temp.fold_statuses('chain');
    IF (st.sa, st.sb, st.sc, st.st1, st.sroot) IS DISTINCT FROM
       ('completed', 'completed', 'completed', 'completed', 'completed') THEN
        RAISE EXCEPTION 'TEST FAILED: final chain statuses a=% b=% c=% t1=% root=%',
            st.sa, st.sb, st.sc, st.st1, st.sroot;
    END IF;

    SELECT instance_id INTO inst FROM _fold_state WHERE variant = 'chain';
    SELECT * INTO f FROM _fold_nodes WHERE variant = 'chain';
    SELECT count(*) INTO mismatches
      FROM (VALUES (f.t1, f.b), (f.root, f.c)) AS pair (then_id, step_id)
      JOIN df.nodes t ON t.instance_id = inst AND t.id = pair.then_id
      JOIN df.nodes s ON s.instance_id = inst AND s.id = pair.step_id
     WHERE t.result IS DISTINCT FROM s.result OR t.result IS NULL;
    IF mismatches <> 0 THEN
        RAISE EXCEPTION 'TEST FAILED: % THEN node(s) lack their last step''s result', mismatches;
    END IF;
    IF df.result(inst)::jsonb IS DISTINCT FROM
       (SELECT result FROM df.nodes WHERE instance_id = inst AND id = f.c) THEN
        RAISE EXCEPTION 'TEST FAILED: df.result() = %', df.result(inst);
    END IF;

    activities := pg_temp.fold_status_activities('chain');
    IF activities <> 3 THEN
        RAISE EXCEPTION 'TEST FAILED: chain scheduled % status activities, expected 3', activities;
    END IF;
END $$;

-- The failed chain: the failure marks both THEN nodes failed through the legacy
-- path, and the statement after the failure never starts.
DO $$
DECLARE
    st RECORD;
    activities BIGINT;
BEGIN
    SELECT * INTO st FROM pg_temp.fold_statuses('failure');
    IF (st.sa, st.sb, st.sc, st.st1, st.sroot) IS DISTINCT FROM
       ('completed', 'failed', 'pending', 'failed', 'failed') THEN
        RAISE EXCEPTION 'TEST FAILED: failed chain statuses a=% b=% c=% t1=% root=%',
            st.sa, st.sb, st.sc, st.st1, st.sroot;
    END IF;

    activities := pg_temp.fold_status_activities('failure');
    IF activities <> 4 THEN
        RAISE EXCEPTION 'TEST FAILED: failed chain scheduled % status activities, expected 4',
            activities;
    END IF;
END $$;

-- JOIN branches run in child orchestrations, which fold their own chains: every node
-- completes, each THEN carries its last step's result, and only the JOIN's own two
-- status activities and the four SQL completions are scheduled (legacy graphs
-- schedule fourteen).
DO $$
DECLARE
    inst TEXT;
    bad INT;
    activities BIGINT;
BEGIN
    SELECT instance_id INTO inst FROM _fold_state WHERE variant = 'join';
    SELECT count(*) INTO bad FROM df.nodes
     WHERE instance_id = inst AND status IS DISTINCT FROM 'completed';
    IF bad <> 0 THEN
        RAISE EXCEPTION 'TEST FAILED: % join node(s) did not complete', bad;
    END IF;
    SELECT count(*) INTO bad
      FROM df.nodes t
      JOIN df.nodes s ON s.instance_id = t.instance_id AND s.id = t.right_node
     WHERE t.instance_id = inst AND t.node_type = 'THEN'
       AND (t.result IS DISTINCT FROM s.result OR t.result IS NULL);
    IF bad <> 0 THEN
        RAISE EXCEPTION 'TEST FAILED: % join THEN node(s) lack their last step''s result', bad;
    END IF;

    activities := pg_temp.fold_status_activities('join');
    IF activities <> 6 THEN
        RAISE EXCEPTION 'TEST FAILED: join scheduled % status activities, expected 6', activities;
    END IF;
END $$;

-- A lock held on a step's row must not hold up its statement: the step skips its
-- running write, and its completion lands once the lock is released.
INSERT INTO _fold_state SELECT df.start(
    'SELECT pg_sleep(2)::text AS slept' ~> 'INSERT INTO public._fold_effects VALUES (1) RETURNING v',
    'node-status-folding-locked'
), 'locked';

DO $$
DECLARE
    inst TEXT;
    first_step TEXT;
    second_step TEXT;
    st TEXT;
    attempts INT := 0;
BEGIN
    SELECT s.instance_id, r.left_node, r.right_node INTO inst, first_step, second_step
      FROM _fold_state s
      JOIN df.instances i ON i.id = s.instance_id
      JOIN df.nodes r ON r.instance_id = i.id AND r.id = i.root_node
     WHERE s.variant = 'locked';

    LOOP
        SELECT status INTO st FROM df.nodes WHERE instance_id = inst AND id = first_step;
        EXIT WHEN st = 'running';
        IF st IN ('completed', 'failed') OR attempts > 500 THEN
            RAISE EXCEPTION 'TEST FAILED: never saw the first step running (status %)', st;
        END IF;
        PERFORM pg_sleep(0.01);
        attempts := attempts + 1;
    END LOOP;

    PERFORM dblink_connect('fold_lock', format('host=localhost port=%s dbname=%L user=postgres',
        current_setting('port'), current_database()));
    PERFORM dblink_exec('fold_lock', format(
        'BEGIN; DO $l$ BEGIN PERFORM FROM df.nodes WHERE instance_id = %L AND id = %L FOR UPDATE; END $l$',
        inst, second_step));

    attempts := 0;
    LOOP
        EXIT WHEN EXISTS (SELECT 1 FROM public._fold_effects);
        IF attempts > 1000 THEN
            RAISE EXCEPTION 'TEST FAILED: the statement waited for its locked status row';
        END IF;
        PERFORM pg_sleep(0.01);
        attempts := attempts + 1;
    END LOOP;
    SELECT status INTO st FROM df.nodes WHERE instance_id = inst AND id = second_step;
    IF st IS DISTINCT FROM 'pending' THEN
        RAISE EXCEPTION 'TEST FAILED: locked step is %, expected pending', st;
    END IF;

    PERFORM dblink_exec('fold_lock', 'COMMIT');
    PERFORM dblink_disconnect('fold_lock');
END $$;

DO $$
DECLARE
    inst TEXT;
    final_status TEXT;
    bad INT;
BEGIN
    SELECT instance_id INTO inst FROM _fold_state WHERE variant = 'locked';
    final_status := df.await_instance(inst, 30);
    IF final_status IS DISTINCT FROM 'completed' THEN
        RAISE EXCEPTION 'TEST FAILED: locked chain ended %', final_status;
    END IF;
    SELECT count(*) INTO bad FROM df.nodes
     WHERE instance_id = inst AND status IS DISTINCT FROM 'completed';
    IF bad <> 0 OR (SELECT count(*) FROM public._fold_effects) <> 1
       OR (SELECT t.result IS DISTINCT FROM s.result
             FROM df.nodes t
             JOIN df.nodes s ON s.instance_id = t.instance_id AND s.id = t.right_node
            WHERE t.instance_id = inst AND t.node_type = 'THEN') THEN
        RAISE EXCEPTION 'TEST FAILED: locked chain did not converge after the lock was released';
    END IF;
END $$;

DROP TABLE _fold_nodes;
DROP TABLE _fold_state;
DROP TABLE public._fold_effects;
SELECT 'TEST PASSED' AS result;
