-- Copyright (c) Microsoft Corporation.
-- Licensed under the PostgreSQL License.

-- df.start() must fail fast when the durable engine cannot accept the start.
--
-- df.start() writes its df.instances/df.nodes rows in the caller's transaction
-- but hands the workflow to the engine over a separate connection. If that
-- hand-off fails, df.start() must abort the whole transaction rather than
-- commit an instance row that would never run (a "stuck" instance nothing
-- recovers). This test forces the hand-off to fail by marking the background
-- worker not-ready, then asserts df.start() raises and leaves no row behind.
--
-- Readiness is toggled via <duroxide>._worker_ready.schema_version (the same
-- signal the client's readiness probe reads). The original value is saved and
-- restored inside one DO block so a mid-test failure never leaves the server
-- wedged for later tests.

CREATE TEMP TABLE _ff_cancel AS SELECT df.start(df.sleep(300), 'fail-fast-cancel') AS id;
DO $$
DECLARE
    dx_schema TEXT := df.duroxide_schema();
    orig      INT;
    raised    BOOLEAN := FALSE;
    cancel_error TEXT;
    leftover  BOOLEAN;
BEGIN
    -- Save the real readiness version, then break it so the client's readiness
    -- probe reports "worker not ready" and the engine hand-off fails.
    EXECUTE format('SELECT schema_version FROM %I._worker_ready LIMIT 1', dx_schema) INTO orig;
    EXECUTE format('UPDATE %I._worker_ready SET schema_version = -1', dx_schema);

    -- df.start() should raise. The graph rows it inserted are rolled back with
    -- the surrounding subtransaction when the exception is caught.
    BEGIN
        PERFORM df.start('SELECT 1', 'fail-fast-probe');
    EXCEPTION WHEN OTHERS THEN
        raised := TRUE;
    END;

    leftover := EXISTS (SELECT 1 FROM df.instances WHERE label = 'fail-fast-probe');
    BEGIN
        PERFORM df.cancel((SELECT id FROM _ff_cancel));
    EXCEPTION WHEN OTHERS THEN
        cancel_error := SQLERRM;
    END;

    -- Restore readiness BEFORE asserting so a failed assertion never leaves the
    -- worker marked not-ready for subsequent tests.
    EXECUTE format('UPDATE %I._worker_ready SET schema_version = %L', dx_schema, orig);

    IF NOT raised THEN
        RAISE EXCEPTION 'TEST FAILED [fail_fast]: df.start() did not raise when the engine could not accept the start';
    END IF;
    IF leftover THEN
        RAISE EXCEPTION 'TEST FAILED [fail_fast]: df.start() left a committed instance row after a failed start';
    END IF;
    IF cancel_error IS NULL OR cancel_error NOT LIKE 'Failed to cancel:%not yet initialized%'
        OR COALESCE(df.status((SELECT id FROM _ff_cancel)), '') NOT IN ('pending', 'running') THEN
        RAISE EXCEPTION 'TEST FAILED [fail_fast]: cancellation hand-off failure: %', cancel_error;
    END IF;

    RAISE NOTICE 'PASSED [fail_fast]: df.start() aborted and committed no instance row';
END $$;

-- Sanity: with readiness restored, a normal df.start() still works end-to-end.
SELECT public._e2e_wait_for_worker_ready(30);
CREATE EXTENSION IF NOT EXISTS dblink;
SELECT dblink_connect('cold_cancel', format(
    'host=localhost dbname=%L port=%s user=postgres application_name=cold_cancel',
    current_database(), current_setting('port')));
BEGIN;
DO $$
DECLARE
    target text := (SELECT id FROM _ff_cancel);
BEGIN
    EXECUTE format('LOCK TABLE %I._worker_ready IN ACCESS EXCLUSIVE MODE', df.duroxide_schema());
    PERFORM dblink_send_query('cold_cancel', format('SELECT df.cancel(%L)', target));
    FOR attempt IN 1..300 LOOP
        PERFORM pg_stat_clear_snapshot();
        IF EXISTS (SELECT FROM pg_stat_activity WHERE application_name='cold_cancel'
                   AND pg_backend_pid()=ANY(pg_blocking_pids(pid))) THEN
            -- The cold session must not hold the row while waiting for readiness.
            PERFORM id FROM df.instances WHERE id=target FOR UPDATE NOWAIT;
            IF NOT FOUND THEN RAISE EXCEPTION 'TEST FAILED: missing cancellation target'; END IF;
            RETURN;
        END IF;
        PERFORM pg_sleep(0.05);
    END LOOP;
    RAISE EXCEPTION 'TEST FAILED: cold client never waited on readiness';
END $$;
COMMIT;
SELECT * FROM dblink_get_result('cold_cancel') AS result(message text);
SELECT * FROM dblink_get_result('cold_cancel') AS result(message text);
DO $$ BEGIN
    IF df.status((SELECT id FROM _ff_cancel)) IS DISTINCT FROM 'cancelled' THEN
        RAISE EXCEPTION 'TEST FAILED: cancellation did not resume after readiness';
    END IF;
END $$;
DROP TABLE _ff_cancel;

CREATE TEMP TABLE _ff_state (instance_id TEXT);
INSERT INTO _ff_state SELECT df.start('SELECT 1', 'fail-fast-ok');

DO $$
DECLARE inst_id TEXT; status TEXT; attempts INT := 0;
BEGIN
    SELECT instance_id INTO inst_id FROM _ff_state;
    LOOP
        SELECT s INTO status FROM df.status(inst_id) s;
        EXIT WHEN lower(status) IN ('completed', 'failed', 'cancelled') OR attempts > 300;
        PERFORM pg_sleep(0.1);
        attempts := attempts + 1;
    END LOOP;

    IF lower(COALESCE(status, 'pending')) <> 'completed' THEN
        RAISE EXCEPTION 'TEST FAILED [normal_start]: df.start() did not complete after readiness restored (status=%)', status;
    END IF;
    RAISE NOTICE 'PASSED [normal_start]: df.start() completes normally when the worker is ready';
END $$;

-- A final status write can win after the initial check but before the
-- cancelling session takes its row lock.
UPDATE df.instances SET status = 'running' WHERE id = (SELECT instance_id FROM _ff_state);
BEGIN;
UPDATE df.instances SET status = 'completed' WHERE id = (SELECT instance_id FROM _ff_state);
DO $$
DECLARE target text := (SELECT instance_id FROM _ff_state);
BEGIN
    PERFORM dblink_send_query('cold_cancel', format('SELECT df.cancel(%L)', target));
    FOR attempt IN 1..300 LOOP
        PERFORM pg_stat_clear_snapshot();
        IF EXISTS (SELECT FROM pg_stat_activity WHERE application_name='cold_cancel'
                   AND pg_backend_pid()=ANY(pg_blocking_pids(pid))) THEN
            RETURN;
        END IF;
        PERFORM pg_sleep(0.05);
    END LOOP;
    RAISE EXCEPTION 'TEST FAILED: cancellation never waited for finalization';
END $$;
COMMIT;
DO $$
DECLARE
    target text := (SELECT instance_id FROM _ff_state);
    reply text;
BEGIN
    SELECT message INTO reply FROM dblink_get_result('cold_cancel') AS result(message text);
    IF reply IS DISTINCT FROM format('Instance %s is already completed', target)
       OR df.status(target) IS DISTINCT FROM 'completed' THEN
        RAISE EXCEPTION 'TEST FAILED: cancellation missed concurrent completion: %', reply;
    END IF;
END $$;
SELECT * FROM dblink_get_result('cold_cancel') AS result(message text);
DROP TABLE _ff_state;

-- The start is durable in the queue but its first acknowledgement is fenced.
SELECT dblink_connect('cancel_before_dispatch', format(
    'host=localhost dbname=%L port=%s user=postgres', current_database(), current_setting('port')));
SELECT dblink_exec('cancel_before_dispatch', format(
    'BEGIN; LOCK TABLE %I.instances IN SHARE MODE', df.duroxide_schema()));
CREATE TEMP TABLE _queued_cancel AS SELECT df.start(df.wait_for_signal('queued-cancel')) AS id;
BEGIN;
LOCK TABLE df.instances IN SHARE MODE;
DO $$
DECLARE
    target text := (SELECT id FROM _queued_cancel);
    waiter int := (SELECT pid FROM dblink('cold_cancel', 'SELECT pg_backend_pid()') AS session(pid int));
    queued bigint;
BEGIN
    PERFORM dblink_send_query('cold_cancel', format('SELECT df.cancel(%L)', target));
    FOR attempt IN 1..300 LOOP
        IF EXISTS (SELECT FROM pg_locks WHERE pid=waiter AND relation='df.instances'::regclass
                   AND mode='RowExclusiveLock' AND NOT granted) THEN
            PERFORM id FROM df.instances WHERE id=target FOR UPDATE NOWAIT;
            IF NOT FOUND THEN RAISE EXCEPTION 'TEST FAILED: missing queued target'; END IF;
            -- With acknowledgement fenced, only the original start should be queued.
            EXECUTE format('SELECT count(*) FROM %I.orchestrator_queue WHERE instance_id=$1',
                           df.duroxide_schema()) INTO queued USING target;
            IF queued <> 1 THEN
                RAISE EXCEPTION 'TEST FAILED: cancellation sent before the table write lock';
            END IF;
            RETURN;
        END IF;
        PERFORM pg_sleep(0.05);
    END LOOP;
    RAISE EXCEPTION 'TEST FAILED: cancellation never waited for the table write lock';
END $$;
COMMIT;
SELECT * FROM dblink_get_result('cold_cancel') AS result(message text);
SELECT * FROM dblink_get_result('cold_cancel') AS result(message text);
SELECT dblink_disconnect('cold_cancel');
SELECT dblink_exec('cancel_before_dispatch', 'ROLLBACK');
DO $$
DECLARE
    id TEXT := (SELECT q.id FROM _queued_cancel q);
BEGIN
    IF df.status(id) IS DISTINCT FROM 'cancelled'
        OR public._e2e_wait_for_engine_terminal(id) IS DISTINCT FROM 'Failed' THEN
        RAISE EXCEPTION 'TEST FAILED: queued cancellation was not accepted';
    END IF;
END $$;
DROP TABLE _queued_cancel;

-- After losing its engine record, a running local row can only be
-- cancelled locally. A request would wait for this queue fence, which
-- gives up to fail the test.
SELECT dblink_exec('cancel_before_dispatch', format(
    'BEGIN; SET LOCAL idle_in_transaction_session_timeout = ''30s'';
     LOCK TABLE %I.orchestrator_queue IN SHARE MODE', df.duroxide_schema()));
BEGIN;
INSERT INTO df.instances(id,root_node,submitted_by,status)
    VALUES ('ca110001','ca110001',current_user::regrole,'running');
INSERT INTO df.nodes(id,instance_id,node_type,query,submitted_by,status)
    VALUES ('ca110001','ca110001','SQL','SELECT 1',current_user::regrole,'running');
DO $$ BEGIN
    PERFORM df.cancel('ca110001');
    IF df.status('ca110001') IS DISTINCT FROM 'cancelled' THEN
        RAISE EXCEPTION 'TEST FAILED: missing engine record left an active local instance';
    END IF;
END $$;
ROLLBACK;
SELECT dblink_exec('cancel_before_dispatch', 'ROLLBACK');
SELECT dblink_disconnect('cancel_before_dispatch');

SELECT 'TEST PASSED: start fail-fast' AS result;
