-- Copyright (c) Microsoft Corporation.
-- Licensed under the PostgreSQL License.
--
-- Test the minimum worker contract, including old installed schemas. The
-- caller sets pg_durable_test.worker_role and executes this as the installer.
DO $worker$
DECLARE
    worker_name text := current_setting('pg_durable_test.worker_role');
    provider_schema name;
    item record;
    columns text;
BEGIN
    IF NOT EXISTS (SELECT FROM pg_catalog.pg_roles WHERE rolname = worker_name) THEN
        EXECUTE format('CREATE ROLE %I LOGIN NOSUPERUSER BYPASSRLS NOINHERIT
            NOCREATEDB NOCREATEROLE NOREPLICATION', worker_name);
    END IF;
    IF NOT EXISTS (
        SELECT FROM pg_catalog.pg_roles WHERE rolname = worker_name
          AND rolcanlogin AND NOT rolsuper AND rolbypassrls AND NOT rolinherit
          AND NOT rolcreatedb AND NOT rolcreaterole AND NOT rolreplication
    ) THEN
        RAISE EXCEPTION 'unexpected test worker attributes';
    END IF;
    IF current_setting('server_version_num')::integer >= 170000 THEN
        EXECUTE format('ALTER ROLE %I SET event_triggers = off', worker_name);
    END IF;

    EXECUTE format('GRANT CONNECT ON DATABASE %I TO %I', current_database(), worker_name);
    EXECUTE format('GRANT USAGE ON SCHEMA df TO %I', worker_name);
    EXECUTE format('GRANT SELECT, DELETE ON df.instances, df.nodes TO %I', worker_name);
    EXECUTE format('GRANT UPDATE (status, updated_at, completed_at) ON df.instances TO %I', worker_name);
    SELECT string_agg(quote_ident(attname), ', ' ORDER BY attnum) INTO columns
    FROM pg_catalog.pg_attribute
    WHERE attrelid = 'df.nodes'::regclass AND NOT attisdropped
      AND attname IN ('status', 'result', 'status_details', 'updated_at');
    EXECUTE format('GRANT UPDATE (%s) ON df.nodes TO %I', columns, worker_name);
    IF to_regclass('df._installation') IS NOT NULL THEN
        EXECUTE format('GRANT SELECT ON df._installation TO %I', worker_name);
    END IF;

    IF current_database() <> current_setting('pg_durable.database') THEN
        RETURN;
    END IF;
    EXECUTE format('GRANT CREATE ON DATABASE %I TO %I', current_database(), worker_name);
    EXECUTE format('GRANT SELECT, INSERT, UPDATE, DELETE ON df._worker_epoch TO %I', worker_name);
    SELECT n.nspname INTO STRICT provider_schema
    FROM pg_namespace n JOIN pg_depend d ON d.objid=n.oid AND d.classid='pg_namespace'::regclass
    JOIN pg_extension e ON e.oid=d.refobjid AND d.refclassid='pg_extension'::regclass
    WHERE e.extname='pg_durable' AND d.deptype='e' AND n.nspname IN ('duroxide', '_duroxide');
    EXECUTE format('ALTER SCHEMA %I OWNER TO %I', provider_schema, worker_name);
    FOR item IN
        SELECT n.nspname, c.relname, c.relkind
        FROM pg_catalog.pg_class c
        JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
        WHERE n.nspname = provider_schema AND c.relkind IN ('r', 'p', 'S')
        ORDER BY c.relkind = 'S', c.oid
    LOOP
        EXECUTE format('ALTER %s %I.%I OWNER TO %I',
            CASE WHEN item.relkind = 'S' THEN 'SEQUENCE' ELSE 'TABLE' END,
            item.nspname, item.relname, worker_name);
    END LOOP;
    FOR item IN
        SELECT p.oid::regprocedure AS signature
        FROM pg_catalog.pg_proc p
        JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace
        WHERE n.nspname = provider_schema AND p.prokind = 'f'
    LOOP
        EXECUTE format('ALTER FUNCTION %s OWNER TO %I', item.signature, worker_name);
    END LOOP;
END
$worker$;
