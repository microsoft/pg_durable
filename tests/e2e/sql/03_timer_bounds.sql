-- Copyright (c) Microsoft Corporation.
-- Licensed under the PostgreSQL License.

SET SESSION AUTHORIZATION df_e2e_user;
DO $$
DECLARE
    invalid text;
BEGIN
    PERFORM df.sleep(2147483647);
    BEGIN
        PERFORM df.sleep(2147483648);
        RAISE EXCEPTION 'TEST FAILED: accepted out-of-range sleep';
    EXCEPTION WHEN OTHERS THEN
        IF SQLERRM NOT LIKE 'Sleep duration must not exceed %' THEN
            RAISE;
        END IF;
    END;
    FOREACH invalid IN ARRAY ARRAY['-1', '0', '2147483648', '9223372036854775808',
                                   '18446744073709551615', '1.5', '"5"'] LOOP
        BEGIN
            PERFORM df.start(df.seq('SELECT 1', jsonb_build_object(
                'node_type', 'SIGNAL',
                'query', format('{"signal_name":"stop","timeout_seconds":%s}', invalid)
            )::text));
            RAISE EXCEPTION 'TEST FAILED: accepted raw SIGNAL timeout %', invalid;
        EXCEPTION WHEN OTHERS THEN
            IF SQLERRM NOT LIKE 'SIGNAL timeout_seconds must be an integer%' THEN
                RAISE;
            END IF;
        END;
    END LOOP;
END $$;

-- These bypass the DSL. Check the actual timer records: a failed timer
-- write can leave df.status reporting 'running' without a pending timer.
CREATE TEMP TABLE _large_timers (id text);
INSERT INTO _large_timers VALUES
    (df.start('{"node_type":"SLEEP","query":"18446744073709552"}')),
    (df.start('{"node_type":"SLEEP","query":"18446744073709551615"}')),
    (df.start('{"node_type":"SIGNAL","query":"{\"signal_name\":\"stop\",\"timeout_seconds\":2147483647}"}'));
RESET SESSION AUTHORIZATION;

DO $$
DECLARE
    pending int;
BEGIN
    FOR attempt IN 1..300 LOOP
        EXECUTE format($sql$
            SELECT count(DISTINCT t.id)
            FROM %I.history h JOIN _large_timers t ON h.instance_id = t.id
            WHERE h.event_data::jsonb->>'type' = 'TimerCreated'
              AND (h.event_data::jsonb->>'fire_at_ms')::bigint >
                  extract(epoch FROM now() + interval '1 year') * 1000
        $sql$, df.duroxide_schema()) INTO pending;
        EXIT WHEN pending = 3;
        PERFORM pg_sleep(0.1);
    END LOOP;
    IF pending IS DISTINCT FROM 3 THEN
        RAISE EXCEPTION 'TEST FAILED: expected three distant timers, got %', pending;
    END IF;
END $$;

SET SESSION AUTHORIZATION df_e2e_user;
SELECT df.cancel(id) FROM _large_timers;
DROP TABLE _large_timers;
RESET SESSION AUTHORIZATION;
SELECT 'TEST PASSED' AS result;
