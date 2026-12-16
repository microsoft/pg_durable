-- Copyright (c) Microsoft Corporation.
-- Licensed under the PostgreSQL License.

-- Use a fresh satellite so counts are independent of other tests and the shared engine.
SELECT current_database() AS usage_control_database \gset
DROP DATABASE IF EXISTS _test_usage_stats WITH (FORCE);
CREATE DATABASE _test_usage_stats;
\connect _test_usage_stats
CREATE EXTENSION pg_durable;
SELECT df.grant_usage('df_e2e_user');

DO $$
DECLARE
    snapshot jsonb;
BEGIN
    SELECT stats INTO STRICT snapshot FROM df.usage_stats;
    IF snapshot #> '{instances,retained}' IS DISTINCT FROM '0'::jsonb
       OR snapshot->'node_types' IS DISTINCT FROM '{}'::jsonb THEN
        RAISE EXCEPTION 'TEST FAILED: empty installation returned %', snapshot;
    END IF;
    IF has_table_privilege('df_e2e_user', 'df.usage_stats', 'SELECT') THEN
        RAISE EXCEPTION 'TEST FAILED: ordinary usage exposed database-wide statistics';
    END IF;
END $$;

SET SESSION AUTHORIZATION df_e2e_user;
CREATE TEMP TABLE _usage_runs AS
SELECT df.start(
    df.if('SELECT true', 'SELECT ''private-result''', df.wait_for_signal('private-signal', 30)),
    'private-label'
) AS id;
INSERT INTO _usage_runs SELECT df.start('SELECT 2', 'older');
RESET SESSION AUTHORIZATION;
INSERT INTO _usage_runs SELECT df.start('SELECT 3', 'legacy');

DO $$
DECLARE
    run_id text;
BEGIN
    FOR run_id IN SELECT id FROM _usage_runs LOOP
        IF df.await_instance(run_id, 30) IS DISTINCT FROM 'completed' THEN
            RAISE EXCEPTION 'TEST FAILED: expected completed workflow';
        END IF;
    END LOOP;
END $$;

BEGIN;
-- Simulate data predating NOT VALID constraints, including an untrusted JSON key.
ALTER TABLE df.nodes DROP CONSTRAINT nodes_node_type_chk, DROP CONSTRAINT nodes_structure_chk;
UPDATE df.nodes SET node_type = 'private-node-type'
WHERE instance_id = (SELECT id FROM df.instances WHERE label = 'legacy');
UPDATE df.instances SET status = NULL WHERE label = 'legacy';
UPDATE df.instances SET created_at = now() - interval '25 hours', status = 'failed' WHERE label = 'older';

CREATE ROLE usage_stats_reader;
GRANT USAGE ON SCHEMA df TO usage_stats_reader;
GRANT SELECT ON df.usage_stats TO usage_stats_reader;
SET LOCAL ROLE usage_stats_reader;
CREATE TEMP TABLE instances (id text);
CREATE TEMP TABLE nodes (id text);
SET LOCAL search_path = pg_temp, pg_catalog;

DO $$
DECLARE
    snapshot jsonb;
BEGIN
    IF has_table_privilege(current_user, 'df.instances', 'SELECT')
       OR has_table_privilege(current_user, 'df.nodes', 'SELECT') THEN
        RAISE EXCEPTION 'TEST FAILED: reader has access to workflow rows';
    END IF;
    SELECT stats INTO STRICT snapshot FROM df.usage_stats;
    -- Check the whole document: no workflow content, identifiers or arbitrary keys.
    IF snapshot IS DISTINCT FROM '{
        "format_version": 1,
        "instances": {
            "retained": 3, "distinct_submitters": 2, "created_last_24h": 2,
            "by_status": {"pending": 0, "running": 0, "completed": 1, "failed": 1, "cancelled": 0, "other": 1}
        },
        "node_types": {
            "SQL": {"instances": 2, "nodes": 3},
            "IF": {"instances": 1, "nodes": 1},
            "SIGNAL": {"instances": 1, "nodes": 1},
            "OTHER": {"instances": 1, "nodes": 1}
        }
    }'::jsonb THEN
        RAISE EXCEPTION 'TEST FAILED: unexpected usage statistics: %', snapshot;
    END IF;
END $$;
ROLLBACK;

\connect :usage_control_database
DROP DATABASE _test_usage_stats WITH (FORCE);
SELECT 'TEST PASSED: 98_usage_stats' AS result;
