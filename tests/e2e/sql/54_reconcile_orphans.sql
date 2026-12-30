-- Copyright (c) Microsoft Corporation.
-- Licensed under the PostgreSQL License.

-- Reconciliation reclaims orphaned engine records: those the engine still holds
-- but pg_durable no longer has a df.instances row for.
--
-- A rolled-back df.start() is the canonical case: df.start() hands the workflow
-- to the engine over a separate connection (which commits), then the caller's
-- transaction rolls back — so the df rows vanish but the engine keeps an inert
-- instance that can never load its (rolled-back) graph and ends up Failed.
-- Reconciliation reclaims such df-less engine records once they age past the
-- retention window, and must leave df-backed instances alone.
--
-- Runs in the "reconcile" phase with pg_durable.reconcile_interval = 2 and
-- pg_durable.retention_days = 0 so a pass acts within the test window instead of
-- the conservative production defaults. Base connection is the superuser
-- (postgres); enable_superuser_instances is on.

-- Helper: does the engine still know this instance?
CREATE OR REPLACE FUNCTION pg_temp.duroxide_has(p_id TEXT)
RETURNS boolean LANGUAGE plpgsql AS $$
DECLARE
    sch TEXT := df.duroxide_schema();
    n   INT;
BEGIN
    EXECUTE format('SELECT pg_catalog.count(*) FROM %I.get_instance_info($1)', sch)
        INTO n USING p_id;
    RETURN n > 0;
END $$;

-- ===========================================================================
-- Scenario 1: a rolled-back df.start() leaves a df-less engine record that
-- reconciliation reclaims.
-- ===========================================================================

-- Capture the id via \gset (a client variable survives the rollback), then stash
-- it in a temp table *after* the rollback so the DO block can read it (\gset
-- variables do not interpolate inside DO blocks).
BEGIN;
SELECT df.start('SELECT 1', 'orphan-probe') AS gid \gset
ROLLBACK;

DROP TABLE IF EXISTS _orphan;
CREATE TEMP TABLE _orphan (id TEXT);
INSERT INTO _orphan VALUES (:'gid');

DO $$
DECLARE
    gid       TEXT;
    appeared  BOOLEAN := FALSE;
    gone      BOOLEAN := FALSE;
    attempts  INT := 0;
BEGIN
    SELECT id INTO gid FROM _orphan;

    -- The engine record materializes once the worker fails to load the
    -- rolled-back graph (~5s). Confirm it exists so the reclaim assertion is real.
    LOOP
        IF pg_temp.duroxide_has(gid) THEN appeared := TRUE; EXIT; END IF;
        EXIT WHEN attempts > 300;  -- 30s
        PERFORM pg_sleep(0.1);
        attempts := attempts + 1;
    END LOOP;
    IF NOT appeared THEN
        RAISE EXCEPTION 'TEST FAILED [orphan_reclaimed]: orphan % never materialized in the engine (cannot test reclaiming)', gid;
    END IF;

    -- Reconciliation (reconcile_interval=2s, retention_days=0) must then reclaim it.
    attempts := 0;
    LOOP
        IF NOT pg_temp.duroxide_has(gid) THEN gone := TRUE; EXIT; END IF;
        EXIT WHEN attempts > 300;  -- 30s
        PERFORM pg_sleep(0.1);
        attempts := attempts + 1;
    END LOOP;
    IF NOT gone THEN
        RAISE EXCEPTION 'TEST FAILED [orphan_reclaimed]: reconciliation did not reclaim the df-less engine record %', gid;
    END IF;

    RAISE NOTICE 'PASSED [orphan_reclaimed]: reconciliation reclaimed the df-less (orphan) engine record';
END $$;

DROP TABLE _orphan;

-- The df row of a start that has not committed is not visible either, but the
-- start is not an orphan. Undo a cancellation that has already reached the
-- engine, then keep the transaction open across a scan.
CREATE EXTENSION IF NOT EXISTS dblink;
SELECT dblink_connect('open_start', format('host=localhost port=%s dbname=%L user=postgres',
    current_setting('port'), current_database()));
SELECT dblink_exec('open_start', 'BEGIN');
CREATE TEMP TABLE _open AS SELECT id FROM dblink('open_start',
    $$SELECT df.start('SELECT 1', 'open-start')$$) AS started(id TEXT);
SELECT dblink_exec('open_start', 'SAVEPOINT before_cancel');
SELECT message FROM _open, dblink('open_start', format('SELECT df.cancel(%L)', id)) AS cancelled(message TEXT);
SELECT dblink_exec('open_start', 'ROLLBACK TO before_cancel');
SELECT public._e2e_wait_for_engine_terminal(id) FROM _open;
-- A scan that reclaims this orphan has seen the open start too.
DO $$
BEGIN
    EXECUTE format('INSERT INTO %I.instances (instance_id, orchestration_name, created_at, updated_at)
        VALUES (''ffffffff'', ''orphan'', now(), now())', df.duroxide_schema());
    EXECUTE format('INSERT INTO %I.executions (instance_id, execution_id, status, started_at, completed_at)
        VALUES (''ffffffff'', 1, ''Failed'', now(), now() - interval ''1 minute'')', df.duroxide_schema());
END $$;
DO $$
BEGIN
    FOR attempt IN 1..300 LOOP
        EXIT WHEN NOT pg_temp.duroxide_has('ffffffff');
        PERFORM pg_sleep(0.1);
    END LOOP;
    IF pg_temp.duroxide_has('ffffffff') THEN
        RAISE EXCEPTION 'TEST FAILED [open_start]: reconciliation did not reclaim the orphan';
    END IF;
    IF NOT pg_temp.duroxide_has((SELECT id FROM _open)) THEN
        RAISE EXCEPTION 'TEST FAILED [open_start]: reconciliation deleted the engine record of an uncommitted start';
    END IF;
END $$;
SELECT dblink_exec('open_start', 'COMMIT');
SELECT dblink_disconnect('open_start');
-- The rollback left the row pending. Cancel it again so that retention removes it.
DO $$
DECLARE target TEXT := (SELECT id FROM _open);
BEGIN
    IF df.status(target) IS DISTINCT FROM 'pending'
        OR df.cancel(target) NOT LIKE '% cancelled: %' THEN
        RAISE EXCEPTION 'TEST FAILED [open_start]: committed start is %', df.status(target);
    END IF;
END $$;
DO $$
DECLARE target TEXT := (SELECT id FROM _open);
BEGIN
    FOR attempt IN 1..300 LOOP
        IF NOT EXISTS (SELECT FROM df.instances WHERE id = target) AND NOT pg_temp.duroxide_has(target) THEN
            RETURN;
        END IF;
        PERFORM pg_sleep(0.1);
    END LOOP;
    RAISE EXCEPTION 'TEST FAILED [open_start]: % was not retired', target;
END $$;
DROP TABLE _open;

-- An early signal leaves a losing timer, but not a live workflow.
CREATE TEMP TABLE _early_signal AS
    SELECT df.start(df.wait_for_signal('early', 86400), 'early-signal') AS id;
DO $$
DECLARE
    target text := (SELECT id FROM _early_signal);
    queued boolean;
BEGIN
    FOR attempt IN 1..300 LOOP
        EXECUTE format('SELECT EXISTS (SELECT FROM %I.orchestrator_queue
            WHERE instance_id=$1 AND work_item::jsonb ? ''TimerFired'' AND visible_at>now())',
            df.duroxide_schema()) INTO queued USING target;
        EXIT WHEN queued;
        PERFORM pg_sleep(0.1);
    END LOOP;
    IF NOT queued THEN RAISE EXCEPTION 'TEST FAILED: no signal timeout queued'; END IF;
    PERFORM df.signal(target, 'early');
END $$;
DO $$
DECLARE target text := (SELECT id FROM _early_signal);
BEGIN
    FOR attempt IN 1..300 LOOP
        IF NOT EXISTS (SELECT FROM df.instances WHERE id=target) AND NOT pg_temp.duroxide_has(target) THEN
            RETURN;
        END IF;
        PERFORM pg_sleep(0.1);
    END LOOP;
    RAISE EXCEPTION 'TEST FAILED: losing timer prevented retirement of %', target;
END $$;
DROP TABLE _early_signal;

-- ===========================================================================
-- Scenario 2: a live, df-backed instance is left alone (reconciliation is not so
-- aggressive that it touches instances pg_durable still tracks). A signal wait
-- keeps it Running — hence neither terminal (removal skips it) nor Failed
-- (reclamation skips it) — so it stays a live, df-backed instance across passes.
-- ===========================================================================

DROP TABLE IF EXISTS _keep;
CREATE TEMP TABLE _keep (id TEXT);
INSERT INTO _keep SELECT df.start(df.wait_for_signal('keep-go'), 'keep');

DO $$
DECLARE
    kid      TEXT;
    status   TEXT;
    attempts INT := 0;
BEGIN
    SELECT id INTO kid FROM _keep;

    -- Wait until the engine is actually running it, so duroxide_has is meaningful.
    LOOP
        SELECT s INTO status FROM df.status(kid) s;
        EXIT WHEN lower(COALESCE(status, '')) = 'running' OR attempts > 300;
        PERFORM pg_sleep(0.1);
        attempts := attempts + 1;
    END LOOP;
    IF lower(COALESCE(status, 'pending')) <> 'running' THEN
        RAISE EXCEPTION 'TEST FAILED [live_kept]: instance % did not reach running (status=%)', kid, status;
    END IF;

    -- Give reconciliation several passes; a live df-backed instance must survive.
    PERFORM pg_sleep(6);
    IF NOT pg_temp.duroxide_has(kid) THEN
        RAISE EXCEPTION 'TEST FAILED [live_kept]: reconciliation reclaimed a df-backed engine record % (too aggressive)', kid;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM df.instances WHERE id OPERATOR(pg_catalog.=) kid) THEN
        RAISE EXCEPTION 'TEST FAILED [live_kept]: reconciliation removed the live df row for %', kid;
    END IF;

    RAISE NOTICE 'PASSED [live_kept]: reconciliation left the live df-backed instance intact';
END $$;

-- Keep df.signal's KEY SHARE lock while the target completes and becomes
-- eligible for retention. Retiring a later peer proves a pass has run.
CREATE EXTENSION IF NOT EXISTS dblink;
SELECT df.duroxide_schema() AS engine_schema \gset
CREATE TEMP VIEW _signal_history AS SELECT instance_id FROM :"engine_schema".history;
BEGIN;
SELECT df.signal((SELECT id FROM _keep), 'keep-go');

DO $$
DECLARE
    held text := (SELECT id FROM _keep);
    peer text;
BEGIN
    IF df.await_instance(held, 30) IS DISTINCT FROM 'completed' THEN
        RAISE EXCEPTION 'TEST FAILED: signal lock prevented completion';
    END IF;
    SELECT id INTO STRICT peer FROM dblink(
        format('host=localhost port=%s dbname=%L user=postgres', current_setting('port'), current_database()),
        $query$SELECT df.start('SELECT 1', 'signal-retention-peer')$query$
    ) AS started(id text);

    FOR attempt IN 1..300 LOOP
        IF df.status(held) IS DISTINCT FROM 'completed' THEN
            RAISE EXCEPTION 'TEST FAILED: retention removed the signal target';
        END IF;
        IF NOT EXISTS (SELECT FROM df.instances WHERE id = peer)
            AND NOT pg_temp.duroxide_has(peer)
            AND NOT EXISTS (SELECT FROM _signal_history WHERE instance_id = peer) THEN
            IF NOT pg_temp.duroxide_has(held)
                OR NOT EXISTS (SELECT FROM _signal_history WHERE instance_id = held) THEN
                RAISE EXCEPTION 'TEST FAILED: retention skipped metadata but removed engine history';
            END IF;
            RAISE NOTICE 'PASSED: retention removed the peer and kept the locked target and history';
            RETURN;
        END IF;
        PERFORM pg_sleep(0.1);
    END LOOP;
    RAISE EXCEPTION 'TEST FAILED: did not observe a retention pass while signalling';
END $$;
COMMIT;

DO $$
DECLARE
    held text := (SELECT id FROM _keep);
BEGIN
    FOR attempt IN 1..300 LOOP
        IF NOT EXISTS (SELECT FROM df.instances WHERE id = held)
            AND NOT pg_temp.duroxide_has(held)
            AND NOT EXISTS (SELECT FROM _signal_history WHERE instance_id = held) THEN
            RETURN;
        END IF;
        PERFORM pg_sleep(0.1);
    END LOOP;
    RAISE EXCEPTION 'TEST FAILED: retention did not remove the released signal target';
END $$;

DROP VIEW _signal_history;
DROP TABLE _keep;

SELECT 'TEST PASSED: reconcile orphans' AS result;
