-- Copyright (c) Microsoft Corporation.
-- Licensed under the PostgreSQL License.

-- Tests: pg_durable.heartbeat_interval sets the worker heartbeat cadence
-- Runs in the "heartbeat-interval" phase with pg_durable.heartbeat_interval = 1.
-- Requires superuser: reads internal df._worker_epoch table

DO $$
DECLARE
    seen TIMESTAMPTZ;
    latest TIMESTAMPTZ;
    beats TIMESTAMPTZ[] := '{}';
    gap INTERVAL;
    deadline TIMESTAMPTZ := clock_timestamp() + interval '15 seconds';
BEGIN
    IF current_setting('pg_durable.heartbeat_interval') <> '1' THEN
        RAISE EXCEPTION 'TEST FAILED: expected pg_durable.heartbeat_interval = 1, got %',
            current_setting('pg_durable.heartbeat_interval');
    END IF;

    -- The worker publishes readiness before it writes the sentinel row.
    WHILE seen IS NULL AND clock_timestamp() < deadline LOOP
        SELECT last_seen_at INTO seen FROM df._worker_epoch LIMIT 1;
        IF seen IS NULL THEN
            PERFORM pg_sleep(0.05);
        END IF;
    END LOOP;
    IF seen IS NULL THEN
        RAISE EXCEPTION 'TEST FAILED: no sentinel row after 15s — worker not running';
    END IF;

    -- The epoch's first heartbeat immediately follows the sentinel insert, so
    -- measure between two heartbeats observed after the first read.
    WHILE cardinality(beats) < 2 AND clock_timestamp() < deadline LOOP
        PERFORM pg_sleep(0.05);
        SELECT last_seen_at INTO latest FROM df._worker_epoch LIMIT 1;
        IF latest IS DISTINCT FROM seen THEN
            beats := beats || latest;
            seen := latest;
        END IF;
    END LOOP;
    IF cardinality(beats) < 2 THEN
        RAISE EXCEPTION 'TEST FAILED: saw % heartbeats before the 15s deadline', cardinality(beats);
    END IF;

    gap := beats[2] - beats[1];
    IF gap < interval '0.5 seconds' OR gap > interval '3 seconds' THEN
        RAISE EXCEPTION 'TEST FAILED: heartbeats were % apart, expected about 1 second', gap;
    END IF;
    RAISE NOTICE 'PASSED: heartbeats were % apart', gap;
END $$;

SELECT 'TEST PASSED' AS result;
