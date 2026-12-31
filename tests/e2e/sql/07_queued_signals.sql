-- Copyright (c) Microsoft Corporation.
-- Licensed under the PostgreSQL License.

SET SESSION AUTHORIZATION df_e2e_user;

-- The first send precedes admission. Hold the SQL prefix so the second
-- sees a recorded graph but still precedes both waits.
SELECT pg_advisory_lock(456, 7);
BEGIN;
CREATE TEMP TABLE _early AS SELECT df.start(
    'SELECT pg_advisory_xact_lock(456, 7)'
    ~> (df.wait_for_signal('next', 5) |=> 'first')
    ~> (df.wait_for_signal('next') |=> 'second')
    ~> 'SELECT ($first::jsonb->>''data'')::int AS a, ($second::jsonb->>''data'')::int AS b'
) AS id;
SELECT df.signal(id, 'next', '1') FROM _early;
COMMIT;
DO $$
BEGIN
    FOR attempt IN 1..300 LOOP
        IF EXISTS (SELECT FROM df.nodes WHERE instance_id = (SELECT id FROM _early)
                   AND node_type = 'SQL' AND status = 'running') THEN
            RETURN;
        END IF;
        PERFORM pg_sleep(0.1);
    END LOOP;
    RAISE EXCEPTION 'TEST FAILED: SQL prefix did not start';
END $$;
SELECT df.signal(id, 'unused', '0') FROM _early;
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

-- The parent cannot use a copy of the RACE winner's approval for a later gate.
CREATE TEMP TABLE _gates AS SELECT df.start(
    df.race(df.wait_for_signal('approve'), df.sleep(60))
    ~> 'SELECT 1'
    ~> df.wait_for_signal('approve')
) AS id;
DO $$
DECLARE
    instance text := (SELECT id FROM _gates);
    ready boolean;
    state text;
BEGIN
    FOR gate IN 1..2 LOOP
        FOR attempt IN 1..300 LOOP
            SELECT count(*) FILTER (WHERE status = 'completed') = gate - 1
               AND count(*) FILTER (WHERE status = 'running') = 1
            INTO ready FROM df.nodes WHERE instance_id = instance AND node_type = 'SIGNAL';
            EXIT WHEN ready OR df.status(instance) IN ('completed', 'failed', 'cancelled');
            PERFORM pg_sleep(0.1);
        END LOOP;
        IF NOT ready THEN
            RAISE EXCEPTION 'TEST FAILED: expected approval gate % to wait, status %', gate, df.status(instance);
        END IF;
        PERFORM df.signal(instance, 'approve', gate::text);
    END LOOP;
    state := df.await_instance(instance, 30);
    IF state IS DISTINCT FROM 'completed' OR df.result(instance)::jsonb->>'data' IS DISTINCT FROM '2' THEN
        RAISE EXCEPTION 'TEST FAILED [sequential approvals]: status %, result %', state, df.result(instance);
    END IF;
END $$;

-- A root loop consumes one message per generation, not both on the first wait.
DROP TABLE IF EXISTS test_signal_iterations;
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

-- Each matching branch receives its own copy, not the parent or its sibling.
CREATE TEMP TABLE _parallel AS SELECT df.start(
    df.join3(df.wait_for_signal('both', 15), df.wait_for_signal('both', 15),
             df.wait_for_signal('other', 15))
) AS id;
DO $$
DECLARE
    instance text := (SELECT id FROM _parallel);
    state text;
    result jsonb;
BEGIN
    FOR attempt IN 1..100 LOOP
        EXIT WHEN (SELECT count(*) FROM df.nodes WHERE instance_id = instance
            AND node_type = 'SIGNAL' AND status = 'running') = 3;
        PERFORM pg_sleep(0.1);
    END LOOP;
    PERFORM df.signal(instance, 'both', '5');
    PERFORM df.signal(instance, 'other', '6');
    state := df.await_instance(instance, 30);
    result := df.result(instance)::jsonb;
    IF state IS DISTINCT FROM 'completed' OR result #>> '{0,data}' IS DISTINCT FROM '5'
        OR result #>> '{1,data}' IS DISTINCT FROM '5' OR result #>> '{2,data}' IS DISTINCT FROM '6' THEN
        RAISE EXCEPTION 'TEST FAILED [broadcast]: status %, result %', state, result;
    END IF;
END $$;

RESET SESSION AUTHORIZATION;
SELECT df.duroxide_schema() AS engine_schema \gset
CREATE TEMP VIEW _signal_events AS
SELECT instance_id, event_data::json->>'type' AS kind, event_data::json->>'data' AS data
FROM :"engine_schema".history
WHERE event_data::json->>'type' IN ('ExternalEvent', 'ExternalEventPersistent');
DO $$
DECLARE
    parent text := (SELECT id FROM _parallel);
    copies text[];
BEGIN
    SELECT array_agg(kind || ':' || data ORDER BY data, kind) INTO copies
    FROM _signal_events WHERE instance_id = (SELECT id FROM _early);
    IF copies IS DISTINCT FROM ARRAY['ExternalEvent:1', 'ExternalEventPersistent:1', 'ExternalEventPersistent:2'] THEN
        RAISE EXCEPTION 'TEST FAILED [unknown then queued]: %', copies;
    END IF;
    SELECT array_agg(kind || ':' || data ORDER BY data, kind) INTO copies
    FROM _signal_events WHERE instance_id = parent OR instance_id LIKE parent || '::%';
    IF copies IS DISTINCT FROM ARRAY['ExternalEventPersistent:5', 'ExternalEventPersistent:5', 'ExternalEventPersistent:6'] THEN
        RAISE EXCEPTION 'TEST FAILED [recipient filtering]: %', copies;
    END IF;
END $$;
DROP VIEW _signal_events;
SET SESSION AUTHORIZATION df_e2e_user;

-- A non-root loop restarts in a child orchestration. Hold the continuation
-- and any signals for that child until the single send has committed.
TRUNCATE test_signal_iterations;
SELECT pg_advisory_lock(456, 7);
CREATE TEMP TABLE _child AS SELECT df.start(
    'SELECT pg_advisory_xact_lock(456, 7)' ~> df.loop(
        df.if('SELECT EXISTS (SELECT FROM test_signal_iterations)',
            (df.wait_for_signal('resume-child', 5) |=> 'resumed')
            ~> 'INSERT INTO test_signal_iterations(item) VALUES (($resumed::jsonb->>''data'')::int)',
            'INSERT INTO test_signal_iterations(item) VALUES (6)'),
        'SELECT count(*) < 2 FROM test_signal_iterations'
    )
) AS id;
-- The root has loaded the graph but its SQL prefix still holds up the child.
-- EXPECT WARNING: no active recipient for signal "resume-child"
DO $$
DECLARE
    instance text := (SELECT id FROM _child);
BEGIN
    FOR attempt IN 1..300 LOOP
        IF EXISTS (SELECT FROM df.nodes WHERE instance_id = instance
                   AND node_type = 'SQL' AND status = 'running') THEN
            IF df.signal(instance, 'resume-child', '0') IS DISTINCT FROM 'OK' THEN
                RAISE EXCEPTION 'TEST FAILED: missing child should warn and return OK';
            END IF;
            RETURN;
        END IF;
        PERFORM pg_sleep(0.1);
    END LOOP;
    RAISE EXCEPTION 'TEST FAILED: child workflow prefix did not start';
END $$;
RESET SESSION AUTHORIZATION;
SELECT id AS parent FROM _child \gset
CREATE FUNCTION public.hold_child_dispatch() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    NEW.visible_at := 'infinity';
    RETURN NEW;
END $$;
CREATE TRIGGER hold_child_dispatch BEFORE INSERT ON :"engine_schema".orchestrator_queue
    FOR EACH ROW WHEN (NEW.instance_id LIKE :'parent' || '::%'
        AND NEW.work_item::jsonb ?| ARRAY['ContinueAsNew', 'ExternalRaised', 'QueueMessage'])
    EXECUTE FUNCTION public.hold_child_dispatch();
SELECT pg_advisory_unlock(456, 7);

CREATE TEMP VIEW _continuing AS
SELECT i.instance_id FROM :"engine_schema".instances i
JOIN :"engine_schema".executions e ON e.instance_id = i.instance_id
    AND e.execution_id = i.current_execution_id
JOIN :"engine_schema".orchestrator_queue q ON q.instance_id = i.instance_id
WHERE i.parent_instance_id = :'parent' AND e.status = 'ContinuedAsNew'
    AND q.work_item::jsonb ? 'ContinueAsNew' AND q.visible_at = 'infinity';
DO $$
BEGIN
    FOR attempt IN 1..300 LOOP
        IF EXISTS (SELECT FROM _continuing) THEN
            RETURN;
        END IF;
        PERFORM pg_sleep(0.1);
    END LOOP;
    RAISE EXCEPTION 'TEST FAILED: child did not reach its continuation';
END $$;

SET SESSION AUTHORIZATION df_e2e_user;
SELECT df.signal(id, 'resume-child', '7') FROM _child;
RESET SESSION AUTHORIZATION;
DROP TRIGGER hold_child_dispatch ON :"engine_schema".orchestrator_queue;
-- Make both visible at once, so the engine fetches them together. duroxide
-- 0.1.30 discards a signal fetched without the continuation, so a signal sent
-- during a restart can still be lost. This does not test that case.
UPDATE :"engine_schema".orchestrator_queue
SET visible_at = statement_timestamp()
WHERE instance_id IN (SELECT instance_id FROM _continuing) AND visible_at = 'infinity';
DROP VIEW _continuing;
SET SESSION AUTHORIZATION df_e2e_user;
DO $$
DECLARE
    state text := df.await_instance((SELECT id FROM _child), 30);
BEGIN
    IF state IS DISTINCT FROM 'completed' OR
       (SELECT array_agg(item ORDER BY iteration) FROM test_signal_iterations)
            IS DISTINCT FROM ARRAY[6,7] THEN
        RAISE EXCEPTION 'TEST FAILED [signal during child restart]: status %', state;
    END IF;
END $$;

-- A RACE loser can still look Running after its parent moves to the next gate.
CREATE TEMP TABLE _race AS SELECT df.start(
    df.race(df.wait_for_signal('advance'), df.wait_for_signal('approve'))
    ~> (df.wait_for_signal('approve', 10) |=> 'after_race')
) AS id;
DO $$
BEGIN
    FOR attempt IN 1..300 LOOP
        IF (SELECT count(*) FROM df.nodes WHERE instance_id = (SELECT id FROM _race)
            AND node_type = 'SIGNAL' AND status = 'running') = 2 THEN
            RETURN;
        END IF;
        PERFORM pg_sleep(0.1);
    END LOOP;
    RAISE EXCEPTION 'TEST FAILED: both RACE branches must be waiting';
END $$;
RESET SESSION AUTHORIZATION;
SELECT id AS race FROM _race \gset
CREATE TRIGGER hold_child_dispatch BEFORE INSERT ON :"engine_schema".orchestrator_queue
    FOR EACH ROW WHEN (NEW.instance_id LIKE :'race' || '::%'
        AND NEW.work_item::jsonb ? 'CancelInstance')
    EXECUTE FUNCTION public.hold_child_dispatch();
SET SESSION AUTHORIZATION df_e2e_user;
SELECT df.signal(id, 'advance') FROM _race;
RESET SESSION AUTHORIZATION;
CREATE TEMP VIEW _held_loser AS
SELECT i.instance_id FROM :"engine_schema".instances i
JOIN :"engine_schema".executions e ON e.instance_id = i.instance_id
    AND e.execution_id = i.current_execution_id
JOIN :"engine_schema".orchestrator_queue q ON q.instance_id = i.instance_id
JOIN df.nodes n ON n.instance_id = i.parent_instance_id
WHERE i.parent_instance_id = :'race' AND e.status = 'Running'
    AND q.work_item::jsonb ? 'CancelInstance' AND q.visible_at = 'infinity'
    AND n.result_name = 'after_race' AND n.status = 'running';
DO $$
BEGIN
    FOR attempt IN 1..300 LOOP
        IF EXISTS (SELECT FROM _held_loser) THEN
            RETURN;
        END IF;
        PERFORM pg_sleep(0.1);
    END LOOP;
    RAISE EXCEPTION 'TEST FAILED: parent did not reach its wait while loser cancellation was pending';
END $$;
SET SESSION AUTHORIZATION df_e2e_user;
SELECT df.signal(id, 'approve', '8') FROM _race;
RESET SESSION AUTHORIZATION;
DROP TRIGGER hold_child_dispatch ON :"engine_schema".orchestrator_queue;
DROP FUNCTION public.hold_child_dispatch();
UPDATE :"engine_schema".orchestrator_queue SET visible_at = statement_timestamp()
WHERE instance_id LIKE :'race' || '::%' AND visible_at = 'infinity'
    AND work_item::jsonb ? 'CancelInstance';
DROP VIEW _held_loser;
SET SESSION AUTHORIZATION df_e2e_user;
DO $$
DECLARE
    instance text := (SELECT id FROM _race);
    state text := df.await_instance(instance, 30);
BEGIN
    IF state IS DISTINCT FROM 'completed' OR df.result(instance)::jsonb->>'data' IS DISTINCT FROM '8' THEN
        RAISE EXCEPTION 'TEST FAILED [pending loser cancellation]: status %, result %', state, df.result(instance);
    END IF;
END $$;

DROP TABLE _early, _gates, _loop, _parallel, _child, _race, test_signal_iterations;
RESET SESSION AUTHORIZATION;

-- After 64 attempts to load its graph, a workflow continues as new. Signals
-- that arrived before that are still unmatched and must be carried forward.
-- Fire the timer between attempts at once, instead of waiting five minutes.
CREATE EXTENSION IF NOT EXISTS dblink;
SELECT dblink_connect('starter', format('host=localhost port=%s dbname=%L user=postgres',
    current_setting('port'), current_database()));
SELECT dblink_exec('starter', 'BEGIN');
SELECT id AS slow FROM dblink('starter', $remote$
    SELECT df.start((df.wait_for_signal('next', 5) |=> 'first') ~> (df.wait_for_signal('next', 5) |=> 'second')
        ~> 'SELECT ($first::jsonb->>''data'')::int AS a, ($second::jsonb->>''data'')::int AS b')
$remote$) AS started(id text) \gset
SELECT reply FROM dblink('starter', format(
    'SELECT df.signal(%L, ''next'', n::text) FROM generate_series(9, 10) n', :'slow')) AS sent(reply text);
CREATE FUNCTION public.fire_timer_now() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    NEW.visible_at := statement_timestamp();
    RETURN NEW;
END $$;
CREATE TRIGGER fire_timer_now BEFORE INSERT ON :"engine_schema".orchestrator_queue
    FOR EACH ROW WHEN (NEW.instance_id = :'slow' AND NEW.work_item::jsonb ? 'TimerFired')
    EXECUTE FUNCTION public.fire_timer_now();
CREATE TEMP VIEW _slow AS
SELECT i.current_execution_id AS execution, (
    SELECT array_agg(h.event_data::json->>'data' ORDER BY h.event_id)
    FROM :"engine_schema".history h
    WHERE h.instance_id = i.instance_id AND h.execution_id = 1
        AND h.event_data::json->>'type' = 'ExternalEventPersistent') AS queued
FROM :"engine_schema".instances i WHERE i.instance_id = :'slow';
DO $$
BEGIN
    FOR attempt IN 1..600 LOOP
        EXIT WHEN (SELECT execution > 1 FROM _slow);
        PERFORM pg_sleep(0.1);
    END LOOP;
    IF (SELECT execution > 1 AND queued = ARRAY['9', '10'] FROM _slow) IS NOT TRUE THEN
        RAISE EXCEPTION 'TEST FAILED: signals did not precede a restart during admission: %', (SELECT _slow FROM _slow);
    END IF;
END $$;
DROP TRIGGER fire_timer_now ON :"engine_schema".orchestrator_queue;
DROP FUNCTION public.fire_timer_now();
SELECT dblink_exec('starter', 'COMMIT');
SELECT dblink_disconnect('starter');
SELECT df.await_instance(:'slow', 30) = 'completed'
    AND df.result(:'slow')::jsonb #> '{rows,0}' = '{"a":9,"b":10}' AS carried \gset
\if :carried
\else
DO $$ BEGIN RAISE EXCEPTION 'TEST FAILED: signals did not survive a restart during admission'; END $$;
\endif
DROP VIEW _slow;
SELECT 'TEST PASSED' AS result;
