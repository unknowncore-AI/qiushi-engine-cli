# MCP runtime

`aros-mcp` connects configured stdio and Streamable HTTP servers. Harness owns
Run/Turn and the tool ledger; this crate owns connection and remote-operation
evidence in a separate SQLite file beside that Harness database. Each Host's
selected user/workspace gets its own registry. No global MCP configuration is
shared between users.

Public Rust, Python and TypeScript contracts come from `contracts/schema.json`.
This crate reexports the generated `Mcp*` types; it does not define another set.

## Configure and discover

The Host mounts these paths under both `/v1` and `/api/v1`:

| Method / path | Body / result |
| --- | --- |
| GET /mcp/servers | `McpServerConfig[]` |
| PUT /mcp/servers | `McpServerConfig` → saved config |
| POST /mcp/servers/{id}/discover | `McpDiscovery`, including raw tools/resources/templates/prompts and explicitly selectable `registered_tools` |
| POST /mcp/servers/{id}/requests | `McpRequest` → durable `McpReceipt` |
| GET /mcp/invocations?server_id=…&limit=100 | newest receipts, maximum 1,000 |
| GET /mcp/invocations/{id} | retained receipt, no network call |
| POST /mcp/invocations/{id}/poll | observe remote task, respecting its poll interval |
| POST /mcp/invocations/{id}/cancel | persist cancel intent, attempt remote cancellation once |
| POST /mcp/invocations/{id}/input | `McpTaskInput` → retained receipt |

Example stdio configuration:

```json
{
  "server_id": "literature",
  "transport": "stdio",
  "command": "python",
  "args": ["server.py"],
  "cwd": "MCP/literature",
  "env_refs": {"API_TOKEN": {"reference": "env:LITERATURE_API_TOKEN"}},
  "package_ref": "mcp/literature@sha256:installed-version"
}
```

HTTP uses `transport: "streamable_http"`, `url` and optional `headers` such as
`{"Authorization":{"reference":"env:MCP_TOKEN","prefix":"Bearer "}}`.
`connection:<id>` references resolve through the Harness's existing protected
model credential store. Responses expose reference names, never resolved keys.
Stdio's `env` contains only non-secret process settings; use `env_refs` for keys.
Command arguments must not contain credentials. Server stderr is not forwarded
because arbitrary diagnostics can contain resolved credentials.

## HTTP OAuth

Set `oauth: {}` on a Streamable HTTP connection to discover its protected
resource metadata and authorization server. A pre-registered client can use
`oauth.client_id`, optional `client_secret_ref` (an existing `McpSecretRef`),
and `token_endpoint_auth_method` (`none`, `client_secret_basic`, or
`client_secret_post`). Without a pre-registered client, the runtime uses an
explicit HTTPS `client_metadata_url` when the issuer advertises that mechanism,
then dynamic registration if the issuer offers it. A server requiring a
pre-registered client reports that requirement. `issuer` optionally pins one of
the resource's advertised authorization servers; `scopes` adds requested scopes.
OAuth and a static Authorization header cannot be configured together. Stdio
continues to use its environment credentials.

| Method / path | Body / result |
| --- | --- |
| GET /mcp/servers/{id}/oauth | `McpOAuthStatus` without tokens or client secrets |
| POST /mcp/servers/{id}/oauth/authorize | `{}` or an allowed `redirect_uri` → status with `authorization_url` and `launch_url` |
| DELETE /mcp/servers/{id}/oauth | Forget local tokens/pending login; it does not claim provider-side revocation |
| GET /mcp/oauth/launch?ticket=… | Consume a one-time browser handoff and redirect to the authorization server |
| GET /mcp/oauth/callback | Public static callback bridge; no token exchange on GET |
| POST /mcp/oauth/callback | `McpOAuthCallback` → status, resume eligible original Runs |

Configure the actual product origin using
`Host::with_mcp_oauth_public_origin("https://research.example")`. Only that
origin's `/v1/mcp/oauth/callback` and `/api/v1/mcp/oauth/callback` are accepted;
request Host/Forwarded headers never select the redirect. HTTP is supported
only for an explicitly configured loopback origin during local development.
The same loopback exception applies to fixture resource/issuer endpoints;
remote authorization, metadata, registration and token endpoints require HTTPS.

For Web, open `authorization_url` in the browser that issued the authorize
request. For Desktop or another external browser, open `launch_url`: its random
single-use ticket locates the original tenant's pending grant, installs a
separate HttpOnly browser-binding cookie, and redirects to that same issuer.
The external browser need not have a product login cookie. It may complete only
that launched pending grant, validated by state, PKCE S256, issuer and the new
binding cookie. A normal Web pending grant retains ordinary tenant authentication.
GET status returns an unused launch link only to the original browser cookie.
Pending authorization expires after ten minutes; a new authorization replaces
the previous flow when its browser binding changed or it expired.

The callback bridge clears code/state from the URL before a same-origin POST.
It has no external assets, sends no referrer, and is not cached. Multi-user
Server assembly mounts this GET publicly. For the external-browser launch and
POST, it selects a unique existing tenant through
`Host::mcp_oauth_launch_matches(ticket)` or
`Host::mcp_oauth_external_callback_matches(state, headers)`; it never accepts a
tenant identifier from the callback. Then it calls `launch_mcp_oauth` or
`finish_mcp_oauth`. Ordinary authenticated callbacks use the selected Host router.

The private MCP SQLite file stores tokens, registration and pending PKCE state
(Unix mode 0600); public config, status, receipts and events contain no secrets.
Discovery uses a separate unauthenticated HTTP client. Bearer tokens are sent
only to the configured exact MCP endpoint, with redirects disabled. Authorization
codes are single-use and never persisted. Interrupted code exchange requires a
new login because the provider may already have consumed the code.

Expiry, HTTP 401 or a standard `invalid_token` response triggers one serialized
refresh. Concurrent late 401 responses reuse a token already rotated by another
request. Other 403 responses are not treated as expired credentials;
`insufficient_scope` retains the required scopes for the next login. Temporary
refresh failures retain the grant; an explicit client-error `invalid_grant`
requires login. Refresh does not replay an operation with an unknown outcome.

Token rotation preserves the issuer/client grant identity of existing remote
Tasks. A call rejected before dispatch or explicitly rejected for authorization
retains its invocation ID as `authorization_required`; successful login queues
that same call. Existing Tasks resume through their task ID. Harness waits
without repeated model requests, resumes the same eligible Run after callback,
and preserves paused/cancelled Runs. `Host::recover()` reconciles a token commit
that preceded a process stop before Run wakeup. Uncertain tool outcomes keep
their original no-replay behavior.

The implementation follows the current MCP
[authorization](https://modelcontextprotocol.io/specification/2026-07-28/basic/authorization),
[issuer discovery](https://modelcontextprotocol.io/specification/2026-07-28/basic/authorization/authorization-server-discovery),
and [client registration](https://modelcontextprotocol.io/specification/2026-07-28/basic/authorization/client-registration)
contracts. Real external services still determine their supported client
registration, scopes and refresh issuance; the included tests use local peers.

`cwd` is relative to the selected user workspace. The executable is resolved by
the OS or can be an explicit installed path. MCP servers execute with this user's
permissions; choosing a workspace does not create an OS sandbox. HTTP redirects
are disabled and endpoint URLs cannot embed credentials, query or fragment.

The client exposes one MCP root: the selected Host's existing user workspace,
as a correctly encoded `file://` directory URI. Main, Knowledge, Memory and
Scaling Runs use this same root. Their `working_directory` selects the relative
file starting point; it does not narrow the readable user workspace. Roots are
location hints, and do not enforce `write_scope` or make local files available
on a remote HTTP server. Existing Runtime write enforcement and MCP tool
admission remain responsible for those boundaries.

Legacy stdio and Streamable HTTP SSE `roots/list` callbacks are answered on the
transport path while the original tool is pending. The client advertises
`roots.listChanged`; a retained HTTP session records its last root URI, so moving
the same workspace and state updates that session with
`notifications/roots/list_changed` without changing task IDs or replaying tool
calls. Older stored sessions that never negotiated roots continue as before,
without claiming a newly negotiated capability or forcing reinitialization.

Modern MRTR and Tasks `roots/list` inputs are filled by the runtime. Roots-only
MRTR continues under the original invocation; mixed MRTR waits for the real
human response and adds roots to that same continuation. Task roots are submitted
once and polling observes their acknowledgement. A briefly repeated request for
already-submitted input stays in task observation rather than asking the human
again. GET receipt is read-only; POST poll also progresses automatic roots.
External input cannot replace the runtime's root URI. Automatic exchanges use
the configured request timeout and retain unknown outcomes without replay.

The [2026 roots specification](https://modelcontextprotocol.io/specification/2026-07-28/client/roots)
deprecates this feature; it is provided for server interoperability. Ordinary
file arguments, resource URIs and configured server locations remain available.

`protocol_version` may pin `2026-07-28`, `2025-11-25`, `2025-06-18`,
`2025-03-26`, or legacy stdio `2024-11-05`. Omission probes modern discovery,
then falls back to initialize/initialized only for a legacy peer. Streamable
HTTP supports JSON and SSE replies; legacy session IDs are retained across host
restarts, and interrupted SSE with an event cursor resumes by GET, not by
reposting a tool call. The deprecated separate HTTP+SSE endpoint transport is
not implemented.

The default capability set contains one `mcp` discovery/call tool. It does not
put every installed tool schema into every model context. After discovery,
callers may select particular `registered_tools` into `RunSpec.tools`; stable
`mcp_<hash>` names map to the actual server and original tool name. Generic
`mcp` calls also dispatch directly through this same registry. Installation
provenance in `package_ref` does not by itself activate an extension package.

Tool declarations use one offline reference check before becoming registered
provider tools, when `describe` selects a tool, and when a retained MCP tool
declaration enters a provider request. JSON Pointer, `$id`, anchors and recursive
references resolve within the supplied schema; valid declarations are not
expanded or rewritten. The current draft determines schema locations and
reference siblings. Examples, ordinary annotation URLs and unreferenced
definitions do not need retrieval. Checks of identical schema bytes are reused;
the saved catalog and its revision remain authoritative.

A missing reference reports the selected declaration's error; the source
descriptor stays in discovery and other tools remain usable. Network and file
references are never fetched, including URLs that happen to share the MCP
endpoint's host. Connection credentials never enter this resolver. This follows
the MCP [reference-resolution contract](https://modelcontextprotocol.io/specification/2026-07-28/basic/index#ref-resolution).
The check binds references; it does not validate call arguments or remote results.
Explicit `tools/call` still follows the peer's validation and existing admission,
and a completed invocation always replays its original receipt.

## Activate installed packages

`GET /v1/mcp/packages` lists runtime activation records. POST to
`/v1/mcp/packages/activate`, `/disable`, or `/unregister` uses an exact installed
reference, for example `{"kind":"plugin","name":"literature","revision":"…"}`.
The response is `McpPackageState`: active, partial, failed, disabled or
unregistered, with server IDs and per-server errors. A missing executable or a
failed discovery is reported as failed/partial and does not advertise working
tools.

Activation reads the existing Extensions installation history without writing
that database. It verifies the selected archive against its file digest and
starts contributions from the registered `System/state/extensions/.versions/<revision>`, preserving every
package resource. `plugin.json` or `manifest.json` can contain an `mcpServers`
object or name a JSON file inside the package; a single `connection` also works.
Relative stdio cwd defaults to this fixed version directory. `${PACKAGE_ROOT}`
in command/args/env expands to that directory, and `${WORKSPACE_ROOT}` identifies
the owning user workspace. A stdio `command` of exactly `${RESEARCH_PYTHON}` uses
the Host's selected research interpreter, including its venv path. Complete
Desktop and CLI/Web installations supply this interpreter; no system Python or
PATH modification is needed. An explicit ordinary command keeps its existing
meaning. A missing selected interpreter is reported before registration changes.
The resolved executable is retained with that activated package revision, so
later Host configuration changes do not silently switch admitted Tasks. Activate
a new installation revision to select a different interpreter; existing revision
bindings remain fixed.

`${ENV_NAME}`/`env:NAME` or `{ "env":"NAME" }` in env
or HTTP headers become runtime credential references. Header prefixes such as
`Bearer ${TOKEN}` are supported. Literal header credentials are rejected.

Each package revision/contribution has a distinct server ID. Activating a newer
revision disables old registrations without rebinding their task IDs or process
configuration. Disable and unregister stop new admissions and close idle stdio
connections; a connection with unresolved work remains available for observing
or cancelling it. Configuration and archive references are retained with tasks.
The default model context continues to contain only the common `mcp` entrypoint.

Runtime unregister does not delete installed files or edit Extensions history.
The Extensions owner removes the working copy through its own uninstall
transaction, preserving user edits and archived task references. Installed and
active revisions may differ: uninstalling a package first unregisters every
activation for its kind/name, not merely the most recently installed revision.

## Calls and continuation

An HTTP client submits a stable invocation ID:

```json
{
  "invocation_id": "paper-lookup-1",
  "method": "tools/call",
  "params": {"name": "lookup", "arguments": {"query": "research topic"}}
}
```

Direct HTTP requests omit `run_id` and `tool_call_id`. Harness provides those
associations for model tool calls. Tools/resources/prompts listing supports the
peer's pagination; discovery follows all pages, and explicit requests retain
the page's `nextCursor`. Resources/read and prompts/get retain their native
result structure. Modern HTTP forwards standard metadata and `x-mcp-header`
parameters, including encoded non-ASCII values.

The operation is durably recorded before dispatch. Reusing the same ID and
request returns its original receipt; reusing the ID for different work fails.
`unknown` means the outcome was not established. It is never permission to repeat
the operation. Each dispatch retains the discovered read-only declaration and
whether it can issue a remote task. Interrupted or timed-out reads that cannot
issue a task return a failed receipt; possible writes and task dispatches remain
unknown. Older receipts without those declarations retain their original meaning.
Caller disconnection releases idle request-scoped connections while outstanding
calls and remote tasks retain theirs. Repeating an invocation ID returns its
saved receipt without redispatch.

Modern Tasks keep `taskId`, input requests, final result/error, polling hints and
timestamps. The runtime implements tasks/get, tasks/update and tasks/cancel.
Legacy 2025-11-25 Tasks use the advertised per-tool taskSupport and
tasks/get/result/cancel. The initial call is never replayed to recover a task.
Once the remote task has ended, a failure to read its result returns that task's
status, original invocation ID and read error to the caller. Research can continue;
an explicit poll can retrieve the same result later without repeating the action.
Disabling a server blocks new calls while existing task handles remain observable
and cancellable. Changing its endpoint/command with unresolved operations is
rejected; use another server ID for a different authority. A changed credential
principal also blocks task continuation instead of silently rebinding it.

For a modern task's `input_required`, render `receipt.task.inputRequests` and
send the user's response through `/input`:

```json
{"input_responses":{"answer":{"action":"accept","content":{"choice":"A"}}}}
```

The human input owner supplies elicitation responses; models cannot auto-approve
them. The runtime supplies roots from the selected workspace.
Submitted keys are persisted before sending, so an interrupted acknowledgement
does not replay human input. Poll for the subsequent task state. Modern MRTR
`input_required` without a task retains its opaque requestState and continues
from that stored response: automatically for roots-only requests, or when the
human's input is supplied through this same endpoint.
The client advertises form elicitation and roots; automatic sampling, URL
elicitation, resource subscriptions and external-reference JSON Schema retrieval
are not advertised or executed. Unsupported legacy client requests receive
method-not-found.

`cancel_requested` and `cancel_acknowledged` are separate from the observed remote
task state. A disconnect during cancel retains intent; later polls establish
the outcome. Cancelling a Run requests cancellation for its known MCP tasks;
the remote receipt remains available even after the Run itself stops.

Completed MCP tools use the common Harness ToolCompleted/MessageAdded commit.
Text, image, audio and embedded resources project into common content/asset
blocks. The original MCP JSON, structuredContent, annotations and metadata remain
in the receipt. Tool errors retain `isError`. No MCP-native block is mislabeled
as a model provider's native content.
Unfinished or failed result reads include the invocation ID and observed task
status, so the caller can read or poll that exact invocation. Successful ordinary
results contain the service's content; explicit requests can opt into a receipt.

## Integration and verification

Host assembly is `mod mcp;` and `.merge(mcp::routes())` in the existing API router.
Capabilities can use `host.harness.available_tools()?`. Existing origin/auth and
selected-Host middleware must cover these routes. There is no additional MCP
authentication database.

```sh
cargo test -p aros-mcp --test runtime
cargo test -p aros-mcp --test roots
cargo test -p aros-harness --test mcp-continuity
cargo test -p aros-mcp --test oauth
cargo test -p aros-host --test mcp_oauth
```

The fixtures launch real local stdio/HTTP peers and a local model protocol peer;
they make no paid calls. They cover both protocol eras, pagination, resources,
prompts, media results, session/SSE reconnect, task restart/input/cancel,
unknown-outcome no-replay, actual Harness dispatch and fork working directories.
Roots checks cover numeric callback IDs, concurrent tools, both transports and
protocol eras, original-task restart, workspace relocation, old session rows,
mixed human/roots requests and disconnected continuations. The Harness fixture
verifies that distinct Main/Knowledge/Scaling working directories retain the
same selected user root and reuse the server connection. Windows drive and UNC
URI checks run on Windows; Unicode and reserved-character URI checks run locally.
OAuth fixtures also cover authorization/PKCE, confidential and dynamic clients,
metadata identity, scope expansion, concurrent refresh, Task restart, Web and
external-browser callbacks, tenant isolation, paused Runs and the token/wakeup
restart boundary. To try the product UI against this fake service, run
`python3 -u crates/mcp/tests/fixtures/oauth_server.py --port 18791`, save the
printed `config`, and authorize it. This loopback fixture automatically grants
synthetic credentials and must not be used as an authentication service.

Protocol references: [2026 versioning](https://modelcontextprotocol.io/specification/2026-07-28/basic/versioning),
[Streamable HTTP](https://modelcontextprotocol.io/specification/2026-07-28/basic/transports/streamable-http),
[released Tasks extension](https://tasks.extensions.modelcontextprotocol.io/specification/2026-07-28/tasks),
[legacy Tasks](https://modelcontextprotocol.io/specification/2025-11-25/basic/utilities/tasks),
[MRTR](https://modelcontextprotocol.io/specification/2026-07-28/basic/patterns/mrtr).


Run deletion freezes that Run's MCP admission before cleanup. The owner keeps
unknown outcomes and active remote task receipts until their existing cancel/poll
path provides terminal evidence; original tools/call requests are never repeated.
Terminal local invocation arguments/results are then removed, with only deleted
Run/invocation identities retained to reject replay. Other Runs, shared servers,
connections, OAuth sessions and catalogs are unchanged. This removes the client's
owned copies; remote service retention is governed by that service, and MCP task
cancellation does not imply deletion of the server's own history.
