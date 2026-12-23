-- Copyright (c) Microsoft Corporation.
-- Licensed under the PostgreSQL License.

-- Test: Startup validation rejects invalid GUC values
-- Requires: pg_durable.max_duroxide_connections = 1 (below minimum of 2)
-- PostgreSQL accepts 1, but the worker exits with an error on each attempt.
-- The postmaster restarts it every five seconds. None of those attempts
-- should publish a valid _worker_ready row.
DO $$
DECLARE
    ready        BOOLEAN;
    table_exists BOOLEAN;
    attempts     INT := 0;
    dx_schema    TEXT := df.duroxide_schema();
BEGIN
    -- Poll <schema>._worker_ready for up to 15 seconds — the worker should never become ready.
    LOOP
        SELECT EXISTS(
            SELECT 1 FROM information_schema.tables
            WHERE table_schema = dx_schema AND table_name = '_worker_ready'
        ) INTO table_exists;

        IF table_exists THEN
            EXECUTE format(
                'SELECT EXISTS(SELECT 1 FROM %I._worker_ready WHERE schema_version >= 1)',
                dx_schema
            ) INTO ready;
        ELSE
            ready := FALSE;
        END IF;

        EXIT WHEN ready OR attempts >= 30;
        PERFORM pg_sleep(0.5);
        attempts := attempts + 1;
    END LOOP;

    IF ready THEN
        RAISE EXCEPTION 'TEST FAILED: worker became ready despite invalid max_duroxide_connections=1';
    END IF;

    RAISE NOTICE 'PASSED: worker did not become ready (refused to start as expected)';
END $$;

SELECT 'TEST PASSED' AS result;
