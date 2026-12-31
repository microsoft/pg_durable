# pg_durable User Guide

**Durable SQL Functions for PostgreSQL**

pg_durable is a PostgreSQL extension for durable SQL workflows. Define steps in SQL, and the extension schedules them and records their progress in PostgreSQL.

---

## Table of Contents

1. [Overview](#overview)
2. [Getting Started](#getting-started)
3. [Core Concepts](#core-concepts)
4. [DSL Reference](#dsl-reference)
5. [Condition Evaluation](#condition-evaluation)
6. [Function Examples](#function-examples)
7. [HTTP Requests](#http-requests)
8. [Multipart Uploads](#multipart-uploads)
9. [Durable Function Variables](#durable-function-variables)
10. [Loops & Cron Jobs](#loops--cron-jobs)
11. [Signals](#signals)
12. [Multi-Database Support](#multi-database-support)
13. [Visualizing Functions](#visualizing-functions)
14. [Monitoring](#monitoring)
15. [User Isolation & Privileges](#user-isolation--privileges)
16. [Connection Host](#connection-host)
17. [HTTP Security](#http-security)
18. [HTTP Allowed Domains](#http-allowed-domains)
19. [Instance Limits](#instance-limits)
20. [Connection Limits](#connection-limits)
21. [Backup and Restore](#backup-and-restore)
22. [Troubleshooting](#troubleshooting)
23. [Quick Reference Card](#quick-reference-card)
24. [Appendix: Test Data Setup](#appendix-test-data-setup)

---

## Overview

### What is pg_durable?

pg_durable enables you to define and execute **durable SQL functions** entirely within PostgreSQL. Unlike traditional job queues or external workflow engines, pg_durable:

- **Lives in your database** - No external services to manage
- **Uses SQL syntax** - Define functions with familiar SQL operators
- **Is fault-tolerant** - Functions survive crashes and restarts
- **Supports scheduling** - Built-in cron-style scheduling for recurring jobs
- **Provides visibility** - Monitor function status directly via SQL queries

### Key Features

| Feature | Description |
|---------|-------------|
| **SQL DSL** | Define functions using plain SQL strings with intuitive operators |
| **Sequential Execution** | Chain steps with `~>` operator |
| **Parallel Execution** | Run steps concurrently with `&` operator or `df.join()` |
| **Race Execution** | First to complete wins with `\|` operator or `df.race()` |
| **Conditional Logic** | Branch with `?>` `!>` operators or `df.if()` |
| **Timers & Delays** | Sleep with `df.sleep()` |
| **Cron Scheduling** | Schedule with `df.wait_for_schedule()` |
| **Eternal Loops** | Create forever-running jobs with `@>` operator or `df.loop()` |
| **Signals** | Wait for external events with `df.wait_for_signal()` |
| **Variable Substitution** | Pass results between steps using `$name` |
| **Labels** | Tag functions with friendly names |
| **Visualization** | Preview function structure with `df.explain()` |
| **Monitoring** | Query function status, history, and metrics |

---

## Getting Started

### Prerequisites

pg_durable requires:
1. **An installed extension**: a Debian package, the Docker image, a source
   build, or `pgxn install pg_durable`. See
   [Packages](https://github.com/microsoft/pg_durable#packages) for the
   available channels and their prerequisites.
2. **PostgreSQL configuration**: Add `pg_durable` to `shared_preload_libraries` in `postgresql.conf`
3. **Server restart**: Required after modifying `shared_preload_libraries`
4. **Extension creation**: Install first in the control database named by
    `pg_durable.database` (default `postgres`), then in any satellite databases

### Enable the Extension

Connect to the control database first:

```sql
CREATE EXTENSION pg_durable;

-- Grant usage to application roles (superuser or delegated admin)
SELECT df.grant_usage('app_role');
```

After control `CREATE EXTENSION` commits, the background worker initializes the
engine asynchronously (normally within a few seconds). Operations needing the
engine report that it is not yet initialized until readiness is published. Once
control is ready, run `CREATE EXTENSION pg_durable` and local usage grants in each
satellite. Satellite installation checks control compatibility/readiness over SQLx
and fails if control is unavailable. See [Multi-Database Support](#multi-database-support).

> **Important:** Preloading alone does not create provider objects or execute
> workflows. Worker initialization and management/polling connections may still
> consume resources while waiting for explicit control installation.

### Your First Durable Function

```sql
-- Execute a simple SQL query as a durable function
SELECT df.start('SELECT ''Hello, durable world!''');
-- Returns: a1b2c3d4 (8-character instance ID)
```

### Check the Result

```sql
-- List all functions
SELECT * FROM df.list_instances();

-- Get result of a specific instance
SELECT df.result('a1b2c3d4');
```

---

> 💡 **Want to run the examples?** The examples in this guide use a `playground` schema with sample data. See the [Appendix: Test Data Setup](#appendix-test-data-setup) to install it.

---

## Core Concepts

### Function Lifecycle

```
┌─────────────┐     ┌─────────────┐     ┌─────────────┐
│   Define    │ ──► │   Start     │ ──► │  Running    │
│  (DSL)      │     │  (returns   │     │  (bg work)  │
│             │     │   inst_id)  │     │             │
└─────────────┘     └─────────────┘     └──────┬──────┘
                                               │
                         ┌─────────────────────┼─────────────────────┐
                         ▼                     ▼                     ▼
                  ┌─────────────┐       ┌─────────────┐       ┌─────────────┐
                  │  Completed  │       │   Failed    │       │  Cancelled  │
                  └─────────────┘       └─────────────┘       └─────────────┘
```

### Instance IDs

Every durable function gets an 8-character hex ID (e.g., `a1b2c3d4`), unique within
its local installation. Use it in the database where the function was started to:
- Check status: `SELECT df.status('a1b2c3d4')`
- Get result: `SELECT df.result('a1b2c3d4')`
- Cancel: `SELECT df.cancel('a1b2c3d4')`

### Durability

After a restart, pg_durable reuses step results recorded in the workflow's
history. SQL and HTTP steps have **at-least-once delivery**. A SQL statement
can commit, or an HTTP service can accept a request, before the worker records
the result. If the worker stops in between, the whole step can run again.
Two attempts can even overlap.

Once a SQL or HTTP failure is recorded, pg_durable does **not**
automatically retry the step. If you want another attempt after a failure,
specify that in your workflow.

#### Make side effects idempotent

Give each logical operation a key that stays the same across attempts. For
example, to log one event per workflow, pair `{sys_instance_id}` with a
constant identifying the step. Let PostgreSQL enforce uniqueness in the
same statement that writes the event:

```sql
CREATE TABLE public.workflow_events (
    instance_id text NOT NULL,
    event text NOT NULL,
    UNIQUE (instance_id, event)
);

SELECT df.start(
    'INSERT INTO public.workflow_events (instance_id, event)
     VALUES (''{sys_instance_id}'', ''started'')
     ON CONFLICT (instance_id, event) DO NOTHING'
);
```

Don't check for an existing row and then insert it: two attempts can both
see no row. For a loop, include a stable item key if each item needs its own
event. Use a business key instead of an instance ID to deduplicate across
workflow starts or after instance history expires. A step that calls
`df.start()` can itself start more than one workflow.

### Graph Construction

DSL functions build graph structures **in memory** without touching the database. Only when you call `df.start()` are the nodes written to the database:

```sql
-- This creates a JSON string representing the graph.
SELECT 'SELECT 1' ~> 'SELECT 2';
-- Returns: {"node_type":"THEN","left_node":{"node_type":"SQL","query":"SELECT 1"},"right_node":{"node_type":"SQL","query":"SELECT 2"}}

-- Only df.start() writes to the database
SELECT df.start('SELECT 1' ~> 'SELECT 2');
```

### Transaction Semantics

`df.start()` queues a workflow and returns its local ID. The engine registers
the instance on first dispatch, not at submission. Use `df.status(id)` to
check the local row even if the worker hasn't picked up the start yet.

By default `df.start()` participates in the **caller's transaction**: the
instance and its graph are written via the caller's session, so if the caller's
transaction rolls back, the durable function is rolled back with it and never
runs.

The `transaction_mode` argument selects which transaction the *start itself*
runs in. It changes nothing about the durable function that gets started:

| `transaction_mode` | Behaviour |
|---|---|
| `'caller'` (default) | Joins the caller's transaction; a `ROLLBACK` discards the durable function. |
| `'new'` | Runs in its own transaction on a separate session; **survives a rollback of the caller's transaction**. |

The caller transaction may remain open for an arbitrary amount of time after
`df.start()` returns. The worker follows that transaction's outcome without
holding an execution connection: it begins the workflow after commit and
terminates the engine record without executing SQL after rollback. Rolling back
only the savepoint that contains `df.start()` is also treated as a rollback even
if the enclosing transaction later commits. A conflicting lock on `df.instances`
or `df.nodes` can delay graph loading after commit. The worker waits for the
lock without using up its retries for transient database failures.

`'new'` provides the same rollback-survival outcome as Oracle autonomous
transactions and `REQUIRES_NEW` propagation for **asynchronously started work**.
It is not a synchronous autonomous routine: only the durable launch has
committed when `df.start()` returns. The workflow can still fail later, and
those errors are observed through `df.status()`, `df.result()`, and the
monitoring APIs rather than propagating through the original call.

Use it when the launch itself must survive a caller rollback and asynchronous
completion is acceptable. Do not use it for business invariants, per-row
trigger logging, or work that must complete before the caller can continue.

```sql
BEGIN;
    INSERT INTO employees (id, name) VALUES (999, 'Test User');

    -- Persists even though the surrounding transaction rolls back below.
    SELECT df.start(
        'INSERT INTO audit_log (message) VALUES (''Inserted employee 999'')',
        'audit',
        transaction_mode => 'new'
    );

    ROLLBACK;  -- employees insert is undone; the audit_log entry remains
```

An unrecognised `transaction_mode` raises an error rather than falling back to
the default, so a typo cannot silently produce a start that does not survive the
rollback you expected it to.

Under `'new'` the start runs under the calling role's identity and privileges,
just as `'caller'` does. The loopback session connects to the caller's database,
even when `database` names a different SQL target. Consequences of the separate session:

- **Variables are the committed snapshot.** The captured `df.vars` snapshot
  contains only *committed* variables. A `df.setvar()` issued earlier in the
  caller's still-open transaction is invisible to it. Commit variables before
  calling, or pass values inline.
- **The caller's snapshot matters too.** In `REPEATABLE READ` or `SERIALIZABLE`,
  the caller can receive the ID but cannot see the new instance in its current
  transaction. End that transaction before checking status or sending a signal.
- **It costs an extra backend.** Each call opens (and closes) a PostgreSQL
  connection, so it counts against `max_connections`. pg_durable caps these
    extra loopback sessions **per database** using advisory admission locks and
  `pg_durable.max_new_transaction_starts` (default `2`); additional callers
  wait up to `pg_durable.new_transaction_start_timeout` seconds (default `5`)
  before failing without opening a second backend. Prefer the default on hot
  paths where transactional roll-up is acceptable. Avoid row triggers and other
  high-fan-out call sites unless you have explicitly validated the workload
  against that cap.
- **It is bounded, not unbounded.** The statement runs with a 30 s
  `lock_timeout`/`statement_timeout`. Without that bound, a caller holding a
  conflicting lock on a `df` table would wait forever — the separate session
  would block on the lock while the caller blocks on the socket, a cycle
  PostgreSQL's deadlock detector cannot see.
- **A returned ID confirms launch, not completion.** Keep the instance ID and
    monitor the workflow when delivery matters. Design the target operation to be
    idempotent because a connection failure can make the launch outcome uncertain.

`transaction_mode => 'new'` is rejected inside a workflow. A `df.sql()` node is
executed as a single statement on an autocommit connection, so a plain
`df.start()` there is already independent of any caller transaction; `'new'`
would buy nothing and consume an extra backend.

### Waiting for Completion

Call `df.await_instance()` in a separate `READ COMMITTED` transaction after
the start commits. With the default `'caller'` mode, the worker cannot run
the workflow until you commit. Waiting in the same transaction will time out,
and the error can roll back the start.

In `REPEATABLE READ` or `SERIALIZABLE`, polling cannot see a status change
committed after the transaction's snapshot. The wait can return a terminal
status already visible in that snapshot, but it cannot observe a later one.

---

## DSL Reference

### Auto-Wrap SQL

Plain SQL strings are automatically wrapped - no need for explicit `df.sql()` calls:

```sql
-- These are equivalent:
'SELECT 1' ~> 'SELECT 2'
df.sql('SELECT 1') ~> df.sql('SELECT 2')
```

### Functions

| Function | Description | Example |
|----------|-------------|---------|
| `df.sleep(seconds)` | Pause for 0 to 2,147,483,647 seconds | `df.sleep(60)` |
| `df.wait_for_schedule(cron)` | Wait until cron matches | `df.wait_for_schedule('0 * * * *')` |
| `df.http(url, method, body, headers, timeout)` | Make HTTP request | `df.http('https://api.example.com', 'POST', '{"key": "value"}')` |
| `df.endpoint(server, path)` | Reference an endpoint destination | `df.http(df.endpoint('partner_api', '/v1/items'), 'GET')` |
| `df.join(a, b)` | Execute in parallel, wait for all | `df.join('SELECT 1', 'SELECT 2')` |
| `df.join3(a, b, c)` | Three in parallel | `df.join3(a, b, c)` |
| `df.race(a, b)` | Execute in parallel, first wins | `df.race(fast_query, slow_query)` |
| `df.if(cond, then, else)` | Conditional branch | `df.if('SELECT true', a, b)` |
| `df.loop(body, condition DEFAULT NULL, continue_on_failure DEFAULT false)` | Repeat forever or while a condition is true, optionally continuing after body activity failures | `df.loop(body, 'SELECT count(*) > 0 FROM q', continue_on_failure => true)` |
| `df.break()` | Exit enclosing loop | `df.break()` |
| `df.break(value)` | Exit loop with **literal** return value (not auto-wrapped as SQL) | `df.break('{"done": true}')` |
| `df.start(func, label, database)` | Start function (optionally in another database) | `df.start('SELECT 1', 'job')` |
| `df.start(func, label, database, transaction_mode)` | Start function in its own transaction when `transaction_mode => 'new'` (survives caller rollback) | `df.start('INSERT INTO audit ...', 'audit', transaction_mode => 'new')` |
| `df.cancel(id, reason)` | Cancel function | `df.cancel('a1b2c3d4', 'Done')` |
| `df.status(id)` | Get status by instance_id (not label) | `df.status('a1b2c3d4')` |
| `df.result(id)` | Get result by instance_id (not label) | `df.result('a1b2c3d4')` |
| `df.explain(input)` | Visualize graph | `df.explain('a1b2c3d4')` |
| `df.setvar(name, value)` | Set durable function variable | `df.setvar('api_url', 'https://...')` |
| `df.getvar(name)` | Get durable function variable | `df.getvar('api_url')` |
| `df.unsetvar(name)` | Remove durable function variable | `df.unsetvar('api_url')` |
| `df.clearvars()` | Clear all durable function variables | `df.clearvars()` |
| `df.wait_for_signal(name)` | Wait for external signal | `df.wait_for_signal('approval')` |
| `df.wait_for_signal(name, timeout)` | Wait with timeout (seconds) | `df.wait_for_signal('approval', 3600)` |
| `df.signal(id, name, data)` | Send signal to instance | `df.signal('a1b2', 'go', '{}')` |
| `df.await_instance(id)` | [Wait for a terminal status](#waiting-for-completion) after commit (default 30s timeout) | `df.await_instance('a1b2c3d4')` |
| `df.await_instance(id, timeout)` | [Wait after commit](#waiting-for-completion) with an explicit timeout in seconds | `df.await_instance('a1b2c3d4', 60)` |

### Operators

| Operator | Name | Description | Example |
|----------|------|-------------|---------|
| `~>` | Sequence | Run left, then right | `'SELECT 1' ~> 'SELECT 2'` |
| `\|=>` | Name | Name result for later use | `'SELECT 1' \|=> 'myvar'` |
| `&` | Join | Run in parallel, wait for all | `'SELECT 1' & 'SELECT 2'` |
| `\|` | Race | Run in parallel, first wins | `fast_query \| slow_query` |
| `?>` | If-Then | Conditional then branch | `cond ?> then_branch` |
| `!>` | Else | Conditional else branch | `cond ?> then !> else` |
| `@>` | Loop | Repeat forever (prefix) | `@> body` |

### Operator Examples

```sql
-- Join: run both in parallel, wait for all
SELECT df.start('SELECT 1' & 'SELECT 2');

-- Race: run both, first to complete wins
SELECT df.start(
    'SELECT quick_result()' | df.sleep(30)  -- timeout after 30s
);

-- If-then-else with operators
SELECT df.start(
    'SELECT count(*) > 10 FROM orders' 
        ?> 'SELECT ''high volume'''
        !> 'SELECT ''low volume'''
);

-- Loop with operator (prefix)
SELECT df.start(
    @> ('INSERT INTO heartbeats (ts) VALUES (now())' ~> df.sleep(60)),
    'heartbeat-job'
);
```

### Graph Depth

A workflow graph can contain at most 256 nested composition levels. `df.start()` and
`df.explain()` reject deeper graphs with a maximum-nesting-depth error. Split a larger workflow
into smaller sub-workflows when it would exceed this limit.

### Variable Substitution

Use `$name` to reference named results in subsequent steps:

```sql
SELECT df.start(
    'SELECT 100 as amount' |=> 'total'        -- save result as $total
    ~> 'SELECT $total * 2 as doubled'         -- use $total in next step
);
```

Each JOIN branch starts with the same named results. Only branches that
assign a name can update it. If several do, the last assignment in branch
order wins, regardless of completion order. Explicitly assigning the original
value counts as an assignment; merely inheriting it does not. If a branch
calls `df.break()`, results from other successful branches are still
available after the loop.

#### Dot-Notation (`$name.column`)

Access specific columns by name instead of just the first column:

```sql
SELECT df.start(
    $$SELECT 42 AS id, 'Alice' AS name$$ |=> 'user'
    ~> $$SELECT $user.id AS id, $user.name AS name$$  -- access specific columns
);
```

#### Null-Safe Accessor (`$name?`, `$name.column?`)

By default, referencing a result with no rows or a NULL value **fails** the instance with a clear error. Use the `?` suffix to substitute `NULL` instead:

```sql
SELECT df.start(
    $$SELECT NULL::text AS val$$ |=> 'x'
    ~> $$SELECT COALESCE($x.val?, 'fallback')$$   -- NULL → 'fallback'
);
```

| Pattern | No rows | NULL value |
|---------|---------|------------|
| `$name` | **Fails** | **Fails** |
| `$name.col` | **Fails** | **Fails** |
| `$name?` | → `NULL` | → `NULL` |
| `$name.col?` | → `NULL` | → `NULL` |

#### Row-Set Expansion (`$name.*`)

Expand a multi-row result into an inline `VALUES` subquery:

```sql
SELECT df.start(
    $$SELECT id, name FROM users WHERE active$$ |=> 'batch'
    ~> $$SELECT count(*) FROM $batch.*$$                   -- FROM expansion
);
```

This is useful for passing row sets between steps. The expansion generates SQL like `(VALUES (1,'Alice'), (2,'Bob')) AS batch(id, name)`.

### Result Format

When a SQL node completes, its result is stored as a JSON object with this shape:

```json
{
  "rows": [
    {"column1": "value1", "column2": 42},
    {"column1": "value2", "column2": 99}
  ],
  "row_count": 2
}
```

| Field | Type | Description |
|-------|------|-------------|
| `rows` | Array of objects | Each element is one row; keys are column names |
| `row_count` | Integer | Number of rows returned |

When accessing results via `df.result(id)`, you get this JSON text. Use PostgreSQL's JSON operators to extract values:

```sql
-- Get the result
SELECT df.result('a1b2c3d4');
-- Returns: '{"rows":[{"answer":42}],"row_count":1}'

-- Extract a specific value
SELECT df.result('a1b2c3d4')::jsonb->'rows'->0->>'answer';
-- Returns: '42'
```

**Special cases:**
- A SQL query returning no rows produces: `{"rows": [], "row_count": 0}`
- `numeric` results are strings, including `NaN`, `Infinity` and `-Infinity`.
  Infinite `date`, `timestamp` and `timestamptz` values are the strings
  `infinity` and `-infinity`. Non-finite floating-point values remain JSON `null`.
- `df.sleep()` returns a top-level JSON object like `{"slept": true, "seconds": 60}`
- `df.wait_for_schedule()` returns a top-level JSON object: `{"scheduled": true}`
- `df.http()` and `df.http_multipart()` return a top-level JSON object with `status`, `body`, `encoding`, `headers`, `ok`, and `duration_ms` fields
- `df.break('value')` stores the literal value as the loop result (not wrapped in `rows`)

SQL steps check result column types and labels before executing the statement,
even if it would return no rows. If columns share a label, pg_durable decodes
only the last value. The label keeps its first position, so a bare `$name`
still reads the first label. The types must match, except that `text`,
`varchar`, `char(n)` and `name` can be mixed, as can `json` and `jsonb`.
Give each column a distinct alias in `SELECT` or `RETURNING` to keep all
values. Cast unsupported types to a supported type such as `text`. An error
reading a particular value can still occur after the statement has committed.

PostgreSQL `json` accepts `\u0000` in a key or string, but `jsonb` cannot
store that character. The SQL step still succeeds and its writes stand.
The worker logs a warning and leaves the node's stored `result` as SQL
`NULL`, not a zero-row result. This also applies to other nodes such as
`df.break()`. Return the `json` column as `text` to preserve its escapes.

If a later step substitutes a literal U+0000 into SQL, that step fails before
its statement runs. Look for `U+0000` in the failed node's `result` using
`df.instance_nodes()`.

### Cron Expression Format

```
┌───────────── minute (0-59)
│ ┌───────────── hour (0-23)
│ │ ┌───────────── day of month (1-31)
│ │ │ ┌───────────── month (1-12)
│ │ │ │ ┌───────────── day of week (0-6, Sun=0)
│ │ │ │ │
* * * * *
```

| Expression | Description |
|------------|-------------|
| `* * * * *` | Every minute |
| `*/5 * * * *` | Every 5 minutes |
| `0 * * * *` | Every hour (at :00) |
| `0 0 * * *` | Daily at midnight |
| `0 9 * * 1-5` | Weekdays at 9am |
| `0 0 1 * *` | First of each month |

---

## Condition Evaluation

When using conditional operators (`?>`, `!>`), `df.if()`, or loop conditions (`df.loop(body, condition)`), pg_durable needs to interpret SQL results as boolean values. This section explains how arbitrary data types are evaluated for truthiness.

### How SQL Results Are Evaluated

When a condition SQL query executes, pg_durable:

1. **Extracts the first column of the first row** from the result
2. **Evaluates that value for truthiness** using the rules below

```sql
-- Example: condition evaluates the first column of first row
SELECT df.start(
    'SELECT count(*) > 10 FROM orders'   -- Returns: true or false
        ?> 'SELECT ''high volume'''
        !> 'SELECT ''low volume'''
);
```

### Truthiness Rules by Type

| Type | Truthy | Falsy |
|------|--------|-------|
| **Boolean** | `true`, `t` | `false`, `f` |
| **Number** | Any non-zero value | `0`, `0.0` |
| **String** | `'true'`, `'t'`, `'yes'`, `'1'`, any non-empty string | `'false'`, `'f'`, `'no'`, `'0'`, empty string `''` |
| **Array/JSON Array** | Non-empty array `[1,2,3]` | Empty array `[]` |
| **Object/JSON Object** | Non-empty object `{"a":1}` | Empty object `{}` |
| **NULL** | — | Always falsy |

### Examples

```sql
-- Boolean expressions (most common)
'SELECT true'                              -- ✓ truthy
'SELECT false'                             -- ✗ falsy
'SELECT count(*) > 0 FROM users'           -- ✓ truthy if count > 0
'SELECT EXISTS(SELECT 1 FROM orders)'      -- ✓ truthy if exists

-- Numeric comparisons
'SELECT 1'                                 -- ✓ truthy (non-zero)
'SELECT 0'                                 -- ✗ falsy (zero)
'SELECT count(*) FROM empty_table'         -- ✗ falsy (returns 0)

-- String conditions
'SELECT ''yes'''                           -- ✓ truthy
'SELECT ''no'''                            -- ✗ falsy
'SELECT status FROM orders WHERE id = 1'   -- ✓ truthy if non-empty string

-- NULL handling
'SELECT NULL'                              -- ✗ falsy
'SELECT name FROM users WHERE id = 999'    -- ✗ falsy if no rows (NULL)
```

### Best Practices

1. **Use explicit boolean expressions** for clarity:

```sql
-- Good: explicit boolean
'SELECT count(*) > 0 FROM pending_tasks'

-- Works but less clear: relies on numeric truthiness
'SELECT count(*) FROM pending_tasks'
```

2. **Handle NULL explicitly** when querying data that might not exist:

```sql
-- Good: COALESCE ensures a boolean result
'SELECT COALESCE(active, false) FROM users WHERE id = $user_id'

-- Risky: NULL if user doesn't exist
'SELECT active FROM users WHERE id = $user_id'
```

3. **Use EXISTS for existence checks**:

```sql
-- Good: EXISTS always returns true/false
'SELECT EXISTS(SELECT 1 FROM orders WHERE status = ''pending'')'

-- Works but returns count instead of boolean
'SELECT count(*) > 0 FROM orders WHERE status = ''pending'''
```

### Loop Condition Example

For `df.loop(body, condition)`, the condition is evaluated after each
successful body execution:

```sql
-- Loop while there are pending items
SELECT df.start(
    df.loop(
        'SELECT process_next_item()',
        'SELECT count(*) > 0 FROM queue WHERE status = ''pending'''  -- condition
    )
);
```

The loop continues while the condition is truthy and exits when it becomes falsy.

---

## Function Examples

### 1. Simple Query

```sql
SELECT df.start(
    'SELECT COUNT(*) FROM playground.users WHERE active = true',
    'count-active-users'
);
```

### 2. Sequential Steps

```sql
SELECT df.start(
    'INSERT INTO playground.logs (msg) VALUES (''Step 1: Starting'')'
    ~> 'INSERT INTO playground.logs (msg) VALUES (''Step 2: Processing'')'
    ~> 'INSERT INTO playground.logs (msg) VALUES (''Step 3: Complete'')',
    'three-step-function'
);
```

### 3. Multi-Step ETL

```sql
SELECT df.start(
    'DELETE FROM playground.target 
     WHERE loaded_at < now() - interval ''1 day'''                    -- cleanup
    ~> 'UPDATE playground.staging 
        SET processed_at = now() WHERE processed_at IS NULL'          -- mark
    ~> 'INSERT INTO playground.target (data, source_id, processed_at) 
        SELECT data, source_id, processed_at FROM playground.staging 
        WHERE processed_at IS NOT NULL',                              -- load
    'daily-etl'
);
```

### 4. With Variables

```sql
SELECT df.start(
    'SELECT id FROM playground.orders 
     WHERE status = ''pending'' LIMIT 1' |=> 'order_id'               -- get order
    ~> 'UPDATE playground.orders 
        SET status = ''processing'' WHERE id = $order_id'             -- mark processing
    ~> df.sleep(2)                                               -- simulate work
    ~> 'UPDATE playground.orders 
        SET status = ''completed'', processed_at = now() 
        WHERE id = $order_id',                                        -- complete
    'process-order'
);
```

### 5. Parallel Execution

```sql
-- Using & operator (preferred)
SELECT df.start(
    'SELECT COUNT(*) as user_count FROM playground.users'             -- branch 1
    & 'SELECT COUNT(*) as order_count FROM playground.orders'         -- branch 2
    ~> 'INSERT INTO playground.logs (msg) 
        VALUES (''Parallel counts complete'')',
    'parallel-counts'
);

-- Or using df.join() function
SELECT df.start(
    df.join(
        'SELECT COUNT(*) as user_count FROM playground.users',
        'SELECT COUNT(*) as order_count FROM playground.orders'
    )
    ~> 'INSERT INTO playground.logs (msg) VALUES (''Done'')',
    'parallel-counts-func'
);
```

### 6. Conditional Logic

```sql
-- Using ?> !> operators (preferred)
SELECT df.start(
    'SELECT COUNT(*) > 3 FROM playground.task_queue WHERE status = ''pending'''
        ?> 'INSERT INTO playground.logs (msg, level) VALUES (''High load!'', ''warning'')'
        !> 'INSERT INTO playground.logs (msg) VALUES (''Queue normal'')',
    'check-task-load'
);

-- Or using df.if() function
SELECT df.start(
    df.if(
        'SELECT COUNT(*) > 3 FROM playground.task_queue WHERE status = ''pending''',
        'INSERT INTO playground.logs (msg, level) VALUES (''High load!'', ''warning'')',
        'INSERT INTO playground.logs (msg) VALUES (''Queue normal'')'
    ),
    'check-task-load-func'
);
```

#### Branching on Row Count with `df.if_rows`

Use `df.if_rows()` to branch based on whether a named result has rows — without executing an extra SQL query:

```sql
SELECT df.start(
    $$SELECT id FROM playground.orders WHERE status = 'pending'$$ |=> 'pending'
    ~> df.if_rows(
        'pending',                                               -- result name
        $$UPDATE playground.orders SET status = 'processing' WHERE id = $pending.id$$,  -- then
        $$INSERT INTO playground.logs (msg) VALUES ('No pending orders')$$               -- else
    ),
    'check-pending'
);
```

### 7. Task Queue Processor

```sql
SELECT df.start(
    'UPDATE playground.task_queue 
     SET status = ''processing'', started_at = now()
     WHERE id = (
         SELECT id FROM playground.task_queue 
         WHERE status = ''pending'' 
         ORDER BY priority DESC, created_at 
         LIMIT 1 
         FOR UPDATE SKIP LOCKED
     )
     RETURNING id, payload' |=> 'task'                                -- claim task
    ~> df.sleep(1)                                               -- process
    ~> 'UPDATE playground.task_queue 
        SET status = ''completed'', completed_at = now()
        WHERE status = ''processing''',                               -- complete
    'process-next-task'
);
```

---

## HTTP Requests

Use `df.http()` to make HTTP requests to external APIs, webhooks, or services.
pg_durable does not automatically retry a failed request. After a restart, it
reuses a recorded result instead of sending the request again. If the worker
stops before recording the result, the service [can receive the same request
more than once](#durability).

### df.http() Function

```sql
df.http(
    url TEXT,                     -- Required: endpoint URL
    method TEXT DEFAULT 'POST',   -- GET, POST, PUT, DELETE, PATCH
    body TEXT DEFAULT NULL,       -- Request body (JSON)
    headers JSONB DEFAULT '{}',   -- Custom headers
    timeout_seconds INT DEFAULT 30
) RETURNS TEXT                    -- JSON response object
```

The destination can also be the `df.http_endpoint` value returned by
[`df.endpoint`](#calling-an-endpoint). All other request arguments are the same.

### df.with_http_options() Function

**Added in 0.2.9.** Existing installations must update the extension schema to
0.2.9 or later to use this helper; replacing the binary alone is not enough.

`df.with_http_options(fut TEXT, options JSONB) RETURNS TEXT` is the entry point for
HTTP modifiers beyond the arguments passed to `df.http` and `df.http_multipart`.

```sql
df.with_http_options(df.http('https://api.github.com/', 'GET'), '{}'::jsonb)
    |=> 'response'
```

Supported keys configure [body limits and response retention](#body-limits-and-response-retention)
or [explicit secret bindings](#explicit-secret-bindings). SQL `NULL` and `{}` return
the input text byte-for-byte. Unknown keys and non-object JSON values, including
JSON `null`, are rejected. Reapplying a supplied key replaces that entire option;
omitted keys are retained.

The input must be a single `HTTP` or `HTTP_MULTIPART` node, optionally named with
`|=>`. SQL nodes and compound graphs are rejected, so apply the helper before
combining nodes. It does not execute a request or change HTTP permissions.

### Response Format

By default, HTTP calls return an `inline` JSON response:

```json
{
  "status": 200,
  "body": "{\"result\": \"success\"}",
  "encoding": "text",
  "headers": {"content-type": "application/json"},
  "ok": true,
  "duration_ms": 245
}
```

| Field | Description |
|-------|-------------|
| `status` | HTTP status code (200, 404, 500, etc.) |
| `body` | Response body (see `encoding`) |
| `encoding` | `text` if the body is the response as-is, `base64` if it is binary |
| `headers` | Response headers object |
| `ok` | `true` for 2xx status codes |
| `duration_ms` | Request duration in milliseconds |

### Body Limits and Response Retention

Use the same options for ordinary and multipart HTTP requests, including calls
to endpoints:

```sql
SELECT df.start(
    df.with_http_options(
        df.http('https://api.github.com/repos/microsoft/pg_durable', 'GET'),
        '{"max_request_bytes":0,"max_response_bytes":8388608,
          "response":"metadata","response_headers":"safe"}'::jsonb
    )
);
```

| Option | Values | Default |
|--------|--------|---------|
| `max_request_bytes` | Non-negative integer; maximum request body size | No limit |
| `max_response_bytes` | Non-negative integer; maximum response body size | No limit |
| `response` | `inline`, `metadata`, `discard`, or `sink` | `inline` |
| `response_headers` | `all`, `safe`, or an array of header names | `all` |
| `into` | Schema-qualified table name; required only for `sink` | None |

These options also accept JSON `null` to restore their defaults. Switching away
from `sink` requires clearing `into` in the same call. A zero-byte
cap permits only an empty body. Limits are opt-in: existing calls keep their
response shape and headers, and a response never changes mode automatically
because of its size.

The request limit applies to the completed body after substitutions and secret
resolution. It includes URL-encoding of form fields and multipart boundaries and
part headers. Preliminary checks reject oversized literal payloads before graph
submission and expanded payloads before scheduling the HTTP activity. Those
checks exclude multipart framing and unresolved secret values; the activity
checks the completed, encoded request before sending. For capped multipart requests,
the client generates `Content-Length`; a supplied value cannot override it.

The response limit is enforced while reading, even without `Content-Length` or
with chunked transfer encoding. It counts bytes after any automatic HTTP
decompression, but before text decoding or base64 encoding. Oversized bodies fail
the HTTP node rather than returning truncated content. This applies to every
response mode and to error responses as well.

| Mode | Result Fields |
|------|---------------|
| `inline` | `status`, `body`, `encoding`, `headers`, `ok`, `duration_ms` |
| `metadata` | `status`, `ok`, `bytes`, `sha256`, `headers`, `duration_ms` |
| `discard` | `status`, `ok`, `bytes`, `headers`, `duration_ms` |
| `sink` | `status`, `ok`, `bytes`, `sha256`, `headers`, `duration_ms`, `sink`, `sink_key`, `sink_database` |

`bytes` and the lowercase hexadecimal SHA-256 digest describe the response bytes
before text or base64 encoding. `metadata` and `discard` do not retain the body
in durable history, node results, or 5xx error previews. They do not store a copy
elsewhere: `$response.body` and `$response.encoding` are absent. Use `inline` for
body access through a named result, or `sink` for explicit SQL access to a stored
body. HTTP 4xx responses still return an envelope;
5xx responses still fail the node.

Header selection is independent of the response mode. An array is a
case-insensitive allow-list; `[]` retains no headers. The `safe` preset retains
`content-type`, `content-length`, `etag`, `last-modified`, `x-ms-request-id`,
`x-ms-version`, `x-request-id`, `content-md5`, `x-ms-content-crc64`,
`x-ms-blob-content-md5`, `digest`, `content-digest`, and `repr-digest`.
`all` retains the existing behavior. Header values are not redacted, so only
retain headers appropriate for your data policy.

These are body-transfer limits, not total history-size or memory quotas.
Request templates, captured variables, and earlier SQL results can already be
in history; base64 and JSON encoding can also make stored values larger than
the original bytes. Omitting a response body does not remove those other copies.

### Storing Responses in a Table

`response: "sink"` stores the response as raw `bytea` in a table you provide,
and returns metadata plus a row reference. It supports ordinary and multipart
requests. The body is buffered, subject to `max_response_bytes`; this is not a
streaming or resumable transfer. Bytes are stored after automatic HTTP
decompression, without text decoding or base64 encoding.

Create the destination in the workflow's target database, with these columns:

```sql
CREATE TABLE public.http_payloads (
    sink_key UUID PRIMARY KEY,
    body BYTEA NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
```

`sink_key` and `body` are required. Additional columns must have defaults or allow
NULL. The table and any destination partition must be permanent, logged tables;
temporary tables, unlogged tables, views, and foreign tables are not sinks.
The submitting role needs schema `USAGE` and table `INSERT` and `SELECT` privileges.
RLS must permit both inserting and reading the new row. Triggers and rules must
not suppress the insert or change its key or body.

Sink writes preserve the submitting role's `search_path` defaults in the target
database, so unqualified names inside triggers resolve as they would on a new
connection by that role. Session-local `SET search_path` changes in the session
calling `df.start` are not captured.

```sql
SELECT df.start(
    df.with_http_options(
        df.http('https://api.github.com/repos/microsoft/pg_durable', 'GET'),
        '{"response":"sink","into":"public.http_payloads",
          "max_response_bytes":8388608,"response_headers":["content-type","etag"]}'::jsonb
    ) |=> 'download'
    ~> 'SELECT sink_key, octet_length(body) AS bytes
        FROM public.http_payloads WHERE sink_key = $download.sink_key::uuid'
);
```

`into` is a literal, schema-qualified PostgreSQL table name. Quoted identifiers
are supported; variable substitution is not performed in this option. Name syntax
and schema qualification are checked when applying options and at submission.
The destination is resolved when the activity stores its response. It uses the
database passed to `df.start`, or the workflow's origin database when omitted.
An explicit sink target remains separate from the origin-local credential catalog
and does not require pg_durable. Source identity is refreshed after storage
admission/connection waits; an own-origin sink validates its exact connection
inside the storage transaction. As with SQL admission, remote storage is not
atomic with source removal.

| Reference Field | Meaning |
|-----------------|---------|
| `sink` | Canonical, schema-qualified table name |
| `sink_key` | UUID string identifying this attempt's row |
| `sink_database` | Database containing the row |

The activity commits the row before returning its reference. Writes use the
submitting role, share `pg_durable.max_user_connections`, and enable synchronous
commit for the storage transaction. The storage phase has its own
`timeout_seconds` budget, including connection admission; `duration_ms` includes
both the HTTP request and storage. A permission, constraint, verification, or
storage-timeout failure fails the node. HTTP 4xx bodies are stored; 5xx responses
still fail without storing a body or including a body preview in the error.

Each attempt inserts a fresh key rather than replacing another attempt's row.
This prevents overlapping attempts with different responses from invalidating
a recorded reference. A timeout or connection loss during commit can leave
an unreferenced row, as can a crash or cancellation after commit but before
completion is recorded. Sink rows are not covered by
pg_durable's history cleanup: manage their retention yourself, retaining rows
while workflows still need them. Deleting or changing them can invalidate saved
references.

The returned envelope has no `body` or `encoding` field. Later SQL can use the
stored bytes directly, for example in `INSERT ... SELECT body`, but there is no
automatic `$download.body` lookup. Returning the bytes as text or base64 from a
later SQL node puts that value back into durable history. Header retention still
follows `response_headers` independently of body storage.

#### Upgrade & Migration

Table sinks use the existing `df.with_http_options` helper, available with the
0.2.9 extension schema. There are no additional extension objects or signature
changes. Create and grant access to your destination tables before submitting
sink workflows. Existing workflows and recorded activity inputs remain unchanged;
previously stored bodies are not moved out of history automatically.

### Reading Response Fields

Address envelope fields directly with dot notation:

```sql
df.http('https://api.example.com/users/123', 'GET') |=> 'user'
~> 'INSERT INTO users_cache (data) VALUES (($user.body)::jsonb)'
```

`$user.body`, `$user.status`, `$user.ok`, and `$user.encoding` all resolve. Inside a SQL
node the value is quoted and escaped appropriately for its type, so `$user.ok` becomes a
bare `true`/`false` and `$user.body` becomes a properly quoted string literal.

Use `$user.field?` for a null-safe read that yields `NULL` instead of failing when the
field is absent.

### Binary Responses

When a response is not textual — an image, a PDF, an audio file — the body cannot be stored
verbatim in a JSON envelope. pg_durable base64-encodes it and sets `"encoding": "base64"`:

```json
{"status": 200, "body": "SUQzBAAAAAAA…", "encoding": "base64", "ok": true}
```

For `text/*`, common text types such as `application/json`, and types ending
in `+json`, `+xml` or `+yaml`, pg_durable decodes the body as text. If the
decoded text contains U+0000, the response keeps its status and headers but
returns the original body bytes as base64. For other or missing content
types, the body is text only if it is valid UTF-8 without U+0000.

To store the raw bytes, decode on the way in:

```sql
df.http('https://api.example.com/report.pdf', 'GET') |=> 'pdf'
~> 'INSERT INTO documents (body) VALUES (decode($pdf.body, ''base64''))'
```

Because the body is *already* base64, it can be handed straight to a multipart upload with
no round trip through a table — see [Multipart Uploads](#multipart-uploads).

### Endpoint Credential Catalog

Endpoint definitions use a handler-less `pg_durable_fdw`. A foreign server holds
the base URL and authentication scheme; each caller's user mapping holds its
credentials. There are no foreign tables or scans.

`auth_scheme` is required. `base_url` may be omitted only with `auth_scheme 'none'`
for a server used solely for named secrets. A supplied base URL must be a nonempty,
literal HTTPS URL, optionally with a path prefix, without userinfo, query or
fragment. Using a server as an HTTP endpoint always requires a base URL. Creating
a server does not authorize network access or bypass HTTP destination restrictions.

| `auth_scheme` | Additional server option | Required user-mapping option |
|---|---|---|
| `none` | None | None for endpoint authentication; named bindings require a mapping |
| `bearer` | None | `token` (without the `Bearer ` prefix) |
| `header` | `header_name`, such as `x-api-key` | `header_value` |
| `query` | None | `query_string`, already URL-encoded, optionally starting with `?` |

Unknown options and authentication schemes are rejected. `managed-identity` is
reserved and rejected until its authentication controls are available. The
catalog does not accept free-form `resource`, `scope` or `client_id` settings.
Header names cannot override routing, framing or multipart content type.
Credential values must be nonempty and valid for their transport; validation
errors do not echo those values. The mapping validator checks individual options;
resolution also requires the option for the server's selected scheme.

Endpoint creation is delegated separately from HTTP execution:

```sql
SELECT df.grant_usage('endpoint_admin', include_http => true);
GRANT USAGE ON FOREIGN DATA WRAPPER pg_durable_fdw TO endpoint_admin;

SET ROLE endpoint_admin;
CREATE SERVER partner_api FOREIGN DATA WRAPPER pg_durable_fdw
    OPTIONS (base_url 'https://partner.azure-api.net', auth_scheme 'bearer');
GRANT USAGE ON FOREIGN SERVER partner_api TO app_role;
RESET ROLE;

SELECT df.grant_usage('app_role', include_http => true);
SET ROLE app_role;
CREATE USER MAPPING FOR CURRENT_USER SERVER partner_api
    OPTIONS (token '<credential>');
ALTER USER MAPPING FOR CURRENT_USER SERVER partner_api
    OPTIONS (SET token '<replacement-token>');
RESET ROLE;
```

The roles above must already exist. `df.grant_usage` does not grant FDW creation
authority, even with `with_grant => true`; use the native FDW grant explicitly.
A caller with server `USAGE` can create and read its own mapping. Other ordinary
roles cannot read its values, including a server owner who is not that mapped
role. `PUBLIC` mappings are not a fallback for endpoint credential lookup.

Server owners can change the destination, so they must be trusted with credentials
sent through their servers. Catalog masking does not prevent an owner from
redirecting a subsequent request to a destination they control.

The catalog resolver checks server `USAGE` and reads the authenticated caller's
mapping on every attempt. Rotation affects the next lookup, not an already-sent
request. Missing or inaccessible credentials fail without privileged fallback.
Mappings also accept individual `secret.<key>` options for explicit bindings.
These are separate from `token`, `header_value` and `query_string`; other option
names remain invalid. Named values may be empty or contain arbitrary text,
including JSON or `=`; they are not parsed as JSON. Header bindings validate the
resolved text before sending it.

User mappings are plaintext in catalogs, WAL and backups. Superuser dumps include
their credential values; less privileged dumps can omit options. Literal values
in provisioning DDL can appear in PostgreSQL logs. Treat backup/restore and
credential provisioning accordingly. Dropping the extension with `CASCADE`
also removes dependent servers and mappings.

### Calling an Endpoint

Pass `df.endpoint(server, path)` as the destination of either HTTP constructor:

```sql
SELECT df.start(
    df.http(df.endpoint('partner_api', '/v1/invoices?status=pending'), 'GET'),
    'fetch-invoices'
);

SELECT df.start(
    df.http_multipart(
        df.endpoint('partner_api', '/v1/upload'),
        parts => '[{"name":"file","filename":"hello.txt","data_b64":"aGVsbG8="}]'::jsonb
    ),
    'upload-file'
);
```

`df.endpoint` returns a `df.http_endpoint` value containing the server name and
path, not an HTTP request or a resolved URL. It does not look up the server or
read credentials. Pass this value directly to the HTTP constructor; keep it typed
when storing it in a SQL variable or column. TEXT destinations are always treated
as URLs, never as serialized endpoint references. The HTTP
constructor records only the server name and path template; the activity checks
the caller's HTTP grant and server `USAGE`, resolves the mapping, and applies
normal HTTP destination checks. `df.explain` shows the server and path without
resolving either.

Use `df.grant_usage('app_role', include_http => true)` to enable HTTP access for
URLs and endpoints. After upgrading an existing installation, run the helper for
roles that need the newly added endpoint support. Existing URL calls retain their
permissions.

The path starts with one `/` and is appended to the server's base path prefix:
`https://host/api/` plus `/items` becomes `https://host/api/items`. Absolute URLs,
protocol-relative paths (`//host`), backslashes, fragments, whitespace, dot
traversal segments and percent-encoded path separators are rejected. Encode
spaces and other URL data before supplying them. Existing `{var}` and `$result`
substitution works in the path; validation runs again after substitution. Server
names are fixed references, not workflow-variable templates.

Caller headers cannot set `Host` or override the credential header (matching
case-insensitively). For query authentication, caller query parameters cannot
duplicate credential parameter names, including percent-encoded spellings.
Credential query values are appended without re-encoding and redacted in request
diagnostics. Secret-looking body text is not expanded by endpoint authentication;
ordinary workflow-variable substitution remains unchanged.

Endpoints and mappings live in the origin database where the workflow is submitted
(selected by `pg_durable.database`). The submitting role must be able to connect
there. The `database` argument to `df.start` selects the SQL execution database;
it does not change HTTP credential lookup or require installing the extension in
that SQL target.

Each HTTP attempt reads endpoint configuration and all referenced mappings in one
consistent, read-only catalog snapshot under the submitting role. Atomic catalog
updates cannot mix an old destination with new credentials within that request.
Later attempts take new snapshots; completed results still replay from history.
The catalog connection shares the SQL user-connection budget and is closed before
HTTP I/O. Raw requests and literal forms without references need no catalog
connection. No credentials are read at graph construction time.
Returned or echoed credentials are still response data and can enter history;
endpoint authentication does not redact response bodies or headers.

### Explicit Secret Bindings

`df.secret(server, key)` returns a JSONB descriptor such as
`{"server":"partner_api","key":"api_key"}`, not a credential or an embeddable
string marker. It performs no lookup. Use it in dedicated maps passed to
`df.with_http_options`:

| Option | Meaning |
|---|---|
| `secret_bindings.headers` | Header names mapped to descriptors, with an optional literal `prefix` |
| `secret_bindings.query` | Query parameter names mapped to descriptors |
| `secret_bindings.form` | Form field names mapped to descriptors |
| `form_fields` | Ordinary form field names and string values, kept literal |

Provision named values in the caller's user mapping:

```sql
CREATE USER MAPPING FOR CURRENT_USER SERVER partner_api
    OPTIONS ("secret.api_key" '<api-key>');

ALTER USER MAPPING FOR CURRENT_USER SERVER partner_api
    OPTIONS (ADD "secret.client_secret" '<client-secret>');

ALTER USER MAPPING FOR CURRENT_USER SERVER partner_api
    OPTIONS (SET "secret.api_key" '<replacement-api-key>');
```

When a credential is no longer needed, remove it independently:

```sql
ALTER USER MAPPING FOR CURRENT_USER SERVER partner_api
    OPTIONS (DROP "secret.client_secret");
```

If the mapping already exists, use `ADD` instead of creating another mapping.
Each `ADD`, `SET` or `DROP` leaves other options unchanged; adding an existing
option or changing/dropping a nonexistent option fails. Quote the entire option
name because it contains a dot. The `secret.` prefix is reserved for named values:
`df.secret('partner_api', 'api_key')` reads `"secret.api_key"`, not `token` or any
other endpoint-authentication option. Keys are case-sensitive, nonempty and
cannot contain control characters or `=`. Quoted names follow PostgreSQL's normal
identifier-length limit.

The same plaintext, backup and provisioning-log caveats as other credentials
apply. A server used only for named secrets can omit `base_url`:

```sql
CREATE SERVER app_secrets FOREIGN DATA WRAPPER pg_durable_fdw
    OPTIONS (auth_scheme 'none');
```

Server `USAGE` and the caller's user mapping are still required. Such a server
cannot be used as an HTTP endpoint until a valid `base_url` is added. A named
secret's server URL, when present, does not restrict the request destination.

An explicit header binding works with raw URLs or endpoint references:

```sql
SELECT df.start(
    df.with_http_options(
        df.http('https://partner.azure-api.net/v1/items', 'GET'),
        jsonb_build_object('secret_bindings', jsonb_build_object(
            'headers', jsonb_build_object('X-Api-Key', df.secret('partner_api', 'api_key'))
        ))
    ),
    'fetch-items'
);
```

For a header prefix, use
`df.secret('partner_api', 'api_key') || '{"prefix":"Bearer "}'::jsonb`.
Prefixes are literal text and allowed only on headers. Query/form bindings encode
their values automatically; no encoding argument is needed.

A form request keeps ordinary data separate from references:

```sql
SELECT df.start(
    df.with_http_options(
        df.http('https://partner.azure-api.net/oauth2/token', 'POST'),
        jsonb_build_object(
            'secret_bindings', jsonb_build_object(
                'form', jsonb_build_object('client_secret', df.secret('partner_api', 'client_secret'))
            ),
            'form_fields', jsonb_build_object(
                'grant_type', 'client_credentials',
                'client_id', 'a1b2c3d4',
                'state', '${secret:literal.text}'
            )
        )
    ),
    'token-request'
);
```

The activity generates `application/x-www-form-urlencoded` and sets that content
type. Both ordinary and secret fields are encoded, including Unicode, delimiters
and empty values. `form_fields` are literal strings: `${secret:...}`, `$result`,
`{var}` and reference-shaped text are not interpreted. Compute ordinary values at
node construction; runtime result bindings for form fields are not supported.
Existing raw-body substitution is unchanged.

Form mode requires POST, PUT or PATCH and cannot accompany a raw `body` or
multipart request. Multipart supports header/query bindings, not secret-valued
parts. Conflicting content types, explicit form-body framing and collisions with
ordinary fields or endpoint authentication fail rather than overwrite values.
Header matching is case-insensitive; query collision checks decode parameter names.

Binding maps, names and prefixes are trusted workflow configuration: never source
them from untrusted payloads. The destination of a credential-bearing request must
also be trusted: a secret's server name selects its mapping, not the allowed
recipient. Only ordinary data belongs in `form_fields` or raw request fields.
Activities re-check HTTP permission and `USAGE` on every referenced
server, using the caller's mapping in the origin database. Missing keys
or mappings fail explicitly, and resolved values are never recursively interpreted.

Secret insertion into paths, raw bodies, nested JSON or multipart contents remains
out of scope. The OAuth example protects the outgoing client secret, but its
returned access token is still response data recorded in history. Response-secret
storage and endpoint-managed OAuth token acquisition are separate capabilities.

### Error Handling

pg_durable does **not** automatically retry a failed HTTP step. Your workflow
must request any retry after a 5xx response, timeout or network error.
[Redelivery](#durability) is different: a step can run again automatically
only if the worker loses track of the attempt before recording its outcome.
The service may already have acted on the request. If it supports an
idempotency key, send the same key on every attempt, for example
`Idempotency-Key: {sys_instance_id}-notify` for one notification per instance.

- **2xx responses**: Success - `ok` is `true`
- **4xx responses**: Returned to user (not a failure) - handle in workflow
- **5xx responses**: The step fails without an automatic retry.
- **Timeouts/Network errors**: The step fails without an automatic retry.

### HTTP Examples

#### 1. Simple GET Request

```sql
SELECT df.start(
    df.http('https://api.example.com/users/123', 'GET') |=> 'user'
    ~> 'INSERT INTO users_cache (data) VALUES (($user.body)::jsonb)',
    'fetch-user'
);
```

#### 2. POST with JSON Body

```sql
SELECT df.start(
    df.http(
        'https://api.example.com/orders',
        'POST',
        '{"product_id": 42, "quantity": 2}'
    ) |=> 'response'
    ~> df.if(
        'SELECT $response.ok',
        'INSERT INTO playground.logs (msg) VALUES (''Order created'')',
        'INSERT INTO playground.logs (msg, level) VALUES (''Order failed'', ''error'')'
    ),
    'create-order'
);
```

#### 3. HTTP with Custom Headers

```sql
SELECT df.start(
    df.http(
        'https://api.example.com/secure/data',
        'GET',
        NULL,
        '{"Authorization": "Bearer token123", "X-Custom-Header": "value"}'::jsonb
    ) |=> 'response'
    ~> 'SELECT ($response::jsonb->>''body'')::jsonb',
    'authenticated-request'
);
```

#### 4. Parallel API Calls

```sql
SELECT df.start(
    df.join(
        df.http('https://api.example.com/users', 'GET'),
        df.http('https://api.example.com/products', 'GET')
    ) |=> 'results'
    ~> 'INSERT INTO playground.logs (msg) VALUES (''Fetched users and products'')',
    'parallel-fetch'
);
```

#### 5. HTTP with Variable Substitution

```sql
SELECT df.start(
    'SELECT id, email FROM playground.users WHERE id = 1' |=> 'user'
    ~> df.http(
        'https://api.example.com/notifications',
        'POST',
        '{"user_id": "$user.id", "message": "Welcome!"}'
    ) |=> 'notification'
    ~> 'UPDATE playground.users SET notified = true WHERE id = $user.id',
    'send-notification'
);
```

#### 6. Handle 4xx Errors in Workflow

```sql
SELECT df.start(
    df.http('https://api.example.com/users/999', 'GET') |=> 'response'
    ~> df.if(
        'SELECT $response.status = 404',
        'INSERT INTO playground.logs (msg) VALUES (''User not found - creating new'')'
            ~> df.http('https://api.example.com/users', 'POST', '{"name": "New User"}'),
        'SELECT ($response.body)::jsonb'
    ),
    'fetch-or-create-user'
);
```

#### 7. Webhook Integration

```sql
SELECT df.start(
    'SELECT order_id, status, total FROM playground.orders WHERE id = 1' |=> 'order'
    ~> df.http(
        'https://partner.example.com/webhook/order-update',
        'POST',
        '{"order_id": "$order.order_id", "status": "$order.status", "total": "$order.total"}',
        '{"X-Webhook-Secret": "shared-secret-123"}'::jsonb
    ) |=> 'webhook_response'
    ~> 'INSERT INTO playground.logs (msg) VALUES (''Webhook sent: '' || $webhook_response.status)',
    'send-order-webhook'
);
```

#### 8. Scheduled API Polling

```sql
SELECT df.start(
    @> (
        df.wait_for_schedule('*/5 * * * *')  -- Every 5 minutes
        ~> df.http('https://api.example.com/status', 'GET') |=> 'status'
        ~> df.if(
            'SELECT (($status::jsonb->>''body'')::jsonb->>''healthy'')::boolean = false',
            'INSERT INTO playground.logs (msg, level) VALUES (''Service unhealthy!'', ''error'')',
            'SELECT ''healthy'''
        )
    ),
    'api-health-monitor'
);
```

#### 9. Real-World Example: Scheduled GitHub Commit Sync

This example creates a scheduled durable function that fetches the last 5 commits from a GitHub repository every 30 minutes and stores them in a table. It demonstrates variables, HTTP requests, parsing complex JSON, and scheduled loops.

```sql
-- Create table to store commit data (sha, author, message, time)
CREATE TABLE IF NOT EXISTS github_commits (
    id SERIAL PRIMARY KEY,
    sha TEXT UNIQUE,
    author TEXT,
    message TEXT,
    committed_at TIMESTAMPTZ,
    fetched_at TIMESTAMPTZ DEFAULT now()
);

-- Configure the sync URL using durable function variable
SELECT df.setvar('github_url', 'https://api.github.com/repos/microsoft/duroxide/commits?per_page=5');

-- Start scheduled commit sync (runs every 30 minutes)
SELECT df.start(
    @> (
        (df.http(
            '{github_url}',
            'GET',
            NULL,
            '{"Accept": "application/vnd.github.v3+json", "User-Agent": "pg_durable"}'::jsonb
        ) |=> 'response')
        ~> 'INSERT INTO github_commits (sha, author, message, committed_at)
            SELECT 
                c->>''sha'',
                c->''commit''->''author''->>''name'',
                c->''commit''->>''message'',
                (c->''commit''->''author''->>''date'')::timestamptz
            FROM jsonb_array_elements(($response::jsonb->>''body'')::jsonb) AS c
            ON CONFLICT (sha) DO UPDATE SET
                fetched_at = now()
            RETURNING sha'
        ~> df.wait_for_schedule('*/30 * * * *')  -- Every 30 minutes
    ),
    'github-commit-sync'
);

-- Check the results
SELECT sha, author, committed_at, LEFT(message, 50) AS message FROM github_commits;

-- To stop the sync:
-- SELECT df.cancel('<instance_id>', 'Stopping commit sync');
```

This demonstrates:
- Configuring API endpoints with durable function variables
- Calling a real REST API (GitHub)
- Setting required headers (User-Agent, Accept)
- Parsing nested JSON (extracting `commit.author.name` and `commit.message`)
- Upserting with ON CONFLICT
- Creating a scheduled loop that runs every 30 minutes

---

## Multipart Uploads

`df.http_multipart()` sends a `multipart/form-data` request — the format file uploads use.
It needs the same `include_http => true` grant as `df.http()`.

```sql
df.http_multipart(
    url TEXT,                     -- Required: endpoint URL
    method TEXT DEFAULT 'POST',
    parts JSONB DEFAULT '[]',     -- Array of part objects
    headers JSONB DEFAULT '{}',
    timeout_seconds INT DEFAULT 30
) RETURNS TEXT                    -- Same JSON envelope as df.http()
```

Each part is an object with `name` and `data_b64`, optionally `filename` (which makes it a
file upload) and `content_type`:

```sql
SELECT df.start(
    'SELECT id, doc FROM invoices WHERE id = 1' |=> 'inv'
    ~> df.http_multipart(
        'https://api.example.com/upload', 'POST',
        jsonb_build_array(
            jsonb_build_object(
                'name', 'file',
                'filename', 'invoice.pdf',
                'content_type', 'application/pdf',
                'data_b64', (SELECT encode(doc, 'base64') FROM invoices WHERE id = 1))),
        '{"Authorization": "Bearer token"}'::jsonb
    ) |=> 'upload'
    ~> 'UPDATE invoices SET uploaded = $upload.ok WHERE id = $inv.id',
    'upload-invoice'
);
```

`encode(bytea, 'base64')` wraps its output at 76 columns. That is accepted as-is — no
`replace(..., E'\n', '')` needed.

### Chaining a Download into an Upload

Because a binary response body is already base64, it can be passed straight into a part.
No table, no temporary storage:

```sql
SELECT df.start(
    df.http('https://api.example.com/render.pdf', 'GET') |=> 'pdf'
    ~> df.http_multipart(
        'https://api.example.com/archive', 'POST',
        jsonb_build_array(
            jsonb_build_object(
                'name', 'file', 'filename', 'render.pdf',
                'content_type', 'application/pdf',
                'data_b64', '$pdf.body'))
    ) |=> 'archived'
    ~> 'INSERT INTO archive_log (ok) VALUES ($archived.ok)',
    'fetch-and-archive'
);
```

### data_b64 Is Whole-Value Only

A variable reference in `data_b64` must be the *entire* value:

```sql
'data_b64', '$pdf.body'        -- ✅
'data_b64', '{my_payload}'     -- ✅
'data_b64', 'prefix$pdf.body'  -- ❌ node fails
```

Splicing a value into the middle of a base64 string cannot produce valid base64, so
pg_durable fails the node with a clear message instead of uploading a corrupt part. Every
other field — `url`, `name`, `filename`, headers — interpolates normally.

For a complete worked example, see
[examples/audio-roundtrip/](examples/audio-roundtrip/), which sends text to a
text-to-speech API and pipes the returned MP3 directly into a transcription upload.

---

## Durable Function Variables

Durable function variables allow you to configure durable functions with external values like API endpoints, credentials, or configuration settings. Variables are set **before** starting a durable function and remain **immutable** during execution.

### How Variables Work

1. **Set variables** using `df.setvar()` before calling `df.start()`
2. Variables are **captured** when `df.start()` is called
3. Variables are **immutable** during durable function execution
4. Use `{varname}` syntax in SQL to substitute variable values

### Variable Functions

| Function | Description |
|----------|-------------|
| `df.setvar(name, value)` | Set a variable (before durable function starts) |
| `df.getvar(name)` | Get a variable value |
| `df.unsetvar(name)` | Remove a variable |
| `df.clearvars()` | Clear all variables |

> **Important**: `df.setvar()`, `df.unsetvar()`, and `df.clearvars()` cannot be called from within a running durable function. They are for configuration only.

> **Variables are not secrets.** `df.vars` stores values as plaintext, and the value is copied
> into durable execution history when `df.start()` runs. See
> [Variables and secrets](#variables-and-secrets) before putting a credential in one.

### System Variables

These read-only variables are automatically available during durable function execution:

| Variable | Description |
|----------|-------------|
| `{sys_instance_id}` | Current durable function instance ID |
| `{sys_label}` | Durable function label (if provided) |

### Variables and secrets

Variables keep credentials out of node templates, but do not provide secret storage.
For example:

```sql
SELECT df.setvar('api_key', '<credential>');
SELECT df.start(df.http('https://api.example.com/users', 'GET', NULL,
                        '{"Authorization": "Bearer {api_key}"}'::jsonb), 'fetch-users');
```

| Location | Holds the credential? | Notes |
|----------|----------------------|-------|
| `df.nodes.query` | No — stores the literal `{api_key}` | Substitution happens at execution time, not when the node is created. |
| `df.vars.value` | **Yes, plaintext** | RLS isolates it from other users. It is *not* encrypted, and it is not hidden from a superuser or the table owner. |
| Durable execution history | **Yes, plaintext** | `df.start()` snapshots every variable you own into the orchestration input, and the substituted header is recorded as the HTTP step's input. Parallel branches and each loop iteration re-record it. |
| WAL, backups, replicas | **Yes** | Follows every write above, typically with a longer retention than `pg_durable.retention_days`. |
| Server log | May contain it | Request diagnostics redact URLs, but SQL and errors can still expose values. See [What reaches the server log](#what-reaches-the-server-log). |
| Query monitoring and PostgreSQL logs | Depends on the statement and server settings | Bind parameters avoid inlining the value in the `df.setvar()` statement. Client-side `psql` variable expansion, including values read with `\getenv`, does not provide that protection. Values later substituted into workflow SQL become literal query text. |

Inlining a credential in `df.http(...)` also stores it in `df.nodes.query`; it does not
avoid exposure in that workflow's execution history.

Practical guidance:

- Prefer credentials that are short-lived and narrowly scoped, so history exposure is bounded.
- Treat `df.vars` as configuration — hostnames, table names, batch sizes, API versions.
- Treat a database backup as containing every credential any workflow has used.
- Set `pg_durable.retention_days` to the shortest value your operations allow.

### Variable Substitution

> **Security note**: All `{...}` substitutions — including `{varname}`, `{sys_label}`, and `{sys_instance_id}` — perform **raw text substitution**. The value is inserted directly into the SQL string without escaping or parameterization. This is by design so that variables can hold SQL fragments like table names or expressions. Since you control both the variable value and the query template, and SQL executes under your own role, this is safe for configuration values you set yourself. Do **not** store untrusted external input in variables that get substituted into SQL. For passing query *results* between steps, use `$name` (via `|=>`), which applies proper SQL escaping.

Use `{varname}` in SQL queries to substitute variable values:

```sql
-- Set up configuration
SELECT df.setvar('api_base', 'https://api.example.com');
SELECT df.setvar('page_size', '50');

-- Start durable function using variables
SELECT df.start(
    df.http('{api_base}/users?per_page={page_size}', 'GET')
    ~> 'INSERT INTO playground.logs (msg) VALUES (''Fetched users'')',
    'fetch-users'
);
```

### Example: Configurable ETL Pipeline

```sql
-- Configure the pipeline
SELECT df.setvar('source_table', 'raw_orders');
SELECT df.setvar('target_table', 'processed_orders');
SELECT df.setvar('batch_size', '100');

-- Start the pipeline
SELECT df.start(
    'SELECT * FROM {source_table} LIMIT {batch_size}::int' |=> 'batch'
    ~> 'INSERT INTO {target_table} SELECT * FROM $batch.*',
    'etl-pipeline'
);
```

### Example: Using System Variables for Logging

```sql
SELECT df.start(
    'INSERT INTO audit_log (instance_id, label, action, ts) 
     VALUES (''{sys_instance_id}'', ''{sys_label}'', ''started'', now())'
    ~> 'SELECT process_data()'
    ~> 'INSERT INTO audit_log (instance_id, label, action, ts) 
        VALUES (''{sys_instance_id}'', ''{sys_label}'', ''completed'', now())',
    'audit-example'
);
```

### Example: HTTP with Variables

```sql
-- Configure API endpoint
SELECT df.setvar('webhook_url', 'https://hooks.example.com/notify');

-- Durable function that calls the configured webhook
SELECT df.start(
    'SELECT id, status FROM orders WHERE id = 1' |=> 'order'
    ~> df.http('{webhook_url}', 'POST', '{"order_id": "$order"}'),
    'order-webhook'
);
```

### Variable Lifecycle

```
┌─────────────────────────────────────────────────────────────┐
│  User Session                                               │
│  ┌─────────────────────────────────────────────────────┐    │
│  │ df.setvar('key', 'value')  ← Configure variables    │    │
│  │ df.setvar('url', 'https://...')                     │    │
│  └─────────────────────────────────────────────────────┘    │
│                           │                                 │
│                           ▼                                 │
│  ┌─────────────────────────────────────────────────────┐    │
│  │ df.start(workflow, 'label')                         │    │
│  │   → Variables CAPTURED (snapshot taken)             │    │
│  │   → Variables become IMMUTABLE for this execution   │    │
│  └─────────────────────────────────────────────────────┘    │
└─────────────────────────────────────────────────────────────┘
                           │
                           ▼
┌─────────────────────────────────────────────────────────────┐
│  Background Worker (Durable Function Execution)             │
│  ┌─────────────────────────────────────────────────────┐    │
│  │ {key} → 'value'         ← Substitution works        │    │
│  │ {url} → 'https://...'                               │    │
│  │ {sys_instance_id} → 'a1b2c3d4'                      │    │
│  │                                                     │    │
│  │ df.setvar('x', 'y')     ← ERROR! Cannot modify      │    │
│  └─────────────────────────────────────────────────────┘    │
└─────────────────────────────────────────────────────────────┘
```

---

## Loops & Cron Jobs

### Eternal Loops

Use the `@>` operator or `df.loop()` to create functions that run forever. Each iteration starts a new execution and retains named results from previous iterations.

```sql
-- Simple heartbeat every 30 seconds (using @> operator)
SELECT df.start(
    @> ('INSERT INTO playground.heartbeats (ts) VALUES (now())' ~> df.sleep(30)),
    'heartbeat-30s'
);

-- Same using df.loop() function
SELECT df.start(
    df.loop(
        'INSERT INTO playground.heartbeats (ts) VALUES (now())' ~> df.sleep(30)
    ),
    'heartbeat-30s-func'
);
```

The unified signature is
`df.loop(body, condition DEFAULT NULL, continue_on_failure DEFAULT false)`.

> **Experimental:** The `continue_on_failure` syntax is subject to change in
> future releases.

It supports four call shapes:

```sql
df.loop(body)
df.loop(body, condition)
df.loop(body, continue_on_failure => true)
df.loop(body, condition, continue_on_failure => true)
```

By default, it and `@>` are fail-fast: an iteration failure fails the loop.
Passing `continue_on_failure => false` is equivalent to the default and does
not change where the loop is hosted. When it is `true`, each body iteration
runs as a child orchestration. After a successful body iteration, the child's
results are merged into the parent result map before the optional condition is
evaluated. After a consumed typed application failure from a body activity,
the condition is skipped and the parent starts the next iteration. This
includes any error returned by a body SQL, HTTP, or multipart activity, such as
a query, authorization, connection, or network error. Condition failures,
malformed graph or child data, unrecognized child errors, child-ID collisions,
and orchestration/runtime failures remain fatal.

This is useful for scheduled maintenance such as a pg_textsearch-style
per-index compactor. A simplified periodic backstop repeatedly runs one
compaction step until the index has no more reducible debt:

```sql
SELECT df.start(
    df.loop(
        df.wait_for_schedule('*/5 * * * *')
        ~> df.loop(
            $$SELECT public.bm25_compact_step(
                'documents_idx'::regclass
            ) AS ran$$
            |=> 'step'
            ~> df.if(
                'SELECT $step.ran',
                'SELECT true',
                df.break()
            )
        ),
        continue_on_failure => true
    ),
    'documents-index-compaction'
);
```

The managed pg_textsearch workflow also validates the physical index identity
before each cascade, so replacing or dropping the index stops stale work.

The condition and continuation policy can be combined:

```sql
df.loop(
    'SELECT process_next_item()',
    'SELECT count(*) > 0 FROM task_queue',
    continue_on_failure => true
)
```

The next schedule is computed only after the prior iteration finishes. Slow or
failed iterations therefore do not overlap, queue missed ticks, or backfill
earlier schedule times.

### Cron-Style Scheduling

Use `df.wait_for_schedule()` with a cron expression:

```sql
-- Every minute: log a tick
SELECT df.start(
    @> (
        df.wait_for_schedule('* * * * *')
        ~> 'INSERT INTO playground.logs (msg) VALUES (''Minute tick: '' || now()::text)'
    ),
    'every-minute-tick'
);

-- Every 5 minutes: check for pending tasks
SELECT df.start(
    @> (
        df.wait_for_schedule('*/5 * * * *')
        ~> 'SELECT COUNT(*) as pending FROM playground.task_queue 
            WHERE status = ''pending''' |=> 'count'
        ~> 'INSERT INTO playground.logs (msg) VALUES (''Pending tasks: '' || $count)'
    ),
    'task-monitor-5min'
);

-- Hourly: clean up old logs
SELECT df.start(
    @> (
        df.wait_for_schedule('0 * * * *')
        ~> 'DELETE FROM playground.logs 
            WHERE created_at < now() - interval ''24 hours'''
    ),
    'hourly-log-cleanup'
);

-- Daily at midnight: archive completed orders
SELECT df.start(
    @> (
        df.wait_for_schedule('0 0 * * *')
        ~> 'UPDATE playground.orders SET status = ''archived'' 
            WHERE status = ''completed'' 
            AND processed_at < now() - interval ''7 days'''
    ),
    'daily-order-archive'
);

-- Weekdays at 9am: generate report
SELECT df.start(
    @> (
        df.wait_for_schedule('0 9 * * 1-5')
        ~> 'SELECT playground.generate_report(''daily_summary'')'
    ),
    'weekday-morning-report'
);
```

### While Loops

Use `df.loop(body, condition)` to repeat while a condition is true:

```sql
-- Process items while queue has entries
SELECT df.start(
    df.loop(
        'SELECT process_next_item()' ~> df.sleep(1),
        'SELECT count(*) > 0 FROM task_queue WHERE status = ''pending'''
    ),
    'queue-processor'
);
```

### Breaking Out of Loops

Use `df.break()` to exit a loop from inside its body:

```sql
-- Process batches until done flag is set
SELECT df.start(
    df.loop(
        'SELECT process_batch()' |=> 'batch'
        ~> (
            '$batch.done'
                ?> df.break('{"status": "complete", "total": $batch.count}')
                !> df.sleep(5)
        )
    ),
    'batch-processor'
);
```

`df.break(value)` exits the loop and returns `value` as the loop's final result.

> **Note:** Unlike most DSL functions, `df.break()` does **not** auto-wrap its argument as SQL. The string you pass is returned verbatim as a literal value (typically JSON or text). To break with the result of a SQL query, run the query first and reference the result via variable substitution:
>
> ```sql
> df.loop(
>     'SELECT summary FROM report' |=> 'r'
>     ~> df.break('$r.summary')
> )
> ```

### How Loops Execute

Each loop iteration advances via *continue-as-new*. Named results carry over
to the next iteration, whether the loop is the **root** of the function or
not. Where the restart happens depends on the loop's position:

- A fail-fast **root loop** (the function graph's outermost node, e.g. `df.start(df.loop(...))` or `df.start(@> 'SELECT work()')`) runs inline on the function's own orchestration. There is no surrounding work to preserve, so each iteration simply restarts the function. The `@>` operator does not make a loop root by itself: `df.seq('SELECT setup()', @> 'SELECT work()')` is non-root because the sequence is the graph root.
- A fail-fast **non-root loop** (a loop with prefix/suffix nodes, or one nested inside a `df.if()`, JOIN (`&`), or RACE (`|`) branch) runs as its own **child sub-orchestration**. Starting a new iteration repeats the loop body, not the steps before the loop. Those steps still have [at-least-once delivery](#durability).
- Fail-fast iterations execute inline within whichever orchestration hosts the loop. Explicit `continue_on_failure => false` keeps this placement; it does not force a non-root loop into the function's root orchestration.
- A loop with `continue_on_failure => true` runs every body iteration in a child orchestration. After a successful body iteration, the child's results are merged into the parent result map before the optional condition is evaluated. After any error returned by a body SQL, HTTP, or multipart activity, the condition is skipped and the loop parent proceeds to the next iteration. Condition failures and unrecognized child, graph, protocol, orchestration, or runtime failures remain fatal.

These child sub-orchestrations are internal durable instances and do **not**
appear in `df.list_instances()`, which lists only instances started with
`df.start()`. `df.instance_nodes()` / `df.explain()` show the loop parent as
running and may show a failed iteration on its body-root or descendant nodes.
Those node statuses are not permanent per-iteration history: a later iteration
can supersede them with newer execution status.

A root loop records all its named results in history on every restart, even
when the values haven't changed. Large values can make the history of a
long-running loop grow quickly. Capture just the columns you need.

All loops have a finite backstop of 8,388,608 (`2^23`) iterations: about 80
years at five-minute intervals, or a little over 97 days at the enforced
one-second minimum.

### Stopping a Loop Externally

```sql
-- Cancel by instance ID
SELECT df.cancel('a1b2c3d4', 'Manual stop');

-- Find by label first, then cancel
SELECT instance_id FROM df.list_instances() WHERE label = 'every-minute-tick';
-- Then cancel with the found ID
SELECT df.cancel('found_id', 'Stopping cron job');
```

Cancellation cascades from the parent instance to active loop children. A loop cancelled because it lost a `df.race()` is shown as a terminal `failed` node with a cancellation reason in `df.instance_nodes()` / `df.explain()`; the parent instance can still complete through the winning branch. Cancelling the whole workflow with `df.cancel()` reports the parent instance as `cancelled`.

`df.cancel()` waits for a concurrent status write before deciding whether to
send the request. If the instance is already `completed`, `failed` or
`cancelled`, the call reports that status and leaves it unchanged. If the
workflow completed or failed in the engine but the instance still looks active,
the call restores that status and returns `Instance <id> had already completed`
or `Instance <id> had already failed`.
If `completed_at` was missing, retention starts at the time of the repair,
not when the workflow ended. Existing installations need
`ALTER EXTENSION pg_durable UPDATE` to record this timestamp.
If a cancellation reaches the engine but your transaction rolls back,
retrying can repair the local status. A failed request raises an SQL error
instead of returning a failure message.

---

## Signals

Signals allow external code to send events to running durable functions. This enables:
- **Human-in-the-loop workflows** - Wait for approval before proceeding
- **Webhook callbacks** - Receive notifications from external systems
- **Event-driven coordination** - Synchronize between processes

### Waiting for a Signal

Use `df.wait_for_signal()` to pause execution until a signal arrives:

```sql
-- Wait forever for a signal
df.wait_for_signal('signal_name')

-- Wait with timeout (seconds) - returns after timeout if no signal
df.wait_for_signal('signal_name', 3600)  -- 1 hour timeout
```

### Sending a Signal

Use `df.signal()` with the ID returned by `df.start()`:

```sql
SELECT df.signal('instance_id', 'signal_name', '{"data": "value"}');
```

Call `df.signal()` in a read-write transaction. It locks the instance row
`FOR KEY SHARE` until the transaction ends so retention cannot remove the
target during the send. This requires `UPDATE` on at least one column of
`df.instances`. `df.grant_usage()` includes it; a role with only `SELECT`
on the table gets SQLSTATE `42501`. If `df.instances` already shows you a
finished workflow, the call raises `55000` before any of this applies. If you
still see it as `running`, because your snapshot is older or the status was
reset, the lock comes first and a role with only `SELECT` gets `42501`.

`df.signal()` raises SQLSTATE `55000` if the workflow has already completed,
failed or been cancelled. It checks both `df.instances` and the engine, so you
can get this error while your transaction still sees the instance as `running`:
under `REPEATABLE READ`, for example, the workflow may have finished after your
snapshot was taken. The workflow can also finish between the check and delivery,
so `OK` does not confirm consumption. The signal is enqueued separately:
rolling back the caller's transaction does not retract it. If another session
has locked the engine's queue table, the call waits up to 30 seconds, then
raises an error without queuing the signal.

If one statement signals several instances, the first `55000` stops the
statement. Earlier sends stay enqueued and later instances get nothing.
Retrying the whole statement can send duplicates. Send each signal in its
own transaction, or catch `object_not_in_prerequisite_state` per instance
in PL/pgSQL.

**Parameters:**
- `instance_id` - The durable function instance ID (required)
- `signal_name` - Name used by the matching `df.wait_for_signal()` call
- `signal_data` - Optional signal payload text (defaults to `'{}'`). Valid JSON is preserved as JSON; other text is delivered as a JSON string.

### Signal Delivery

**`OK` means the engine accepted the signal, not that a wait received it.**
For example, the workflow can finish before the engine delivers it.

For newly loaded workflows, a signal can satisfy a later wait, even across
a loop restart. Each recipient consumes messages in order by signal name.
A retry is a new message. Workflows loaded before the upgrade still need
a matching wait in place when a signal arrives, or the engine drops it.

At a loop restart, each recipient keeps its **oldest 100 unmatched messages
across all signal names combined**. It discards newer unmatched messages
beyond that limit, even if `df.signal()` returned `OK` for each one.
In rare cases, a signal sent while a loop is restarting is also lost after
`OK`. If the workflow is still waiting for it, send it again.

**A workflow without loops can restart too, before it loads.** If it cannot
load for about five minutes, usually because the transaction that started it is
still open, it restarts, and does so again about every five minutes until it
loads. The same limit and the same rare loss apply to each restart. Before a
workflow loads, every signal counts as unmatched.

If two active parallel branches can wait on `approval`, each gets one copy.
Their parent does not also get a copy for a later `approval` wait. All
copies are enqueued in one transaction.

**Wait for the branch to start.** `df.join()` and `df.join3()` branches,
`df.race()` branches, non-root loops and the bodies of `continue_on_failure`
loops run as child workflows. A signal sent before a child exists cannot
reach it. Wait until the
[branch's signal node is running](#waiting-on-signals) before sending. For a
`df.race()` branch inside a loop, that does not guarantee delivery.

If a child waits for one decision and its parent later waits for another,
**each decision must have a unique signal name**. Otherwise an early signal
can queue for the parent without warning, and a retry to the child can
approve both. A child still running after its wait can also receive a
signal it never reads, even though `df.signal()` returns `OK`.

If the recorded workflow contains a wait for the name but no active
recipient matches, `df.signal()` issues a warning and returns `OK`. There
is no such warning before the workflow loads or if even one branch matches.

If a missed signal matters, use a timeout and check `timed_out`. For a
decision that must survive a lost signal, also store it in a table and check
the table on timeout. If you resend, limit the number of attempts and stop
once the workflow passes the wait. A retry, or a reply that arrives after a
timeout, can satisfy the next wait on that name. Use a unique name per
decision. If a loop reuses a name, verify the decision ID in the payload.

### Signal Result Format

When a signal is received (or times out), the result is a JSON object:

```json
{
  "signal_name": "approval",
  "timed_out": false,
  "data": {"approved": true, "approver": "jane@acme.com"}
}
```

If the signal times out:
```json
{
  "signal_name": "approval",
  "timed_out": true,
  "data": null
}
```

### Example: Order Approval Workflow

An expired wait is not a rejection. Check `timed_out` before reading the
approver's decision.

```sql
SELECT df.start(
    'SELECT id FROM orders WHERE id = 1' |=> 'order'
    ~> (df.wait_for_signal('approval', 86400) |=> 'sig')  -- 24h timeout
    ~> df.if(
        'SELECT ($sig::jsonb->>''timed_out'')::boolean',
        'UPDATE orders SET status = ''expired'' WHERE id = $order.id',
        df.if(
            'SELECT ($sig::jsonb->''data''->>''approved'')::boolean',
            'UPDATE orders SET status = ''approved'' WHERE id = $order.id',
            'UPDATE orders SET status = ''rejected'' WHERE id = $order.id'
        )
    ),
    'order-approval'
);

-- Once the workflow is waiting, use the ID returned by df.start().
SELECT df.signal('a1b2c3d4', 'approval', '{"approved": true, "approver": "jane@acme.com"}');
```

### Example: Multi-Party Approval

Use a distinct signal name for each approver. Each branch waits up to one
hour. A timeout or a negative reply leaves the document unchanged.

```sql
SELECT df.start(
    'SELECT id FROM documents WHERE id = 1' |=> 'doc'
    ~> (df.join3(
        df.wait_for_signal('legal_approval', 3600),
        df.wait_for_signal('tech_approval', 3600),
        df.wait_for_signal('mgmt_approval', 3600)
    ) |=> 'approvals')
    ~> $sql$
        UPDATE documents SET status = 'approved'
        WHERE id = $doc.id AND (
            SELECT bool_and(reply @> '{"timed_out":false,"data":{"approved":true}}')
            FROM jsonb_array_elements($approvals::jsonb) AS decisions(reply)
        )
    $sql$,
    'multi-approval'
);

-- For a newly loaded workflow, use the returned ID to check each branch.
SELECT query::jsonb->>'signal_name' AS signal_name
FROM df.instance_nodes('a1b2c3d4')
WHERE node_type = 'SIGNAL' AND inferred_status = 'running';

-- Send each decision only once its own branch appears above.
SELECT df.signal('a1b2c3d4', 'legal_approval', '{"approved": true}');
SELECT df.signal('a1b2c3d4', 'tech_approval', '{"approved": true}');
SELECT df.signal('a1b2c3d4', 'mgmt_approval', '{"approved": true}');
```

### Example: Webhook Callback Pattern

A callback that arrives before the wait stays queued for it. A timeout means
the wait received no matching signal before its timer fired, not that the
external job failed. Record a callback timeout instead of a job failure.

```sql
SELECT df.start(
    df.http('{job_api}/start', 'POST', '{"type": "render"}') |=> 'job'
    ~> df.wait_for_signal('job_complete', 3600) |=> 'result'
    ~> df.if(
        'SELECT NOT ($result::jsonb->>''timed_out'')::boolean',
        'INSERT INTO completed_jobs VALUES ($job, $result)',
        'INSERT INTO callback_timeouts VALUES ($job, $result)'
    ),
    'webhook-job'
);

-- External system calls back via df.signal when job completes
-- (e.g., via a webhook endpoint that calls df.signal)
```

---

## Multi-Database Support

pg_durable supports local installations in multiple databases with one shared
runtime. Distinguish three roles:

- **Control database:** selected by `pg_durable.database` (default `postgres`),
    with the single runtime/provider store. Install the extension here explicitly
    and wait for worker readiness before installing satellites.
- **Origin database:** where `df.start()` is called. Each satellite has local
    `df` APIs, instances, nodes, variables, grants, and RLS, but no `_duroxide` schema.
- **Execution database:** all SQL nodes use the origin by default. An explicit
    `database` argument selects another database on the same cluster; that target
    does not need the extension unless the SQL itself calls `df` APIs.

Satellite installation requires a compatible control worker with readiness schema
version `3` (including its origin registry and protected submission accounting).
Provider migrations run only in control through the worker's `ApplyAll`;
satellite creation never creates control
automatically. The provider namespace is extension-owned, its contents are created
by `pg_durable.worker_role`, and satellite objects belong to the local installer.

### Running SQL in Another Database

```sql
-- Run a query in the 'analytics' database
SELECT df.start(
    'INSERT INTO reports (date, total) SELECT now(), count(*) FROM events',
    'daily-report',
    'analytics'
);

-- Using named parameter syntax (skip the label)
SELECT df.start(
    'SELECT 1',
    database => 'analytics'
);
```

All SQL nodes in the function execute against the specified database. The DSL itself (`~>`, `&`, `df.sql()`, etc.) is unchanged — database is purely a property of the instance.

### Key Points

- **One database per invocation.** All SQL in a single `df.start()` call targets the same database. For cross-database workflows, start separate durable functions per database, or use `dblink`/`postgres_fdw` within your SQL.
- **Origin-local defaults.** Omitting `database` (or passing NULL) uses the origin through activity routing; control-database behavior is unchanged.
- **Validated at submission time.** If the database doesn't exist, `df.start()` raises an immediate error.
- **Role isolation preserved.** The function runs as the user who called `df.start()`, not the background worker. The login role must be able to connect to the target database (`GRANT CONNECT`).
- **Local APIs and variables.** Use status, result, explain, signal, cancel, await, and listing APIs in the origin. RLS and variable capture remain local. Public IDs stay eight characters; the engine privately namespaces satellite IDs by database OID and installation UUID.
- **Local transactions.** Caller-mode starts retain local commit/rollback semantics. New-transaction starts launch in the caller's database and use a per-database admission cap. There is no cross-database atomicity between metadata, engine state, and SQL targets.

### Worker Access and Lifecycle

The default worker is the `postgres` superuser. Alternatively, provision a
[dedicated non-superuser worker](#dedicated-worker-role). Application grants,
including HTTP access, are database-local. A satellite admin granted `with_grant => true` can read
`df.metrics()` totals for **all** users and origins in the shared engine.

Dropping a satellite removes its local metadata. **Normal DROP does not wait
for arbitrary SQL/HTTP activities**, but can wait for retention to finish
deleting a workflow's history. Fresh OID/UUID checks after resource waits
and immediately before dispatch reject stale queued work, including explicit
remote SQL targets.
Admission is not atomic with DROP: a last-check-to-send race remains, and already
dispatched effects can finish after normal or forced removal. Engine
cleanup is eventual on reconciliation; an unreachable origin is not treated as
absent. There is no DDL hook or cross-database reference count.
Ordinary PostgreSQL locks held by caller transactions or user statements still
apply; removing the separate activity-long guard does not bypass those locks.

**Dropping control destroys the shared engine for every satellite.** Local
satellite metadata cannot recover that history. Remove satellites first, control
last. Origin connections are bounded by
[`pg_durable.max_origin_connections`](docs/api-reference.md#pg_durablemax_origin_connections),
not by a ceiling on database names; idle satellites have no retained origin pool.
See [Multi-Database Extension Installation](docs/multi-database-installation.md)
for design and upgrade details.

SQL retains autocommit for control, default/explicit-self satellites and remote
targets, including `VACUUM` and concurrent index creation. Preflight identity
transactions end before business SQL and do not change its timeout/isolation
settings. Runtime shutdown and server-side cancellation/quiescence remain
[known limitations](docs/multi-database-installation.md#release-blockers).
No automatic drain or administrative quiesce API is provided.

### Example: Multi-Tenant Processing

```sql
-- Process data in each tenant database
SELECT df.start(
    'CALL refresh_materialized_views()',
    'tenant-alpha-refresh',
    'tenant_alpha'
);

SELECT df.start(
    'CALL refresh_materialized_views()',
    'tenant-beta-refresh',
    'tenant_beta'
);
```

---

## Visualizing Functions

### df.explain()

Use `df.explain()` to visualize function structure. It works in two modes:

**1. Live Instance** - Pass an instance ID to see execution status:

```sql
SELECT df.explain('a1b2c3d4');
```

Output shows status markers for each node:
```
Instance: a1b2c3d4 (my-job)
Status:   ✓ Completed
Output:   {"result": 42}

SQL |=> 'step1': SELECT 1                    ✓ Completed
→ SQL |=> 'step2': SELECT 2                  ✓ Completed
→ SQL: INSERT INTO results...               ✓ Completed
```

**2. Dry-Run Preview** - Pass a DSL expression to visualize without executing:

```sql
SELECT df.explain(
    'SELECT 1' |=> 'a'
    ~> 'SELECT 2' |=> 'b'
    ~> df.if(
        'SELECT $a > 0',
        'SELECT ''yes''',
        'SELECT ''no'''
    )
);
```

Output shows the graph structure:
```
SQL |=> 'a': SELECT 1
→ SQL |=> 'b': SELECT 2
→ IF
    ✓ then:
      SQL: SELECT 'yes'
    ✗ else:
      SQL: SELECT 'no'
```

### Status Markers

| Marker | Meaning |
|--------|---------|
| `✓ Completed` | Node finished successfully |
| `✗ Failed` | Node encountered an error |
| `⏳ Running` | Node currently executing |
| `○ Pending` | Node waiting to execute |

### Visualizing Complex Structures

**ETL Pipeline with Parallel Validation:**

```sql
SELECT df.explain(
    'SELECT * FROM staging WHERE status = ''pending'' LIMIT 1' |=> 'record'
    ~> df.if(
        'SELECT $record IS NOT NULL',
        'UPDATE staging SET status = ''validating'' WHERE id = $record.id'
            ~> df.join(
                'SELECT validate_schema($record.data)' |=> 'schema_ok',
                'SELECT validate_rules($record.data)' |=> 'rules_ok'
            )
            ~> df.if(
                'SELECT $schema_ok AND $rules_ok',
                'INSERT INTO target SELECT * FROM staging WHERE id = $record.id'
                    ~> 'UPDATE staging SET status = ''loaded'' WHERE id = $record.id',
                'UPDATE staging SET status = ''failed'' WHERE id = $record.id'
            ),
        'SELECT ''no pending records'''
    )
);
```

Output:
```
SQL |=> 'record': SELECT * FROM staging WHERE status = 'pending' LIMIT 1
→ IF
    ✓ then:
      SQL: UPDATE staging SET status = 'validating' WHERE id = $record.id
      → JOIN (2)
          ║ branch 1:
            SQL |=> 'schema_ok': SELECT validate_schema($record.data)
          ║ branch 2:
            SQL |=> 'rules_ok': SELECT validate_rules($record.data)
      → IF
          ✓ then:
            SQL: INSERT INTO target SELECT * FROM staging WHERE id = $record.id
            → SQL: UPDATE staging SET status = 'loaded' WHERE id = $record.id
          ✗ else:
            SQL: UPDATE staging SET status = 'failed' WHERE id = $record.id
    ✗ else:
      SQL: SELECT 'no pending records'
```

**Cron Job with Cleanup Loop:**

```sql
SELECT df.explain(
    df.loop(
        df.wait_for_schedule('0 * * * *')
        ~> 'DELETE FROM logs WHERE created_at < now() - interval ''7 days''' |=> 'deleted'
        ~> df.if(
            'SELECT $deleted > 0',
            'INSERT INTO audit (action, count) VALUES (''cleanup'', $deleted)',
            'SELECT ''nothing to clean'''
        )
    )
);
```

Output:
```
LOOP
    ↻ body:
      WAIT_SCHEDULE '0 * * * *'
      → SQL |=> 'deleted': DELETE FROM logs WHERE created_at < now() - interval '7 days'
      → IF
          ✓ then:
            SQL: INSERT INTO audit (action, count) VALUES ('cleanup', $deleted)
          ✗ else:
            SQL: SELECT 'nothing to clean'
```

**Daily Midnight Order Archive (from Examples section):**

```sql
-- Visualize the daily-order-archive function before starting it
SELECT df.explain(
    df.loop(
        df.wait_for_schedule('0 0 * * *')
        ~> 'SELECT COUNT(*) as cnt FROM playground.orders 
            WHERE status = ''completed'' 
            AND processed_at < now() - interval ''7 days''' |=> 'to_archive'
        ~> df.if(
            'SELECT $to_archive > 0',
            'UPDATE playground.orders SET status = ''archived'' 
             WHERE status = ''completed'' 
             AND processed_at < now() - interval ''7 days''' |=> 'archived'
                ~> 'INSERT INTO playground.logs (msg, level) 
                    VALUES (''Archived '' || $archived || '' orders'', ''info'')',
            'INSERT INTO playground.logs (msg) 
             VALUES (''No orders to archive'')'
        )
    )
);
```

Output:
```
LOOP
    ↻ body:
      WAIT_SCHEDULE '0 0 * * *'
      → SQL |=> 'to_archive': SELECT COUNT(*) as cnt FROM playground.orders WHERE status = 'completed' AND processed_at < now() - interval '7 days'
      → IF
          ✓ then:
            SQL |=> 'archived': UPDATE playground.orders SET status = 'archived' WHERE status = 'completed' AND processed_at < now() - interval '7 days'
            → SQL: INSERT INTO playground.logs (msg, level) VALUES ('Archived ' || $archived || ' orders', 'info')
          ✗ else:
            SQL: INSERT INTO playground.logs (msg) VALUES ('No orders to archive')
```

---

## Monitoring

`df.list_instances()` (both overloads), `df.instance_info()` and `df.metrics()`
are best-effort reads. If a satellite cannot resolve the control store, they
emit a warning rather than aborting the SQL statement. `df.list_instances()`
still returns the local rows, without the fields that come from the engine. The
other two return no rows, which is not proof that the instance does not exist or
that metrics are zero. Retry after control connectivity recovers.
`df.instance_executions()` intentionally remains strict: a history lookup failure
raises an error rather than looking like an instance with no execution history.
Submission, signal and cancellation operations also retain their strict errors.

### List All Instances

`df.list_instances` has two overloads, selected by argument count: a **basic** form (0–2 args) returning 6 columns, and a **paginated** form (3–4 args) returning 9 columns (adding `created_at`, `completed_at`, `next_cursor`). To reach the paginated form, pass at least three arguments, using `NULL` for filters you want to skip.

```sql
-- Basic overload (6 columns: instance_id, label, function_name, status, execution_count, output)

-- All instances (most recent 100)
SELECT * FROM df.list_instances();

-- Filter by status (lowercase)
SELECT * FROM df.list_instances('running');
SELECT * FROM df.list_instances('completed');
SELECT * FROM df.list_instances('failed');

-- With a page size
SELECT * FROM df.list_instances(NULL, 10);

-- Paginated overload (9 columns: the six above plus created_at, completed_at, next_cursor)

-- Filter by label (issue #87) — three args selects the paginated overload
SELECT * FROM df.list_instances(NULL, 100, 'nightly-report');
```

**Basic overload columns:** `instance_id`, `label`, `function_name`, `status`, `execution_count`, `output`

**Paginated overload columns:** the six above plus `created_at`, `completed_at`, `next_cursor`

`created_at` and `completed_at` are the submission and termination timestamps
from `df.instances`. `completed_at` covers success, failure and cancellation.
Older failures or cancellations can have a `NULL` timestamp. Rows are returned
newest-first (`created_at DESC`, then `id` as a stable tiebreaker).

#### Paginating large result sets (issue #146)

The **paginated overload** uses keyset (cursor) pagination. Each page carries a `next_cursor` value (identical on every row of the page); pass it back as the `after_cursor` argument to fetch the next page. `next_cursor` is `NULL` on the final page. (The basic 0–2 argument form does not return `next_cursor` — pass at least three arguments to paginate.)

```sql
-- Page 1: three args (NULL status, limit 50, NULL label) selects the paginated overload
SELECT instance_id, status, next_cursor
FROM df.list_instances(NULL, 50, NULL);

-- Page 2: pass page 1's next_cursor as the 4th argument
SELECT instance_id, status, next_cursor
FROM df.list_instances(NULL, 50, NULL, '323032362d...');
```

Filters (`status_filter`, `label_filter`) are sticky across pages — keep passing the same filter values along with the cursor. The cursor is opaque; pass it back verbatim. A malformed cursor raises an error rather than silently restarting from page 1.

Both overloads include instances waiting for their first dispatch. The engine
registers an instance at dispatch, not at `df.start()`. Until then,
`function_name`, `execution_count`, and `output` are `NULL`.

If a satellite cannot resolve the control store, or the monitoring connection or
the engine metadata query fails, PostgreSQL emits a warning and these three
fields are `NULL` for every row on the page.
Even for a completed instance, `NULL` output in that case means the result
could not be read. The paginated form still returns `next_cursor` when
another page exists.

> **Page-size limit:** `limit_count` is capped by the `pg_durable.list_instances_max_limit` GUC (default `1000`). A request for more rows than the cap raises an error instead of being silently truncated — lower `limit_count` or use the paginated overload (`after_cursor`/`next_cursor`) for larger result sets. A superuser can raise the cap at runtime (`ALTER SYSTEM SET pg_durable.list_instances_max_limit = …; SELECT pg_reload_conf();`); by default ordinary callers cannot change it. See [docs/api-reference.md](docs/api-reference.md#pg_durablelist_instances_max_limit).

### Instance Details

```sql
SELECT * FROM df.instance_info('a1b2c3d4');
```

**Columns:** `instance_id`, `label`, `function_name`, `function_version`, `current_execution_id`, `status`, `output`

### Execution History

For loops and retried functions, see the execution history:

```sql
-- Last 5 executions (default)
SELECT * FROM df.instance_executions('a1b2c3d4');

-- Last 20 executions
SELECT * FROM df.instance_executions('a1b2c3d4', 20);
```

**Columns:** `execution_id`, `status`, `event_count`, `duration_ms`, `output`

### Function Nodes

See the function graph structure, one row per node, with both the stored status
and a derived status that interprets the durable-execution state model:

```sql
SELECT * FROM df.instance_nodes('a1b2c3d4');
```

**Columns:** `node_id`, `node_type`, `query`, `result_name`, `left_node`, `right_node`, `status`, `result`, `status_details`, `inferred_status`, `inferred_status_from_ancestor_id`, `updated_at`

- **`status`** — the status physically stored on the node: `pending`, `running`,
  `completed`, or `failed`.
- **`result`** — JSON payload returned as text for compatibility. Cast when
    using JSON operators: `result::jsonb->...`.
- **`status_details`** — JSON execution metadata written by the worker (the
    `execution_id` generation stamp), returned as text for compatibility. Cast when
    using JSON operators: `status_details::jsonb->...`. You normally do not read
    this directly; it is what `inferred_status` is derived from.
- **`inferred_status`** — the stored status reinterpreted top-down from the root
  node. It adds one derived value, **`skipped`**, and reconciles loop re-entry:
  - `skipped` means the workflow no longer expects work from this node in
    the current generation. An untaken `df.if()` arm may never have started;
    a losing `df.race()` arm or a cancelled step may have been interrupted.
    **This is not proof that nothing ran.** SQL may already have committed.
  - A node from an earlier loop iteration can read `pending` when a new
    iteration supersedes its stored outcome.
  - If `df.cancel()` cancels the instance or the instance fails, nodes that
    would otherwise read `running` or `pending` read `skipped`. Only
    `completed` and `failed` outcomes from the current generation keep
    those inferred statuses.
- **`inferred_status_from_ancestor_id`** — when `inferred_status` was *derived*
  from an ancestor (a `skipped` branch, or a superseded loop node), this names the
  ancestor node that drove the inference; otherwise `NULL`.

> This is read-time interpretation only — it does not change how the graph
> executes. `df.race()` still abandons the losing branch and `df.join()` still
> waits for every branch; `inferred_status` only changes how those outcomes are
> *reported*.

#### Node state transitions

```mermaid
stateDiagram-v2
    [*] --> pending
    pending --> running: scheduled (written)
    running --> completed: success (written)
    running --> failed: error (written)

    pending --> skipped: abandoned branch / df.cancel() / instance failure (derived)
    running --> skipped: abandoned branch / df.cancel() / instance failure (derived)
    completed --> pending: superseded by newer execution (derived)
    failed --> pending: superseded by newer execution (derived)
    completed --> skipped: earlier iteration, instance cancelled or failed (derived)
    failed --> skipped: earlier iteration, instance cancelled or failed (derived)

    classDef physical fill:#dfd,stroke:#080;
    classDef derived stroke-dasharray: 5 5,fill:#eee;
    classDef hybrid fill:#dfd,stroke:#080,stroke-dasharray: 5 5;
    class running,completed,failed physical
    class skipped derived
    class pending hybrid
```

**Written** transitions change `df.nodes.status`. **Derived** transitions
change only what `df.instance_nodes()` and `df.explain()` display.
`df.start()` writes `pending`, but `pending` can also mean that a later loop
iteration has not yet reached a node whose stored outcome belongs to an
earlier iteration.

An ancestor failure, an untaken branch or a lost race can leave a node
`skipped`. After `df.cancel()` or instance failure, even an earlier loop
outcome reads `skipped` instead of `pending`.

The instance can also end without a final node update.
In that case, even without a deciding ancestor or a change to `execution_id`,
an unfinished node reads `skipped`. A stored `running` step may have been
interrupted after its SQL committed; a stored `pending` step may never have
started.

### Detecting What an Instance is Waiting On

An instance with status `'running'` may be actively processing or blocked waiting for an external event (signal, schedule, or timer). Use `df.instance_nodes()` to inspect what an instance is waiting on.

#### Waiting on Signals

To find signal nodes reported as running:

```sql
SELECT n.node_id,
       n.query::jsonb->>'signal_name' AS signal_name,
       n.inferred_status
FROM df.instance_nodes('a1b2c3d4') AS n
WHERE n.node_type = 'SIGNAL'
  AND n.inferred_status = 'running';
```

Parallel branches can wait for several signals at once. In a newly loaded
workflow, a row here normally means that the branch has started and can receive
its signal. A `df.race()` inside a loop is an exception: a branch that lost an
earlier iteration can still show `running` before the next iteration's branch
exists. A signal sent then reaches neither, so use a timeout and resend.

In a workflow loaded before the upgrade, this is **not a readiness check**: the
worker marks a node `running` before the engine registers the wait, so a signal
sent as soon as the row appears can still miss it. See
[Signal Delivery](#signal-delivery).

#### Waiting on Schedules and Timers

Similarly, detect timer and schedule waits:

```sql
-- Waiting on cron schedule
SELECT n.node_id,
       n.query::jsonb->>'cron_expr' AS cron_schedule,
       n.inferred_status
FROM df.instance_nodes('a1b2c3d4') AS n
WHERE n.node_type = 'WAIT_SCHEDULE'
  AND n.inferred_status = 'running';

-- Waiting on timer (sleep)
SELECT n.node_id,
       n.query::text AS duration_seconds,
       n.inferred_status
FROM df.instance_nodes('a1b2c3d4') AS n
WHERE n.node_type = 'SLEEP'
  AND n.inferred_status = 'running';
```

This is useful for dashboards and operational queries that need to understand why a running instance is not making progress.

---

### System Metrics (Explicit Grant Required)

```sql
-- Fresh installs require an admin grant, including df.grant_usage(..., with_grant => true).
SELECT * FROM df.metrics();
```

**Columns:** `total_instances`, `running_instances`, `completed_instances`, `failed_instances`, `total_executions`, `total_events`

> **Note:** `df.metrics()` returns aggregate totals for the shared engine across
> all users and origins, even when called from a satellite. Ordinary
> `df.grant_usage('role')` omits it; `with_grant => true` grants it automatically
> along with local delegation rights. Granting satellite administration therefore
> also exposes all-engine totals. A direct `EXECUTE` grant is another explicit
> opt-in. `df.list_instances()` remains local and RLS-scoped.
> For older installations that retain `PUBLIC EXECUTE`, see
> [Hardening Upgraded Installs](#hardening-upgraded-installs).

### Database Usage Statistics

Use `df.usage_stats` to see how many workflows this database retains, how many
were created in the last 24 hours, and which features their graphs use. Unlike
`df.metrics()`, this view covers **all roles in the current database only**.
It reads local history on demand and neither stores nor sends snapshots.

```sql
-- As the administrator, grant access to an existing monitoring role.
GRANT USAGE ON SCHEMA df TO monitor_role;
GRANT SELECT ON df.usage_stats TO monitor_role;

SELECT stats FROM df.usage_stats;

-- How many retained workflows contain a loop?
SELECT COALESCE((stats #>> '{node_types,LOOP,instances}')::bigint, 0) AS workflows_with_loops
FROM df.usage_stats;
```

The reader needs no access to individual workflows. `df.grant_usage()` does not
grant this view, even with `with_grant => true`. The [JSON document](docs/api-reference.md#dfusage_stats-view)
contains counts and a format version, not names, identifiers, timestamps, or
workflow content. Grant access only to roles trusted to see database-wide
activity, including small counts.

Counts describe **retained graphs, not executions**. A loop with two SQL steps
counts as one instance containing two SQL nodes, however often it runs. Even an
untaken branch contributes its nodes. Cleanup can lower counts, including the
24-hour count, so don't sum successive snapshots. Each query scans retained
instances and nodes.

### Quick Status Check

`df.status()` and `df.result()` take an **`instance_id`** (returned by `df.start()`), **not** a label. Passing a label returns `NULL`.

```sql
-- Status only (lowercase: 'pending', 'running', 'completed', 'failed', 'cancelled')
SELECT df.status('a1b2c3d4');

-- Result only
SELECT df.result('a1b2c3d4');
```

If you started the run with a label, resolve the label to an `instance_id` first:

```sql
-- Status for a labeled run
SELECT df.status(instance_id)
FROM df.list_instances()
WHERE label = 'my-job';
```

If you reuse a label across runs, multiple instances can match — pass the specific `instance_id` you want.

### Worker Liveness

In the **control database**, check whether the background worker is alive and healthy:

```sql
SELECT started_at, last_seen_at,
       now() - last_seen_at AS time_since_last_heartbeat
  FROM df._worker_epoch;
```

- `time_since_last_heartbeat` under three heartbeat intervals (15 seconds by default) → worker is alive
- No rows in `df._worker_epoch` → the worker hasn't published a heartbeat yet

The background worker updates `last_seen_at` in control every
`pg_durable.heartbeat_interval` seconds (5 by default). An empty satellite
`df._worker_epoch` is normal; satellites do not have separate workers.

A stale timestamp can also mean the heartbeat could not update the row.
Check the PostgreSQL log for heartbeat errors. A timeout or connection error
does not stop the runtime; the worker tries again at the next heartbeat.
If the initial write fails, the worker still checks its identity and detects
extension replacement, but the timestamp can remain missing or stale until
the next initialization.

Each heartbeat commits a small write, even when no workflows are running. To
reduce that load on an idle server, raise the interval and scale your liveness
threshold with it:

```ini
# postgresql.conf — requires a restart
pg_durable.heartbeat_interval = 60
```

The worker also notices `DROP EXTENSION` through its heartbeat and checks for
`CREATE EXTENSION` at the same interval, so a longer interval can delay
readiness after `CREATE EXTENSION` by up to one interval. Until the worker is
ready, `df.start()` reports that it is not yet initialized.

### Automatic Reconciliation

pg_durable tracks each workflow in its own `df` tables, while the durable engine
keeps workflow state in a separate schema. To keep those two stores consistent —
and to keep `df.instances`/`df.nodes` from growing without bound — the background
worker runs a **best-effort reconciliation pass**:

- **Repairs stale workflow statuses.** If an execution ended without updating
  `df.instances`, the worker changes `pending` or `running` to the engine's
  outcome (`completed`, `failed`, or `cancelled`). The execution must have
  ended at least a minute ago. The worker verifies the recorded graph root
  or submission transaction and leaves ambiguous matches alone, including
  older histories without that evidence. A cancellation before graph loading
  can leave a start made inside a savepoint pending if the cancellation
  transaction rolls back. The worker skips locked rows until a later
  pass and never overwrites a terminal status. It does not rerun steps or
  recreate missing results. Each repair logs the instance ID, status and
  engine completion time at `LOG` level.
  If a workflow's history is unreadable, the worker logs its ID instead and
  leaves its status alone. Calling `df.cancel()` still restores the outcome that
  the engine recorded.

  Repair restores the engine's `completed_at`; it does not restart the
  retention window. If that time is already more than
  `pg_durable.retention_days` ago, the next retention pass removes the
  repaired row. A client polling less often may miss the terminal status.
- **Removes expired terminal instances.** Old **terminal** instances (status
  `completed`, `failed`, or `cancelled`) and their `df.nodes` rows are deleted,
    along with their engine records. Retention does not remove running or pending
    instances from an existing installation, regardless of age.
- **Reclaims orphaned engine records.** `df.start()` writes the `df` rows in the
  caller's transaction but hands the workflow to the engine over a separate
  connection; if that transaction **rolls back**, the `df` rows vanish while the
  engine keeps an inert record (it can never load its rolled-back graph, so it
  ends up failed). Reconciliation deletes such df-less engine records once they
  age past `retention_days`. Anything the engine is still tracking with a live
  `df` row is left untouched, and so is a start whose transaction is still open.

After the corresponding engine work, history, and origin metadata are gone,
reconciliation removes the protected submission record and frees its retained
quota capacity. This includes submissions whose caller transaction or savepoint
rolled back. Failed metadata cleanup delays retained-capacity release, but does
not make retired work consume active capacity again.

Satellite maintenance visits `_origins` registrations made by activity routing for
submitted work, in bounded batches under the shared origin connection budget.
Registration is not synchronous with `df.start()`; unused installations are not
discovered by an all-database scan. After confirmed removal or replacement,
bounded reconciliation cancels running roots without waiting for retention;
terminal engine deletion still respects retention. Connection failures defer
cleanup rather than establish absence. Control removal is destructive to every
origin's engine state. Both control and satellite retention advance through
bounded pages even when every candidate's engine record is still running.
Those instances keep their engine records and `df` rows and are revisited on a
later scan, without blocking cleanup of later eligible instances.
Once a scan begins, unfinished pages continue after a 100 ms yield rather than
waiting for another `reconcile_interval`. Each slice visits one registered origin
for at most one retention page and 100 status checks. Other origins
get a turn before a busy origin resumes. Only age-expired or over-limit
rows consume the retention candidate budget. Legacy orphan candidates exclude
satellite roots and children in SQL before their bounded page is loaded into memory.
The worker also discovers satellite installations from their submissions,
even when the first workflow is cancelled before an activity starts.

Metadata queries have server-side deadlines. In each slice, satellite status
repair and retention get 15 seconds each. For retention, that covers
connection setup, candidate selection, timer cleanup and readiness checks.
Once a history delete starts, the worker finishes it before rotating to the
next origin, even if this takes longer. The candidate limit bounds
materialized rows, not every row PostgreSQL might examine when determining
the newest retained set.
Satellite retention skips locked or changed rows and applies the same
workflow and timer checks as control retention. Slow or unavailable
origins are deferred without being presumed removed.
Confirmed removed/replaced registrations are eventually deleted only when no
matching engine instances, executions, history, queues or locks remain. Concurrent
activity registration is serialized with that deletion.

With reconciliation enabled, the first scan is due one interval or 60 seconds
after worker startup, whichever comes first. Connection retries count toward
that time. Reinitializing the runtime in the same worker process keeps the
scheduled deadline. If it has passed, the worker starts a new scan once the
runtime is ready.

Two Postmaster-context GUCs govern it (set in `postgresql.conf`, restart to apply):

```ini
# Idle interval between reconciliation scans; unfinished pages continue promptly.
# 0 disables reconciliation, including continuation slices.
pg_durable.reconcile_interval = 3600

# Days a terminal instance is retained before reconciliation removes it (and its
# engine record); also the age bound for reclaiming orphaned engine records.
# 0 removes terminal instances as soon as the next pass runs.
pg_durable.retention_days = 30
```

Retention combines the age window with two fixed limits:

- **Per submitting role:** each role can retain its newest 10,000 terminal
  instances in each database. Another role reaching 10,000 completions does
  not by itself displace that history.
- **Per database:** after applying the per-role limit, the worker keeps
  the newest 100,000 remaining terminal instances across all roles. Above
  that ceiling a busy role can still displace another role's history.

A run beyond either limit is eligible for removal even if it ended only
minutes ago. `retention_days` still applies below both limits. The worker
sets the age and count cutoffs once per database scan, so later completions
do not displace history between pages. An instance counts as soon as
`df.instances` shows that it finished, even while the engine still has work
for it. Instance IDs break timestamp ties, with larger IDs kept first.
Legacy rows with neither a completion nor a creation time rank last.

If more than 4,096 roles reach 10,000 instances, or the worker runs out of
time to rank them, it checks only age for that database until the next scan.

Notes:

- Age is measured from `completed_at` when set, otherwise from `created_at`.
  If a status update repairs a finished workflow without supplying a timestamp,
  retention starts at repair time. Run `ALTER EXTENSION pg_durable UPDATE`
  in each existing installation to record future cancellations and repairs.
  `updated_at` is not used because callers can change it and would otherwise
  be able to influence what is removed.
- In control and satellite databases, retention skips locked instances and
  checks each workflow and its descendants together. A running execution,
  queued work other than timers, or an outstanding dispatch token defers
  that tree, not its peers.
- A finished workflow can leave unused timers, for example when a signal
  arrives before its timeout. The worker removes unclaimed timers only
  from the tree it checked, even if they are already due. Each transaction
  removes at most 10,000 timers. A full batch schedules another slice
  without waiting for the next scan interval. Any remaining timer defers
  its tree. Timer cleanup stays committed even if history deletion fails.
- The worker rechecks queues and dispatch tokens before deleting history.
  In control it skips instances locked or changed since timer cleanup and
  deletes engine history and `df` rows in one transaction. A failed batch
  rolls back and is retried in smaller pages.
- In a satellite, the worker locks the rows in a page that have not changed
  and holds them through the engine delete in control. It then deletes the
  satellite's `df` rows. A failed page is retried in smaller pages here too.
  With just one candidate, the worker unlocks the row and disconnects from
  the satellite while the engine delete runs. It then reconnects and deletes
  the row if it has not changed.
- If the satellite delete fails or is skipped after the engine delete, the
  page's `df` rows remain without engine history. A later slice or scan
  removes a row only while its status is still terminal and it is past a
  retention limit. If the submitting role sets `status` back to `pending` or
  `running` during the delete, retention never selects that row again, and it
  keeps counting against the retained quota. Call `df.cancel()` on it. That
  marks the row `cancelled`, and a later scan removes it.
- History deletion uses the existing Duroxide pool. The engine delete keeps
  its five-second statement timeout whenever a page has multiple
  candidates, even if only one is ready. With just one candidate, a large
  history can take as long as needed without holding up signals to other
  candidates. Lock waits remain limited to 1.5 seconds.
- A new engine message can arrive after the last check. Its acknowledgement
  may wait for the same instance's deletion to finish. If both dispatchers
  are waiting, other workflows can be delayed. A late acknowledgement
  for a finished workflow can also leave an engine execution marked
  `Running` with no instance, history or `df` row. This does not
  rerun the workflow's SQL. The orphan scan cannot find an
  execution without an instance. If the root's submission record still
  exists, it can continue to count against the retained quota.
- Reconciliation is best-effort: the worker logs failures and retries on
  later passes.
- If you need to retain terminal history beyond these limits (e.g. for auditing),
  copy the rows you care about into your own table before they age out.

---

## User Isolation & Privileges

### How Privilege Isolation Works

Durable functions **execute with the privileges of the user who submitted them**, not the background worker's privileges. This means:

- ✅ Your SQL runs as **you**, with your permissions
- ✅ You can only access tables and data **you** have access to
- ✅ Non-superusers cannot escalate privileges through durable functions
- ✅ Superusers' functions run with superuser privileges (expected behavior)

**Example:**

```sql
-- Alice creates a table she owns
CREATE USER alice;
CREATE TABLE alice_data (secret TEXT);
ALTER TABLE alice_data OWNER TO alice;

-- Alice submits a durable function
SET SESSION AUTHORIZATION alice;
SELECT df.start('SELECT * FROM alice_data');
-- ✅ This works - alice can access her own table

SELECT df.start('SELECT * FROM bob_data');
-- ❌ This fails - alice doesn't have permission
```

### How Identity Is Captured

When you call `df.start()`, pg_durable captures **one** piece of identity:

- **`current_user`** — Your effective role at the time of submission (stored as `submitted_by`)

The background worker then connects to PostgreSQL **directly as `submitted_by`** and executes your SQL with that role's privileges. There is no `SET ROLE` indirection.

**Important:** The captured role must have the `LOGIN` attribute, because the background worker authenticates as that role. If `current_user` lacks `LOGIN`, `df.start()` will reject the submission with an error.

### SECURITY DEFINER Warning

Calling `df.start()` inside a `SECURITY DEFINER` function captures the **function owner's** identity, not the caller's identity. Any SQL embedded in the `fut` argument runs later with the owner's privileges, even if an unprivileged caller supplied that SQL.

**Dangerous pattern:**

```sql
-- Admin creates a wrapper owned by a privileged role
CREATE FUNCTION run_report(q TEXT) RETURNS TEXT
LANGUAGE SQL SECURITY DEFINER AS $$
    SELECT df.start(df.sql(q), 'report');
$$;

-- Unprivileged caller supplies SQL that runs as the function owner
SELECT run_report('SELECT * FROM admin_only_table');
```

This follows normal PostgreSQL `SECURITY DEFINER` semantics: inside the function, `current_user` is the function owner, and pg_durable captures that effective role at `df.start()` time.

Avoid passing untrusted SQL, futures, or SQL fragments to `df.start()` from a `SECURITY DEFINER` context unless you explicitly intend the resulting workflow to run as the function owner. Prefer `SECURITY INVOKER` functions, fixed server-side workflow definitions, and explicit argument validation.

### Working with Roles

Since the captured role must have `LOGIN`, you cannot use `SET ROLE` to submit workflows as a `NOLOGIN` group role. Instead, grant the necessary table privileges directly to login-capable roles:

```sql
-- Grant table access to alice directly
GRANT SELECT ON analyst_reports TO alice;

-- Alice submits as herself (her own login role)
SET SESSION AUTHORIZATION alice;
SELECT df.start('SELECT * FROM analyst_reports');
-- ✅ Runs as 'alice' — alice has LOGIN and the required privileges
```

If you need multiple users to share access to the same tables, grant privileges via a group role but submit as the individual login role:

```sql
-- Create a group role and grant it to users
CREATE ROLE analysts NOLOGIN;
GRANT analysts TO alice;
GRANT analysts TO bob;

-- Grant table access to the group
GRANT SELECT ON analyst_reports TO analysts;

-- Alice submits as herself (inherits analysts privileges)
SET SESSION AUTHORIZATION alice;
SELECT df.start('SELECT * FROM analyst_reports');
-- ✅ Runs as 'alice', who inherits SELECT from 'analysts'
```

**Note:** `SET ROLE` to a `NOLOGIN` role before calling `df.start()` will fail because the worker cannot authenticate as a role without `LOGIN`.

### What Happens If a Role Is Dropped?

If the user who submitted a function is dropped **before execution**:

- The background worker will fail to connect
- The instance transitions to `failed` status
- You'll see a clear error message: `"Failed to connect as 'username'..."`

**Important:** Don't drop roles that have running or pending durable functions.

### Current Limitations

#### HTTP Requests

`df.http()` and `df.http_multipart()` share a server-wide destination policy.
Permission to use each function is checked for the submitting role, but there
are no per-role domain allowlists.

**Security model:** [pg_durable.http_security](#http-security) defaults to
`restricted` mode, which enforces a hardcoded SSRF IP blocklist and the
[HTTP domain allow-list](#http-allowed-domains), which defaults to Azure service
subdomains and `api.github.com`. Administrators can replace the domain list
with `pg_durable.http_allowed_domains` and restart PostgreSQL. This does not
relax the other restrictions or exempt superuser requests. Only the
development-only `unrestricted` mode bypasses domain and IP restrictions.

These protections apply to the built-in HTTP activities, not arbitrary SQL
functions, user-defined functions, or third-party Postgres extensions that a
workflow role can execute from SQL nodes. Administrators must manage extension
installation, function privileges, and network egress separately. See
[HTTP security](docs/http-security.md) for the full security model.

**Future:** Per-user HTTP isolation and URL allowlists are planned.

#### Cross-Instance Visibility

Row-level security (RLS) restricts each user to their own instances and nodes:

- Users can only see instances they submitted (`submitted_by = current_user`)
- `df.list_instances()`, `df.status()`, `df.result()` automatically filter to the caller's own data
- `df.cancel()` and `df.signal()` check ownership before acting — attempts on other users' instances return "Instance not found or access denied"
- Superusers bypass RLS and can see all instances (standard PostgreSQL behavior)

### What reaches the server log

The background worker writes an execution trace to the PostgreSQL server log. That log is a
different security boundary from the database: RLS does not apply to it, it is not bound by
`pg_durable.retention_days`, and it is often shipped and backed up separately.

| Trace | Contents |
|-------|----------|
| HTTP and multipart requests | Method, scheme, host, port and path. **Query-string values, userinfo and the URL fragment are redacted** in request diagnostics. Bare tokens and pairs with empty or padding-only values are redacted whole; other parameter *names* are kept. Do not put credentials in paths or parameter names. |
| HTTP request errors | Request URLs are removed from HTTP client errors; explicitly reported URLs are redacted as above. Response bodies included in 5xx errors are not redacted. |
| HTTP and multipart request headers and bodies | Not directly included in request traces. An endpoint can echo them in its response. |
| SQL nodes | The submitting role and any explicit target database, plus the fully-substituted SQL text when `pg_durable.log_workflow_sql` is on. |
| Workflow result | Successful completion logs the serialized result's size in bytes, not its contents. Retrieve the unchanged result with `df.result(id)`. |

`pg_durable.log_workflow_sql` (default `on`) controls SQL text in the worker's execution
trace. SQL cannot be reliably redacted after substitution, so this is an on/off switch.
It requires a server restart:

```ini
# postgresql.conf — omit workflow SQL text from the log
pg_durable.log_workflow_sql = off
```

Turning it off keeps the submitting role and any explicit target database in the trace, but removes
statement text. It does not suppress completion summaries, error messages, or PostgreSQL's
own statement logging. Keep credentials out of SQL even when this setting is off.

### Security Best Practices

1. **Separate the worker from application logins.** Use the [dedicated worker role](#dedicated-worker-role) to manage workflow metadata without `SUPERUSER`. Never grant its membership or provider write access to application roles.
2. **Do not put credentials in `df.vars`** — Variables are scoped per-user via RLS, but they are stored as plaintext and are copied into durable execution history. See [Variables and secrets](#variables-and-secrets)
3. **Use labels carefully** — Instance labels are visible only to the submitting user (RLS-filtered) and superusers
4. **Monitor instances** — Superusers can use `df.list_instances()` to see all users' instances; regular users see only their own
5. **Avoid unsafe `SECURITY DEFINER` wrappers around `df.start()`** — Never allow untrusted callers to supply SQL or futures to `df.start()` from a `SECURITY DEFINER` context unless definer-level execution is intentional.

### Dedicated worker role

`pg_durable.worker_role` defaults to `postgres`. To run the worker without
`SUPERUSER`, use a dedicated `LOGIN BYPASSRLS` role. It needs no role
memberships, `CREATEDB`, or `CREATEROLE`. `BYPASSRLS` lets the worker see all
users' workflow metadata; it does not grant access to any objects.

For example, for a fresh control installation in `postgres`, first create the
role as an administrator:

```sql
CREATE ROLE durable_worker LOGIN NOSUPERUSER BYPASSRLS NOINHERIT;
-- PostgreSQL 17+: prevent login and DDL event triggers in worker sessions.
ALTER ROLE durable_worker SET event_triggers = off;
```

Set `pg_durable.worker_role = 'durable_worker'` in `postgresql.conf` and restart.
Connect as the extension installer, **not** as the worker, and run:

```sql
BEGIN;
CREATE EXTENSION pg_durable;
GRANT CONNECT, CREATE ON DATABASE postgres TO durable_worker;
GRANT USAGE ON SCHEMA df TO durable_worker;
GRANT SELECT, DELETE ON df.instances, df.nodes TO durable_worker;
GRANT UPDATE (status, updated_at, completed_at) ON df.instances TO durable_worker;
GRANT UPDATE (status, result, status_details, updated_at) ON df.nodes TO durable_worker;
GRANT SELECT ON df._installation TO durable_worker;
GRANT SELECT, INSERT, UPDATE, DELETE ON df._worker_epoch TO durable_worker;
ALTER SCHEMA _duroxide OWNER TO durable_worker;
COMMIT;
```

The worker creates the engine tables **after** this transaction commits. The
current provider needs database-level `CREATE` even if its schema already
exists. On each satellite, grant `CONNECT` and the same `df` schema and
metadata privileges, but omit database `CREATE`, the epoch-table grants, and
the provider-schema ownership change. Explicitly grant `CONNECT` again when
cloning a database whose `PUBLIC` connection privilege will be revoked.
If you revoke the default `PUBLIC EXECUTE` on `df.duroxide_schema()`, also
grant the worker `EXECUTE` on that function in control.

**Converting an existing installation:** keep the existing extension and data.
As the installer, grant the metadata privileges above (skip `_installation` or
`status_details` on older schemas where absent). In control, transfer ownership
of the **verified pg_durable provider namespace and its existing tables,
sequences and functions** to the new worker, including its readiness, origins
and submission-ledger tables when present. Fresh installs use `_duroxide`;
upgraded installations may use `duroxide`. Do not reassign the installer's
unrelated objects, the extension itself, or the `df` schema. Then switch the GUC
and restart. Reapply the relevant grants when an extension update adds columns
or tables. No `ALTER EXTENSION UPDATE` is needed just to change worker identity.
The worker logs missing privileges and retries after a grant is repaired.

Keep the worker login, its schemas, provider objects, and database DDL under
trusted administration: control over engine state can direct work as other
users. Configure local authentication for the worker and submitters without
weakening remote authentication. SQL steps still connect as the submitter,
with that user's normal settings. A configured **non-superuser** worker cannot
submit workflows or execute their user steps. Finish or resubmit any workflows
under that identity before converting. The existing superuser opt-in is unchanged.

### Privilege Grants

`CREATE EXTENSION pg_durable` does **not** grant general `df` usage to `PUBLIC`.
After installing, an admin must grant application access in each origin database.
RLS ensures per-user isolation even when multiple roles share the same local grants.

**Recommended — use the built-in helper:**

```sql
-- Grant all required df privileges to a role
SELECT df.grant_usage('app_role');

-- Grant with HTTP access (opt-in)
SELECT df.grant_usage('app_role', include_http => true);

-- Grant with delegation — target role can itself call df.grant_usage/df.revoke_usage
SELECT df.grant_usage('admin_role', include_http => true, with_grant => true);
```

`df.grant_usage()` issues every GRANT a role needs to call DSL functions, submit workflows, and read results. EXECUTE is revoked from PUBLIC — only superusers and roles granted `with_grant => true` can call it. **This function is the authoritative source for the required grant set** — see the equivalent manual grants below for the full list.

This function is purely additive — it never issues REVOKE. To downgrade a role's privileges (e.g., remove HTTP access), call `df.revoke_usage()` first, then `df.grant_usage()` with the desired options.

**Upgrading variable grants (0.2.10):** `ALTER EXTENSION pg_durable UPDATE`
updates the grant helpers but leaves existing privileges unchanged. New
grants no longer include table-wide `UPDATE` or `DELETE` on `df.vars`.
Before narrowing access, replace direct deletes with `df.unsetvar()` or
`df.clearvars()` and record any delegated grants: `df.revoke_usage()`
cascades to dependent grants.

In each upgraded database, have the original grantors follow these steps:

1. **Regrant delegated administrators first**, starting at the top of the
   delegation chain. Each administrator needs the new privileges with
   `with_grant => true` before calling `df.grant_usage()` again. To narrow
   the administrator's own grant too, run `SELECT df.revoke_usage('admin_role');`
   immediately before this grant:

   ```sql
   SELECT df.grant_usage('admin_role', with_grant => true);
   ```

2. **Narrow each affected application role's access** by revoking and
   regranting it. If a cascading revoke already removed the grant, just
   restore it.

   ```sql
   SELECT df.revoke_usage('app_role');
   SELECT df.grant_usage('app_role');
   ```

Add `include_http => true` to each grant that should retain HTTP access.
Check direct grants and inherited role privileges separately.

> **Granting to `PUBLIC`:** `df.grant_usage('public')` grants every role access to
> this database's `df` installation, not other installations. This defeats the
> local deny-by-default posture. PostgreSQL does not allow `WITH GRANT OPTION`
> for `PUBLIC`, so leave `with_grant` off.

With helper definitions from 0.2.4 onward, use lowercase `'public'` to target
all roles unambiguously. PostgreSQL reserves that spelling. Starting in
0.2.10, both grant helpers also accept `'PUBLIC'` for all roles unless a
quoted role named `"PUBLIC"` exists. In that case, `'PUBLIC'` still targets
just that role. Other role names remain case-sensitive.

**Parameters:**

| Parameter | Default | Description |
|-----------|---------|-------------|
| `p_role` | *(required)* | Target role name |
| `include_http` | `false` | Enable `df.http()` and `df.http_multipart()` for URLs and endpoints (opt-in network access) |
| `with_grant` | `false` | Grant local privileges WITH GRANT OPTION and allow `df.grant_usage()` / `df.revoke_usage()` delegation. Also grants `df.metrics()`, exposing all-engine totals across users and origins even from a satellite. The caller must hold each underlying privilege WITH GRANT OPTION. |

<details>
<summary>Equivalent manual grants (for reference)</summary>

The ordinary DSL functions (`df.sql`, `df.start`, `df.status`, etc.) keep PostgreSQL's default `PUBLIC EXECUTE`, so granting `USAGE ON SCHEMA df` is the single access gate that makes them callable — no per-function `GRANT EXECUTE` is required. Only the **sensitive** functions (`df.http`, `df.metrics`, `df.grant_usage`, `df.revoke_usage`) have `PUBLIC EXECUTE` revoked at install time and must be granted explicitly.

```sql
-- Access gate: schema USAGE makes every ordinary df.* function callable
GRANT USAGE ON SCHEMA df TO app_role;
-- Optional: HTTP access (include_http => true)
-- SELECT df.grant_usage('app_role', include_http => true);

-- Optional: system-wide metrics access (also granted automatically by
--           df.grant_usage(role, with_grant => true))
-- GRANT EXECUTE ON FUNCTION df.metrics() TO app_role;

-- Optional: delegated administration (with_grant => true)
-- GRANT EXECUTE ON FUNCTION df.grant_usage(text, boolean, boolean) TO app_role;
-- GRANT EXECUTE ON FUNCTION df.revoke_usage(text) TO app_role;

-- Table privileges
GRANT SELECT ON df.instances TO app_role;
GRANT UPDATE (status, updated_at) ON df.instances TO app_role;
GRANT SELECT ON df.nodes TO app_role;
GRANT INSERT (id, label, root_node, submitted_by, database) ON df.instances TO app_role;
GRANT INSERT (id, instance_id, node_type, query, result_name, left_node, right_node, submitted_by, database) ON df.nodes TO app_role;
GRANT SELECT, INSERT (name, value), UPDATE (value) ON df.vars TO app_role;
GRANT INSERT (name) ON df._variable_removals TO app_role;
```

> With `with_grant => true`, every `GRANT` above is issued `WITH GRANT OPTION` so the role can re-delegate access.

</details>

**Delegated administration (PaaS pattern):**

In environments where application roles do not have superuser access, the superuser (or PaaS infrastructure) can delegate grant management to a non-superuser admin role:

```sql
-- Superuser or PaaS hook grants the admin role with delegation
SELECT df.grant_usage('customer_admin', include_http => true, with_grant => true);

-- The admin role (non-superuser) can now manage other roles:
SET ROLE customer_admin;
SELECT df.grant_usage('app_backend');           -- standard access
-- include_http => true requires the admin to have WITH GRANT OPTION on
-- df.http(); otherwise PostgreSQL's native privilege check blocks the grant.
SELECT df.revoke_usage('app_backend');          -- revoke when needed
```

> **Delegation note:** `with_grant => true` requires the caller to hold each underlying privilege WITH GRANT OPTION. Superusers satisfy this automatically. Delegated admins (granted via `with_grant => true`) can also create additional delegated admins, since they hold all privileges WITH GRANT OPTION.

Alternatively, create an indirection role and grant membership to application roles:

```sql
-- Create a shared role for pg_durable access
CREATE ROLE pg_durable_user NOLOGIN;
SELECT df.grant_usage('pg_durable_user');

-- Grant membership to application roles
GRANT pg_durable_user TO app_backend, etl_service;
```

> **Security note:** If a user/role has INSERT privilege on `df.nodes`, they can construct function graphs with any available node type (including powerful types like HTTP). Granular restrictions on node types are deferred to future work.

> **Note:** `GRANT EXECUTE ON ALL FUNCTIONS` only applies to functions that exist when the grant runs. After upgrading pg_durable with `ALTER EXTENSION pg_durable UPDATE`, re-run `df.grant_usage('role')` (or re-issue the manual grants) so new functions are accessible.

Users get `SELECT` and `INSERT` on `df.instances` and `df.nodes` (required for `df.start()`, `df.status()`, `df.result()`). Column-level `UPDATE` on `(status, updated_at)` allows `df.cancel()` to set status. No full `UPDATE` or `DELETE` — the identity column (`submitted_by`) and structural columns are protected.

> **Note:** `df.vars` uses per-user scoping via an `owner` column and RLS — each user can only read and write their own variables. Superusers bypass RLS but the DSL functions (`df.setvar()`, `df.getvar()`, etc.) still scope to the calling user via explicit filters. Values are stored as plaintext and are copied into durable execution history — see [Variables and secrets](#variables-and-secrets).

### Revoking Privileges

To remove a role's access, have each **original grantor** run:

```sql
SELECT df.revoke_usage('app_role');
```

`df.revoke_usage()` runs as the caller. It revokes the privileges that
grantor issued to the role: schema `USAGE`, table and column privileges,
and `EXECUTE` on sensitive functions, including `df.http()` and `df.metrics()`.
Revocation cascades to dependent grants, but independent grants from other
roles remain.

PostgreSQL treats a superuser's `REVOKE` as a revoke by the object owner.
If a delegated administrator granted access to `PUBLIC`, a superuser's call
can report success while everyone still has access. Run the revoke as that
administrator, either directly or with `SET ROLE` if authorized.

### Hardening Upgraded Installs

Upgrades preserve existing `PUBLIC` grants. Check which version of pg_durable
was first installed in the database:

- Databases upgraded from 0.1.1 retain schema and table privileges and
  `EXECUTE` on `df.http()` and `df.metrics()`.
- Databases created with 0.2.2 or 0.2.3 retain `PUBLIC EXECUTE` on
  `df.metrics()`. Any role with `USAGE` on schema `df` can then read
  engine-wide totals, even after an upgrade.

In each affected database, revoke the installation grants as the object
owner. Have any other [original grantors](#revoking-privileges) revoke their
own grants separately. Choose the procedure by the **current** `pg_durable`
version in `pg_extension.extversion`: replacing the library alone does not
update the SQL helpers.

**Using the helper:** The 0.2.2 and 0.2.3 helpers require a matching
`pg_roles` row, which the `PUBLIC` pseudo-role does not have. On those
schemas, either use the manual revokes below or update the extension first.
If replacing a pre-0.2.4 binary, drain in-flight workflows before installing
0.2.4 or later. Once the newer version is installed on the server, have the
extension owner run:

```sql
ALTER EXTENSION pg_durable UPDATE;
```

With helper definitions from **0.2.4 onward**, this removes the `PUBLIC`
grants, including `EXECUTE` on `df.http()` and `df.metrics()`:

```sql
SELECT df.revoke_usage('public');
```

**Without updating a 0.2.2 or 0.2.3 schema:** Revoke the grants directly.
Leave `EXECUTE` on ordinary functions intact; schema `USAGE` controls access
to them.

```sql
BEGIN;
REVOKE USAGE ON SCHEMA df FROM PUBLIC;
REVOKE EXECUTE ON FUNCTION df.http(text, text, text, jsonb, integer),
    df.metrics(), df.grant_usage(text, boolean, boolean), df.revoke_usage(text)
    FROM PUBLIC;
REVOKE SELECT, INSERT (id, label, root_node, submitted_by, database),
    UPDATE (status, updated_at) ON df.instances FROM PUBLIC;
REVOKE SELECT, INSERT (id, instance_id, node_type, query, result_name,
    left_node, right_node, submitted_by, database) ON df.nodes FROM PUBLIC;
REVOKE SELECT, INSERT, UPDATE, DELETE ON df.vars FROM PUBLIC;
COMMIT;
```

After either path, grant access only to the roles that need it:

```sql
SELECT df.grant_usage('app_role');
```

The 0.2.2 and 0.2.3 grant helpers also granted `df.metrics()` directly to
named roles. Revoking `PUBLIC` does not remove those grants. If the role does
not need access, have the original grantor run
`REVOKE EXECUTE ON FUNCTION df.metrics() FROM app_role;`.

---

## Connection Host

Set `pg_durable.host` in `postgresql.conf` to override the host for every PostgreSQL connection created by pg_durable:

```ini
pg_durable.host = '/var/run/postgresql'
```

This postmaster setting requires a PostgreSQL restart. When it is empty or unset, pg_durable uses `PGHOST`, falling back to `127.0.0.1` when `PGHOST` is also unset.

---

## HTTP Security

Since v0.2.9, `pg_durable.http_security` controls both HTTP activities without
rebuilding the extension. This server-wide, superuser-only Postmaster setting
requires a PostgreSQL restart; session, role, and database settings cannot
override it, and a configuration reload does not apply it.

| Mode | Policy |
|------|--------|
| `disabled` | Reject all HTTP requests, including crafted workflow nodes |
| `restricted` (default) | Require HTTPS and approved hostnames; block private IPs, proxies, and redirects |
| `unrestricted` | Permit any HTTP(S) destination, including private networks; development only |

```ini
# postgresql.conf
pg_durable.http_security = 'restricted'
```

An authorized `ALTER SYSTEM SET` can also configure the next server startup.
HTTP function privileges, TLS verification, and redirect blocking remain in
effect in both enabled modes. Pending requests and retries use the policy
active when they execute; previously recorded results replay normally.

The former HTTP Cargo features are no longer accepted. The default preserves
the former Azure/GitHub policy. Installations previously built without HTTP
support must explicitly select `disabled` before restarting with the new
binary to keep HTTP blocked. See
[Upgrade & Migration](docs/http-security.md#upgrade--migration) for the
replacement settings.

---

## HTTP Allowed Domains

Since v0.2.9, administrators can replace the destination allow-list for
`df.http()` and `df.http_multipart()` in restricted mode:

```ini
# postgresql.conf
pg_durable.http_security = 'restricted'
pg_durable.http_allowed_domains = 'api.github.com, *.blob.core.windows.net'
```

This server-wide **Postmaster-context** setting requires a PostgreSQL restart.
It can also be configured through an authorized `ALTER SYSTEM SET`; a reload
alone does not apply it. All users can inspect the active list with
`SHOW pg_durable.http_allowed_domains`, but sessions and roles cannot override it.

Use comma-separated hostnames. `api.example.com` matches only that host;
`*.example.com` matches subdomains at any depth, but not `example.com` itself.
Whitespace around entries is ignored, matching is case-insensitive, and
internationalized hostnames can use UTF-8 or ASCII/Punycode. Do not include
URLs, ports, IP addresses, or trailing dots.

**The configured list replaces all defaults.** Without an override,
restricted mode permits the Azure service subdomains and `api.github.com`.
Test domains such as `httpbingo.org` must be explicitly included when needed.
An empty list (`''`) denies every domain in restricted mode. Malformed lists
are rejected as a whole; an invalid startup value prevents PostgreSQL from
starting rather than silently restoring defaults.

This setting does not enable HTTP in disabled mode, and unrestricted mode
bypasses it even when it is empty. The HTTPS
requirement, IP blocklist, proxy and redirect restrictions, and HTTP function
privileges are unchanged. After restart, pending requests and retries use the
new list. See [HTTP security](docs/http-security.md#5-layer-2-endpoint-allow-list)
for the full syntax and default domain list.

---

## Instance Limits

`df.start()` checks two quotas before creating an instance or enqueueing work:

| Setting | Default | Counts |
|---------|---------|--------|
| `df.max_concurrent_per_user` | `100` | Instances not yet terminal in the durable engine, including queued, sleeping, looping, and signal-waiting workflows |
| `df.max_instances_per_user` | `10000` | Retained submissions, including rolled-back starts and completed, failed, and cancelled workflows |

Each quota applies to the **submitting role (`current_user`) in the origin
database**. `SET ROLE` and `SECURITY DEFINER` affect that identity just as they
affect workflow execution. An explicit SQL target database does not move the
quota to that database. Superuser submission identities bypass both quotas,
but still require `pg_durable.enable_superuser_instances = on`.

Both settings accept integers from `0` to `2147483647`; `0` disables that
individual quota. They are superuser-settable (`SUSET`) and can be changed
without a restart. For example, an administrator can set defaults for new
connections by an application role:

```sql
ALTER ROLE app_user IN DATABASE appdb SET df.max_concurrent_per_user = 200;
ALTER ROLE app_user IN DATABASE appdb SET df.max_instances_per_user = 25000;
```

Server settings in `postgresql.conf` or `ALTER SYSTEM` take effect on reload.
Session `SET` overrides affect `'caller'` starts. **`transaction_mode => 'new'`
uses the separate session's role/database/server defaults**, not the caller's
session overrides. Configure those defaults to apply the same policy to both
modes; `SET ROLE` alone does not load a role's connection defaults.

At a quota, the call fails with SQLSTATE `53400` (`configuration_limit_exceeded`)
and a `HINT` identifying the relevant setting. Finishing work frees concurrent
capacity once the engine records the terminal state. Cancellation releases it
after the engine processes the request, not immediately when `df.cancel()`
returns. Changing the displayed instance status does not release capacity.
Neither rollback, completion, nor cancellation frees retained-instance capacity.
Capacity is freed when [automatic reconciliation](#automatic-reconciliation)
removes the engine state and protected submission accounting. If reconciliation
is disabled, or retained work has not aged out, an administrator must adjust
retention or raise the quota.

The default retained quota equals reconciliation's per-role 10,000-terminal-instance
retention cap. A role with 10,000 recent instances can therefore remain blocked
until its history ages out under `pg_durable.retention_days` (30 days by default);
running reconciliation alone need not free a slot. Tune the quota for the
expected submission volume and retention window before deploying. Retention
settings require a restart; the quota itself can be changed at runtime.

Concurrent starts by the same role in the same database wait for the preceding
**submitting transaction** to commit or roll back before checking capacity.
They do not wait for workflows to finish. Keep submitting transactions short
and use PostgreSQL `lock_timeout` to bound admission waits. Counts include
current committed rows and the caller's own changes even under `REPEATABLE READ`
or `SERIALIZABLE`. Rollback, including rollback to a savepoint, releases the
transaction lock and discards the graph, but does not erase submission accounting:
engine enqueue commits independently. Rolled-back starts consume active capacity
until the engine records their failure and retained capacity until reconciliation
removes their engine state and accounting. Quota counts can therefore exceed the
number of visible `df.instances` rows.

When workflow SQL calls `df.start()`, the nested call waits in PostgreSQL's
lock queue for up to 1.5 seconds, or less if `lock_timeout` is shorter and
nonzero. If another transaction by the same role in the same database holds
the quota lock longer, `df.start()` raises `55P03` (`lock_not_available`)
before submitting the child. An uncaught timeout fails the SQL step, and
pg_durable does not retry it. The 1.5-second cap does not apply to ordinary
client sessions.

Keep transactions that call `df.start()` short. Avoid starting many children
from parallel branches in one long SQL statement: the first branch to acquire
the lock keeps it until its transaction ends.

Perform business-table updates before starting workflows when possible, and
avoid leaving submitting transactions idle. Consider PostgreSQL
`idle_in_transaction_session_timeout` as well as `lock_timeout`. Applications
must retry entire transactions on deadlock or serialization failures; admission
adds another lock/read to transactions, including workflow SQL that starts
other workflows. Both quotas must be `0` to disable admission locking.

Do not follow a `'caller'` start with a `'new'` start for the same role and
database while the caller transaction remains open: the separate session waits
on the caller's admission lock and eventually hits its 30-second timeout.
Commit or roll back the caller transaction first.

These are instance quotas, not calls-per-second or byte limits. They do not
bound an individual graph's size or history. Changing a quota does not cancel
or delete existing work; it only controls admission of new instances. The
defaults also apply after a binary-only upgrade, without `ALTER EXTENSION UPDATE`.
Existing workflows whose SQL calls `df.start()` also encounter the new limits;
an over-quota SQL step can fail its enclosing workflow.

Fresh 0.2.10 installations include an owner-leading index for quota checks.
Run `ALTER EXTENSION pg_durable UPDATE TO '0.2.10'` to add it on an existing
installation. Binary-only upgrades still enforce quotas, but the local count
can scan other roles' history until the index is installed. Active accounting
also checks the role's retained IDs against the engine, so larger histories
increase admission cost even with the index. Measure representative workloads
before substantially raising retention or quotas. Disabling the active quota
skips execution-status lookups, but retained accounting still reads the protected
submission ledger. Disabling both quotas skips admission checks. Successful
enqueues are recorded even while limits are disabled.

---

## Connection Limits

pg_durable uses separate limits for control management, provider, origin metadata,
SQL execution, and independent-start connections.

### Connection Architecture

The main connection categories are:

| Category | Purpose | GUC | Default |
|----------|---------|-----|---------|
| **Management pool** | Control metadata, origin lookup and registration | `pg_durable.max_management_connections` | 6 |
| **Origin routes** | Satellite metadata connections, shared by activities and maintenance | `pg_durable.max_origin_connections` | 12 |
| **Duroxide pool** | Orchestration history, work queues, retention ranking and history deletion | `pg_durable.max_duroxide_connections` | 10 |
| **User-execution** | SQL steps, HTTP credential lookups and response sink writes as the submitting user | `pg_durable.max_user_connections` | 10 |
| **New-start loopback** | Extra launch sessions in the caller's database, capped per database | `pg_durable.max_new_transaction_starts` | 2 |

The worker also has a dedicated one-connection control polling pool. Backend API
calls need additional control-client connections and one cached control-state
connection per satellite backend that uses the engine. Control-local readiness
uses SPI in the caller's transaction. Each active satellite
route reserves one origin connection slot; routes close afterward.
There is no idle pool per satellite or fixed database-name count ceiling.

### GUC Reference

All connection-limit GUCs are **Postmaster-context** — set them in `postgresql.conf` and restart PostgreSQL.

```ini
# postgresql.conf

# Control management pool: metadata, origin lookup and registration
# Minimum: 1 (warning logged). Increase for high-concurrency workloads.
pg_durable.max_management_connections = 6

# Shared satellite connection budget for activities and maintenance.
# Range: 2..1000. Each active route reserves 1 metadata slot.
pg_durable.max_origin_connections = 12

# Duroxide provider pool: the worker requires at least 2 connections.
pg_durable.max_duroxide_connections = 10

# Limit on connections as submitting users. The two activity slots
# currently make values above 2 equivalent to 2.
pg_durable.max_user_connections = 10

# Seconds an activity waits for a user connection slot, not time in the engine queue.
pg_durable.execution_acquire_timeout = 30

# Maximum concurrent transaction_mode => 'new' launch sessions PER DATABASE.
# Additional callers wait for a slot instead of opening more backends.
pg_durable.max_new_transaction_starts = 2

# How long (seconds) df.start(..., transaction_mode => 'new') waits for a
# launch slot before failing without opening the loopback session.
pg_durable.new_transaction_start_timeout = 5
```

> **Other GUCs:** `pg_durable.list_instances_max_limit` (SUSET context, default `1000`) caps the per-call page size of `df.list_instances()`. Unlike the connection-limit GUCs above, it is superuser-settable at runtime (no restart) and is not loaded from `postgresql.conf` at startup only. See [docs/api-reference.md](docs/api-reference.md#pg_durablelist_instances_max_limit). `pg_durable.log_workflow_sql` (Postmaster context, default `on`) controls whether workflow SQL text is written to the server log — see [What reaches the server log](#what-reaches-the-server-log).

### Connection Budget Formula

Budget the worker's connections separately from backend API calls and
per-database launch sessions. Each of the two activity slots can hold at
most one user connection at a time:

```
Worker ceiling = max_management_connections
    + max_origin_connections
    + max_duroxide_connections
    + min(max_user_connections, 2)
    + 1 (dedicated polling connection)

Additional = sum of active new-start loopbacks across databases
         + backend control-client/readiness connections
```

With the default settings, the budget for one running worker is
`6 + 12 + 10 + 2 + 1 = 31` connections. This is a ceiling, not a reservation.
Each database can additionally admit up to two new-start loopbacks by default.
Allow headroom for backend API connections as well as ordinary application sessions.
This formula does not certify old-task quiescence during control-runtime replacement;
see the [deferred lifetime guarantees](docs/multi-database-installation.md#deferred-lifetime-guarantees).

> **Tip**: Ensure PostgreSQL's `max_connections` is large enough to accommodate pg_durable's budget plus your application's direct connections.

### Backpressure Behavior

Origin routes and maintenance share a semaphore. The transaction-aware graph
probe checks for a free origin slot without waiting. If all slots are busy,
the workflow stays pending and a durable timer schedules another probe.
This leaves the worker free for other activities and does not spend the
retry budget for database errors. Other activities and maintenance wait up
to 30 seconds for a slot per admission attempt. Increasing
`max_management_connections` does not raise this satellite budget.

After graph admission, the worker retries temporary failures in origin
routing, SQL connection validation, HTTP privilege checks and node status
writes up to three times with backoff. Terminal instance updates use the
workflow's durable retry schedule instead of retrying routing in the worker.
A denied user privilege or a confirmed installation replacement stops the step.
These retries do not repeat the workflow's SQL or HTTP request. A persistent
write failure can still leave `df.result()` unavailable even if the step
succeeded.

Cancellation is not immediate. The worker checks the activity's cancellation
token during retries and just before dispatch. The runtime signals the token
when it cannot renew the activity lock, normally checked every 25 seconds.
SQL or HTTP can still start in that window after `df.cancel()` returns.

Origin metadata queries normally have a 1.5-second lock timeout and a 5-second
statement timeout. Graph probes limit lock waits to 150 ms and use a durable
timer to try again. These limits bound metadata contention and cancellation
cleanup; they do not limit user SQL or HTTP duration. Remote control-state
probes have 1.5-second server deadlines and a 5-second overall deadline. An
unavailable control installation returns an error instead of reusing stale
readiness.

All roles share **two worker activity slots**. When both are busy, other
activities wait in the engine queue. `pg_durable.execution_acquire_timeout`
does not apply to that wait. Two long SQL steps can therefore delay work for
every role, even when PostgreSQL has connections available.

`pg_durable.max_user_connections` limits connections **within** running
activities. Values above `2` currently have no effect on concurrency.
SQL steps hold a connection as the submitting user. HTTP activities release
the credential lookup connection before sending the request and acquire a
separate connection only if they write the response to a sink.

With `max_user_connections = 1`, the second activity can wait for the
first to release its user connection slot. This is the wait that
`execution_acquire_timeout` limits. With the default 30-second timeout,
the waiting step fails with:

```text
pg_durable: connection limit reached (max_user_connections=1). Timed out after 30s waiting for an available execution slot.
```

For `df.start(..., transaction_mode => 'new')`, admission control applies
*before* the loopback session is opened:

- At most `pg_durable.max_new_transaction_starts` loopback launch sessions exist
    at once **per database** (default `2`), enforced with advisory locks
- Extra callers wait up to `pg_durable.new_transaction_start_timeout` seconds
  (default `5`) for a slot
- If the wait expires, `df.start()` raises:
  ```
  pg_durable: transaction_mode => 'new' launch limit reached (max_new_transaction_starts=2).
  Timed out after 5s waiting for a launch slot before opening the loopback session.
  ```
- Because the rejection happens before the extra session is opened, a timed-out
  launch leaves no partial `df.instances`, `df.nodes`, or engine state behind

### Startup Validation

The background worker validates GUC values at startup:

- PostgreSQL accepts `max_duroxide_connections = 1`, but the worker exits
  with an error. The postmaster restarts it every five seconds. Set
  `pg_durable.max_duroxide_connections` to at least `2` and restart
  PostgreSQL to apply the change.
- `max_management_connections = 1` → worker starts but logs a **warning**
- `max_origin_connections` accepts `2` through `1000` (default `12`)
- Invalid values are caught before any connections are created

### Interaction with PostgreSQL CONNECTION LIMIT

PostgreSQL's per-role `CONNECTION LIMIT` (set via `ALTER ROLE ... CONNECTION LIMIT n`) counts against the **authenticating role** (the role in the connection string), not the role set via `SET ROLE`.

For pg_durable, this means:
- **Management, origin, polling, and duroxide pools** authenticate as `pg_durable.worker_role`; their connections count against that role's limit where PostgreSQL enforces it
- **User-execution connections** authenticate as the submitting user (`submitted_by`) — these count against *that* role's limit
- **Backend connections** authenticate as whatever role the application uses

If you use per-role connection limits, ensure each role's limit accounts for pg_durable's usage.

On PostgreSQL 14 and later, user-execution connections set
`client_connection_check_interval` to one second unless a faster check is
already configured. PostgreSQL can then interrupt a long statement if the
worker disconnects. Cancelling a workflow or losing a race does not immediately
close the connection, and the check cannot undo a commit.

If the inherited interval is longer than one second but no more than 30
seconds, the first check can still use that interval. Only for intervals
over 30 seconds does the worker reconnect before running user SQL to apply
the one-second setting from the start. It retries briefly if PostgreSQL
still counts the closing session against a connection limit.

### Example Configurations

**Small deployment** (single app, few concurrent workflows):
```ini
pg_durable.max_management_connections = 3
pg_durable.max_duroxide_connections = 5
pg_durable.max_user_connections = 2
# Worker ceiling including default origin budget and polling: 3 + 12 + 5 + 2 + 1 = 23
# Add per-database loopbacks and backend API/application connections.
```

**Medium deployment** (defaults — suitable for most workloads):
```ini
# Default worker ceiling: 31; add loopbacks and backend API/application connections.
```

**Large deployment** (more capacity for metadata and provider queries, still two activity slots):
```ini
pg_durable.max_management_connections = 10
pg_durable.max_duroxide_connections = 15
pg_durable.max_user_connections = 2
# Worker ceiling including default origin budget and polling: 10 + 12 + 15 + 2 + 1 = 40
# Add per-database loopbacks and backend API/application connections.
```

---

## Backup and Restore

Use a **physical backup of the PostgreSQL cluster** to preserve workflows,
including their execution history and pending work. If the original server
stays online, both it and a clone can continue the same workflows that were
unfinished at the recovery point. Both can send HTTP requests or run SQL
that writes to other systems through `postgres_fdw` or `dblink`.

**Before starting a clone for inspection**, remove `pg_durable` from the
clone's effective `shared_preload_libraries` setting. Leave other libraries
in place. If it was the only entry, set `shared_preload_libraries = ''`.
Check for overrides in `postgresql.auto.conf` and the startup command.
The worker starts as soon as recovery finishes, so waiting until the server
is up to cancel work is too late. Without preloading, you can inspect the
tables directly, but functions that load the extension library are unavailable.
Only re-enable preloading and restart the clone when it is safe to resume work.

**Do not use a logical dump to resume workflows.** `pg_dump` normally omits
the rows of extension-owned tables, including `df.instances`, `df.nodes` and
`df.vars`. In the control database, it does include the engine tables that
the worker created separately. Restoring those queues and histories can
restart work that has no corresponding `df.instances` row. Restoring a
satellite also creates a new installation identity.

### Migrate application data without workflow history

1. Stop new submissions in the control database and all satellites. Let
   workflows finish or stop them, including scheduled loops. Check that
   their work has stopped before dumping. Save any variables or workflow
   records you need separately. Protect those records and the dump as
   [sensitive data](#variables-and-secrets).
2. Use the same pg_durable release on the source and destination. Before
   dumping, run the following as the extension owner in the source control
   database and then in each source satellite:

   ```sql
   ALTER EXTENSION pg_durable UPDATE;
   ```

   Installing the new binary alone does not update the SQL schema.
   `pg_dump` records function grants but does not pin the extension version.
   If the source still grants access to functions that the destination's
   default version no longer provides, those grants can abort the restore.

   Before dumping, run `SELECT df.grant_usage('app_role');` for each role
   that relies on legacy `PUBLIC` grants on `df` objects from v0.1.1, since
   `pg_dump` omits those grants.
3. In the source control database, run `SELECT df.duroxide_schema();` to
   identify the engine schema. Exclude it from the dump. The example uses
   `_duroxide`; substitute `duroxide` if the function returns that name.

   ```sh
   pg_dump --format=custom --exclude-schema=_duroxide --file=control.dump --dbname=postgres
   pg_restore --list control.dump > control.list
   ```

4. Inspect `control.list` before restoring. `pg_dump` can retain privileges
   on the extension-owned schema even when you exclude its contents. If
   the source used `duroxide` and the destination will create `_duroxide`,
   comment out the obsolete `ACL - SCHEMA duroxide` entry by putting `;`
   at the start of that line. Otherwise the restore can fail when it tries
   to grant privileges on a schema that no longer exists. Keep other grants.
5. Copy `control.dump` and `control.list` to the destination. Install
   pg_durable and provision the required roles before
   [preloading the extension and restarting PostgreSQL](#prerequisites).
   Restore into an empty control database **without** pre-creating the
   extension. The example assumes `postgres` is the control database on
   each server.

   ```sh
   pg_restore --single-transaction --use-list=control.list --dbname=postgres control.dump
   ```

   The single transaction keeps `CREATE EXTENSION` invisible to the worker
   until the restore commits. Otherwise the worker can start migrations
   while `pg_restore` is still creating objects.
6. If you use a [dedicated worker role](#dedicated-worker-role), restore its
   metadata grants, `CONNECT` and `CREATE` on the control database, and
   ownership of the destination provider schema (`_duroxide` on a fresh
   install). The worker needs these privileges to initialize. Do not repeat
   `CREATE EXTENSION`.
7. [Check that the control worker is running](#worker-liveness). Restore
   each satellite from its own dump using `--single-transaction`; satellites
   have no engine schema to exclude. Check grants, reapply variables as their
   owners, and start new workflows as needed. The old instances are not restored.

---

## Troubleshooting

### Extension Exists But Workflows Don't Start

**Symptom**: You've run `CREATE EXTENSION pg_durable` but `df.start()` returns an instance ID that never completes.

**Cause**: The background worker is not running, usually because `pg_durable` is not in `shared_preload_libraries`.

**Solution**:
1. Check if `pg_durable` is in `shared_preload_libraries`:
   ```sql
   SHOW shared_preload_libraries;
   ```
2. If missing, add to `postgresql.conf`:
   ```ini
   shared_preload_libraries = 'pg_durable'  # or 'pg_durable,other_ext'
   ```
3. Restart PostgreSQL (required for `shared_preload_libraries` changes)
4. Verify the background worker started by checking PostgreSQL logs for:
   ```
   pg_durable: duroxide background worker starting...
   pg_durable: extension detected, proceeding with initialization
   pg_durable: duroxide runtime started
   ```

### "Failed to connect to duroxide store" Error

**Symptom**: Calling `df.start()`, `df.status()`, or monitoring functions returns an error:
```
Failed to connect to duroxide store: ...
```

**Possible Causes**:

1. **Control extension unavailable**: Install explicitly in `pg_durable.database` first, then in each satellite after control is ready. Recreating dropped control does not recover lost engine history.

2. **Background worker not yet ready**: After `CREATE EXTENSION`, the background worker initializes the engine schema asynchronously (normally within a few seconds). Simply retry after a short delay — once the worker finishes, the error resolves on its own.

3. **Database connection issues**: PostgreSQL is not accepting connections
   - Check PostgreSQL is running
   - Verify connection string environment variables if customized

### Background Worker Not Initializing

**Symptom**: After `CREATE EXTENSION`, functions still don't execute, and logs show:
```
pg_durable: waiting for CREATE EXTENSION pg_durable...
```

**Cause**: The background worker is waiting for the extension to be created in the database it's connected to.

**Solution**:
1. Verify the control extension exists in `pg_durable.database`
2. Check which database the background worker connects to:
   - Controlled by the `pg_durable.database` GUC (set in `postgresql.conf`); defaults to `postgres`
    - One runtime serves control and all registered satellite origins
3. If you need pg_durable in a different database:
     - Wait for control readiness, then create a local satellite installation
     - Verify worker-role access in both control and the satellite; changing
         `pg_durable.database` is not a migration of existing engine state

### Extension Drop/Recreate Issues

**Symptom**: After `DROP EXTENSION pg_durable CASCADE`, workflows still appear to be running or you see errors.

**Satellite drop:** Short metadata transactions protect validation and access on
one connection. DROP does not drain arbitrary SQL/HTTP activities. Fresh identity
checks reject stale admission, but do not close the last-check-to-send race or
stop already-dispatched SQL/HTTP. Engine records can remain until reconciliation.
The shared runtime and other origins continue. Satellites have no provider objects;
`CASCADE` is needed only if other local dependencies require it.

**Control drop:** The worker polls control existence about every five seconds and
requests runtime shutdown after detecting removal; the pinned runtime does not
guarantee a joined activity drain. Worker-created objects depend on
the extension-owned provider namespace, so control removal requires `CASCADE`.
This destroys engine history for every satellite. Do not use drop/recreate as an
upgrade procedure; use `ALTER EXTENSION UPDATE`. After intentional recreation,
wait for control readiness before starting new work or installing satellites.

### Functions Complete But Results Are Empty

**Symptom**: `df.status()` shows `Completed` but `df.result()` returns empty or null.

**Possible Causes**:

1. **Query returns no rows**: The SQL query executed successfully but returned no data
   ```sql
   SELECT * FROM users WHERE id = 999999;  -- no such user
   ```
   
2. **Variable not named**: Use `|=>` to capture results in named variables
   ```sql
   -- Bad: result not captured
   SELECT df.start('SELECT id FROM users LIMIT 1');
   
   -- Good: result captured
   SELECT df.start('SELECT id FROM users LIMIT 1' |=> 'user_id');
   ```

3. **ETL workflow that doesn't return data**: If the function performs INSERTs/UPDATEs, those succeed without returning data. Add a final query to return status:
   ```sql
   SELECT df.start(
     'INSERT INTO logs (msg) VALUES (''done'')' ~>
     'SELECT ''success'' as status'
   );
   ```

### Slow Function Startup

**Symptom**: There's a delay between `df.start()` returning and the function actually executing.

**Explanation**: This is normal during:
- **Initial extension creation**: The background worker checks for the extension every `pg_durable.heartbeat_interval` seconds (5 by default), then initializes
- **After DROP/CREATE**: The background worker notices at its next heartbeat, then reinitializes

**Solution**: If delays persist beyond startup:
1. Check PostgreSQL logs for errors
2. Verify the background worker is running (see "Extension Exists But Workflows Don't Start")
3. Check for resource contention (CPU, disk I/O, connection limits)

### Superuser Cannot Start Workflows

**Symptom**: A superuser calling `df.start()` gets an error like:
```
pg_durable: superuser instances are disabled. current_user "postgres" is a superuser, but pg_durable.enable_superuser_instances is off. To allow this, set pg_durable.enable_superuser_instances = on and restart PostgreSQL.
```

**Cause**: By default, `pg_durable.enable_superuser_instances` is `false`. This is a security safeguard — superuser-submitted workflows bypass RLS and run with full privileges, which could be dangerous in shared environments.

**Solution**: If you intentionally want to submit workflows as a superuser:
1. Add to `postgresql.conf`:
   ```ini
   pg_durable.enable_superuser_instances = on
   ```
2. Restart PostgreSQL (this is a Postmaster-context GUC)

Alternatively, create a dedicated non-superuser role for workflow submission and grant it the necessary privileges.

### "current_user does not have LOGIN privilege" Error

**Symptom**: Calling `df.start()` returns an error:
```
current_user "role_name" does not have LOGIN privilege. The background worker must connect as this role to execute SQL. Grant LOGIN to this role or call df.start() as a role with LOGIN.
```

**Cause**: The background worker must connect to PostgreSQL as the role that submitted the workflow. Roles without the `LOGIN` privilege cannot be authenticated, so `df.start()` rejects the submission.

This commonly happens when you use `SET ROLE` to switch to a group role (typically `NOLOGIN`) before calling `df.start()`.

**Solution**:
- Submit workflows as a login-capable role (your own user, not a group role)
- If you need shared table access, grant privileges via a group role and submit as the individual user:
  ```sql
  -- Instead of SET ROLE analysts; df.start(...):
  GRANT analysts TO alice;  -- alice inherits privileges
  SET SESSION AUTHORIZATION alice;
  SELECT df.start('SELECT * FROM analyst_data');  -- runs as alice
  ```
- If a role needs `LOGIN`, alter it: `ALTER ROLE role_name LOGIN;`

### Debugging Failed Workflows

When a durable function fails or produces unexpected results, use these steps to diagnose the issue from `psql` — no server log access required.

#### Step 1: Check Status

```sql
SELECT df.status('a1b2c3d4');
-- Returns: 'pending', 'running', 'completed', 'failed', or 'cancelled'
```

If the status is `Failed`, proceed to the next steps. If it's `Completed` but results are wrong, skip to Step 3.

#### Step 2: Check Failed Nodes

```sql
SELECT node_id, node_type, result
FROM df.instance_nodes('a1b2c3d4')
WHERE status = 'failed';
```

The failed node's `result` can contain an error message, such as a permission
error or a `U+0000` substitution error. `df.result()` only returns the stored
result of a completed root node.

#### Step 3: Visualize the Execution Tree

```sql
SELECT df.explain('a1b2c3d4');
```

This shows the graph structure with status markers on each node:
- `✓ Completed` — node finished successfully
- `✗ Failed` — node encountered an error
- `⏳ Running` — node is in progress
- `⊘ Skipped` — no further work is expected in this generation; the node may have been bypassed or interrupted
- `○ Pending` — the current generation has no recorded outcome yet

The markers reflect the same derived status as the `inferred_status` column of `df.instance_nodes()`, so the tree view and the node table always agree.

`df.explain()` tells you **where** in the graph execution stopped, but not **why**. For that, inspect individual nodes.

#### Step 4: Inspect Individual Nodes

```sql
SELECT node_id, node_type, result_name, status, inferred_status,
       left(query, 80) AS query,
       left(result, 120) AS result
FROM df.instance_nodes('a1b2c3d4');
```

This shows every node in the graph with its status and result. Key things to look for:

| What to check | What it means |
|---------------|---------------|
| A node with `status = 'failed'` | This is the node that caused the failure |
| A completed node with `result IS NULL` | No result was stored. For example, the worker discarded a value containing U+0000. |
| A SQL result with `"row_count": 0` and `"rows": []` | The statement returned no rows. |
| A node with `inferred_status = 'skipped'` | Check the stored `status` and generation. A `pending` node may never have started; a `running` node may have been interrupted after its SQL committed. Check the target data before retrying. |
| `inferred_status = 'pending'` on a node that previously completed | The stored completion belongs to an earlier loop iteration. |
| Result contains `{"jsonb": null}` | Possible type extraction issue — see "Known Limitations" below |
| A stored `running` node with no result | If the instance has ended, the node may have been interrupted. |

#### Step 5: Trace Variable Flow

When using `|=>` to pass results between steps, check how values flow through the graph:

```sql
-- Show only nodes that produce named results
SELECT result_name, status, result
FROM df.instance_nodes('a1b2c3d4')
WHERE result_name IS NOT NULL
ORDER BY node_id;
```

If a downstream step received the wrong value:
1. Find the node that produced the variable (by `result_name`)
2. Check its `result` column — this is the JSON that gets substituted for `$name`
3. Verify the JSON structure matches what the downstream SQL expects

#### Example: Diagnosing a Variable Issue

```sql
-- Suppose step 'total' should produce a number, but downstream SQL fails
SELECT result_name, result FROM df.instance_nodes('a1b2c3d4')
WHERE result_name = 'total';

-- If result is: {"rows": [{"count": 42}], "row_count": 1}
-- Then $total substitutes the FULL JSON object, not just 42
-- Fix: use ($total::jsonb->'rows'->0->>'count')::int in downstream SQL
```

#### Known Limitations of Node Inspection

- **Template SQL only**: The `query` column shows the SQL template with `$name` placeholders, not the substituted SQL that actually ran. If variable substitution caused the bug, you won't see the final SQL.
- **Missing error details**: If a failed node's `result` is `NULL`, check the PostgreSQL server logs for details.

#### Debugging Checklist

1. **Status is `Failed`?** → Check the failed node's `result` in `df.instance_nodes()`
2. **Status is `Completed` but wrong results?** → Trace variable flow through `df.instance_nodes()`, check each named result
3. **Status stuck on `Pending` or `Running`?** → Check [worker liveness](#worker-liveness). For a [signal wait](#waiting-on-signals), check the signal name and timing: a signal sent before its parallel branch started never reaches it, even if `df.signal()` returned `OK`.
4. **Variable has unexpected value?** → Check the producing node's `result` column; remember results are JSON objects, not bare values
5. **Still stuck?** → Check PostgreSQL server logs for lines starting with `pg_durable:` (see below)

### Check Background Worker Logs

To debug background worker issues, check PostgreSQL logs:

```bash
# Find PostgreSQL log location
psql -c "SHOW log_directory;"
psql -c "SHOW log_filename;"

# Example (adjust path for your installation)
tail -f /var/log/postgresql/postgresql-17-main.log

# Or for pgrx development:
tail -f ~/.pgrx/17.log
```

Look for lines starting with `pg_durable:` for background worker activity.

---

## Quick Reference Card

```sql
-- Start a durable function (plain SQL auto-wrapped)
SELECT df.start('SELECT 1', 'optional-label');

-- Start in a different database
SELECT df.start('SELECT 1', 'label', 'analytics');
SELECT df.start('SELECT 1', database => 'analytics');

-- Chain steps with ~>
SELECT df.start('SELECT 1' ~> 'SELECT 2' ~> 'SELECT 3');

-- Name a result with |=>
SELECT df.start('SELECT 1' |=> 'myvar' ~> 'SELECT $myvar * 2');

-- Parallel join (& operator or df.join)
SELECT df.start('SELECT 1' & 'SELECT 2');         -- operator
SELECT df.start(df.join('SELECT 1', 'SELECT 2')); -- function

-- Race (| operator or df.race) - first wins
SELECT df.start('fast_query' | df.sleep(30));     -- operator
SELECT df.start(df.race(fast, slow));             -- function

-- Conditional (?> !> operators or df.if)
SELECT df.start('SELECT true' ?> 'yes' !> 'no');  -- operator
SELECT df.start(df.if('SELECT true', 'yes', 'no')); -- function

-- Loop forever (@> operator or df.loop)
SELECT df.start(@> (body ~> df.sleep(60)));       -- operator
SELECT df.start(df.loop(body ~> df.sleep(60)));   -- function

-- While loop (continues while condition is true)
SELECT df.start(df.loop(body, 'SELECT count(*) > 0 FROM queue'));

-- Break out of loop
df.break()                               -- exit loop
df.break('{"done": true}')               -- exit with literal return value (not SQL)

-- Timers
df.sleep(60)                             -- 60 seconds
df.wait_for_schedule('*/5 * * * *')      -- every 5 min

-- HTTP requests
df.http('https://api.example.com', 'GET')                    -- simple GET
df.http('https://api.example.com', 'POST', '{"key": "val"}') -- POST with body
df.http(url, 'GET', NULL, '{"Auth": "Bearer x"}'::jsonb)     -- with headers

-- Durable function variables (set BEFORE df.start)
SELECT df.setvar('api_url', 'https://api.example.com');      -- set variable
SELECT df.getvar('api_url');                                  -- get variable
SELECT df.unsetvar('api_url');                                -- remove variable
SELECT df.clearvars();                                        -- clear all

-- Use variables in workflows: {varname}
SELECT df.start(df.http('{api_url}/data', 'GET'));           -- variable substitution
-- System vars: {sys_instance_id}, {sys_label}

-- Signals (wait for external events)
df.wait_for_signal('approval')                    -- wait forever
df.wait_for_signal('approval', 3600)              -- wait with 1h timeout
SELECT df.signal('inst_id', 'approval', '{}');    -- send signal

-- Visualize
SELECT df.explain('instance_id');        -- live instance
SELECT df.explain('a' ~> 'b');           -- dry-run preview

-- Monitor
SELECT * FROM df.list_instances();
SELECT * FROM df.instance_info('id');
SELECT df.status('id');
SELECT df.result('id');

-- Cancel
SELECT df.cancel('id', 'reason');
```

---

## Appendix: Test Data Setup

Copy and paste this script into `psql` to create test schemas and sample data for the examples in this guide:

```sql
-- ============================================================================
-- pg_durable Test Data Setup
-- Run this script to create sample schemas and data for testing functions
-- ============================================================================

-- Create a playground schema for testing
CREATE SCHEMA IF NOT EXISTS playground;

-- Users table
CREATE TABLE IF NOT EXISTS playground.users (
    id SERIAL PRIMARY KEY,
    name VARCHAR(100) NOT NULL,
    email VARCHAR(255) UNIQUE NOT NULL,
    active BOOLEAN DEFAULT true,
    created_at TIMESTAMP DEFAULT now()
);

-- Orders table
CREATE TABLE IF NOT EXISTS playground.orders (
    id SERIAL PRIMARY KEY,
    user_id INTEGER REFERENCES playground.users(id),
    amount DECIMAL(10,2) NOT NULL,
    status VARCHAR(50) DEFAULT 'pending',
    created_at TIMESTAMP DEFAULT now(),
    processed_at TIMESTAMP
);

-- Task queue for job processing examples
CREATE TABLE IF NOT EXISTS playground.task_queue (
    id SERIAL PRIMARY KEY,
    payload JSONB NOT NULL,
    status VARCHAR(50) DEFAULT 'pending',
    priority INTEGER DEFAULT 0,
    created_at TIMESTAMP DEFAULT now(),
    started_at TIMESTAMP,
    completed_at TIMESTAMP
);

-- Logs table for function output
CREATE TABLE IF NOT EXISTS playground.logs (
    id SERIAL PRIMARY KEY,
    msg TEXT NOT NULL,
    level VARCHAR(20) DEFAULT 'info',
    created_at TIMESTAMP DEFAULT now()
);

-- Heartbeats table for cron examples
CREATE TABLE IF NOT EXISTS playground.heartbeats (
    id SERIAL PRIMARY KEY,
    ts TIMESTAMP NOT NULL,
    source VARCHAR(100) DEFAULT 'pg_durable'
);

-- Metrics table for aggregation examples
CREATE TABLE IF NOT EXISTS playground.metrics (
    id SERIAL PRIMARY KEY,
    metric_name VARCHAR(100) NOT NULL,
    metric_value DECIMAL(15,4) NOT NULL,
    recorded_at TIMESTAMP DEFAULT now()
);

-- Staging table for ETL examples
CREATE TABLE IF NOT EXISTS playground.staging (
    id SERIAL PRIMARY KEY,
    data JSONB,
    source_id INTEGER,
    processed_at TIMESTAMP
);

-- Target table for ETL examples
CREATE TABLE IF NOT EXISTS playground.target (
    id SERIAL PRIMARY KEY,
    data JSONB,
    source_id INTEGER,
    processed_at TIMESTAMP,
    loaded_at TIMESTAMP DEFAULT now()
);

-- Insert sample users
INSERT INTO playground.users (name, email, active) VALUES
    ('Alice Johnson', 'alice@example.com', true),
    ('Bob Smith', 'bob@example.com', true),
    ('Carol White', 'carol@example.com', true),
    ('David Brown', 'david@example.com', false),
    ('Eve Davis', 'eve@example.com', true)
ON CONFLICT (email) DO NOTHING;

-- Insert sample orders
INSERT INTO playground.orders (user_id, amount, status) VALUES
    (1, 99.99, 'pending'),
    (1, 149.50, 'completed'),
    (2, 75.00, 'pending'),
    (3, 200.00, 'processing'),
    (3, 50.00, 'pending'),
    (5, 125.00, 'completed')
ON CONFLICT DO NOTHING;

-- Insert sample tasks
INSERT INTO playground.task_queue (payload, status, priority) VALUES
    ('{"type": "email", "to": "alice@example.com", "subject": "Welcome!"}', 'pending', 1),
    ('{"type": "email", "to": "bob@example.com", "subject": "Order Confirmation"}', 'pending', 2),
    ('{"type": "report", "name": "daily_sales"}', 'pending', 0),
    ('{"type": "cleanup", "target": "temp_files"}', 'completed', 0),
    ('{"type": "sync", "source": "external_api"}', 'pending', 3)
ON CONFLICT DO NOTHING;

-- Insert some staging data for ETL
INSERT INTO playground.staging (data, source_id) VALUES
    ('{"product": "Widget A", "qty": 10}', 1001),
    ('{"product": "Widget B", "qty": 25}', 1002),
    ('{"product": "Gadget X", "qty": 5}', 1003)
ON CONFLICT DO NOTHING;

-- Insert sample metrics
INSERT INTO playground.metrics (metric_name, metric_value) VALUES
    ('cpu_usage', 45.5),
    ('memory_usage', 72.3),
    ('disk_io', 15.8),
    ('network_in', 1024.0),
    ('network_out', 512.5)
ON CONFLICT DO NOTHING;

-- Create helper function for reports (used in examples)
CREATE OR REPLACE FUNCTION playground.generate_report(report_type TEXT)
RETURNS TEXT AS $$
BEGIN
    INSERT INTO playground.logs (msg, level) 
    VALUES ('Generated report: ' || report_type, 'info');
    RETURN 'Report generated: ' || report_type || ' at ' || now()::text;
END;
$$ LANGUAGE plpgsql;

-- Summary
SELECT 'Test data setup complete!' as status;
SELECT 'Users: ' || COUNT(*) FROM playground.users;
SELECT 'Orders: ' || COUNT(*) FROM playground.orders;
SELECT 'Tasks: ' || COUNT(*) FROM playground.task_queue;
```

After running this script, you can test durable functions against the `playground` schema.
