# Signals Specification

## Overview

Signals let an external sender notify a running workflow, for example when
an approver makes a decision or a job finishes. In a newly loaded workflow,
signals are messages queued by name, so one can arrive before the wait that
consumes it. A workflow loaded before the upgrade keeps the original
behavior: if the engine processes a signal before a matching wait has
subscribed, the signal is dropped.

## API

### DSL Function: Wait for Signal

```sql
-- Wait forever
df.wait_for_signal('signal_name')

-- Wait with timeout (seconds)
df.wait_for_signal('signal_name', 3600)  -- 1 hour timeout
```

### SQL Function: Send Signal

```sql
-- Send signal to a running instance
SELECT df.signal('instance_id', 'signal_name', '{"data": "value"}');
SELECT df.signal('instance_id', 'signal_name', 'approve');
```

**Parameters:**
- `instance_id` - The durable function instance ID (labels not supported, not unique)
- `signal_name` - Name of the signal to send
- `signal_data` - Optional text payload (defaults to `'{}'`). Valid JSON is preserved as structured JSON; non-JSON text is delivered as a JSON string.

Send a JSON object when workflow SQL expects structured fields such as `data.approved`. Send plain text for simple opaque values such as `approve`.

`OK` confirms that the engine accepted the signal for the workflow. It does
not confirm that any wait received it. See [Error Handling](#error-handling)
for late signals, parallel waits and repeated sends.

## Signal Result Format

The `df.wait_for_signal()` function returns a JSON object:

**Signal received:**
```json
{
  "signal_name": "approval",
  "timed_out": false,
  "data": {"approved": true, "approver": "jane@acme.com"}
}
```

**Signal received with plain text payload:**
```json
{
    "signal_name": "approval",
    "timed_out": false,
    "data": "approve"
}
```

**Timeout (when timeout_seconds specified):**
```json
{
  "signal_name": "approval",
  "timed_out": true,
  "data": null
}
```

## Usage Examples

In the multi-party example, wait until each branch is running before sending
its signal. A signal sent before a branch starts never reaches it. See
[Signal Delivery](../USER_GUIDE.md#signal-delivery) for how to check, and
for guidance on timeouts and resending.

### Basic Signal Wait

```sql
SELECT df.start(
    'SELECT id FROM orders WHERE id = 1' |=> 'order'
    ~> df.wait_for_signal('approval') |=> 'sig'
    ~> 'INSERT INTO audit_log VALUES ($order.id, $sig::jsonb->''data''->>''approver'')',
    'order-approval'
);

-- Later, send the signal
SELECT df.signal('a1b2c3d4', 'approval', '{"approved": true, "approver": "jane"}');
```

### Signal with Timeout

```sql
SELECT df.start(
    'SELECT id FROM orders WHERE id = 1' |=> 'order'
    ~> df.wait_for_signal('approval', 86400) |=> 'sig'  -- 24 hour timeout
    ~> df.if(
        'SELECT NOT ($sig::jsonb->>''timed_out'')::boolean',
        -- Signal received
        df.if(
            'SELECT ($sig::jsonb->''data''->>''approved'')::boolean',
            'UPDATE orders SET status = ''approved'' WHERE id = $order.id',
            'UPDATE orders SET status = ''rejected'' WHERE id = $order.id'
        ),
        -- Timed out
        'UPDATE orders SET status = ''expired'' WHERE id = $order.id'
    ),
    'order-with-timeout'
);
```

### Multi-Party Approval

Distinct signal names keep one approval from satisfying unrelated branches.
This example treats receipt as approval and waits indefinitely for all three.

```sql
SELECT df.start(
    'SELECT id FROM documents WHERE id = 1' |=> 'doc'
    ~> df.join3(
        df.wait_for_signal('legal_approval'),
        df.wait_for_signal('tech_approval'),
        df.wait_for_signal('mgmt_approval')
    ) |=> 'approvals'
    ~> 'UPDATE documents SET status = ''approved'' WHERE id = $doc.id',
    'multi-approval'
);

-- Each approver sends their signal
SELECT df.signal('...', 'legal_approval', '{"approved": true}');
SELECT df.signal('...', 'tech_approval', '{"approved": true}');
SELECT df.signal('...', 'mgmt_approval', '{"approved": true}');
```

### Webhook Callback Pattern

An early callback stays queued for the wait. A timeout means the wait
received no matching signal before its timer fired. Record the timeout, not
a job failure: the external job may have succeeded.

```sql
-- Start a job and wait for external callback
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

-- External system calls back via API or direct SQL
-- POST /api/signal/{instance_id}/job_complete  -> calls df.signal()
```

---

## Implementation

1. [`df.wait_for_signal()`](../src/dsl.rs) builds a `SIGNAL` node with a
   nonempty name and an optional positive timeout. `df.start()` persists
   the graph.
2. The [orchestration](../src/orchestrations/execute_function_graph.rs)
   marks the node `running` **before** `execute_signal_node()` subscribes.
   It calls `ctx.dequeue_event()`, or `ctx.schedule_wait()` for a graph
   recorded before signals were queued, so that replay repeats the same
   operation. For a timed wait, `ctx.select2()` races the subscription
   against a durable timer.
3. [`df.signal()`](../src/dsl.rs) checks that the caller can see the
   `df.instances` row under row-level security. It refuses a finished
   instance. Otherwise it locks the row `FOR KEY SHARE`, so retention cannot
   remove it during the send. It does not check whether the workflow has
   subscribed.
4. [`raise_external_event()`](../src/client.rs) uses the recorded graph to
   choose recipients: the root and each active descendant whose part of the
   graph waits on the name, even if it has already passed that wait. It leaves
   out ancestors of another recipient. Descendants include parallel branches
   and non-root loops. It then checks the root's current
   engine execution and enqueues every copy in one transaction. It sends
   nothing if the engine has finished the workflow or does not know it. If
   the graph contains the wait but no active recipient matches, it warns
   and `df.signal()` still returns `OK`.

Each recipient consumes its copies in order by name. An unmatched copy waits
for a later subscription. At a restart, each recipient keeps the oldest 100
unmatched messages across all names. Loops restart between iterations. Any
workflow also restarts after 64 attempts to load its graph, or about five
minutes if the transaction that started it stays open. In a workflow loaded
before the upgrade, a copy matches only a subscription that already exists.
Otherwise it can remain in the orchestration history, but the engine does not
buffer it.

## Error Handling

| Scenario | Behavior |
|----------|----------|
| Missing or inaccessible instance | `df.signal()` raises `Instance not found or access denied: <id>`. |
| Engine rejects the send to the root | `df.signal()` raises an error. |
| Engine's queue stays locked for 30 seconds | `df.signal()` raises an error and queues nothing. |
| Completed, failed or cancelled instance | `df.signal()` raises SQLSTATE `55000`, even if the caller's snapshot still shows the instance as `running`. |
| Instance finishes after the check | `df.signal()` returns `OK`, but the signal is not delivered. |
| No matching subscription yet | The signal stays queued for a later wait on that name. A workflow loaded before the upgrade drops it. |
| Wrong signal name | No wait receives the signal. An untimed wait can then wait indefinitely. |
| Branch not started when the signal is sent | The branch misses the signal. |
| Parallel branches waiting on the same name | Each active branch gets its own copy. |
| Multiple sends for one wait | One signal satisfies the wait. The others stay queued and can satisfy later waits on that name. |
| Timer wins | The wait returns `timed_out: true` and `data: null`, not an error. |

## Tests

- [DSL unit tests](../src/lib.rs) cover node construction, names and timeouts.
- [Signal E2E tests](../tests/e2e/sql/07_signals.sql) cover delivery, timeouts
  and payloads. The basic test resends, as callers of older workflows do.
- [Queued signal E2E tests](../tests/e2e/sql/07_queued_signals.sql) cover early
  signals, loop restarts, restarts before loading and parallel branches.
- [Race E2E test](../tests/e2e/sql/23_signal_in_race.sql) exercises delivery
  to a parallel branch.
