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

-- DELETE cannot be granted per column. The rule checks base-table privileges
-- as the view owner, but CURRENT_USER remains the invoking role. Never accept
-- an owner from the caller or depend on the view owner being subject to RLS.
CREATE VIEW df._variable_removals AS SELECT NULL::pg_catalog.text AS name WHERE false;
REVOKE ALL ON df._variable_removals FROM PUBLIC;
CREATE RULE remove_variables AS ON INSERT TO df._variable_removals DO INSTEAD
    DELETE FROM ONLY df.vars AS v
    WHERE v.owner OPERATOR(pg_catalog.=) pg_catalog.quote_ident(CURRENT_USER)::pg_catalog.regrole
      AND (NEW.name IS NULL OR v.name OPERATOR(pg_catalog.=) NEW.name);

CREATE OR REPLACE FUNCTION df.grant_usage(
    p_role TEXT,
    include_http boolean DEFAULT false,
    with_grant boolean DEFAULT false
)
RETURNS VOID
LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp
AS $fn$
DECLARE
    grant_opt TEXT := '';
BEGIN
    -- PostgreSQL reserves lowercase public, but "PUBLIC" can be a real role.
    IF p_role COLLATE pg_catalog."C" OPERATOR(pg_catalog.=) 'PUBLIC'
       AND pg_catalog.to_regrole('"PUBLIC"') IS NULL THEN
        p_role := 'public';
    END IF;

    IF with_grant THEN
        grant_opt := ' WITH GRANT OPTION';
    END IF;

    -- Schema access — the access gate for ordinary df.* functions (see header).
    EXECUTE pg_catalog.format('GRANT USAGE ON SCHEMA df TO %I', p_role) OPERATOR(pg_catalog.||) grant_opt;

    -- df.http() — opt-in because it makes outbound network requests.
    IF include_http THEN
        EXECUTE pg_catalog.format('GRANT EXECUTE ON FUNCTION df.http(text, text, text, jsonb, integer) TO %I', p_role) OPERATOR(pg_catalog.||) grant_opt;
        EXECUTE pg_catalog.format('GRANT EXECUTE ON FUNCTION df.http(df.http_endpoint, text, text, jsonb, integer) TO %I', p_role) OPERATOR(pg_catalog.||) grant_opt;
        -- df.http_multipart() shares the same opt-in (HTTP egress is one privilege).
        EXECUTE pg_catalog.format('GRANT EXECUTE ON FUNCTION df.http_multipart(text, text, jsonb, jsonb, integer) TO %I', p_role) OPERATOR(pg_catalog.||) grant_opt;
        EXECUTE pg_catalog.format('GRANT EXECUTE ON FUNCTION df.http_multipart(df.http_endpoint, text, jsonb, jsonb, integer) TO %I', p_role) OPERATOR(pg_catalog.||) grant_opt;
    END IF;

    -- Admin helpers and system-wide metrics — with_grant => true marks a
    -- pg_durable admin, so it also grants df.metrics() (cluster-wide aggregate
    -- counts).
    IF with_grant THEN
        EXECUTE pg_catalog.format('GRANT EXECUTE ON FUNCTION df.grant_usage(text, boolean, boolean) TO %I', p_role) OPERATOR(pg_catalog.||) grant_opt;
        EXECUTE pg_catalog.format('GRANT EXECUTE ON FUNCTION df.revoke_usage(text) TO %I', p_role) OPERATOR(pg_catalog.||) grant_opt;
        EXECUTE pg_catalog.format('GRANT EXECUTE ON FUNCTION df.metrics() TO %I', p_role) OPERATOR(pg_catalog.||) grant_opt;
    END IF;

    -- Table privileges
    EXECUTE pg_catalog.format('GRANT SELECT ON df.instances TO %I', p_role) OPERATOR(pg_catalog.||) grant_opt;
    EXECUTE pg_catalog.format('GRANT UPDATE (status, updated_at) ON df.instances TO %I', p_role) OPERATOR(pg_catalog.||) grant_opt;
    EXECUTE pg_catalog.format('GRANT SELECT ON df.nodes TO %I', p_role) OPERATOR(pg_catalog.||) grant_opt;
    EXECUTE pg_catalog.format('GRANT INSERT (id, label, root_node, submitted_by, database) ON df.instances TO %I', p_role) OPERATOR(pg_catalog.||) grant_opt;
    EXECUTE pg_catalog.format('GRANT INSERT (id, instance_id, node_type, query, result_name, left_node, right_node, submitted_by, database) ON df.nodes TO %I', p_role) OPERATOR(pg_catalog.||) grant_opt;
    EXECUTE pg_catalog.format('GRANT SELECT, INSERT (name, value), UPDATE (value) ON df.vars TO %I', p_role) OPERATOR(pg_catalog.||) grant_opt;
    EXECUTE pg_catalog.format('GRANT INSERT (name) ON df._variable_removals TO %I', p_role) OPERATOR(pg_catalog.||) grant_opt;

    RAISE NOTICE 'pg_durable: granted df usage privileges to "%"', p_role;
END;
$fn$;

CREATE OR REPLACE FUNCTION df.revoke_usage(p_role TEXT)
RETURNS VOID
LANGUAGE plpgsql
SET search_path = pg_catalog, pg_temp
AS $fn$
BEGIN
    -- PostgreSQL reserves lowercase public, but "PUBLIC" can be a real role.
    IF p_role COLLATE pg_catalog."C" OPERATOR(pg_catalog.=) 'PUBLIC'
       AND pg_catalog.to_regrole('"PUBLIC"') IS NULL THEN
        p_role := 'public';
    END IF;

    -- Mirror of df.grant_usage(): undo exactly what it grants. Revoking schema
    -- USAGE is the access gate that locks the role out of ordinary df.*
    -- functions; the sensitive functions and table privileges are undone below.
    -- CASCADE also removes any sub-grants the role made via WITH GRANT OPTION.

    -- Sensitive functions (granted explicitly by grant_usage()).  A delegated
    -- admin may lack privilege on some of these (e.g. df.http); skip those.
    BEGIN
        EXECUTE pg_catalog.format('REVOKE EXECUTE ON FUNCTION df.http(text, text, text, jsonb, integer) FROM %I CASCADE', p_role);
    EXCEPTION WHEN insufficient_privilege THEN
        NULL;
    END;
    BEGIN
        EXECUTE pg_catalog.format('REVOKE EXECUTE ON FUNCTION df.http(df.http_endpoint, text, text, jsonb, integer) FROM %I CASCADE', p_role);
    EXCEPTION WHEN insufficient_privilege THEN
        NULL;
    END;
    BEGIN
        EXECUTE pg_catalog.format('REVOKE EXECUTE ON FUNCTION df.metrics() FROM %I CASCADE', p_role);
    EXCEPTION WHEN insufficient_privilege THEN
        NULL;
    END;
    BEGIN
        EXECUTE pg_catalog.format('REVOKE EXECUTE ON FUNCTION df.http_multipart(text, text, jsonb, jsonb, integer) FROM %I CASCADE', p_role);
    EXCEPTION WHEN insufficient_privilege THEN
        NULL;
    END;
    BEGIN
        EXECUTE pg_catalog.format('REVOKE EXECUTE ON FUNCTION df.http_multipart(df.http_endpoint, text, jsonb, jsonb, integer) FROM %I CASCADE', p_role);
    EXCEPTION WHEN insufficient_privilege THEN
        NULL;
    END;
    BEGIN
        EXECUTE pg_catalog.format('REVOKE EXECUTE ON FUNCTION df.grant_usage(text, boolean, boolean) FROM %I CASCADE', p_role);
    EXCEPTION WHEN insufficient_privilege THEN
        NULL;
    END;
    BEGIN
        EXECUTE pg_catalog.format('REVOKE EXECUTE ON FUNCTION df.revoke_usage(text) FROM %I CASCADE', p_role);
    EXCEPTION WHEN insufficient_privilege THEN
        NULL;
    END;

    -- Table privileges.
    -- Column-level revokes must match the column-level grants from grant_usage().
    IF pg_catalog.has_table_privilege(CURRENT_USER, 'df.vars', 'DELETE WITH GRANT OPTION') THEN
        -- Also remove table grants made by earlier versions.
        EXECUTE pg_catalog.format('REVOKE INSERT, UPDATE, DELETE ON df.vars FROM %I CASCADE', p_role);
    END IF;
    EXECUTE pg_catalog.format('REVOKE SELECT, INSERT (name, value), UPDATE (value) ON df.vars FROM %I CASCADE', p_role);
    IF pg_catalog.has_column_privilege(CURRENT_USER, 'df._variable_removals', 'name', 'INSERT WITH GRANT OPTION') THEN
        EXECUTE pg_catalog.format('REVOKE INSERT (name) ON df._variable_removals FROM %I CASCADE', p_role);
    END IF;
    EXECUTE pg_catalog.format('REVOKE INSERT (id, instance_id, node_type, query, result_name, left_node, right_node, submitted_by, database) ON df.nodes FROM %I CASCADE', p_role);
    EXECUTE pg_catalog.format('REVOKE SELECT ON df.nodes FROM %I CASCADE', p_role);
    EXECUTE pg_catalog.format('REVOKE INSERT (id, label, root_node, submitted_by, database) ON df.instances FROM %I CASCADE', p_role);
    EXECUTE pg_catalog.format('REVOKE UPDATE (status, updated_at) ON df.instances FROM %I CASCADE', p_role);
    EXECUTE pg_catalog.format('REVOKE SELECT ON df.instances FROM %I CASCADE', p_role);

    -- Schema access — the access gate for all ordinary df.* functions.
    EXECUTE pg_catalog.format('REVOKE USAGE ON SCHEMA df FROM %I CASCADE', p_role);

    RAISE NOTICE 'pg_durable: revoked df usage privileges granted by "%" from "%"', current_user, p_role;
END;
$fn$;
