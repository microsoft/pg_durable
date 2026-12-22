-- Copyright (c) Microsoft Corporation.
-- Licensed under the PostgreSQL License.

SET SESSION AUTHORIZATION df_e2e_user;

CREATE TEMP TABLE _json_cases (scenario text, id text);
INSERT INTO _json_cases VALUES
    ('value', df.start($sql$SELECT '{"items":["x\u0000y"]}'::json AS payload$sql$)),
    ('key', df.start($sql$SELECT '[{"\u0000":1}]'::json AS payload$sql$)),
    ('duplicate', df.start($sql$SELECT '"\u0000"'::json AS payload, 1 AS payload$sql$)),
    ('substitution', df.start(
        (df.loop(df.break($json${"key":"x\u0000y"}$json$)) |=> 'payload')
        ~> 'SELECT $payload.key'
    ));

DO $$
DECLARE
    c record;
    state text;
    failure text;
BEGIN
    FOR c IN SELECT * FROM _json_cases LOOP
        state := df.await_instance(c.id, 30);
        SELECT result INTO failure FROM df.instance_nodes(c.id)
        WHERE node_type = 'SQL' AND status = 'failed';
        IF state IS DISTINCT FROM 'failed' OR failure IS NULL OR failure NOT LIKE
            (CASE WHEN c.scenario = 'duplicate' THEN '%Duplicate result column label%payload%'
                  ELSE '%U+0000%' END) THEN
            RAISE EXCEPTION 'TEST FAILED [%]: status %, error %', c.scenario, state, failure;
        END IF;
        IF c.scenario = 'substitution' AND NOT EXISTS (
            SELECT FROM df.nodes WHERE instance_id = c.id AND node_type = 'LOOP'
                AND status = 'completed' AND result IS NULL
        ) THEN
            RAISE EXCEPTION 'TEST FAILED: invalid JSON prevented terminal LOOP status';
        END IF;
    END LOOP;
END $$;

DROP TABLE _json_cases;
RESET SESSION AUTHORIZATION;
SELECT 'TEST PASSED' AS result;
