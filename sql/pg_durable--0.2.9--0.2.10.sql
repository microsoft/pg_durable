-- Copyright (c) Microsoft Corporation.
-- Licensed under the PostgreSQL License.

CREATE INDEX idx_instances_submitted_by ON df.instances(submitted_by, id);

-- df.cancel() runs as the caller. Stamp NEW without granting the caller
-- UPDATE on completed_at or elevating privileges for the status write.
CREATE FUNCTION df._stamp_completed_at() RETURNS pg_catalog.trigger
LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp
AS $fn$
BEGIN
    NEW.completed_at := pg_catalog.clock_timestamp();
    RETURN NEW;
END;
$fn$;
REVOKE EXECUTE ON FUNCTION df._stamp_completed_at() FROM PUBLIC;
CREATE TRIGGER df_stamp_completed_at
BEFORE UPDATE OF status ON df.instances
FOR EACH ROW WHEN (NEW.status OPERATOR(pg_catalog.=) ANY (ARRAY['completed', 'failed', 'cancelled'])
    AND NEW.completed_at IS NULL
    AND (OLD.status IS NULL OR OLD.status OPERATOR(pg_catalog.=) ANY (ARRAY['pending', 'running'])))
EXECUTE FUNCTION df._stamp_completed_at();

-- Use the owner's table privileges so a reader can see database-wide counts
-- without access to individual workflows. Grant SELECT separately from df.grant_usage().
CREATE VIEW df.usage_stats WITH (security_barrier = true) AS
WITH node_counts AS (
    SELECT COALESCE(kind.name, 'OTHER') AS node_type,
           pg_catalog.count(DISTINCT n.instance_id) AS instances,
           pg_catalog.count(*) AS nodes
    FROM df.nodes AS n
    JOIN df.instances AS i ON i.id OPERATOR(pg_catalog.=) n.instance_id
    -- Older rows can predate the NOT VALID checks. Only literals become JSON keys.
    LEFT JOIN (VALUES
        ('SQL'), ('THEN'), ('IF'), ('JOIN'), ('LOOP'), ('BREAK'), ('RACE'),
        ('SLEEP'), ('WAIT_SCHEDULE'), ('HTTP'), ('HTTP_MULTIPART'), ('SIGNAL')
    ) AS kind(name) ON kind.name OPERATOR(pg_catalog.=) n.node_type
    GROUP BY 1
)
SELECT pg_catalog.jsonb_build_object(
    'format_version', 1,
    'instances', pg_catalog.jsonb_build_object(
        'retained', pg_catalog.count(*),
        'distinct_submitters', pg_catalog.count(DISTINCT submitted_by),
        'created_last_24h', pg_catalog.count(*) FILTER (
            WHERE created_at OPERATOR(pg_catalog.>=)
                  (pg_catalog.statement_timestamp() OPERATOR(pg_catalog.-) '24 hours'::pg_catalog.interval)
              AND created_at OPERATOR(pg_catalog.<=) pg_catalog.statement_timestamp()
        ),
        'by_status', pg_catalog.jsonb_build_object(
            'pending', pg_catalog.count(*) FILTER (WHERE status OPERATOR(pg_catalog.=) 'pending'),
            'running', pg_catalog.count(*) FILTER (WHERE status OPERATOR(pg_catalog.=) 'running'),
            'completed', pg_catalog.count(*) FILTER (WHERE status OPERATOR(pg_catalog.=) 'completed'),
            'failed', pg_catalog.count(*) FILTER (WHERE status OPERATOR(pg_catalog.=) 'failed'),
            'cancelled', pg_catalog.count(*) FILTER (WHERE status OPERATOR(pg_catalog.=) 'cancelled'),
            'other', pg_catalog.count(*) FILTER (WHERE status IS NULL OR status OPERATOR(pg_catalog.<>) ALL (
                ARRAY['pending', 'running', 'completed', 'failed', 'cancelled']))
        )
    ),
    'node_types', COALESCE((
        SELECT pg_catalog.jsonb_object_agg(node_type,
            pg_catalog.jsonb_build_object('instances', instances, 'nodes', nodes))
        FROM node_counts
    ), '{}'::pg_catalog.jsonb)
) AS stats
FROM df.instances;
REVOKE ALL ON df.usage_stats FROM PUBLIC;
