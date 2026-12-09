---
name: pg-durable-sql
description: 'Generate correct pg_durable SQL code for durable function workflows. USE WHEN: writing pg_durable DSL, creating durable functions, using df.start(), composing ~> |=> & | ?> !> @> operators, building ETL pipelines, loops, parallel joins, race conditions, conditional branching, HTTP requests, signals, cron scheduling, or variable substitution in pg_durable. DO NOT USE FOR: general PostgreSQL queries unrelated to pg_durable, Rust extension development, or duroxide internals.'
---

# pg_durable SQL Generation

Generate correct, idiomatic pg_durable durable function SQL using the `df.*` schema functions and operators.

## Critical Rules

1. **All DSL expressions are TEXT.** Operators and functions return JSON-encoded TEXT strings representing a function graph. Only `df.start()` actually executes anything.
2. **SQL strings are auto-wrapped.** Plain SQL strings like `'SELECT 1'` are automatically converted to SQL nodes — you do NOT need `df.sql()`.
3. **Single-quote escaping.** Each DSL node is itself a single-quoted SQL string, so any single quotes *inside* it must be doubled. To filter `status = 'pending'`, write the whole node as `'SELECT * FROM orders WHERE status = ''pending'''` (note the doubled quotes around `pending` and the closing `'''`).
4. **Operators are SQL-level custom operators.** They work on `TEXT` operands. Parentheses control grouping.
5. **`df.setvar()` must be called BEFORE `df.start()`.** Variables are captured at start time and are immutable during execution.
6. **Two variable syntaxes:** `{varname}` for durable function variables (from `df.setvar`), `$name` for result captures (from `|=>`). Do NOT mix them up.

## Operators — Complete Reference

| Operator | Name | What It Does | Example |
|----------|------|-------------|---------|
| `~>` | Sequence | Run left, then right | `'SELECT 1' ~> 'SELECT 2'` |
| `\|=>` | Name/Capture | Capture result as named variable | `'SELECT id FROM t' \|=> 'row_id'` |
| `&` | Join | Run both in parallel, wait for ALL | `'SELECT 1' & 'SELECT 2'` |
| `\|` | Race | Run both in parallel, FIRST wins | `'fast' \| df.sleep(30)` |
| `?>` | If-Then | Conditional then branch | `'SELECT true' ?> 'then SQL'` |
| `!>` | Else | Conditional else branch | `'cond' ?> 'then' !> 'else'` |
| `@>` | Loop | Infinite loop (prefix operator) | `@> ('body' ~> df.sleep(60))` |

### Operator Precedence and Grouping

- `~>` chains left to right: `'A' ~> 'B' ~> 'C'` means A then B then C
- `&` groups parallel branches: `'A' & 'B' & 'C'` runs all three concurrently
- `?>` and `!>` combine for if/then/else: `condition ?> then_branch !> else_branch`
- `@>` is a PREFIX operator — it goes BEFORE the loop body: `@> (body)`
- Use parentheses to nest: `('A' & 'B') ~> 'C'` means run A and B in parallel, then C

## Functions — Complete Reference

### Node Creation

```sql
-- SQL node (rarely needed — auto-wrap handles this)
df.sql(query TEXT) → TEXT

-- Sleep/pause execution
df.sleep(seconds INT) → TEXT

-- Wait for cron schedule to match
df.wait_for_schedule(cron_expr TEXT) → TEXT
-- Cron format: 'minute hour day_of_month month day_of_week'
-- Examples: '* * * * *' (every min), '0 * * * *' (hourly), '0 0 * * *' (daily midnight)

-- HTTP request (accepts TEXT URL or df.http_endpoint from df.endpoint())
df.http(
    url TEXT | df.http_endpoint,        -- Required: URL or df.endpoint('server', '/path')
    method TEXT DEFAULT 'POST',         -- GET, POST, PUT, DELETE, PATCH
    body TEXT DEFAULT NULL,             -- JSON body (supports $var substitution)
    headers JSONB DEFAULT NULL,         -- Non-secret headers only (use pg_durable_fdw for credentials)
    timeout_seconds INT DEFAULT 30      -- Timeout
) → TEXT
-- Returns JSON: {"status":200, "body":"...", "encoding":"text"|"base64", "headers":{}, "ok":true, "duration_ms":245}
-- 4xx responses are returned in the envelope (ok=false); 5xx, timeouts, and network
-- errors fail the node immediately without automatic retries.
-- In restricted HTTP mode (pg_durable.http_security = 'restricted'), destinations
-- must match pg_durable.http_allowed_domains.

-- Multipart upload (supports base64 parts, including binary body from prior df.http())
df.http_multipart(
    url TEXT | df.http_endpoint,
    method TEXT DEFAULT 'POST',
    parts JSONB DEFAULT '[]',           -- [{"name":"file","filename":"a.bin","data_b64":"..."}]
    headers JSONB DEFAULT NULL,
    timeout_seconds INT DEFAULT 30
) → TEXT

-- Typed endpoint reference & explicit secret bindings (resolved from pg_durable_fdw at request time)
df.endpoint(server TEXT, path TEXT) → df.http_endpoint
df.secret(server TEXT, key TEXT) → JSONB
df.with_http_options(fut TEXT, options JSONB) → TEXT

-- Wait for external signal
df.wait_for_signal(
    name TEXT,                          -- Signal name to wait for
    timeout_seconds INT DEFAULT NULL    -- NULL = wait forever
) → TEXT
-- Returns JSON: {"signal_name":"...", "timed_out":false, "data":{...}}
-- On timeout:   {"signal_name":"...", "timed_out":true,  "data":null}
```

### Control Flow

```sql
-- Sequence (function variant of ~>)
df.seq(a TEXT, b TEXT) → TEXT

-- Name result (function variant of |=>)
df.as(fut TEXT, name TEXT) → TEXT

-- Parallel join — wait for ALL (function variant of &)
df.join(a TEXT, b TEXT) → TEXT
df.join3(a TEXT, b TEXT, c TEXT) → TEXT

-- Race — FIRST to complete wins (function variant of |)
df.race(a TEXT, b TEXT) → TEXT

-- Conditional branch (function variant of ?> !>)
df.if(condition TEXT, then_branch TEXT, else_branch TEXT) → TEXT

-- Conditional branch on whether a NAMED result has rows (no SQL re-run).
-- result_name is a capture from |=> earlier in the graph.
df.if_rows(result_name TEXT, then_branch TEXT, else_branch TEXT) → TEXT

-- Loop — one unified signature
df.loop(
    body TEXT,
    condition TEXT DEFAULT NULL,
    continue_on_failure BOOLEAN DEFAULT false
) → TEXT
-- Experimental: continue_on_failure syntax may change in future releases.
-- NULL condition: infinite loop.
-- Non-NULL condition: do-while semantics; evaluate it after each successful body.
-- With continue_on_failure => true, a consumed body activity failure skips the
-- condition and starts the next iteration. The loop's condition and
-- orchestration/runtime failures remain fatal.

-- Break from enclosing loop
df.break() → TEXT                                    -- Exit with NULL
df.break(value TEXT) → TEXT                          -- Exit with return value
```

### Execution & Management

```sql
-- Start a durable function (this is the ONLY function that triggers execution)
df.start(
    fut TEXT,                           -- The DSL graph expression
    label TEXT DEFAULT NULL,            -- Optional friendly name
    database TEXT DEFAULT NULL,         -- Optional target database
    transaction_mode TEXT DEFAULT 'caller'  -- 'caller' | 'new'
) → TEXT                                -- Returns 8-char instance ID

-- transaction_mode selects which transaction the START runs in; it changes
-- nothing about the durable function itself.
--   'caller' (default) -- joins the caller's transaction, rolled back with it
--   'new'              -- runs in its own transaction on a separate session, so
--                         it SURVIVES a ROLLBACK of the caller's transaction
--                         (the same outcome as an Oracle autonomous transaction
--                         for asynchronously started work). The returned ID
--                         confirms launch, not completion; execution errors are
--                         observed through monitoring APIs. That session sees only
--                         committed rows, so df.setvar() values not yet
--                         committed are NOT captured. Rejected inside a
--                         workflow, and an unrecognised value raises. Avoid
--                         per-row/high-fan-out use and make effects idempotent.
df.start('INSERT INTO audit ...', 'audit', transaction_mode => 'new');

-- Cancel a running instance
df.cancel(instance_id TEXT, reason TEXT DEFAULT 'Cancelled by user') → TEXT

-- Send signal to a waiting instance
df.signal(
    instance_id TEXT,                   -- Target instance
    signal_name TEXT,                   -- Must match df.wait_for_signal() name
    signal_data TEXT DEFAULT '{}'       -- Text payload; valid JSON remains structured, other text becomes a JSON string
) → TEXT

Use a JSON object when workflow SQL expects structured fields; use plain text for simple opaque values.

-- Query status
df.status(instance_id TEXT) → TEXT      -- 'pending', 'running', 'completed', 'failed', 'cancelled' (lowercase)

-- Block caller session until terminal state (cannot be called inside a workflow)
df.await_instance(
    instance_id TEXT,
    timeout_seconds INT DEFAULT 30
) → TEXT                                -- 'completed', 'failed', or 'cancelled'
-- WARNING: Do NOT call df.await_instance() on workflows running CREATE/DROP/REINDEX
-- CONCURRENTLY or VACUUM — its open transaction snapshot blocks concurrent DDL until
-- timeout. Poll with separate df.status() calls instead.
-- Note: df.wait_for_completion() is a deprecated alias; use df.await_instance().

-- Get result
df.result(instance_id TEXT) → TEXT      -- JSON result from final node

-- Visualize graph (dry-run or live)
df.explain(input TEXT) → TEXT           -- Pass instance_id OR DSL expression
```

### Durable Function Variables

```sql
-- Set BEFORE df.start() — captured at start time, immutable during execution
df.setvar(name TEXT, value TEXT) → TEXT
df.getvar(name TEXT) → TEXT
df.unsetvar(name TEXT) → TEXT
df.clearvars() → TEXT
```

### Monitoring

```sql
-- Basic overload (0–2 args, 6 columns):
df.list_instances(status_filter TEXT DEFAULT NULL, limit_count INT DEFAULT 100)
-- Columns: instance_id, label, function_name, status, execution_count, output

-- Paginated overload (3–4 args, 9 columns — pass NULL to skip unused filters):
df.list_instances(
    status_filter TEXT,
    limit_count INT,
    label_filter TEXT,
    after_cursor TEXT DEFAULT NULL
)
-- Columns: instance_id, label, function_name, status, execution_count, output, created_at, completed_at, next_cursor

df.instance_info(instance_id TEXT)
-- Columns: instance_id, label, function_name, function_version, current_execution_id, status, output

df.instance_nodes(instance_id TEXT)
-- Columns: node_id, node_type, query, result_name, left_node, right_node, status, result, status_details, inferred_status, inferred_status_from_ancestor_id, updated_at
-- inferred_status reinterprets status with a derived 'skipped' (untaken if/then/race branch) and loop re-entry as 'pending'

df.instance_executions(instance_id TEXT, limit_count INT DEFAULT 5)
-- Columns: execution_id, status, event_count, duration_ms, output

df.metrics()
-- Columns: total_instances, running_instances, completed_instances, failed_instances, total_executions, total_events
```

## Variable Substitution

There are TWO separate variable systems. Do not confuse them.

### 1. Result Variables: `$name` (from `|=>`)

Capture a step's result and use it later in the same workflow:

```sql
SELECT df.start(
    'SELECT id FROM users WHERE active LIMIT 1' |=> 'user_id'
    ~> 'UPDATE users SET last_seen = now() WHERE id = $user_id'
);
```

- Set by: `|=>` operator or `df.as()` function
- Syntax in SQL: `$name`
- Scope: Within the running durable function instance
- Values: Auto-quoted strings, JSON objects accessible with `$var::jsonb`

### 2. Durable Function Variables: `{name}` (from `df.setvar()`)

Pre-configured **non-secret** configuration values captured when `df.start()` is called:

```sql
SELECT df.setvar('api_base', 'https://api.example.com');
SELECT df.setvar('page_size', '50');

SELECT df.start(
    df.http('{api_base}/items?limit={page_size}', 'GET')
);
```

- Set by: `df.setvar()` BEFORE `df.start()`
- Syntax in SQL: `{name}` (raw text substitution — never use for untrusted input)
- Captured: Snapshot taken at `df.start()` time
- Immutable: Cannot be changed during execution
- **Never store API keys, tokens, or secrets in `df.setvar()` or inline `df.http()` headers** — both persist plaintext credentials into `df.vars` / `df.nodes` and durable execution history. Use `pg_durable_fdw` instead (below).

### 3. System Variables: `{sys_*}`

Automatically available during execution:

- `{sys_instance_id}` — Current instance ID (8-char hex)
- `{sys_label}` — Instance label (if provided to `df.start()`)

## HTTP Authentication & Secrets (`pg_durable_fdw`)

Store HTTP credentials in PostgreSQL foreign server user mappings using `pg_durable_fdw` so secrets are resolved at request time and never written to `df.nodes` or durable execution history:

```sql
-- Non-owners need: GRANT USAGE ON FOREIGN DATA WRAPPER pg_durable_fdw TO <role>;
CREATE SERVER partner_api
    FOREIGN DATA WRAPPER pg_durable_fdw
    OPTIONS (
        base_url 'https://api.example.com',
        auth_scheme 'bearer'             -- also: 'header', 'query', 'none'
    );

CREATE USER MAPPING FOR CURRENT_USER SERVER partner_api
    OPTIONS (token '<credential>');

-- Call using df.endpoint() — no credentials in the workflow graph or history
SELECT df.start(
    df.http(df.endpoint('partner_api', '/v1/data'), 'GET')
);
```

For explicit header/query/form secret bindings (e.g., `api-key` headers on raw URLs or endpoints), store `"secret.<key>"` options on the user mapping and bind via `df.with_http_options()` + `df.secret('server', 'key')`:

```sql
SELECT df.start(
    df.with_http_options(
        df.http('https://api.example.com/v1/items', 'GET'),
        jsonb_build_object('secret_bindings', jsonb_build_object(
            'headers', jsonb_build_object('X-Api-Key', df.secret('partner_api', 'api_key'))
        ))
    )
);
```

- Calling **Entra ID-only (`disableLocalAuth = true`) Azure endpoints** before native `managed-identity` ships: use `auth_scheme 'bearer'` with a short-lived Entra access token rotated via `ALTER USER MAPPING ... OPTIONS (SET token '...')`. Note the ~1-hour TTL and that `restricted` mode blocks IMDS/`login.microsoftonline.com` from inside workflows.
- User mappings remain plaintext in PostgreSQL catalogs, WAL, and backups; prefer short-lived, narrowly scoped credentials.

## Condition Evaluation (Truthiness)

Used by: `?>`, `!>`, `df.if()`, and the optional condition in `df.loop()`

The first column of the first row is evaluated:

| Type | Truthy | Falsy |
|------|--------|-------|
| Boolean | `true`, `t` | `false`, `f` |
| Number | Any non-zero | `0`, `0.0` |
| String | `'true'`, `'t'`, `'yes'`, non-zero numeric strings, and any other non-empty string (e.g. `'hello'`) | `'false'`, `'f'`, `'no'`, `'0'`, `''` (empty/whitespace) |
| Array | Non-empty `[1,2]` | Empty `[]` |
| Object | Non-empty `{"a":1}` | Empty `{}` |
| NULL | — | Always falsy |

**Best practice:** Use explicit boolean expressions:

```sql
-- Good: explicit boolean
'SELECT COUNT(*) > 0 FROM pending_tasks'
'SELECT EXISTS(SELECT 1 FROM orders WHERE status = ''pending'')'

-- Works but unclear: numeric truthiness
'SELECT COUNT(*) FROM pending_tasks'
```

## Common Patterns

### Sequential ETL Pipeline

```sql
SELECT df.start(
    'DELETE FROM target WHERE loaded_at < now() - interval ''7 days'''
    ~> 'UPDATE staging SET processed_at = now() WHERE processed_at IS NULL'
    ~> 'INSERT INTO target (data) SELECT data FROM staging WHERE processed_at IS NOT NULL',
    'etl-pipeline'
);
```

### Variable Capture and Reuse

```sql
SELECT df.start(
    'SELECT id FROM orders WHERE status = ''pending'' LIMIT 1' |=> 'order_id'
    ~> 'UPDATE orders SET status = ''processing'' WHERE id = $order_id'
    ~> df.sleep(2)
    ~> 'UPDATE orders SET status = ''completed'' WHERE id = $order_id',
    'process-order'
);
```

### Parallel Fan-Out / Fan-In

```sql
-- Using & operator
SELECT df.start(
    ('SELECT COUNT(*) FROM users' & 'SELECT COUNT(*) FROM orders')
    ~> 'INSERT INTO logs (msg) VALUES (''Counts collected'')',
    'parallel-counts'
);

-- Using df.join3() function
SELECT df.start(
    df.join3(
        'SELECT COUNT(*) FROM users',
        'SELECT COUNT(*) FROM orders',
        'SELECT COUNT(*) FROM products'
    ),
    'three-way-count'
);
```

### Race with Timeout

```sql
SELECT df.start(
    df.race(
        'SELECT slow_query()',
        df.sleep(30) ~> 'SELECT ''timeout'' AS result'
    ),
    'query-with-timeout'
);
```

### Conditional Branching

```sql
-- Using operators
SELECT df.start(
    'SELECT COUNT(*) > 10 FROM task_queue WHERE status = ''pending'''
        ?> 'INSERT INTO logs (msg) VALUES (''High load!'')'
        !> 'INSERT INTO logs (msg) VALUES (''Normal load'')',
    'load-check'
);

-- Using df.if() function
SELECT df.start(
    df.if(
        'SELECT EXISTS(SELECT 1 FROM orders WHERE status = ''pending'')',
        'UPDATE orders SET status = ''processing'' WHERE status = ''pending''',
        'INSERT INTO logs (msg) VALUES (''Nothing to process'')'
    ),
    'conditional-processing'
);
```

### Infinite Loop with Sleep

```sql
SELECT df.start(
    @> (
        'INSERT INTO heartbeats (ts) VALUES (now())'
        ~> df.sleep(30)
    ),
    'heartbeat'
);

-- Cancel with: SELECT df.cancel('instance_id', 'Stopping heartbeat');
```

### Loop with Break

```sql
SELECT df.start(
    df.loop(
        'UPDATE counter SET val = val + 1'
        ~> df.if(
            'SELECT val >= 10 FROM counter',
            df.break('{"done": true}'),
            'SELECT ''continuing'''
        )
    ),
    'counted-loop'
);
```

### Conditional Loop with Failure Continuation

```sql
SELECT df.start(
    df.loop(
        'SELECT process_next_item()',
        'SELECT EXISTS (
            SELECT 1 FROM work_queue WHERE status = ''pending''
        )',
        continue_on_failure => true
    ),
    'resilient-worker'
);
```

This is a do-while loop: after a successful body execution, the condition is
evaluated and the loop continues while it is truthy. After a consumed body
activity failure, the condition is skipped and the body starts again.
Errors returned by body SQL, HTTP, and multipart activities are consumable.
Condition and orchestration/runtime failures remain fatal.

### Cron Scheduled Job

```sql
SELECT df.start(
    @> (
        'DELETE FROM logs WHERE created_at < now() - interval ''30 days'''
        ~> df.wait_for_schedule('0 0 * * *')  -- Daily at midnight
    ),
    'daily-cleanup'
);
```

### HTTP Request with Variable Substitution

```sql
SELECT df.setvar('webhook_url', 'https://hooks.example.com/notify');

SELECT df.start(
    'SELECT id, status FROM orders WHERE id = 1' |=> 'order'
    ~> df.http(
        '{webhook_url}',
        'POST',
        '{"order": $order}'
    ),
    'order-webhook'
);
```

### Signal-Based Approval Workflow

```sql
SELECT df.start(
    'INSERT INTO logs (msg) VALUES (''Requesting approval'')'
    ~> df.wait_for_signal('approval', 3600) |=> 'decision'
    ~> df.if(
        'SELECT NOT ($decision::jsonb->>''timed_out'')::boolean AND ($decision::jsonb->''data''->>''approved'')::boolean',
        'UPDATE orders SET status = ''approved''',
        'UPDATE orders SET status = ''rejected'''
    ),
    'approval-flow'
);

-- From another session: SELECT df.signal('inst_id', 'approval', '{"approved": true}');
```

### Multi-Database Execution

```sql
-- Run in a different database on the same cluster
SELECT df.start(
    'INSERT INTO reports (date, total) SELECT now(), count(*) FROM events',
    'analytics-report',
    'analytics'    -- target database name
);

-- Or with named parameter
SELECT df.start('SELECT 1', database => 'other_db');
```

## Common Mistakes to Avoid

1. **Forgetting to double single quotes inside SQL strings:**
   ```sql
   -- WRONG: breaks SQL parsing
   'SELECT ''pending'''   -- This is correct for the string 'pending'
   'SELECT 'pending''     -- WRONG: unbalanced quotes
   ```

2. **Using `{var}` when you mean `$var` (or vice versa):**
   ```sql
   -- {var} = durable function variable from df.setvar()
   -- $var  = result capture from |=>
   ```

3. **Calling `df.setvar()` inside a running workflow:**
   ```sql
   -- WRONG: will error at runtime
   SELECT df.start('SELECT 1' ~> df.sql('SELECT df.setvar(''x'', ''y'')'));

   -- CORRECT: set before starting
   SELECT df.setvar('x', 'y');
   SELECT df.start('SELECT {x}');
   ```

4. **Forgetting `@>` is a PREFIX operator:**
   ```sql
   -- WRONG: @> goes BEFORE the body
   'body' @> df.sleep(60)

   -- CORRECT
   @> ('body' ~> df.sleep(60))
   ```

5. **Not wrapping parallel branches in parentheses before sequencing:**
   ```sql
   -- WRONG: ambiguous
   'A' & 'B' ~> 'C'

   -- CORRECT: explicit grouping
   ('A' & 'B') ~> 'C'
   ```

6. **Using `df.start()` inside a DSL expression:**
   ```sql
   -- WRONG: df.start() is not a DSL node
   'SELECT 1' ~> df.start('SELECT 2')

   -- CORRECT: df.start() wraps the entire expression
   SELECT df.start('SELECT 1' ~> 'SELECT 2');
   ```

7. **Expecting `df.start()` to block until completion:**
   ```sql
   -- df.start() returns IMMEDIATELY with an instance ID
   -- Use df.status() or df.await_instance() to check progress
   SELECT df.start('long running query');  -- Returns instantly
   ```

8. **Putting API keys or tokens in `df.setvar()` or inline `df.http()` headers:**
   ```sql
   -- WRONG: persists plaintext secrets in df.vars / df.nodes / durable history
   SELECT df.setvar('api_key', 'secret123');
   SELECT df.start(df.http('https://api.example.com/data', 'GET', NULL, '{"Authorization": "Bearer {api_key}"}'::jsonb));

   -- CORRECT: use pg_durable_fdw with df.endpoint() or df.secret()
   SELECT df.start(df.http(df.endpoint('partner_api', '/data'), 'GET'));
   ```

9. **Calling `df.await_instance()` on workflows with `CONCURRENTLY` DDL or `VACUUM`:**
   ```sql
   -- WRONG: holds an open transaction snapshot that blocks CREATE/DROP/REINDEX CONCURRENTLY
   SELECT df.start('CREATE INDEX CONCURRENTLY idx_x ON t (c)') AS id;
   SELECT df.await_instance('<id>');

   -- CORRECT: poll with separate short df.status() calls instead
   SELECT df.status('<id>');
   ```

10. **Reading signal fields at the top level instead of under `->'data'`:**
    ```sql
    -- WRONG: df.wait_for_signal() wraps payloads in {"signal_name", "timed_out", "data"}
    'SELECT ($decision::jsonb->>''approved'')::boolean'

    -- CORRECT: check timed_out and read from ->'data'
    'SELECT NOT ($decision::jsonb->>''timed_out'')::boolean AND ($decision::jsonb->''data''->>''approved'')::boolean'
    ```
