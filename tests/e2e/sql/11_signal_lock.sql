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

-- A visible metadata row whose engine record has already been retired.
BEGIN;
INSERT INTO df.instances (id, root_node, submitted_by, status)
SELECT retiring, '00000001', 'df_e2e_user'::regrole, 'completed' FROM _signal_lock;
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
END $$;
SELECT dblink_disconnect('sender');
DROP TABLE _signal_lock;
SELECT 'TEST PASSED' AS result;
