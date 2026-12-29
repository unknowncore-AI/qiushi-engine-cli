# Scheduled work and external agent conversations

`aros-control` owns trigger delivery and external CLI attachments. It does not
own Harness Run/Turn, research Loop/Step or execution process state. SQLite
(default) or PostgreSQL contains the trigger/input journal; actual Run and process receipts remain with
their existing owners. Each store binds a trusted user/workspace on first open;
opening it for another owner or submitting another user's scope fails.

Both stores expose `open_with_storage(..., StoreConfig)`;
`Host::with_controls_storage(path, owner, profiles, config)` selects them together.
These public entry points receive the deployment's **base** tenant namespace,
then append `_control` exactly once. The deployment derives the base as `aros_`
plus the first 32 SHA-256 hex characters of compact JSON
`[deployment_id,user_id,workspace_id]`. Requests do not choose this namespace.
The shared `aros-storage` crate owns the PostgreSQL driver, verified TLS,
connection-reference lookup and timeouts. Control owns its native SQL in
`sql/001_sqlite.sql` and `sql/001_postgres.sql`; there is no SQL-text translation.

Control's owner row serializes short PostgreSQL write transactions, retaining
SQLite's transaction ordering for idempotent command receipts and trigger
leases. Independent workers can claim schedules; the lease token fences stale
delivery completion. A small idle connection pool avoids repeated TLS setup
while polling. Failed sessions are discarded; a new request can reconnect,
but a failed SQL operation or transaction is never automatically replayed.

Switching configuration does not hide an existing SQLite journal. Use
`migrate_sqlite_to_postgres(source, owner, base_config, executor)` while the
deployment is changing backends. The migration holds a SQLite writer cut,
streams all domain records into one PostgreSQL transaction, and retains command
receipts, occurrence/input sequence counters, leases, frozen CLI requests,
native thread IDs and output cursors. It accepts an empty destination or its
own identical prior import. A `MigrationReceipt` records the source digest,
row counts, destination schema and original execution owner.

PostgreSQL commits before the SQLite closure marker. A repeated explicit
migration recognizes the destination receipt and can finish that marker without
overwriting later PG work. A changed source cut or unrelated destination state
returns a conflict. After closure, existing/new SQLite store handles reject
further operations. This is recoverable migration across two transactions;
it does not claim a cross-database atomic commit.

External loops bind to the existing `LocalExecutor::identity()`, not a new
control-runtime identity. A different execution ledger may accept shared
inputs or cancellation intent and read the control attachment, but it cannot
dispatch, observe local output or kill the owner's process. The original owner
handles those intents; its stable execution receipts prevent a lost control
commit from repeating a native turn. A foreign attachment has `execution:null`
until queried on the actual process owner. Moving Control to PG does not move
workspaces, process receipts, CLI native history or live processes to another
machine. Unavailable owners are not silently rebound.

`tests/postgres.rs` uses an isolated PostgreSQL instance and real local
subprocesses to check concurrent leases, explicit migration, the commit/marker
gap, source closure, executor affinity, native continuation, namespace isolation
and reconnect after database restart. It makes no provider/model calls.

## Host integration

The supplied `host/src/schedules.rs` and `host/src/agent_loops.rs` are independent
Router modules; the integrating Host declares them with `pub mod`. Construct
them once per tenant, using that tenant's Host clone, workspace executor and
state directory. Never choose the store owner from a request payload.

```rust,ignore
let schedules = ScheduleService::new(host.clone(),
    ScheduleStore::open(state.join("control.sqlite"), owner.clone())?);
let loops = AgentLoopService::new(host.clone(),
    AgentLoopStore::open(state.join("control.sqlite"), owner,
        host.executor.clone(), configured_cli_profiles)?);
let routes = schedules.clone().router().merge(loops.clone().router());
// Merge under the same authentication/origin middleware as the tenant Host.
// The product's /api alias can nest a clone of these routes.
let schedule_worker = schedules.spawn(shutdown.subscribe());
let loop_worker = loops.spawn(shutdown.subscribe());
// Signal and await workers when this tenant runtime shuts down.
```

One-shot and fixed-period times use UTC Unix milliseconds. Intervals accept
1 second through 365 days. Calendar schedules use an IANA time zone, local
hour/minute and selected weekdays; daily work selects all seven days. A skipped
local time at the spring DST transition has no occurrence. A repeated local time
at the autumn transition runs once, at its earlier instant.
After downtime, missed ticks coalesce into one occurrence whose
`scheduled_at_ms` is the first missed time and `missed_intervals` counts the
additional skipped occurrences. The next due time stays on the original cadence
or local calendar, without replaying every missed invocation.
History and errors remain queryable; there is no model call just to wait.

An occurrence freezes its target before delivery. Its stable command ID and Run
ID survive lost replies and expired delivery leases. The destination must honor
that command ID: the included adapter uses Harness `submit_command` or the
tenant's existing research proxy. SQL does not pretend to atomically commit a
remote command. A transport failure retries that same identity with bounded
backoff. A definite command rejection is recorded as failed.

Pausing stops future claims and holds pending delivery. A command already leased
may complete; pausing does not cancel its Run. Resuming retains the same pending
identity. Editing a definition affects future occurrences; accepted occurrences
keep their frozen target. Editing only a title/target does not rearm a consumed
one-shot. Set a new trigger time to explicitly run it again. Interval triggers
can admit new Runs while earlier Runs continue; research commands enforce their
own Session admission and budgets.

Deleting a schedule removes it from the active list and cancels delivery that
has not started. Its definition and history remain readable by ID. A command
already in flight can still be accepted and have its receipt recorded; deleting
the arrangement does not cancel research that has already received it.

## HTTP contract

Public types have one source in `contracts/schema.json`. Generated Rust,
TypeScript, Python and OpenAPI share the exact wire fields; this crate re-exports
the Rust types. `ScheduleFiringExt` supplies command/Run identities without moving
scheduler behavior into the generated contract. Import the trait when using
those helpers (`use aros_control::*` already includes it).

| Route | Request and result |
| --- | --- |
| `GET /v1/schedules` | Optional `project_id`, `session_id`, `after` (last ID), `limit=50` (1..200); array of `ScheduleSnapshot` |
| `POST /v1/schedules` | `{command_id, expected_revision: null-or-integer, spec: ScheduleSpec}`; `ScheduleSnapshot` |
| `GET /v1/schedules/{id}` | `ScheduleSnapshot` |
| `POST /v1/schedules/{id}/enabled` | `{command_id, expected_revision, enabled}`; `ScheduleSnapshot` |
| `POST /v1/schedules/{id}/delete` | `{command_id, expected_revision}`; deleted `ScheduleSnapshot`, retaining history |
| `GET /v1/schedules/{id}/history` | Optional `before_seq`, `limit=50`; newest-first `ScheduleFiring[]` |
| `GET /v1/agent-loops/profiles` | Configured profile IDs; no credential/config contents |
| `GET /v1/agent-loops` | Same project/session/ID pagination; `LoopAttachment[]` |
| `POST /v1/agent-loops` | `{command_id,spec:AgentLoopSpec}`; attachment only, does not call a model |
| `GET /v1/agent-loops/{id}` | `LoopAttachment`, retaining the native `thread_id` separately from execution IDs |
| `POST /v1/agent-loops/{id}/input` | `{command_id,text}`; durable `LoopInput` acceptance; worker dispatches it |
| `GET /v1/agent-loops/{id}/input` | `after_sequence=0`, `limit=50`; `LoopInput[]` |
| `GET /v1/agent-loops/{id}/output` | `input_id`, `stream=stdout|stderr`, `offset=0`, `max_bytes=32768` (up to 1MiB); existing binary `OutputChunk` with `next_offset` |
| `POST /v1/agent-loops/{id}/cancel` | `{command_id}`; cancel queued inputs and request cancellation of the real process; attachment includes its actual receipt |

`ScheduleSpec` is `{id, scope, session_id?, title, trigger, target, enabled}`.
`scope` is the existing `{user_id,workspace_id,project_id?}` contract. Trigger is
`{kind:"once",at_ms}`, `{kind:"interval",start_at_ms,every_ms}` or
`{kind:"calendar",start_at_ms,timezone,hour,minute,weekdays}`. Weekdays are a
nonempty, unique selection from 1 (Monday) through 7 (Sunday). Target is either
`{kind:"run",spec:RunSpec}` (standalone domain only), or
`{kind:"research",operation,payload}`. Research operations are `task`,
`create_session`, `message`, `start_loop`, `spirit`.
Owner scope/Session/command IDs are supplied by the adapter. Session operations
validate that the Session belongs to the same scope before delivery.

`task` uses `{text}` for an existing Session and `{text,template}` for a new
Session on each occurrence. The template uses the existing Session model,
mode, instructions, budget and context-policy fields. A stable creation command
retains the normally allocated Session ID across delivery retries. The task
records its instruction once and invokes the existing reply owner; it does not
create a second research loop. An existing Session keeps its goal, model and
controls. If paused, it receives the instruction but does not resume itself.
The receipt includes `session_id`, `message_id`, `run_id` and the actual `reply`
projection, allowing clients to follow the answer in its Session.

Legacy operations keep their existing Research API semantics. In particular,
`create_session` creates the Session without requesting an initial reply and
retains its original stable ID scheme; existing schedules are not rewritten.

`ScheduleSnapshot` is `{spec,revision,next_due_ms,created_at_ms,updated_at_ms,deleted_at_ms?}`.
`ScheduleFiring` includes `seq,id,schedule_id,revision,scope,session_id,
scheduled_at_ms,missed_intervals,target,state,attempts,retry_at_ms,lease_token,
lease_until_ms,receipt,error`; state is pending/dispatching/delivered/failed/cancelled.
The receipt acknowledges destination admission; read the destination for its
current Run/research state. A `delivered` firing is not research completion.

## External CLI profiles and continuation

`LoopProfile` is host configuration: `{id,program,args,protocol,
timeout_ms?,max_output_bytes?}`. Protocol is `codex_exec`, `claude_code_stream`
or `claude_code_json`. `program` names an installed absolute executable;
`args` are explicit prefix arguments (e.g. `--profile research`). Credentials are
resolved by that CLI's protected configuration or an explicitly installed
credential-loading entrypoint. Execution uses its existing restricted base
environment and workspace home; it does not inherit arbitrary Host credentials.
Do not place secret values in profile arguments or execution requests. The store
does not copy a login, install a CLI or silently enable permission-bypass flags.
Omitting `max_output_bytes` retains complete CLI output on disk; an explicit
positive value limits retained bytes per stream. Reads remain paginated. Existing
attachments keep their frozen profile, including any previously configured cap.
The event reader stores byte cursors rather than partial message bodies in the
control database. Large JSONL events and single JSON results are read from the
execution log in pages, projecting only native thread and completion metadata.
Their original contents remain available through the output endpoint; large
failure events refer there for full error details. A control restart continues
the same event and execution without repeating the CLI input. Background observation
reads only the active input identity and output cursor. With no new output or
process completion, it leaves the input record unchanged and does not rebuild
the user-facing attachment. Output progress and completion still commit against
the cursor read before parsing.

`AgentLoopSpec` is `{id,scope,session_id?,profile_id,cwd}`; cwd is workspace-relative.
Creation freezes the selected profile. Each input has a stable execution ID and
is sent once as a CLI turn through `LocalExecutor::start_background`. The installed
`aros-execution-supervisor` owns its process, output and original receipt after
the Host exits. It uses the same resource admission and runtime installation
lease as other background work; missing supervisor configuration is an error.
Input text is persisted with the execution request and delivered through stdin;
it does not consume the operating system's argument space. Calls use an argv,
never shell interpolation:

```text
<program> <profile-args> exec --json --skip-git-repo-check -- -
<program> <profile-args> exec resume --json --skip-git-repo-check <thread_id> -- -
```

The Codex adapter recognizes native `thread.started`, `turn.completed`,
`turn.failed` JSONL events. Native stdout is retained by execution and read by byte cursor;
UTF-8 decoding belongs after assembling bytes, so pagination can split a code
point. A zero process exit without a valid native completion is not success.
Same-command input retries return their original acceptance. Additional inputs
queue while a turn runs, then resume the same provider thread. A new explicit
input can continue that thread after a confirmed cancellation.
Cancellation intent is durable before contacting execution; a restarted worker
finishes that cancellation even when a later input has already been queued. Native startup and
cancellation run outside the control writer transaction. Execution records a
cancelled request even if its dispatcher has not registered it yet, so a delayed
dispatch cannot launch work after that cancellation. Independent conversations
advance concurrently; each native input retains its original execution ID.

Claude Code profiles use the same input queue, output cursors and cancellation:

```text
<program> <profile-args> --print --output-format stream-json --verbose --include-partial-messages [--resume <session_id>] --input-format text
<program> <profile-args> --print --output-format json [--resume <session_id>] --input-format text
```

The stream adapter retains the `system/init` native `session_id`; a final
`result` checks that same identity. JSON mode assembles one complete object,
including pretty-printed output, and obtains its Session ID from the result.
Both require `subtype: "success"`, `is_error: false` and a successful process
receipt before completing an input. Error results remain failures even when
their subtype says success or the process exits zero. Partial messages, tool
events and reported usage stay in the original output; the adapter does not
reinterpret them as Harness turns or add estimated provider costs.

The common `thread_id` attachment field holds Codex's thread ID or Claude Code's
Session ID, independently of the local execution ID. Claude JSON mode can only
learn that ID at the final result; use streaming when a Session must be attached
while it is running. Provider framing/continuation flags are owned by the
adapter: profiles cannot set `--continue`, `--fork-session`, disable native
persistence or override output/resume arguments. Permissions, model/settings
selection and existing CLI credentials remain configured by the host owner.
Native events and JSON results are read incrementally from retained execution
output; large events do not require a second full copy in the control journal.
New inputs use stdin, while previously dispatched argv requests retain their
original request and receipt. Provider-specific stdin/context limits remain
native CLI errors; the adapter does not impose the former 16KiB argv limit.

`LoopInput` is `{id,sequence,text,state,execution_id,created_at_ms,finished_at_ms,
error}`. State is queued/dispatching/running/completed/failed/cancelled/uncertain.
`LoopAttachment` is `{spec,thread_id,cancelled,pending_inputs,current_input,
execution}`. These are input delivery/native-protocol observations, not another
Harness Run state machine. `execution` is the actual executor receipt.

Restart resumes queued delivery and observes the same surviving execution,
output cursor and native identity. An interrupted supervisor acknowledgement
also reconciles the registered receipt before permitting another turn.
The Host walks pending conversations by stable ID, continuing from the last
page and wrapping after the end. Running conversations remain observable
without keeping later conversations outside the worker's discovery window.
Each conversation retains its own persisted input sequence.
Pre-upgrade thread-owned executions keep their original identity; they are not
converted or relaunched. If execution loses its supervisor, the input becomes
uncertain; it is not automatically replayed and queued follow-ups remain held.
Adopting a CLI process after its independent supervisor is lost, or steering an
in-flight CLI turn, remains unsupported. A missing native thread cannot be
replaced by `--last` or a new thread
without explicitly creating a new loop. Native history stays in the selected
CLI's own profile; retaining our thread reference does not recreate deleted CLI
history.

The protocol was checked against the installed CLI help, fixed v08
`f54993cb` exec/resume thread handling, and
[official non-interactive documentation](https://learn.chatgpt.com/docs/non-interactive-mode).
Claude Code was checked against installed 2.1.291 CLI help,
[official headless/resume documentation](https://code.claude.com/docs/en/headless)
and the official SDK's result fields. Local subprocess fixtures exercise both
protocols' continuation and cancellation without invoking either CLI or any
paid model. Native Windows/macOS execution is not certified here. These two
adapters do not claim support for every external-agent ecosystem or in-flight
SDK control-message steering.

Build the shared supervisor before running the loop subprocess checks:

```sh
cargo build -p aros-execution --bin aros-execution-supervisor -p aros-host --bin aros-host
AROS_EXECUTION_SUPERVISOR="$PWD/target/debug/aros-execution-supervisor" \
  cargo test -p aros-control --test agent_loops --test claude_loops
AROS_HOST_BINARY="$PWD/target/debug/aros-host" \
  AROS_EXECUTION_SUPERVISOR="$PWD/target/debug/aros-execution-supervisor" \
  python3 crates/host/tests/external_loop_reopen.py
```

The Host check kills the actual launching process while a deterministic CLI
turn is running, lets that original process finish without a Host, then reopens
the same state and reads its retained input/result. It checks the original PID,
one side effect, native-thread follow-up and unchanged credential isolation.
Control also retains explicit unknown-history and failed-supervisor-acknowledgement
checks; neither condition authorizes redispatch.
