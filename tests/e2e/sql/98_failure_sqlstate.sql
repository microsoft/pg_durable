-- Copyright (c) Microsoft Corporation.
-- Licensed under the PostgreSQL License.

-- Test: structured SQL node failures (#315, SQLSTATE half).
-- A failed SQL node records df.nodes.status_details->'failure' (visible through
-- df.instance_nodes().status_details) with the PostgreSQL SQLSTATE when the
-- source is a database error, a documented fallback category otherwise, and
-- never an invented SQLSTATE. The human-readable df.nodes.result is unchanged.
-- Runs as postgres (creates/drops a role and tables).

DO $setup$
BEGIN
    PERFORM pg_terminate_backend(pid)
      FROM pg_stat_activity
      WHERE usename = 'fail_sqlstate_user' AND pid <> pg_backend_pid();
    BEGIN DROP OWNED BY fail_sqlstate_user; EXCEPTION WHEN undefined_object THEN NULL; END;
    BEGIN DROP ROLE fail_sqlstate_user;     EXCEPTION WHEN undefined_object THEN NULL; END;
END $setup$;

DROP TABLE IF EXISTS fail_sqlstate_unique, fail_sqlstate_private;

CREATE ROLE fail_sqlstate_user LOGIN;
SELECT df.grant_usage('fail_sqlstate_user');
GRANT TEMPORARY ON DATABASE postgres TO fail_sqlstate_user;

CREATE TABLE fail_sqlstate_unique (id INT PRIMARY KEY);
ALTER TABLE fail_sqlstate_unique OWNER TO fail_sqlstate_user;
-- Owned by postgres; the workflow role has no privileges on it.
CREATE TABLE fail_sqlstate_private (secret TEXT);
INSERT INTO fail_sqlstate_private VALUES ('top secret row value');

SET SESSION AUTHORIZATION fail_sqlstate_user;
CREATE TEMP TABLE _fail_state (label TEXT, instance_id TEXT);
INSERT INTO _fail_state VALUES
    ('unique',     df.start(df.sql('INSERT INTO fail_sqlstate_unique VALUES (1), (1)'), 'fail-sqlstate-unique')),
    ('permission', df.start(df.sql('SELECT secret FROM fail_sqlstate_private'),        'fail-sqlstate-permission')),
    ('fallback',   df.start(df.sql($q$SELECT '1 day'::interval AS unsupported$q$),     'fail-sqlstate-fallback'));
RESET SESSION AUTHORIZATION;

DO $$
DECLARE
    rec RECORD;
    final_status TEXT;
    node RECORD;
    failure JSONB;
    expected_state TEXT;
    expected_category TEXT;
BEGIN
    FOR rec IN SELECT * FROM _fail_state LOOP
        SELECT df.await_instance(rec.instance_id, 30) INTO final_status;
        IF lower(final_status) <> 'failed' THEN
            RAISE EXCEPTION 'TEST FAILED [%]: expected failed, got %', rec.label, final_status;
        END IF;

        SELECT n.result::text AS result, n.status_details AS details INTO node
        FROM df.instance_nodes(rec.instance_id) n
        WHERE n.status = 'failed' LIMIT 1;

        failure := (node.details::jsonb) -> 'failure';
        IF failure IS NULL THEN
            RAISE EXCEPTION 'TEST FAILED [%]: no failure object in status_details: %', rec.label, node.details;
        END IF;

        -- Compatibility: the human-readable text is still the node result.
        IF node.result NOT LIKE '%SQL execution failed:%'
           AND rec.label <> 'fallback' THEN
            RAISE EXCEPTION 'TEST FAILED [%]: legacy result text changed: %', rec.label, node.result;
        END IF;
        IF failure ->> 'message' <> (node.result::jsonb #>> '{}') THEN
            RAISE EXCEPTION 'TEST FAILED [%]: envelope message differs from result', rec.label;
        END IF;

        -- Identity and timestamp are present.
        IF failure ->> 'instance_id' <> rec.instance_id
           OR failure ->> 'node_id' IS NULL
           OR failure ->> 'execution_id' IS NULL
           OR failure ->> 'failed_at' IS NULL
           OR (failure ->> 'version')::int <> 1 THEN
            RAISE EXCEPTION 'TEST FAILED [%]: incomplete envelope: %', rec.label, failure;
        END IF;

        -- No SQL text, bound values or row data in anything persisted.
        IF node.details LIKE '%SELECT secret%' OR node.details LIKE '%INSERT INTO%' OR node.details LIKE '%top secret%' THEN
            RAISE EXCEPTION 'TEST FAILED [%]: envelope leaks SQL text or data: %', rec.label, node.details;
        END IF;

        IF rec.label = 'fallback' THEN
            IF failure ? 'sqlstate' THEN
                RAISE EXCEPTION 'TEST FAILED [fallback]: SQLSTATE invented: %', failure;
            END IF;
            IF failure ->> 'category' <> 'activity_error' THEN
                RAISE EXCEPTION 'TEST FAILED [fallback]: category = %', failure ->> 'category';
            END IF;
        ELSE
            expected_state := CASE rec.label WHEN 'unique' THEN '23505' ELSE '42501' END;
            IF failure ->> 'sqlstate' <> expected_state
               OR failure ->> 'category' <> 'sql_database_error' THEN
                RAISE EXCEPTION 'TEST FAILED [%]: expected % / sql_database_error, got %',
                    rec.label, expected_state, failure;
            END IF;
        END IF;
    END LOOP;

    RAISE NOTICE 'TEST PASSED: structured SQL failures (23505, 42501, fallback)';
END $$;

DROP TABLE _fail_state;
DROP TABLE fail_sqlstate_unique, fail_sqlstate_private;
DROP OWNED BY fail_sqlstate_user;
DROP ROLE fail_sqlstate_user;
