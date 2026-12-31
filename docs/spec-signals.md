# Signals Specification

## Overview

Signals let an external sender notify a running workflow, for example when
an approver makes a decision or a job finishes. A signal is **not a message
saved for a future wait**. If the engine processes the signal before a
matching wait has subscribed, the signal is dropped.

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

`OK` confirms that the engine accepted the signal for the root instance. It
does not confirm that any wait received it. See [Error Handling](#error-handling)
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

The sends below assume the corresponding waits are already subscribed.
Neither a fixed delay nor a node status of `running` guarantees this.
See [Signal Delivery](../USER_GUIDE.md#signal-delivery) for guidance on
timeouts and resending.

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

A timeout means the wait received no matching signal before its timer fired.
An early callback can be accepted and its signal dropped before subscription.
Record the timeout, not a job failure: the external job may have succeeded.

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
   marks the node `running` **before** `execute_signal_node()` calls
   `ctx.schedule_wait()`. For a timed wait, `ctx.select2()` races the
   subscription against a durable timer.
3. [`df.signal()`](../src/dsl.rs) checks that the caller can see the
   `df.instances` row under row-level security. It refuses a finished
   instance. Otherwise it locks the row `FOR KEY SHARE`, so retention cannot
   remove it during the send. It does not check whether the workflow has
   subscribed.
4. [`raise_external_event()`](../src/client.rs) checks the root's current
   engine execution and enqueues the event for the root in one transaction.
   It sends nothing if the engine has finished the workflow or does not know
   it. It then attempts to send a copy to each descendant it finds running.
   These include parallel branches and non-root loops. Inspecting
   descendants or sending a copy can fail with a warning without changing
   the root call's `OK` result.

Each orchestration matches its own copy to a pending subscription of that
name. An unmatched event can remain in the orchestration history, but the
engine does not buffer it for a later subscription.

## Error Handling

| Scenario | Behavior |
|----------|----------|
| Missing or inaccessible instance | `df.signal()` raises `Instance not found or access denied: <id>`. |
| Engine rejects the send to the root | `df.signal()` raises an error. |
| Engine's queue stays locked for 30 seconds | `df.signal()` raises an error and queues nothing. |
| Completed, failed or cancelled instance | `df.signal()` raises SQLSTATE `55000`, even if the caller's snapshot still shows the instance as `running`. |
| Instance finishes after the check | `df.signal()` returns `OK`, but the signal is not delivered. |
| No matching subscription yet, or wrong signal name | The engine drops the signal. An untimed wait can then wait indefinitely. |
| Child branch not found running during fan-out | The branch misses the signal. |
| Parallel branches subscribed to the same name | One send can satisfy every matching branch. |
| Multiple sends for one wait | One signal satisfies the wait. Extra signals are dropped unless another matching wait is subscribed when they are processed. |
| Timer wins | The wait returns `timed_out: true` and `data: null`, not an error. |

## Tests

- [DSL unit tests](../src/lib.rs) cover node construction, names and timeouts.
- [Signal E2E tests](../tests/e2e/sql/07_signals.sql) cover delivery, timeouts
  and payloads. The basic test resends because the first send can precede
  subscription.
- [Race E2E test](../tests/e2e/sql/23_signal_in_race.sql) exercises delivery
  to a parallel branch.
