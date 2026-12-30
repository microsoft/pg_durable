CREATE EXTENSION IF NOT EXISTS dblink;
DROP DATABASE IF EXISTS _e87_origin WITH (FORCE);
CREATE DATABASE _e87_origin;
SELECT dblink_connect('e87source', format('host=localhost port=%s dbname=_e87_origin user=postgres', current_setting('port')));
SELECT dblink_connect('e87ddl', format('host=localhost port=%s dbname=_e87_origin user=postgres', current_setting('port')));
SELECT dblink_exec('e87source', 'CREATE EXTENSION pg_durable');
SELECT dblink_exec('e87source', 'BEGIN');
CREATE TEMP TABLE _e87_state AS SELECT * FROM dblink('e87source', $sql$
    SELECT df.start('SELECT 87 AS value', 'e87-retry'),
        'pgdf-' || (SELECT oid FROM pg_database WHERE datname = current_database())
            || '-' || (SELECT replace(id::text, '-', '') FROM df._installation) || '-'
$sql$) AS source(id text, prefix text);
CREATE FUNCTION pg_temp.e87_wait(check_sql text, assertion text, graph_admission boolean DEFAULT false)
RETURNS void LANGUAGE plpgsql AS $$
DECLARE deadline timestamptz := clock_timestamp() + interval '20 seconds'; ok bool;
BEGIN
    LOOP
        PERFORM pg_stat_clear_snapshot();
        IF graph_admission AND EXISTS (SELECT FROM pg_stat_activity
                   WHERE datname = '_e87_origin' AND application_name = 'pg_durable:worker:management'
                     AND state = 'active' AND query LIKE 'LOCK TABLE ONLY df._installation%'
                     AND clock_timestamp() - query_start > interval '750 ms') THEN
            RAISE EXCEPTION 'TEST FAILED: satellite graph admission held a worker slot too long';
        END IF;
        EXECUTE check_sql INTO ok;
        IF ok IS TRUE THEN RETURN; END IF;
        IF clock_timestamp() > deadline THEN RAISE EXCEPTION 'TEST FAILED: %', assertion; END IF;
        PERFORM pg_sleep(0.025);
    END LOOP;
END $$;
DO $$ BEGIN
    EXECUTE format($view$
        CREATE TEMP VIEW _e87_probe AS
        SELECT h.event_data::jsonb AS event FROM %I.history h
        JOIN _e87_state s ON h.instance_id = s.prefix || s.id
    $view$, df.duroxide_schema());
END $$;
SELECT pg_temp.e87_wait($check$
    SELECT EXISTS (SELECT 1 FROM _e87_probe WHERE event->>'type' = 'ActivityCompleted'
        AND event->>'result' LIKE '%%in_progress%%')
$check$, 'graph probe observes the uncommitted caller');
-- Queue the DDL before releasing the caller's AccessShare lock, then keep the
-- installation locked across a full route admission timeout.
SELECT dblink_send_query('e87ddl', 'BEGIN; LOCK TABLE df._installation IN ACCESS EXCLUSIVE MODE');
SELECT pg_temp.e87_wait($check$
    SELECT EXISTS (SELECT 1 FROM pg_locks l JOIN pg_stat_activity a USING(pid)
        WHERE a.datname = '_e87_origin' AND l.mode = 'AccessExclusiveLock' AND NOT l.granted)
$check$, 'installation lock queued');
SELECT dblink_exec('e87source', 'COMMIT');
SELECT pg_temp.e87_wait('SELECT dblink_is_busy(''e87ddl'') = 0', 'DDL owns installation lock');
SELECT * FROM dblink_get_result('e87ddl') AS ddl(status text);
SELECT * FROM dblink_get_result('e87ddl') AS ddl(status text);
SELECT * FROM dblink_get_result('e87ddl') AS ddl(status text);
CREATE TEMP TABLE _e87_before AS
    SELECT count(*) AS waits FROM _e87_probe WHERE event->>'type' = 'ActivityCompleted'
        AND event->>'result' LIKE '%in_progress%';
SELECT pg_temp.e87_wait($check$
    SELECT (SELECT count(*) FROM _e87_probe WHERE event->>'type' = 'ActivityCompleted'
        AND event->>'result' LIKE '%in_progress%') > (SELECT waits FROM _e87_before)
        AND NOT EXISTS (SELECT 1 FROM _e87_probe WHERE event->>'type' = 'ActivityFailed'
            OR event->>'result' LIKE '%retry%')
$check$, 'waiting on the installation lock must not spend a graph retry', graph_admission => true);
DROP TABLE _e87_before;
SELECT dblink_exec('e87ddl', 'ROLLBACK');
DO $$
DECLARE status text; result jsonb;
BEGIN
    SELECT s INTO status FROM dblink('e87source', format('SELECT df.await_instance(%L, 30)',
        (SELECT id FROM _e87_state))) AS source(s text);
    SELECT r INTO result FROM dblink('e87source', format('SELECT df.result(%L)::jsonb',
        (SELECT id FROM _e87_state))) AS source(r jsonb);
    IF status <> 'completed' OR result #>> '{rows,0,value}' <> '87' THEN
        RAISE EXCEPTION 'TEST FAILED: graph did not recover after routing contention: %, %', status, result;
    END IF;
END $$;
-- Block routing after SQL has run, then fail the terminal metadata write once.
-- Sequence advances survive the injected rollback.
SELECT dblink_exec('e87source', $sql$
    CREATE SEQUENCE public.sql_attempts;
    CREATE SEQUENCE public.write_attempts;
    CREATE FUNCTION public.interrupt_write() RETURNS trigger LANGUAGE plpgsql AS $fn$
    BEGIN
        IF nextval('public.write_attempts') = 1 THEN
            RAISE EXCEPTION 'transient metadata error' USING ERRCODE = '55P03';
        END IF;
        RETURN NEW;
    END $fn$;
    CREATE TRIGGER interrupt_write BEFORE UPDATE ON df.nodes
        FOR EACH ROW WHEN (NEW.status = 'completed') EXECUTE FUNCTION public.interrupt_write();
$sql$);
SELECT dblink_exec('e87source', $sql$
    BEGIN;
    DO $hold$ BEGIN PERFORM pg_advisory_xact_lock(870087, 1); END $hold$;
$sql$);
UPDATE _e87_state SET id = (SELECT id FROM dblink('e87ddl', $sql$
    SELECT df.start('SELECT pg_advisory_xact_lock(870087, 1), nextval(''public.sql_attempts'') AS value')
$sql$) AS source(id text));
SELECT pg_temp.e87_wait($check$
    SELECT EXISTS (SELECT FROM pg_locks WHERE locktype = 'advisory'
        AND classid = 870087 AND objid = 1 AND NOT granted)
$check$, 'SQL activity started');
SELECT dblink_exec('e87ddl', 'BEGIN; LOCK TABLE df._installation IN ACCESS EXCLUSIVE MODE');
SELECT dblink_exec('e87source', 'COMMIT');
CREATE TEMP VIEW _e87_waiting AS SELECT pid FROM pg_stat_activity
    WHERE datname = '_e87_origin' AND application_name = 'pg_durable:worker:management'
      AND wait_event_type = 'Lock' AND query LIKE 'LOCK TABLE ONLY df._installation%';
SELECT pg_temp.e87_wait('SELECT EXISTS (SELECT FROM _e87_waiting)', 'first route attempt');
CREATE TEMP TABLE _e87_first AS SELECT pid FROM _e87_waiting;
SELECT pg_temp.e87_wait('SELECT EXISTS (SELECT pid FROM _e87_waiting EXCEPT SELECT pid FROM _e87_first)',
    'routing retried after the lock timeout');
SELECT dblink_exec('e87ddl', 'ROLLBACK');
DO $$
DECLARE status text; result jsonb; attempts bigint;
BEGIN
    SELECT s INTO status FROM dblink('e87source', format('SELECT df.await_instance(%L, 30)',
        (SELECT id FROM _e87_state))) AS source(s text);
    SELECT r, n INTO result, attempts FROM dblink('e87source', format(
        'SELECT df.result(%L)::jsonb, last_value FROM public.sql_attempts', (SELECT id FROM _e87_state)))
        AS source(r jsonb, n bigint);
    IF status IS DISTINCT FROM 'completed' OR result #>> '{rows,0,value}' IS DISTINCT FROM '1'
        OR attempts <> 1 OR EXISTS (SELECT FROM _e87_probe WHERE event->>'type' = 'ActivityFailed') THEN
        RAISE EXCEPTION 'TEST FAILED: metadata retry lost the result or repeated SQL: %, %, %',
            status, result, attempts;
    END IF;
END $$;
DROP VIEW _e87_waiting;
DROP TABLE _e87_first;
-- A statement failure is not a connection refusal, even with the same SQLSTATE.
-- The successful step above consumed the first sequence value.
DO $$
DECLARE instance text; status text; attempts bigint;
BEGIN
    SELECT id INTO instance FROM dblink('e87source', $sql$
        SELECT df.start($step$DO $body$ BEGIN
            PERFORM nextval('public.sql_attempts');
            RAISE EXCEPTION 'user statement failure' USING ERRCODE = '55000';
        END $body$;$step$)
    $sql$) AS source(id text);
    SELECT s INTO status FROM dblink('e87source', format('SELECT df.await_instance(%L, 30)', instance))
        AS source(s text);
    SELECT n INTO attempts FROM dblink('e87source', 'SELECT last_value FROM public.sql_attempts')
        AS source(n bigint);
    IF status IS DISTINCT FROM 'failed' OR attempts IS DISTINCT FROM 2 THEN
        RAISE EXCEPTION 'TEST FAILED: expected one failing user statement: %, %', status, attempts;
    END IF;
END $$;
-- Fail the first route to each instance status. The running update retries
-- locally; the terminal failure must reach the orchestration's durable timer.
SELECT dblink_exec('e87source', 'BEGIN');
UPDATE _e87_state SET id = (SELECT id FROM dblink('e87source',
    'SELECT df.start(''SELECT 87'')') AS source(id text));
CREATE SEQUENCE public.e87_status_routes;
SELECT format($ddl$
    CREATE FUNCTION public.e87_interrupt_route() RETURNS trigger LANGUAGE plpgsql AS $fn$
    BEGIN
        IF NEW.database_oid = %L AND (
            SELECT event_data::jsonb->>'name' FROM %I.history
            WHERE instance_id = %L AND event_data::jsonb->>'type' = 'ActivityScheduled'
            ORDER BY event_id DESC LIMIT 1
        ) = 'pg_durable::activity::update-instance-status' THEN
            IF nextval('public.e87_status_routes') IN (1, 3) THEN
                RAISE EXCEPTION 'temporary status route failure' USING ERRCODE = '55P03';
            END IF;
        END IF;
        RETURN NEW;
    END $fn$;
    CREATE TRIGGER e87_interrupt_route BEFORE INSERT ON %I._origins
        FOR EACH ROW EXECUTE FUNCTION public.e87_interrupt_route();
$ddl$, split_part(prefix, '-', 2), df.duroxide_schema(), prefix || id, df.duroxide_schema())
FROM _e87_state \gexec
SELECT dblink_exec('e87source', 'COMMIT');
DO $$
DECLARE status text;
BEGIN
    SELECT s INTO status FROM dblink('e87source', format('SELECT df.await_instance(%L, 30)',
        (SELECT id FROM _e87_state))) AS source(s text);
    IF status IS DISTINCT FROM 'completed' OR (SELECT last_value FROM public.e87_status_routes) <> 4
       OR (SELECT count(*) FROM _e87_probe WHERE event->>'type' = 'ActivityFailed'
           AND event #>> '{details,Application,message}' LIKE '%temporary status route failure%') <> 1
       OR (SELECT count(*) FROM _e87_probe WHERE event->>'type' = 'ActivityScheduled'
           AND event->>'name' = 'pg_durable::activity::update-instance-status'
           AND (event->>'input')::jsonb->>'status' = 'completed') <> 2 THEN
        RAISE EXCEPTION 'TEST FAILED: expected local running retry and durable terminal retry';
    END IF;
END $$;
DROP FUNCTION public.e87_interrupt_route() CASCADE;
DROP SEQUENCE public.e87_status_routes;
-- The same wrapper must not retry a confirmed installation replacement.
DELETE FROM _e87_state;
SELECT dblink_exec('e87source', 'BEGIN');
INSERT INTO _e87_state SELECT * FROM dblink('e87source', $sql$
    SELECT df.start('SELECT 88 AS value', 'e87-replaced'),
        'pgdf-' || (SELECT oid FROM pg_database WHERE datname = current_database())
            || '-' || (SELECT replace(id::text, '-', '') FROM df._installation) || '-'
$sql$) AS source(id text, prefix text);
SELECT pg_temp.e87_wait($check$
    SELECT EXISTS (SELECT 1 FROM _e87_probe WHERE event->>'type' = 'ActivityCompleted'
        AND event->>'result' LIKE '%%in_progress%%')
$check$, 'replacement case observes uncommitted caller');
SELECT dblink_send_query('e87ddl', 'BEGIN; LOCK TABLE df._installation IN ACCESS EXCLUSIVE MODE');
SELECT pg_temp.e87_wait($check$
    SELECT EXISTS (SELECT 1 FROM pg_locks l JOIN pg_stat_activity a USING(pid)
        WHERE a.datname = '_e87_origin' AND l.mode = 'AccessExclusiveLock' AND NOT l.granted)
$check$, 'replacement DDL queued');
SELECT dblink_exec('e87source', 'COMMIT');
SELECT pg_temp.e87_wait('SELECT dblink_is_busy(''e87ddl'') = 0', 'replacement DDL owns lock');
SELECT * FROM dblink_get_result('e87ddl') AS ddl(status text);
SELECT * FROM dblink_get_result('e87ddl') AS ddl(status text);
SELECT * FROM dblink_get_result('e87ddl') AS ddl(status text);
SELECT dblink_exec('e87ddl', 'DROP EXTENSION pg_durable CASCADE; CREATE EXTENSION pg_durable; COMMIT');
SELECT pg_temp.e87_wait($check$
    SELECT EXISTS (SELECT 1 FROM _e87_probe WHERE event->>'type' = 'ActivityFailed'
        AND event #>> '{details,Application,message}' LIKE '%Origin installation removed or replaced%')
$check$, 'confirmed replacement is a permanent activity failure');
SELECT dblink_disconnect('e87source');
SELECT dblink_disconnect('e87ddl');
DROP DATABASE _e87_origin WITH (FORCE);
DROP VIEW _e87_probe;
DROP TABLE _e87_state;
DROP FUNCTION pg_temp.e87_wait(text, text, boolean);
SELECT 'TEST PASSED: transaction-aware routing retries transient lock contention' AS result;
