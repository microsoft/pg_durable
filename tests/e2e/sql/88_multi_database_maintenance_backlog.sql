CREATE EXTENSION IF NOT EXISTS dblink;
DO $$ BEGIN
    IF current_setting('pg_durable.reconcile_interval') <> '60'
        OR current_setting('pg_durable.retention_days') <> '30' THEN
        RAISE EXCEPTION 'TEST SETUP ERROR: requires maintenance-backlog phase';
    END IF;
END $$;
DROP DATABASE IF EXISTS _e88_busy WITH (FORCE);
DROP DATABASE IF EXISTS _e88_peer WITH (FORCE);
DROP DATABASE IF EXISTS _e88_unavailable WITH (FORCE);
DROP DATABASE IF EXISTS _e88_failed WITH (FORCE);
-- Lower OID than the long scan makes the failed origin appear first in every
-- round, so a third round deterministically exposes accidental restarts.
CREATE DATABASE _e88_failed;
CREATE DATABASE _e88_busy;
CREATE DATABASE _e88_peer;
CREATE DATABASE _e88_unavailable;
CREATE TEMP TABLE _e88_origins(name text, oid oid, installation uuid);
DO $$
DECLARE database_name text;
BEGIN
    FOREACH database_name IN ARRAY ARRAY['_e88_failed','_e88_busy','_e88_peer','_e88_unavailable'] LOOP
        PERFORM dblink_connect(database_name,format('host=localhost port=%s dbname=%L user=postgres',
            current_setting('port'),database_name));
        PERFORM dblink_exec(database_name,'CREATE EXTENSION pg_durable');
        INSERT INTO _e88_origins SELECT database_name,oid,id FROM dblink(database_name,
            'SELECT (SELECT oid FROM pg_database WHERE datname=current_database()),id FROM df._installation')
            AS source(oid oid,id uuid);
    END LOOP;
END $$;
SELECT dblink_exec('_e88_failed', $sql$
    CREATE SEQUENCE public.e88_retirement_attempts;
    CREATE FUNCTION public.e88_reject_retirement() RETURNS trigger LANGUAGE plpgsql AS $fn$
    BEGIN
        -- Sequence increments survive the deletion rollback, unlike table writes.
        PERFORM nextval('public.e88_retirement_attempts');
        RAISE EXCEPTION 'E88 persistent retirement failure';
    END $fn$;
    CREATE TRIGGER e88_reject_retirement BEFORE DELETE ON df.nodes
        FOR EACH ROW EXECUTE FUNCTION public.e88_reject_retirement();
    BEGIN;
    INSERT INTO df.instances(id,root_node,submitted_by,status,created_at,completed_at)
        VALUES ('00000001','00000001',current_user::regrole,'completed',now()-interval '31 days',now()-interval '31 days');
    INSERT INTO df.nodes(id,instance_id,node_type,query,submitted_by,status,result)
        VALUES ('00000001','00000001','SQL','SELECT 1',current_user::regrole,'completed','{}');
    COMMIT;
$sql$);
SELECT dblink_exec('_e88_busy', $sql$
    BEGIN;
    SET CONSTRAINTS ALL DEFERRED;
    -- 1,011 candidates take two pages once a lock timeout has halved the
    -- first. The 10,000th newest row (10751 = 000029ff) is in the second
    -- page's ID range.
    -- Re-ranking after a new completion would evict it early.
    INSERT INTO df.instances(id,root_node,submitted_by,status,created_at,completed_at)
        SELECT lpad(to_hex(n),8,'0'),lpad(to_hex(n),8,'0'),current_user::regrole,'completed',
            now()-interval '31 days',
            CASE WHEN n<=10 THEN now()
                 WHEN n<=10009 THEN now()+interval '1 day'
                 WHEN n=10751 THEN now()+interval '12 hours'
                 ELSE now()-interval '31 days' END
        FROM generate_series(1,11011) n;
    INSERT INTO df.instances(id,root_node,submitted_by,status,created_at,completed_at)
        VALUES ('d0000001','d0000001','pg_monitor'::regrole,'completed',now()-interval '1 day',now()-interval '1 day'),
               ('d0000002','d0000002',current_user::regrole,'running',now(),NULL);
    INSERT INTO df.nodes(id,instance_id,node_type,query,submitted_by,status,result)
        SELECT id,id,'SQL','SELECT 1',submitted_by,'completed','{}'::jsonb FROM df.instances;
    COMMIT;
$sql$);
CREATE TEMP TABLE _e88_live AS
SELECT 'pgdf-' || o.oid || '-' || replace(o.installation::text, '-', '') || '-' || started.id AS engine_id
FROM _e88_origins o CROSS JOIN dblink('_e88_busy',
    'SELECT df.start(df.wait_for_signal(''e88-hold''), ''e88-active'')') AS started(id text)
WHERE o.name = '_e88_busy';
DO $$
DECLARE subscribed bool;
BEGIN
    FOR attempt IN 1..300 LOOP
        EXECUTE format('SELECT EXISTS (SELECT FROM %I.history
            WHERE instance_id = $1 AND event_data::jsonb->>''type'' IN
                (''ExternalSubscribed'', ''ExternalSubscribedPersistent''))',
            df.duroxide_schema()) INTO subscribed USING (SELECT engine_id FROM _e88_live);
        EXIT WHEN subscribed;
        PERFORM pg_sleep(0.1);
    END LOOP;
    IF NOT subscribed THEN RAISE EXCEPTION 'TEST FAILED: live workflow never subscribed'; END IF;
END $$;
SELECT dblink_exec('_e88_busy', $sql$
    UPDATE df.instances SET status='completed', completed_at=now()+interval '2 days'
    WHERE label='e88-active';
$sql$);
SELECT dblink_exec('_e88_peer', $sql$
    BEGIN;
    INSERT INTO df.instances(id,root_node,submitted_by,status,created_at,completed_at)
        VALUES ('00000001','00000001',current_user::regrole,'completed',now()-interval '31 days',now()-interval '31 days');
    INSERT INTO df.nodes(id,instance_id,node_type,query,submitted_by,status,result)
        VALUES ('00000001','00000001','SQL','SELECT 1',current_user::regrole,'completed','{}');
    COMMIT;
    -- Hold up the identity check on the worker's first connection. The lock
    -- timeout must earn the peer another turn before the next cycle.
    BEGIN;
    LOCK TABLE df._installation IN ACCESS EXCLUSIVE MODE;
$sql$);
ALTER DATABASE _e88_unavailable ALLOW_CONNECTIONS false;
DO $$
DECLARE item record;
BEGIN
    FOR item IN SELECT * FROM _e88_origins LOOP
        EXECUTE format('INSERT INTO %I._origins(database_oid,installation_id) VALUES ($1,$2) ON CONFLICT DO NOTHING',
            df.duroxide_schema()) USING item.oid::bigint,item.installation;
    END LOOP;
END $$;
-- Keep a concurrent start and cancellation queued through the first scan.
CREATE OR REPLACE FUNCTION public.e88_defer_dispatch() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.instance_id LIKE TG_ARGV[0] THEN NEW.visible_at := now() + interval '1 day'; END IF;
    RETURN NEW;
END $$;
DO $$
BEGIN
    EXECUTE format('DROP TRIGGER IF EXISTS e88_defer_dispatch ON %I.orchestrator_queue', df.duroxide_schema());
    EXECUTE format('CREATE TRIGGER e88_defer_dispatch BEFORE INSERT ON %I.orchestrator_queue
        FOR EACH ROW EXECUTE FUNCTION public.e88_defer_dispatch(%L)', df.duroxide_schema(),
        (SELECT 'pgdf-' || oid || '-%' FROM _e88_origins WHERE name='_e88_busy'));
END $$;
SELECT dblink_exec('_e88_busy', $sql$
    BEGIN;
    -- The snapshot reads take ACCESS SHARE, but the page's separate
    -- row-version check waits for ROW SHARE. Outlast its lock timeout, then
    -- commit the new row while the smaller retry waits.
    LOCK TABLE df.instances IN EXCLUSIVE MODE;
    DO $submit$
    DECLARE target text; waiting bool; waited bool := false; waits int := 0;
    BEGIN
        FOR attempt IN 1..10000 LOOP
            waiting := EXISTS (SELECT FROM pg_locks WHERE relation='df.instances'::regclass
                AND mode='RowShareLock' AND NOT granted
                AND pg_backend_pid()=ANY(pg_blocking_pids(pid)));
            IF waiting AND NOT waited THEN waits := waits + 1; END IF;
            waited := waiting;
            IF waits = 2 THEN
                target := df.start(df.wait_for_signal('e88-concurrent'), 'e88-concurrent');
                PERFORM df.cancel(target);
                UPDATE df.instances SET completed_at=now()+interval '3 days' WHERE id=target;
                UPDATE df.instances SET status='completed',completed_at=now()+interval '2 days'
                    WHERE id='d0000002';
                UPDATE df.instances SET updated_at=clock_timestamp() WHERE id='00000002';
                RETURN;
            END IF;
            PERFORM pg_sleep(0.01);
        END LOOP;
        RAISE EXCEPTION 'TEST FAILED: satellite retention reached the row lock % time(s)', waits;
    END $submit$;
    COMMIT;
$sql$);
-- The first round has now tried every origin, and the busy one has its second turn.
SELECT dblink_exec('_e88_peer', 'COMMIT');
CREATE TEMP TABLE _e88_progress(first_progress timestamptz, peer_done timestamptz,
    busy_done timestamptz, first_attempt timestamptz, next_cycle_attempt timestamptz);
INSERT INTO _e88_progress VALUES (NULL,NULL,NULL,NULL,NULL);
DO $$
DECLARE deadline timestamptz := clock_timestamp()+interval '120 seconds';
    busy_count bigint; peer_count bigint; attempts bigint;
BEGIN
    LOOP
        SELECT n INTO busy_count FROM dblink('_e88_busy','SELECT count(*) FROM df.instances') AS source(n bigint);
        SELECT n INTO peer_count FROM dblink('_e88_peer','SELECT count(*) FROM df.instances') AS source(n bigint);
        SELECT n INTO attempts FROM dblink('_e88_failed',
            'SELECT CASE WHEN is_called THEN last_value ELSE 0 END FROM public.e88_retirement_attempts')
            AS source(n bigint);
        IF attempts > 0 THEN UPDATE _e88_progress SET first_attempt=COALESCE(first_attempt,clock_timestamp()); END IF;
        IF attempts > 1 THEN
            RAISE EXCEPTION 'TEST FAILED: exhausted origin retried within the same maintenance cycle (% attempts)', attempts;
        END IF;
        IF busy_count < 11015 THEN UPDATE _e88_progress SET first_progress=COALESCE(first_progress,clock_timestamp()); END IF;
        IF peer_count = 0 THEN UPDATE _e88_progress SET peer_done=COALESCE(peer_done,clock_timestamp()); END IF;
        -- Pages retire in ID order.
        IF EXISTS (SELECT FROM dblink('_e88_busy',
            'SELECT id FROM df.instances WHERE id=''00000001'' AND NOT EXISTS (
                SELECT FROM df.instances WHERE id=''00002b03'')') AS skipped(id text)) THEN
            RAISE EXCEPTION 'TEST FAILED: a lock timeout skipped its page';
        END IF;
        IF busy_count <= 10005 THEN
            IF NOT EXISTS (SELECT FROM dblink('_e88_busy',
                'SELECT id FROM df.instances WHERE id=''d0000001''') AS protected(id text)) THEN
                RAISE EXCEPTION 'TEST FAILED: excess completions displaced another role';
            END IF;
            IF NOT EXISTS (SELECT FROM dblink('_e88_busy',
                'SELECT id FROM df.instances WHERE id=''00000002''') AS changed(id text)) THEN
                RAISE EXCEPTION 'TEST FAILED: a changed candidate was not deferred';
            END IF;
            IF busy_count <> 10005 OR NOT EXISTS (SELECT FROM dblink('_e88_busy',
                'SELECT id FROM df.instances WHERE id=''000029ff''') AS protected(id text)) THEN
                RAISE EXCEPTION 'TEST FAILED: live or mid-scan work displaced a retained instance';
            END IF;
            UPDATE _e88_progress SET busy_done=clock_timestamp();
            EXIT;
        END IF;
        IF clock_timestamp()>deadline THEN RAISE EXCEPTION 'TEST FAILED: maintenance backlog did not drain: %',busy_count; END IF;
        PERFORM pg_sleep(0.05);
    END LOOP;
    IF EXISTS (SELECT 1 FROM _e88_progress WHERE peer_done IS NULL
        OR peer_done-first_progress >= interval '40 seconds'
        OR busy_done-first_progress >= interval '40 seconds') THEN
        RAISE EXCEPTION 'TEST FAILED: pages or peer waited for the next 60-second maintenance interval: %',
            (SELECT row_to_json(p) FROM _e88_progress p);
    END IF;
    IF (SELECT first_attempt FROM _e88_progress) IS NULL THEN
        RAISE EXCEPTION 'TEST FAILED: persistent retirement failure was not exercised';
    END IF;
END $$;
DO $$
DECLARE running bool; released int;
BEGIN
    EXECUTE format('SELECT EXISTS (SELECT FROM %1$I.instances i JOIN %1$I.executions e
        ON e.instance_id=i.instance_id AND e.execution_id=i.current_execution_id
        WHERE i.instance_id = $1 AND e.status=''Running'')', df.duroxide_schema())
        INTO running USING (SELECT engine_id FROM _e88_live);
    IF NOT running THEN RAISE EXCEPTION 'TEST FAILED: live engine instance lost'; END IF;
    EXECUTE format('DROP TRIGGER e88_defer_dispatch ON %I.orchestrator_queue', df.duroxide_schema());
    EXECUTE format('UPDATE %I.orchestrator_queue SET visible_at=now() WHERE instance_id=$1',
        df.duroxide_schema()) USING (SELECT left(engine_id,-8) || submitted.id FROM _e88_live
            CROSS JOIN dblink('_e88_busy','SELECT id FROM df.instances WHERE label=''e88-concurrent''') AS submitted(id text));
    GET DIAGNOSTICS released = ROW_COUNT;
    IF released <> 2 THEN RAISE EXCEPTION 'TEST FAILED: expected the queued start and cancellation'; END IF;
END $$;
DROP FUNCTION public.e88_defer_dispatch();
SELECT dblink_exec('_e88_busy', $sql$
    UPDATE df.instances SET status='running' WHERE label='e88-active';
    DO $cancel$ BEGIN PERFORM df.cancel(id) FROM df.instances WHERE label='e88-active'; END $cancel$;
    UPDATE df.instances SET completed_at=now()-interval '31 days' WHERE label IN ('e88-active','e88-concurrent');
$sql$);
-- The short scan must stay exhausted after its cursor reaches the end, but
-- become eligible again once the worker starts its next scheduled cycle.
DO $$
DECLARE deadline timestamptz := clock_timestamp()+interval '90 seconds'; attempts bigint;
BEGIN
    LOOP
        SELECT n INTO attempts FROM dblink('_e88_failed',
            'SELECT CASE WHEN is_called THEN last_value ELSE 0 END FROM public.e88_retirement_attempts')
            AS source(n bigint);
        IF attempts > 1 THEN
            IF attempts <> 2 OR clock_timestamp() <
                (SELECT first_attempt+interval '55 seconds' FROM _e88_progress) THEN
                RAISE EXCEPTION 'TEST FAILED: failed origin retried before next scheduled cycle: %', attempts;
            END IF;
            UPDATE _e88_progress SET next_cycle_attempt=clock_timestamp();
            EXIT;
        END IF;
        IF clock_timestamp()>deadline THEN RAISE EXCEPTION 'TEST FAILED: failed origin not retried next cycle'; END IF;
        PERFORM pg_sleep(0.05);
    END LOOP;
    RAISE NOTICE 'E88 exhaustion evidence: %', (SELECT row_to_json(p) FROM _e88_progress p);
END $$;
SELECT dblink_exec('_e88_busy', $sql$
    DO $wait$ BEGIN
        FOR attempt IN 1..300 LOOP
            EXIT WHEN NOT EXISTS (SELECT FROM df.instances
                WHERE label IN ('e88-active','e88-concurrent') OR id IN ('00000002','000029ff'));
            PERFORM pg_sleep(0.1);
        END LOOP;
        IF EXISTS (SELECT FROM df.instances WHERE label IN ('e88-active','e88-concurrent')) THEN
            RAISE EXCEPTION 'TEST FAILED: cancelled instance was not retired on the next scan';
        END IF;
        IF EXISTS (SELECT FROM df.instances WHERE id='000029ff') THEN
            RAISE EXCEPTION 'TEST FAILED: the next scan did not count the new completion';
        END IF;
        IF EXISTS (SELECT FROM df.instances WHERE id='00000002') THEN
            RAISE EXCEPTION 'TEST FAILED: the next scan did not revisit the changed candidate';
        END IF;
    END $wait$;
$sql$);
DO $$
DECLARE registered bool;
BEGIN
    EXECUTE format('SELECT EXISTS(SELECT 1 FROM %I._origins WHERE database_oid=$1 AND installation_id=$2)',
        df.duroxide_schema()) INTO registered USING
        (SELECT oid::bigint FROM _e88_origins WHERE name='_e88_unavailable'),
        (SELECT installation FROM _e88_origins WHERE name='_e88_unavailable');
    IF registered IS DISTINCT FROM true THEN RAISE EXCEPTION 'TEST FAILED: unreachable registration removed'; END IF;
END $$;
SELECT dblink_disconnect(name) FROM _e88_origins;
DROP DATABASE _e88_busy WITH (FORCE);
DROP DATABASE _e88_peer WITH (FORCE);
DROP DATABASE _e88_unavailable WITH (FORCE);
DROP DATABASE _e88_failed WITH (FORCE);
-- Registration GC must work even if there have never been engine roots.
DO $$
DECLARE deadline timestamptz:=clock_timestamp()+interval '90 seconds'; remaining int;
BEGIN
    LOOP
        EXECUTE format('SELECT count(*) FROM %I._origins o JOIN _e88_origins s
            ON o.database_oid=s.oid::bigint AND o.installation_id=s.installation',df.duroxide_schema())
            INTO remaining;
        EXIT WHEN remaining=0;
        IF clock_timestamp()>deadline THEN RAISE EXCEPTION 'TEST FAILED: empty removed registrations not collected'; END IF;
        PERFORM pg_sleep(0.1);
    END LOOP;
END $$;
DROP TABLE _e88_origins,_e88_progress;
SELECT 'TEST PASSED: maintenance pages continue promptly, peers progress, and removed registrations expire' AS result;
