-- Copyright (c) Microsoft Corporation.
-- Licensed under the PostgreSQL License.

SELECT dblink_connect('sender', format('host=localhost dbname=%L port=%s user=df_e2e_user',
    current_database(), current_setting('port')));
SELECT dblink_exec('sender', 'SET statement_timeout = ''15s''');
CREATE TEMP TABLE _signal_lock AS
SELECT id, pid, left(gen_random_uuid()::text, 8) AS retiring
FROM dblink('sender', 'SELECT df.start(df.sleep(120)), pg_backend_pid()') AS r(id text, pid int);

-- The sending transaction excludes retirement, not normal status updates.
DO $$
DECLARE
    target text := (SELECT id FROM _signal_lock);
    answer text;
BEGIN
    PERFORM dblink_exec('sender', 'BEGIN');
    SELECT result INTO answer FROM dblink('sender',
        format('SELECT df.signal(%L, ''probe'')', target)) AS r(result text);
    IF answer IS DISTINCT FROM 'OK' THEN
        RAISE EXCEPTION 'TEST FAILED: signal returned %', answer;
    END IF;
    PERFORM FROM df.instances WHERE id = target FOR UPDATE SKIP LOCKED;
    IF FOUND THEN
        RAISE EXCEPTION 'TEST FAILED: retirement locked the signal target';
    END IF;
    SET LOCAL lock_timeout = '3s';
    PERFORM FROM df.instances WHERE id = target FOR NO KEY UPDATE;
    IF NOT FOUND THEN
        RAISE EXCEPTION 'TEST FAILED: missing signal target';
    END IF;
    PERFORM dblink_exec('sender', 'COMMIT');
END $$;
SELECT df.cancel(id) FROM _signal_lock;

-- A visible metadata row whose engine record has already been retired. It has
-- to look unfinished, or the signal is refused before it waits for the row.
BEGIN;
INSERT INTO df.instances (id, root_node, submitted_by, status)
SELECT retiring, '00000001', 'df_e2e_user'::regrole, 'running' FROM _signal_lock;
INSERT INTO df.nodes (instance_id, id, submitted_by, node_type, query, status)
SELECT retiring, '00000001', 'df_e2e_user'::regrole, 'SQL', 'SELECT 1', 'completed' FROM _signal_lock;
COMMIT;

BEGIN;
DELETE FROM df.nodes WHERE instance_id = (SELECT retiring FROM _signal_lock);
DELETE FROM df.instances WHERE id = (SELECT retiring FROM _signal_lock);
DO $$
DECLARE
    sender_pid int := (SELECT pid FROM _signal_lock);
BEGIN
    PERFORM dblink_send_query('sender',
        format('SELECT df.signal(%L, ''late'')', (SELECT retiring FROM _signal_lock)));
    FOR attempt IN 1..100 LOOP
        IF pg_backend_pid() = ANY(pg_blocking_pids(sender_pid)) THEN
            RETURN;
        END IF;
        PERFORM pg_sleep(0.05);
    END LOOP;
    RAISE EXCEPTION 'TEST FAILED: signal did not wait for retirement';
END $$;
COMMIT;

DO $$
BEGIN
    PERFORM FROM dblink_get_result('sender', false) AS r(result text);
    IF dblink_error_message('sender') NOT LIKE '%Instance not found or access denied:%' THEN
        RAISE EXCEPTION 'TEST FAILED: signal after retirement: %', dblink_error_message('sender');
    END IF;
    -- dblink needs a final, empty read before it can reuse the connection.
    PERFORM FROM dblink_get_result('sender') AS r(result text);
END $$;

-- The sender's view of the status can be out of date, or edited by the role
-- that submitted the workflow. The engine must still refuse a finished one.
CREATE TEMP TABLE _signal_finished AS
SELECT id FROM dblink('sender', 'SELECT df.start(df.sleep(2))') AS r(id text);

CREATE FUNCTION pg_temp.assert_late_signal_refused(scenario text) RETURNS void LANGUAGE plpgsql AS $$
DECLARE
    target text := (SELECT id FROM _signal_finished);
    seen text;
BEGIN
    SELECT status INTO seen FROM dblink('sender', format('SELECT df.status(%L)', target)) AS r(status text);
    IF seen IS NULL OR seen IN ('completed', 'failed', 'cancelled') THEN
        RAISE EXCEPTION 'TEST SETUP ERROR [%]: sender saw status %', scenario, seen;
    END IF;
    PERFORM FROM dblink('sender', format('SELECT df.signal(%L, ''late'')', target)) AS r(result text);
    RAISE EXCEPTION 'TEST FAILED [%]: signalled a finished workflow', scenario;
EXCEPTION WHEN object_not_in_prerequisite_state THEN
    NULL;
END $$;

-- Take the sender's snapshot while the workflow is unfinished.
SELECT dblink_exec('sender', 'BEGIN ISOLATION LEVEL REPEATABLE READ');
SELECT * FROM dblink('sender', (SELECT format('SELECT df.status(%L)', id) FROM _signal_finished)) AS r(status text);
-- df.instances shows completion before the engine has recorded it. A late
-- signal can still be accepted in between.
DO $$
BEGIN
    IF public._e2e_wait_for_engine_terminal((SELECT id FROM _signal_finished)) IS DISTINCT FROM 'Completed' THEN
        RAISE EXCEPTION 'TEST SETUP ERROR: the workflow did not complete';
    END IF;
END $$;
SELECT pg_temp.assert_late_signal_refused('earlier snapshot');
SELECT dblink_exec('sender', 'ROLLBACK');

-- Retention can keep a finished row locked while it deletes a large history.
-- A signal that waited for the row would hit the sender's statement timeout.
BEGIN;
SELECT id FROM df.instances WHERE id = (SELECT id FROM _signal_finished) FOR UPDATE;
DO $$
BEGIN
    PERFORM FROM dblink('sender', format('SELECT df.signal(%L, ''late'')',
        (SELECT id FROM _signal_finished))) AS r(result text);
    RAISE EXCEPTION 'TEST FAILED: signalled a finished workflow';
EXCEPTION WHEN object_not_in_prerequisite_state THEN
    NULL;
END $$;
COMMIT;

SELECT dblink_exec('sender', format('UPDATE df.instances SET status = ''running'' WHERE id = %L', id))
FROM _signal_finished;
SELECT pg_temp.assert_late_signal_refused('status reset by its owner');

SELECT dblink_disconnect('sender');
DROP FUNCTION pg_temp.assert_late_signal_refused(text);
DROP TABLE _signal_lock, _signal_finished;
SELECT 'TEST PASSED' AS result;
