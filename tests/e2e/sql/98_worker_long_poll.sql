-- Copyright (c) Microsoft Corporation.
-- Licensed under the PostgreSQL License.

-- Tests: the background worker waits for work with LISTEN/NOTIFY instead of
-- querying its queues every 100 ms when idle (#445). The provider's listener is
-- a worker connection whose last statement is LISTEN.
-- Requires superuser: reads other sessions' query text in pg_stat_activity

DO $$
DECLARE
    listeners INT;
    attempts INT := 0;
BEGIN
    LOOP
        PERFORM pg_stat_clear_snapshot();
        SELECT count(*) INTO listeners
          FROM pg_stat_activity
         WHERE application_name = 'pg_durable:worker:duroxide'
           AND query ILIKE 'LISTEN%';
        EXIT WHEN listeners > 0 OR attempts >= 150;
        PERFORM pg_sleep(0.1);
        attempts := attempts + 1;
    END LOOP;
    IF listeners = 0 THEN
        RAISE EXCEPTION 'TEST FAILED: the background worker has no LISTEN connection after 15s';
    END IF;
END $$;

SELECT 'TEST PASSED' AS result;
