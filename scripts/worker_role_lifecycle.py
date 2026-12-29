#!/usr/bin/env python3
# Copyright (c) Microsoft Corporation.
# Licensed under the PostgreSQL License.
"""Exercise a minimally privileged worker, conversion, and privilege failures."""

import argparse
from collections.abc import Iterator
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import time

from upgrade_lifecycle import (
    Cluster, PROJECT, WORKER_ROLE, build, install, literal, require_equal, run,
)


def wait_for(cluster, query, expected="t", database="postgres"):
    deadline = time.monotonic() + cluster.timeout
    while True:
        actual = cluster.sql(query, database=database)
        if actual == expected:
            return
        if time.monotonic() >= deadline:
            raise RuntimeError(f"Timed out waiting for {query!r}: {actual!r}; see {cluster.log}")
        time.sleep(0.1)


def epoch(cluster):
    return cluster.sql("SELECT epoch_id::text FROM df._worker_epoch;")


def restart_ready(cluster):
    previous = epoch(cluster)
    cluster.stop()
    cluster.start()
    cluster.wait_for_new_epoch(previous)


def assert_worker(cluster):
    require_equal(cluster.sql(
        f"SELECT rolsuper, rolbypassrls, rolcreatedb, rolcreaterole, rolreplication "
        f"FROM pg_roles WHERE rolname={literal(WORKER_ROLE)};"), "f|t|f|f|f")
    require_equal(cluster.sql(
        f"SELECT has_database_privilege({literal(WORKER_ROLE)}, 'postgres', 'CREATE'), "
        f"has_table_privilege({literal(WORKER_ROLE)}, 'df.instances', 'UPDATE'), "
        f"has_column_privilege({literal(WORKER_ROLE)}, 'df.instances', 'submitted_by', 'UPDATE');"),
        "t|f|f")
    require_equal(cluster.sql(
        "SELECT count(DISTINCT a.application_name) = 3 AND bool_and(r.rolname="
        f"{literal(WORKER_ROLE)} AND NOT r.rolsuper) "
        "FROM pg_stat_activity a JOIN pg_roles r ON r.oid=a.usesysid "
        "WHERE a.application_name IN ('pg_durable:worker:management', "
        "'pg_durable:worker:poll', 'pg_durable:worker:duroxide');"), "t")


def expect_submission_rejected(cluster, mode):
    try:
        cluster.sql(f"SELECT df.start('SELECT 1', transaction_mode => {literal(mode)});",
                    role=WORKER_ROLE)
    except subprocess.CalledProcessError as error:
        if "cannot submit or execute workflows" not in error.stderr:
            raise
    else:
        raise RuntimeError(f"Worker identity was accepted for transaction_mode={mode}")


def expect_startup_failure(cluster, setup, repair, message):
    previous = epoch(cluster)
    cluster.sql(setup)
    cluster.stop()
    mark = cluster.log.stat().st_size
    cluster.start()
    wait_for_log(cluster, message, mark)
    require_equal(epoch(cluster), previous)
    cluster.sql(repair)
    cluster.wait_for_new_epoch(previous)
    assert_worker(cluster)


def wait_for_log(cluster: Cluster, message: str, mark: int) -> None:
    deadline = time.monotonic() + cluster.timeout
    while message.encode() not in cluster.log.read_bytes()[mark:]:
        if time.monotonic() >= deadline:
            raise RuntimeError(f"Expected diagnostic {message!r}; see {cluster.log}")
        time.sleep(0.1)


@contextmanager
def table_lock(cluster: Cluster, relation: str) -> Iterator[None]:
    cluster.sql("UPDATE public.worker_lock_gate SET release_lock=false;")
    with ThreadPoolExecutor(max_workers=1) as executor:
        holder = executor.submit(cluster.sql, f"""
            SET application_name = 'pg_durable:lock-test';
            BEGIN;
            LOCK TABLE {relation} IN SHARE MODE;
            DO $$ BEGIN
                WHILE NOT (SELECT release_lock FROM public.worker_lock_gate) LOOP
                    PERFORM pg_sleep(0.05);
                END LOOP;
            END $$;
            COMMIT;
        """)
        try:
            wait_for(cluster, f"""
                SELECT EXISTS (
                    SELECT FROM pg_locks l JOIN pg_stat_activity a ON a.pid=l.pid
                    WHERE a.application_name='pg_durable:lock-test'
                      AND l.relation={literal(relation)}::regclass
                      AND l.mode='ShareLock' AND l.granted);
            """)
            yield
        finally:
            cluster.sql("UPDATE public.worker_lock_gate SET release_lock=true;")
            holder.result(timeout=cluster.timeout)


def assert_write_blocked(cluster: Cluster, relation: str, application: str) -> None:
    waiting = f"""
        FROM pg_locks l JOIN pg_stat_activity a ON a.pid=l.pid
        WHERE a.application_name={literal(application)}
          AND l.relation={literal(relation)}::regclass
          AND l.mode='RowExclusiveLock' AND NOT l.granted
    """
    wait_for(cluster, f"SELECT EXISTS (SELECT {waiting});")
    pid, started = cluster.sql(
        f"SELECT a.pid, a.query_start {waiting} ORDER BY a.pid LIMIT 1;").split("|")
    # The same write must remain blocked beyond the former 1.5-second limit,
    # not fail and be replaced by another attempt on the same connection.
    deadline = time.monotonic() + 2
    while time.monotonic() < deadline:
        require_equal(cluster.sql(
            f"SELECT EXISTS (SELECT {waiting} AND a.pid={int(pid)} "
            f"AND a.query_start={literal(started)}::timestamptz);"), "t")
        time.sleep(0.1)


def exercise_worker_lock_waits(cluster: Cluster) -> None:
    cluster.sql("""
        CREATE TABLE public.worker_lock_gate (release_sql boolean, release_lock boolean);
        INSERT INTO public.worker_lock_gate VALUES (false, false);
        GRANT SELECT ON public.worker_lock_gate TO df_e2e_user;
        CREATE TABLE public.worker_lock_effects (test_name text, actor text);
        GRANT INSERT ON public.worker_lock_effects TO df_e2e_user;
        CREATE FUNCTION public.worker_lock_activity(test_name text) RETURNS void
        LANGUAGE plpgsql AS $$ BEGIN
            PERFORM pg_advisory_xact_lock(8231, 1);
            WHILE NOT (SELECT release_sql FROM public.worker_lock_gate) LOOP
                PERFORM pg_sleep(0.05);
            END LOOP;
            INSERT INTO public.worker_lock_effects VALUES (test_name, current_user);
        END $$;
    """)
    for relation, application in (
        (f"{cluster.schema}.history", "pg_durable:worker:duroxide"),
        (f"{cluster.schema}.worker_queue", "pg_durable:worker:duroxide"),
        ("df.instances", "pg_durable:worker:management"),
        ("df.nodes", "pg_durable:worker:management"),
        ("df._worker_epoch", "pg_durable:worker:poll"),
    ):
        previous_epoch = epoch(cluster)
        cluster.sql("UPDATE public.worker_lock_gate SET release_sql=false;")
        query = literal(f"SELECT public.worker_lock_activity({literal(relation)})")
        instance = cluster.sql(f"SELECT df.start({query});", role="df_e2e_user")
        wait_for(cluster, "SELECT EXISTS (SELECT FROM pg_locks "
                 "WHERE locktype='advisory' AND classid=8231 AND objid=1 AND granted);")
        with table_lock(cluster, relation):
            # Keep the SQL activity running throughout a blocked heartbeat.
            if relation == "df._worker_epoch":
                last_beat = cluster.sql("SELECT last_seen_at FROM df._worker_epoch;")
                wait_for_log(cluster, "heartbeat failed; keeping runtime", cluster.log.stat().st_size)
            else:
                cluster.sql("UPDATE public.worker_lock_gate SET release_sql=true;")
                assert_write_blocked(cluster, relation, application)
        cluster.sql("UPDATE public.worker_lock_gate SET release_sql=true;")
        wait_for(cluster, f"SELECT df.status({literal(instance)})='completed';")
        if relation == "df._worker_epoch":
            wait_for(cluster, f"SELECT last_seen_at > {literal(last_beat)} FROM df._worker_epoch;")
        require_equal(epoch(cluster), previous_epoch)
        require_equal(cluster.sql(
            "SELECT count(*) > 0 AND bool_and(status='completed') FROM df.nodes "
            f"WHERE instance_id={literal(instance)};"), "t")
        require_equal(cluster.sql(
            "SELECT count(*), bool_and(actor='df_e2e_user') FROM public.worker_lock_effects "
            f"WHERE test_name={literal(relation)};"), "1|t")
        print(f"PASS: {cluster.worker_role or 'postgres'} waits for {relation} "
              "without losing status, resetting the epoch, or repeating SQL", flush=True)

    queue = f"{cluster.schema}.orchestrator_queue"
    for function, arguments, status, engine_status in (
        ("df.signal", ", 'provider-lock', '{}'", "completed", "Completed"),
        ("df.cancel", "", "cancelled", "Failed"),
    ):
        instance = cluster.sql("SELECT df.start(df.wait_for_signal('provider-lock'));",
                               role="df_e2e_user")
        wait_for(cluster, f"SELECT EXISTS (SELECT FROM {cluster.schema}.history "
                 f"WHERE instance_id={literal(instance)} "
                 "AND event_data::jsonb->>'type'='ExternalSubscribedPersistent' "
                 "AND event_data::jsonb->>'name'='provider-lock');")
        with ThreadPoolExecutor(max_workers=1) as executor:
            request = None
            try:
                with table_lock(cluster, queue):
                    request = executor.submit(
                        cluster.sql, f"SELECT {function}({literal(instance)}{arguments});",
                        role="df_e2e_user")
                    assert_write_blocked(cluster, queue, "pg_durable:backend:duroxide")
            finally:
                if request is not None:
                    request.result(timeout=cluster.timeout)
        wait_for(cluster, f"SELECT df.status({literal(instance)})={literal(status)} AND EXISTS ("
                 f"SELECT FROM {cluster.schema}.executions WHERE instance_id={literal(instance)} "
                 f"AND status={literal(engine_status)});")
        print(f"PASS: {cluster.worker_role or 'postgres'} backend provider waits for "
              f"{function}() lock", flush=True)
    cluster.sql("DROP FUNCTION public.worker_lock_activity(text); "
                "DROP TABLE public.worker_lock_gate, public.worker_lock_effects;")


def exercise(cluster, pg_major):
    cluster.initialize()
    try:
        cluster.worker_role = ""
        cluster.start()
        cluster.sql("CREATE EXTENSION pg_durable;")
        cluster.ready()
        require_equal(cluster.sql("SHOW pg_durable.worker_role;"), "")
        require_equal(cluster.sql(
            "SELECT count(*) > 0 AND bool_and(usename='postgres') FROM pg_stat_activity "
            "WHERE application_name='pg_durable:worker:management';"), "t")
        cluster.sql(
            "CREATE ROLE df_e2e_user LOGIN; "
            "GRANT USAGE, CREATE ON SCHEMA public TO df_e2e_user; "
            "SELECT df.grant_usage('df_e2e_user', include_http => true); "
            "CREATE TABLE public.worker_role_effects (phase text, actor text); "
            "GRANT SELECT, INSERT ON public.worker_role_effects TO df_e2e_user;")
        exercise_worker_lock_waits(cluster)
        instance = cluster.sql(
            "SELECT df.start(df.seq("
            "'INSERT INTO public.worker_role_effects VALUES (''before'', current_user)', "
            "df.seq(df.wait_for_signal('worker-conversion'), "
            "'INSERT INTO public.worker_role_effects VALUES (''after'', current_user)')));",
            role="df_e2e_user")
        wait_for(cluster, f"SELECT EXISTS (SELECT FROM {cluster.schema}.history "
                 f"WHERE instance_id={literal(instance)} AND event_data::jsonb->>'type'='ExternalSubscribedPersistent' "
                 "AND event_data::jsonb->>'name'='worker-conversion');")
        # A workflow admitted before the role switch must not acquire worker rights on resume.
        cluster.sql(f"CREATE ROLE {WORKER_ROLE} LOGIN BYPASSRLS NOINHERIT; "
                    f"SELECT df.grant_usage({literal(WORKER_ROLE)}); "
                    f"GRANT INSERT ON public.worker_role_effects TO {WORKER_ROLE}")
        reserved = cluster.sql(
            "SELECT df.start(df.seq(df.wait_for_signal('resume'), "
            "'INSERT INTO public.worker_role_effects VALUES (''reserved'', current_user)'))",
            role=WORKER_ROLE)
        wait_for(cluster, f"SELECT EXISTS (SELECT FROM {cluster.schema}.history "
                 f"WHERE instance_id={literal(reserved)} AND event_data::jsonb->>'type'='ExternalSubscribedPersistent')")
        cluster.sql(f"SELECT df.revoke_usage({literal(WORKER_ROLE)})")
        cluster.provision_worker()
        cluster.worker_role = WORKER_ROLE
        restart_ready(cluster)
        assert_worker(cluster)
        cluster.sql(f"SELECT df.signal({literal(instance)}, 'worker-conversion', '{{}}');",
                    role="df_e2e_user")
        wait_for(cluster, f"SELECT df.status({literal(instance)})='completed';")
        require_equal(cluster.sql(
            "SELECT phase, actor FROM public.worker_role_effects ORDER BY phase;"),
            "after|df_e2e_user\nbefore|df_e2e_user")
        cluster.sql(f"SELECT df.signal({literal(reserved)}, 'resume', '{{}}')")
        wait_for(cluster, f"SELECT df.status({literal(reserved)})='failed'")
        require_equal(cluster.sql("SELECT count(*) FROM public.worker_role_effects "
                                  "WHERE phase='reserved'"), "0")
        print("PASS: superuser-to-non-superuser conversion preserved suspended work", flush=True)

        cluster.sql("CREATE DATABASE worker_role_origin;")
        cluster.sql("CREATE EXTENSION pg_durable; "
                    "SELECT df.grant_usage('df_e2e_user');", database="worker_role_origin")
        cluster.provision_worker(database="worker_role_origin")
        instance = cluster.sql("SELECT df.start('SELECT current_user AS identity');",
                               role="df_e2e_user", database="worker_role_origin")
        wait_for(cluster, f"SELECT df.status({literal(instance)})='completed';",
                 database="worker_role_origin")
        require_equal(cluster.sql(
            f"SELECT df.result({literal(instance)})::jsonb->'rows'->0->>'identity';",
            database="worker_role_origin"), "df_e2e_user")
        require_equal(cluster.sql(
            f"SELECT has_table_privilege({literal(WORKER_ROLE)}, 'df._worker_epoch', "
            "'INSERT,UPDATE,DELETE');", database="worker_role_origin"), "f")
        print("PASS: satellite execution uses the submitter and minimum metadata grants", flush=True)

        mark = cluster.log.stat().st_size
        cluster.sql(f"REVOKE DELETE ON df.nodes FROM {WORKER_ROLE};",
                    database="worker_role_origin")
        instance = cluster.sql("SELECT df.start('SELECT current_user');",
                               role="df_e2e_user", database="worker_role_origin")
        wait_for_log(cluster, "Origin worker preflight failed: Worker role requires DELETE on df.nodes",
                     mark)
        cluster.sql(f"GRANT DELETE ON df.nodes TO {WORKER_ROLE};",
                    database="worker_role_origin")
        wait_for(cluster, f"SELECT df.status({literal(instance)})='completed';",
                 database="worker_role_origin")
        print("PASS: missing satellite privileges are diagnosed and recover after repair", flush=True)

        for mode in ("caller", "new"):
            expect_submission_rejected(cluster, mode)
        print("PASS: worker identity rejected at both submission entry points", flush=True)

        # A non-superuser worker still maintains the quota ledger. The public
        # client must not require table access to that ledger as the submitter.
        cluster.sql("SET df.max_instances_per_user=1; SET ROLE df_e2e_user; "
                    "DO $$ BEGIN "
                    "PERFORM df.start('SELECT 1'); "
                    "RAISE EXCEPTION 'expected retained-instance quota rejection'; "
                    "EXCEPTION WHEN configuration_limit_exceeded THEN NULL; END $$")
        print("PASS: submission quotas still apply with a non-superuser worker", flush=True)

        cluster.sql(
            "CREATE ROLE worker_role_decoy; "
            f"GRANT worker_role_decoy TO {WORKER_ROLE}; "
            "CREATE SCHEMA worker_role_hostile; "
            "GRANT USAGE ON SCHEMA worker_role_hostile TO PUBLIC; "
            "CREATE FUNCTION worker_role_hostile.hashtext(text) RETURNS integer "
            "LANGUAGE plpgsql AS $$ BEGIN RAISE EXCEPTION 'UNSAFE_WORKER_SEARCH_PATH'; END $$;")
        settings = {
            "search_path": "worker_role_hostile,pg_catalog",
            "role": "worker_role_decoy",
            "default_transaction_read_only": "on",
            "default_transaction_isolation": "serializable",
            "default_tablespace": "pg_default",
            "statement_timeout": "1ms",
            "lock_timeout": "1ms",
            "idle_in_transaction_session_timeout": "1ms",
        }
        if pg_major >= 14:
            settings["idle_session_timeout"] = "1ms"
        if pg_major >= 17:
            settings["transaction_timeout"] = "1ms"
        for name, value in settings.items():
            cluster.sql(f"ALTER ROLE {WORKER_ROLE} IN DATABASE postgres SET {name}={literal(value)};")
        restart_ready(cluster)
        instance = cluster.sql("SELECT df.start('SELECT 1');", role="df_e2e_user")
        wait_for(cluster, f"SELECT df.status({literal(instance)})='completed';")
        exercise_worker_lock_waits(cluster)
        cluster.sql(f"ALTER ROLE {WORKER_ROLE} IN DATABASE postgres RESET ALL;")
        cluster.sql(f"REVOKE worker_role_decoy FROM {WORKER_ROLE}; DROP ROLE worker_role_decoy;")
        print("PASS: worker startup options override hostile role/database defaults", flush=True)

        previous = epoch(cluster)
        mark = cluster.log.stat().st_size
        cluster.sql(f"REVOKE USAGE ON SCHEMA df FROM {WORKER_ROLE};")
        try:
            wait_for_log(cluster, "epoch sentinel unavailable", mark)
            wait_for_log(cluster, "requires USAGE on schema df", mark)
            instance = cluster.sql("SELECT df.start('SELECT 1');", role="df_e2e_user")
            require_equal(cluster.sql(f"SELECT df.status({literal(instance)})"), "pending")
        finally:
            cluster.sql(f"GRANT USAGE ON SCHEMA df TO {WORKER_ROLE};")
        cluster.wait_for_new_epoch(previous)
        wait_for(cluster, f"SELECT df.status({literal(instance)})='completed'")
        print("PASS: a lost schema grant stops dispatch until the grant is restored", flush=True)

        for fallback in (False, True):
            previous = epoch(cluster)
            if fallback:
                cluster.sql("""
                    CREATE FUNCTION public.reject_test_epoch() RETURNS trigger LANGUAGE plpgsql AS $$
                    BEGIN RAISE EXCEPTION 'test sentinel insert failure'; END $$;
                    CREATE TRIGGER reject_test_epoch BEFORE INSERT ON df._worker_epoch
                        FOR EACH ROW EXECUTE FUNCTION public.reject_test_epoch();
                """)
                cluster.stop()
                mark = cluster.log.stat().st_size
                cluster.start()
                wait_for_log(cluster, "monitoring extension OID", mark)
                cluster.sql("DROP TRIGGER reject_test_epoch ON df._worker_epoch; "
                            "DROP FUNCTION public.reject_test_epoch()")
            mark = cluster.log.stat().st_size
            cluster.sql(f"ALTER ROLE {WORKER_ROLE} NOBYPASSRLS;")
            wait_for_log(cluster, "worker identity is no longer usable", mark)
            cluster.sql(f"ALTER ROLE {WORKER_ROLE} BYPASSRLS;")
            cluster.wait_for_new_epoch(previous)
            print(f"PASS: heartbeat detects lost worker identity (OID fallback: {fallback})", flush=True)

        for setup, repair, message in (
            (f"ALTER ROLE {WORKER_ROLE} NOLOGIN;",
             f"ALTER ROLE {WORKER_ROLE} LOGIN;", "is not permitted to log in"),
            (f"ALTER ROLE {WORKER_ROLE} NOBYPASSRLS;",
             f"ALTER ROLE {WORKER_ROLE} BYPASSRLS;", "requires BYPASSRLS or SUPERUSER"),
            (f"REVOKE USAGE ON SCHEMA df FROM {WORKER_ROLE};",
             f"GRANT USAGE ON SCHEMA df TO {WORKER_ROLE};", "requires USAGE on schema df"),
            (f"REVOKE CREATE ON DATABASE postgres FROM {WORKER_ROLE};",
             f"GRANT CREATE ON DATABASE postgres TO {WORKER_ROLE};",
             "requires CREATE on the control database"),
            ("REVOKE EXECUTE ON FUNCTION df.duroxide_schema() FROM PUBLIC;",
             "GRANT EXECUTE ON FUNCTION df.duroxide_schema() TO PUBLIC;",
             "permission denied for function duroxide_schema"),
            (f"REVOKE DELETE ON df.nodes FROM {WORKER_ROLE};",
             f"GRANT DELETE ON df.nodes TO {WORKER_ROLE};", "requires DELETE on df.nodes"),
            (f"REVOKE UPDATE (status_details) ON df.nodes FROM {WORKER_ROLE};",
             f"GRANT UPDATE (status_details) ON df.nodes TO {WORKER_ROLE};",
             "requires UPDATE (status_details) on df.nodes"),
            (f"ALTER SCHEMA {cluster.schema} OWNER TO postgres;",
             f"ALTER SCHEMA {cluster.schema} OWNER TO {WORKER_ROLE};",
             "requires ownership of provider schema"),
            (f"ALTER TABLE {cluster.schema}._worker_ready OWNER TO postgres;",
             f"ALTER TABLE {cluster.schema}._worker_ready OWNER TO {WORKER_ROLE};",
             "requires ownership of provider object"),
        ):
            expect_startup_failure(cluster, setup, repair, message)
            print(f"PASS: {message}", flush=True)

        # A fresh control install must not depend on engine tables that only
        # the worker can create after the install transaction is visible.
        cluster.sql("DROP EXTENSION pg_durable CASCADE")
        cluster.sql("CREATE EXTENSION pg_durable")
        cluster.provision_worker()
        cluster.ready()
        wait_for(cluster, "SELECT EXISTS (SELECT FROM df._worker_epoch)")
        cluster.sql("SELECT df.grant_usage('df_e2e_user')")
        instance = cluster.sql("SELECT df.start('SELECT current_user AS actor')", role="df_e2e_user")
        wait_for(cluster, f"SELECT df.status({literal(instance)})='completed'")
        require_equal(cluster.sql(
            f"SELECT df.result({literal(instance)})::jsonb->'rows'->0->>'actor'"), "df_e2e_user")
        assert_worker(cluster)
        print("PASS: fresh provider and submission ledger initialized by non-superuser", flush=True)
    finally:
        cluster.stop()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--pg-config", type=Path, required=True)
    parser.add_argument("--timeout", type=int, default=60)
    args = parser.parse_args()
    if args.timeout <= 0:
        parser.error("--timeout must be positive")
    parent = PROJECT / "target/worker-role-lifecycle"
    parent.mkdir(parents=True, exist_ok=True)
    output = Path(tempfile.mkdtemp(dir=parent))
    print(f"Worker-role lifecycle evidence: {output}", flush=True)
    try:
        pg_config = args.pg_config.resolve()
        pg_major = int(run(pg_config, "--version").split()[1].split(".")[0])
        package = build(PROJECT, output / "candidate", pg_config, pg_major)
        prefix = output / "postgres"
        shutil.copytree(pg_config.parent.parent, prefix)
        install(package, prefix)
        exercise(Cluster(prefix, output, args.timeout), pg_major)
        return 0
    except (OSError, ValueError, RuntimeError, subprocess.SubprocessError) as error:
        message = getattr(error, "stderr", None) or str(error)
        (output / "error.txt").write_text(message + "\n")
        print(f"Worker-role lifecycle FAILED: {message}\nSee {output}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
