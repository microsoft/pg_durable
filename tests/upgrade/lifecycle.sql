-- Copyright (c) Microsoft Corporation.
-- Licensed under the PostgreSQL License.

CREATE ROLE upgrade_lifecycle_user LOGIN;
SELECT df.grant_usage('upgrade_lifecycle_user');

CREATE TABLE public.upgrade_lifecycle_cases (
    name text PRIMARY KEY,
    instance_id text NOT NULL UNIQUE,
    shape text NOT NULL,
    waiting boolean NOT NULL
);
-- One row per marker execution; assertions check counts and logical iteration
-- values separately from the occurrence assigned at insertion.
CREATE TABLE public.upgrade_lifecycle_marks (
    label text NOT NULL,
    path text NOT NULL,
    occurrence integer NOT NULL,
    value integer,
    executed_by text NOT NULL DEFAULT current_user,
    PRIMARY KEY (label, path, occurrence)
);
GRANT SELECT, INSERT ON public.upgrade_lifecycle_cases, public.upgrade_lifecycle_marks
    TO upgrade_lifecycle_user;

-- Records one marker row for (label, path), assigning the next occurrence for
-- that pair, and returns the supplied value. Executes only when the worker
-- reaches the corresponding SQL node, never during graph construction or replay.
CREATE FUNCTION public.upgrade_lifecycle_mark(p_label text, p_path text,
                                              p_value integer DEFAULT NULL)
RETURNS integer
LANGUAGE sql
SECURITY INVOKER
SET search_path = pg_catalog
AS $$
    INSERT INTO public.upgrade_lifecycle_marks (label, path, occurrence, value)
    SELECT p_label, p_path,
           coalesce(max(occurrence), 0) + 1, p_value
    FROM public.upgrade_lifecycle_marks
    WHERE label = p_label AND path = p_path
    RETURNING value;
$$;
GRANT EXECUTE ON FUNCTION public.upgrade_lifecycle_mark(text, text, integer)
    TO upgrade_lifecycle_user;

-- Construction-time helper: renders a marker SQL node at a structural path,
-- optionally recording an integer expression. The expression is inserted raw so
-- DSL substitution tokens (e.g. {lifecycle_seed}, $seed) survive to runtime.
CREATE FUNCTION public.upgrade_lifecycle_mark_sql(p_label text, p_path text,
                                                  p_value_expr text DEFAULT NULL)
RETURNS text LANGUAGE sql AS $$
    SELECT CASE WHEN p_value_expr IS NULL
        THEN format('SELECT public.upgrade_lifecycle_mark(%L, %L) AS value', p_label, p_path)
        ELSE format('SELECT public.upgrade_lifecycle_mark(%L, %L, %s) AS value',
                    p_label, p_path, p_value_expr)
    END;
$$;

-- Construction-time helper: renders a boolean condition SQL that compares the
-- number of recorded markers at a path against a predicate fragment.
CREATE FUNCTION public.upgrade_lifecycle_count_sql(p_label text, p_path text, p_pred text)
RETURNS text LANGUAGE sql AS $$
    SELECT format('SELECT COUNT(*) %s FROM public.upgrade_lifecycle_marks'
                  ' WHERE label = %L AND path = %L', p_pred, p_label, p_path);
$$;

-- Builds a durable graph for one behavior family and starts an instance.
--
-- Every waiting shape suspends on the 'resume' signal at a meaningful point
-- inside its structure, so resuming forces the new binary to replay the
-- pre-suspension history. The seq shape additionally captures a variable before
-- suspension and must reuse it afterward, even though the live variable changed.
CREATE FUNCTION public.upgrade_lifecycle_start(label text, shape text, waiting boolean)
RETURNS text LANGUAGE plpgsql AS $$
DECLARE
    gate text := df.wait_for_signal('resume');
    graph text;
    instance text;
    quoted_value text := $value$C:\path\O'Reilly$value$;
    quoted_check text;
BEGIN
    CASE shape
        WHEN 'seq' THEN
            -- Resolve the label at runtime as well as reusing the captured seed.
            graph := df.as(
                public.upgrade_lifecycle_mark_sql('{sys_label}', 'r.0', '{lifecycle_seed}'), 'seed');
            IF waiting THEN
                graph := df.seq(graph, gate);
            END IF;
            graph := df.seq(graph, public.upgrade_lifecycle_mark_sql(
                '{sys_label}', 'r.1', '$seed::integer + {lifecycle_increment}'));

        WHEN 'quoting' THEN
            graph := df.as(format(
                'SELECT %L::text AS value, %L::jsonb AS object_value, %L::jsonb AS array_value',
                quoted_value, jsonb_build_object('value', quoted_value)::text,
                jsonb_build_array(quoted_value)::text), 'quoted');
            quoted_check := format($check$(
                SELECT CASE WHEN quoted.value = %L
                    AND quoted.value = $quoted AND quoted.value = $quoted?
                    AND quoted.value = $quoted.value AND quoted.value = $quoted.value?
                    AND quoted.object_value::jsonb = $quoted.object_value::jsonb
                    AND quoted.array_value::jsonb = $quoted.array_value::jsonb
                    THEN 1 ELSE 0 END FROM $quoted.*
            )$check$, quoted_value);
            -- The child records backslash-bearing inputs before suspension,
            -- then must retain its quoting version across continue_as_new.
            graph := df.seq(graph, df.loop(
                df.seq(
                    public.upgrade_lifecycle_mark_sql(label, 'r.0', quoted_check),
                    df.seq(
                        df.if(public.upgrade_lifecycle_count_sql(label, 'r.0', '= 1'),
                              CASE WHEN waiting THEN gate ELSE 'SELECT 1' END, 'SELECT 1'),
                        public.upgrade_lifecycle_mark_sql(label, 'r.1', quoted_check))),
                public.upgrade_lifecycle_count_sql(label, 'r.0', '< 2')));

        WHEN 'if-then' THEN
            -- Then branch suspends mid-branch; the else branch must stay unrun.
            graph := df.if('SELECT true',
                df.seq(df.seq(public.upgrade_lifecycle_mark_sql(label, 'r.t.0'), gate),
                       public.upgrade_lifecycle_mark_sql(label, 'r.t.1')),
                public.upgrade_lifecycle_mark_sql(label, 'r.e'));

        WHEN 'if-else' THEN
            -- Else branch suspends mid-branch; the then branch must stay unrun.
            graph := df.if('SELECT false',
                public.upgrade_lifecycle_mark_sql(label, 'r.t'),
                df.seq(df.seq(public.upgrade_lifecycle_mark_sql(label, 'r.e.0'), gate),
                       public.upgrade_lifecycle_mark_sql(label, 'r.e.1')));

        WHEN 'loop' THEN
            -- Suspend during the first iteration; later iterations run on resume.
            -- The body marks r.b, waits only on the first pass, then marks the
            -- counter r.c. The condition loops while r.c has an odd count.
            graph := df.loop(
                df.seq(
                    -- Repeated compatible result labels must also work on
                    -- the next iteration after a binary-only upgrade.
                    df.seq(public.upgrade_lifecycle_mark_sql(label, 'r.b')
                        || $sql$, 1, 2, pg_notify('loop_a', 'a'), pg_notify('loop_b', 'b'),
                                  'old'::text AS title, 'new'::varchar(50) AS title$sql$,
                        df.if(public.upgrade_lifecycle_count_sql(label, 'r.c', '= 0'),
                              gate, 'SELECT 1')),
                    public.upgrade_lifecycle_mark_sql(label, 'r.c')),
                public.upgrade_lifecycle_count_sql(label, 'r.c', '% 2 <> 0'));

        WHEN 'break' THEN
            -- Control iterations independently of marker effects, so a replayed
            -- marker cannot make the break fire early and hide a lost iteration.
            graph := df.seq(df.as('SELECT 0', 'iteration'),
                df.loop(
                    df.seq(
                        df.seq(
                            df.as('SELECT $iteration::integer + 1', 'iteration'),
                            df.seq(public.upgrade_lifecycle_mark_sql(
                                       label, 'r.0', '$iteration::integer'),
                                df.if('SELECT $iteration::integer = 1', gate, 'SELECT 1'))),
                        df.if('SELECT $iteration::integer = 3', df.break(), 'SELECT 1')),
                    'SELECT true'));

        WHEN 'join' THEN
            -- One branch completes immediately; the other suspends. Resuming must
            -- not re-run the already-completed branch.
            graph := df.join(
                df.seq(df.seq(public.upgrade_lifecycle_mark_sql(label, 'r.0'), gate),
                       public.upgrade_lifecycle_mark_sql(label, 'r.1')),
                public.upgrade_lifecycle_mark_sql(label, 'r.b'));

        WHEN 'join-rebind' THEN
            -- The legacy JOIN restores the right branch's inherited 1. The
            -- SQL input using that value is already recorded at suspension.
            graph := df.seq(df.as('SELECT 1', 'cursor'),
                df.join(df.as('SELECT 2', 'cursor'), 'SELECT 0'));
            graph := df.seq(graph, public.upgrade_lifecycle_mark_sql(label, 'r.before', '$cursor'));
            graph := df.seq(df.seq(graph, gate),
                public.upgrade_lifecycle_mark_sql(label, 'r.after', '$cursor'));

        WHEN 'join-break-rebind' THEN
            -- The old break-first JOIN never merged the suspended sibling.
            graph := df.seq(df.as('SELECT 1', 'cursor'),
                df.loop(df.join(df.break(), df.seq(
                    df.as(public.upgrade_lifecycle_mark_sql(label, 'r.sibling', '2'), 'cursor'),
                    gate))));
            graph := df.seq(graph, public.upgrade_lifecycle_mark_sql(label, 'r.after', '$cursor'));

        WHEN 'root-restart' THEN
            -- Suspend in the second execution, then continue once more under
            -- the new binary. An unbound name stays literal in the SQL string.
            graph := df.loop(
                df.seq(
                    df.as(public.upgrade_lifecycle_mark_sql(label, 'r.iter',
                        $expr$CASE WHEN '$previous' = '7' THEN 99 ELSE 7 END$expr$), 'previous'),
                    df.if(public.upgrade_lifecycle_count_sql(label, 'r.iter', '= 2'),
                          gate, 'SELECT 1')),
                public.upgrade_lifecycle_count_sql(label, 'r.iter', '< 3'));

        WHEN 'race' THEN
            -- The winner suspends on the signal while the loser holds a long
            -- timer. Resuming the winner cancels the loser, which never marks.
            graph := df.race(
                df.seq(df.seq(public.upgrade_lifecycle_mark_sql(label, 'r.w'), gate),
                       public.upgrade_lifecycle_mark_sql(label, 'r.w2')),
                df.seq(df.sleep(3600), public.upgrade_lifecycle_mark_sql(label, 'r.l')));

        ELSE
            RAISE EXCEPTION 'Unknown lifecycle shape: %', shape;
    END CASE;

    instance := df.start(graph, label);
    INSERT INTO public.upgrade_lifecycle_cases VALUES (label, instance, shape, waiting);
    RETURN instance;
END $$;
