# Contract Reference

The Contract is the versioned RPC schema shared by the CLI, the MCP server, and
the SDK. This reference describes what the current daemon implements: the
transport, the result envelope, the version handshake, method routing, the Tool
catalog, and the two error channels.

The daemon recognizes sixteen method names. `contract.version`, `tools.list`,
`tools.call`, `session.create`, and `session.end` have handlers in this build.
The other eleven known methods return a `not_implemented` error envelope. A
method name outside the sixteen is an `unknown_method` protocol error.

## Transport and framing

- JSON-RPC 2.0 over newline-delimited JSON on one Unix socket.
- A frame is one JSON value on one line, at most 1 MiB (`MAX_FRAME_SIZE`).
- Each connection is multiplexed. The daemon reads frames continuously and
  dispatches known methods concurrently, with a fixed cap of 128 requests in
  flight per connection. Responses are written through one serialized writer
  per connection and may therefore arrive out of order; correlate each
  response with its request by `id`.
- After reading a frame the daemon waits for one of the 128 in-flight slots
  before dispatching it. While all 128 are in flight it stops reading further
  frames, so at most one frame is read ahead. This backpressure bounds the
  queued work; the daemon never buffers unbounded work for a connection.
- The `contract.version` handshake is processed before any later frame on the
  same connection: no later request is dispatched until the handshake response
  has been produced.
- The daemon answers every request `id` exactly once. Its response `id` equals
  the request `id`; a `null` `id` appears only on a `parse_error`.
- An inbound frame larger than `MAX_FRAME_SIZE` is answered with
  `frame_too_large` when the daemon can recover an `id` from the first 1 MiB,
  after which the daemon closes that connection.
- A request carries `jsonrpc`, an integer `id`, `method`, and `params`. `params`
  is an object and defaults to `{}`.
- The daemon decodes every frame as a request. A frame that is not valid JSON,
  or valid JSON that does not match the request shape, is a `parse_error` with
  a null `id`.
- A response carries `jsonrpc`, the same `id`, and exactly one of `result` or
  `error`.

### Request ids

Daemon to client:

- The `id` of every response equals the `id` of the request it answers.
- `null` is used only for `parse_error`, where no request `id` was decoded.
- Every request `id` is answered exactly once.

Typed client to daemon:

- Ids are positive integers, allocated atomically starting at 1 per connection.
- An id is never reused within a connection.

## Result envelope

Every method, once the connection is negotiated, returns its domain outcome in
the JSON-RPC `result` member as one envelope:

```json
{"status":"ok","data":{}}
```

```json
{"status":"degraded","data":{}}
```

```json
{"status":"error","error":{"code":"<stable>","message":"<human>","data":{}}}
```

- `status` is `ok`, `degraded`, or `error`.
- `ok` and `degraded` carry `data`. `degraded` uses the same data shape as
  `ok`; only the status differs.
- `error` carries a domain failure: a stable `code`, a human-readable
  `message`, and optional `data`.
- The optional `data` member belongs to the error object, not the envelope.

`Outcome::is_error()` is the single shared predicate for an error envelope: it
is true for `status` `error` and false for `ok` and `degraded`. Every surface
that reduces an envelope to a coarser signal derives that signal from this
predicate rather than matching the variants itself, so those mappings cannot
diverge. MCP's `isError` flag and a CLI exit code, when those surfaces land,
both ask the same function.

Domain failures use this envelope. Protocol failures use the JSON-RPC `error`
member. The two channels never mix.

## Version negotiation

`contract.version` is the handshake and the first call on a connection.

Params:

```json
{"client_protocol_major": 1}
```

`client_protocol_major` is required and is an integer.

A client is compatible when:

```text
min_client_major <= client_protocol_major <= protocol_major
```

A compatible handshake returns this envelope in `result` and unlocks the
connection:

```json
{"status":"ok","data":{"semver":"0.1.0","protocol_major":1,"min_client_major":1,"capabilities":["environment"]}}
```

`capabilities` lists the optional Contract features the daemon advertises. This
build advertises `environment`: a daemon advertising it can provision
Environments through `session.create` and `session.end`.

An incompatible handshake returns a JSON-RPC error, not an envelope, with code
`-32002` and this data object:

```json
{"code":"version_mismatch","semver":"0.1.0","protocol_major":1,"min_client_major":1}
```

Rules:

- Repeating `contract.version` on a negotiated connection is allowed and
  returns the same `ok` envelope.
- Pipelining the handshake with later requests is allowed: the handshake frame
  is processed first, so those later frames see a negotiated connection.
- Every other known method on an unnegotiated connection returns the same
  `version_mismatch` protocol error.
- An unknown method returns `unknown_method` regardless of negotiation.

Validation order:

```text
decode request (parse_error) -> method lookup (unknown_method)
  -> negotiation check (version_mismatch) -> params validation (invalid_params)
```

## Methods

Every method except `contract.version` requires a negotiated connection; on an
unnegotiated connection it returns the `version_mismatch` protocol error.

| Method | Route | Status in this build |
| --- | --- | --- |
| `contract.version` | handshake and version query | `ok` envelope |
| `tools.list` | Tool catalog | `ok` envelope; needs no Session |
| `tools.call` | Tool invocation | result envelope; malformed params are `invalid_params` |
| `session.create` | session lifecycle | `ok` or `degraded` envelope; Session error codes |
| `session.get` | session lifecycle | `not_implemented` |
| `session.end` | session lifecycle | `ok` envelope; Session error codes |
| `artifact.get` | artifacts | `not_implemented` |
| `history.sessions` | history | `not_implemented` |
| `history.events` | history | `not_implemented` |
| `snapshot.list` | snapshots | `not_implemented` |
| `snapshot.diff` | snapshots | `not_implemented` |
| `snapshot.restore` | snapshots | `not_implemented` |
| `policy.get` | policy | `not_implemented` |
| `policy.allow` | policy | `not_implemented` |
| `policy.revoke` | policy | `not_implemented` |
| `gc` | maintenance | `not_implemented` |

The eleven `not_implemented` methods are routed but do not interpret their
params, because their Feature has not landed. Each returns a domain error
envelope such as:

```json
{"status":"error","error":{"code":"not_implemented","message":"method snapshot.list is not implemented in this build"}}
```

## session.create

`session.create` provisions an Environment for a Workspace and returns the
Session. Params:

```json
{"workspace":"/home/dev/app","name":"checkout-flow"}
```

- `workspace` is a required string. A missing or non-string `workspace` fails
  with the `invalid_params` protocol error.
- `workspace` must be the absolute path of the Workspace directory that holds
  `tessik.toml`. A relative path is `invalid_config`.
- `name` is an optional label carried on the Session result.

`session.create` decodes its params before anything else; a missing or
non-string `workspace` is `invalid_params`. It then validates before it touches
the container runtime: a relative `workspace`, a path that is not a directory,
an unreadable `tessik.toml`, or any configuration rule failure is
`invalid_config`, and no runtime command runs.

It then performs these steps in order:

1. Detect the container runtime. No usable runtime is `runtime_unavailable`.
2. Create a private network for the Session, one labelled container per
   declared Service, the Workspace mount, and the cache volumes for declared
   cache directories. Cache volumes are workspace-scoped and keyed by setup
   inputs, not by Session, and creating them is idempotent across Sessions.
3. Start the app Service's container; it must be running before setup can
   execute.
4. Run the Setup command in the app container, appending its output to the app
   Service's captured log. A nonzero exit is `setup_failed`: the attempt's
   containers and the Session network are removed, while workspace cache
   volumes are retained and no completion marker is recorded, so the next
   Session reruns setup.
5. Start the remaining Services in declaration order.
6. TCP-probe each Service's readiness port until every Service is ready or the
   readiness deadline expires.
7. Hand the Session to a background supervisor that polls every Service that
   is not failed, restarts it when its container exits or its declared health
   probe fails, and marks a Service that exhausts its restarts `failed`.

The app container starts first because setup runs inside it; the remaining
Services start in declaration order.

The Workspace is bind-mounted read-write at `/workspace` on the app Service
only. Each declared cache directory is backed by one named cache volume.

The readiness deadline defaults to 180 seconds and is overridden by
`TESSIK_READINESS_TIMEOUT_MS`, in milliseconds. The supervision interval and
restart limits have their own overrides, documented under
[Health supervision](#health-supervision).

A Session that reaches ready returns `ok`; an expired deadline returns
`degraded` with the Environment retained. Both carry this data shape:

```json
{"status":"ok","data":{"session_id":"7d4c3b2a-9f8e-4d6c-b5a4-132435465768","workspace":"/home/dev/app","name":"checkout-flow","state":"ready","services":[{"name":"app","role":"app","state":"ready","endpoint":"http://127.0.0.1:32768","restart_count":0,"log_tail":"ready in 412 ms\n"}]}}
```

- `state` is `ready` or `degraded` in a `session.create` result, and `ended` in
  a `session.end` result.
- Service `state` is `starting`, `ready`, `failed`, or `exited`.
- A Service whose container exits before it becomes ready is reported `failed`,
  and `last_error` names the exit code.
- Service `role` is `app` or `backing`.
- `endpoint` is a `http://127.0.0.1:<port>` URL when the Service published a
  port, and is omitted when it published none.
- `restart_count` is the number of supervisor restarts of the Service.
- `last_error` is present only when the Service recorded a failure, and names
  the last container exit or health probe failure.
- `log_tail` carries the final 4096 bytes of the Service log, prefixed with
  `[truncated N bytes]` when earlier bytes were dropped.
- `services` has one entry per declared Service, in declaration order.

Per-Service full logs are kept in the data directory at
`sessions/<session_id>/logs/<service>.log`.

### Health supervision

After readiness the daemon supervises the Session in the background, polling
each Service that is not already failed once per health interval. At each poll
it inspects the Service container and, for a ready Service that declares an HTTP
health path, issues an HTTP GET and expects a 2xx or 3xx response.

A detected container exit, or a failed health probe, triggers a restart with
bounded backoff: the delay before the second, third, and fourth start is 1, 2,
and 4 seconds. A restart below the threshold increments `restart_count`,
refreshes the Service's published host ports and `endpoint`, returns the
Service to `ready` once readiness passes, and updates the registry's Service
statuses.

The third restart within five minutes is the last one attempted: reaching the
threshold marks the Service `failed`, records `last_error` and `log_tail`, and
sets the Session `degraded`. Supervision of that Service stops, and a failed
Service stays failed until the Session ends.

Health is declared per Service, with the probe interval in seconds (default 5)
and an optional HTTP path:

```toml
[services.app]
health = { interval_seconds = 5, http_path = "/health" }
```

A Service with no `health` table, or with no `http_path`, is still watched for
container exits at the health interval, and a healthy ready Service is never
restarted. A Session that is `degraded` at create time keeps being supervised,
so a slow Service can still become ready.

Daemon-wide overrides are read once at startup. `TESSIK_HEALTH_INTERVAL_MS`
(default 5000) sets the poll interval and, when present, overrides every
Service's `health.interval_seconds`; `TESSIK_RESTART_THRESHOLD` (default 3) sets
the restarts within the window that mark a Service failed; and
`TESSIK_RESTART_WINDOW_MS` (default 300000) sets that window. The interval and
the window are milliseconds; an unset, blank, non-numeric, or zero value falls
back to its default.

### Setup caching

Setup results are cached per Workspace and reused across Sessions. The cache
key is derived from the resolved (canonical) Workspace path, the app Service
image, the Setup command and working directory, and the path and contents of
every declared lockfile; a missing lockfile is itself a distinct state.
Renaming a lockfile or changing its contents therefore produces a different
key.

The cache volumes are labelled `dev.tessik.workspace` and
`dev.tessik.cache-key`, and they survive `session.end`. A later Session that
resolves to the same key skips the Setup command, while a changed, newly
present, or newly missing lockfile produces a different key and reruns setup.
Volumes and completion markers for superseded keys are not garbage-collected
in this build.

Completion is recorded only after the Setup command exits zero, so a failed
setup leaves no completion marker and the next Session reruns. Completion
markers live under the daemon data directory, keyed by cache key. A completion
marker whose cache volume is missing is discarded, and setup reruns. If that
marker cannot be discarded, `session.create` fails with `provision_failed` at
step `cache` rather than trusting it. On a rerun, setup output still lands in
the app Service log exactly as before.

## session.end

`session.end` releases one Session. Params:

```json
{"session_id":"7d4c3b2a-9f8e-4d6c-b5a4-132435465768"}
```

`session_id` is required and is a UUID string. `session.end` stops the Session's
supervisor, then removes the labelled containers and the Session network, keeps
the captured logs, and answers `ok` with `state` ended. It never removes
workspace cache volumes, which are workspace-scoped and outlive the Session.
The result carries the latest Service statuses: a Service that was marked
failed is still reported `failed`, and every other Service is reported
`exited`. For an id this daemon never knew, the result omits `workspace` and
`name`, and its `services` array is empty:

```json
{"status":"ok","data":{"session_id":"7d4c3b2a-9f8e-4d6c-b5a4-132435465768","state":"ended","services":[]}}
```

Repeating the call, or ending an id this daemon does not know, also answers
`ok` with `state` ended.

## service_restart

`service_restart` stops, removes, recreates, and starts one named Service of
an existing Session, then waits for that Service to become ready. Params:

```json
{"service":"app","session_id":"7d4c3b2a-9f8e-4d6c-b5a4-132435465768"}
```

`service` is required and is a non-empty string naming a declared Service.
`session_id` is required and is a UUID string, as with `session.end`. An
unknown key, a missing or non-string `service`, or an empty `service` is a
domain `invalid_arguments` error naming the argument:

```json
{"status":"error","error":{"code":"invalid_arguments","message":"invalid argument `service`: must not be empty","data":{"argument":"service","detail":"must not be empty"}}}
```

A `service` that names no Service the Session declares is
`service_not_found`:

```json
{"status":"error","error":{"code":"service_not_found","message":"service `cache` is not declared in this session","data":{"session_id":"7d4c3b2a-9f8e-4d6c-b5a4-132435465768","service":"cache"}}}
```

A Session that is not live (still provisioning or already failed) answers
`provision_failed` with `{"session_id":"<uuid>","step":"lifecycle","detail":"session is not live"}`:

```json
{"status":"error","error":{"code":"provision_failed","message":"restart failed for session 7d4c3b2a-9f8e-4d6c-b5a4-132435465768: session is not live","data":{"session_id":"7d4c3b2a-9f8e-4d6c-b5a4-132435465768","step":"lifecycle","detail":"session is not live"}}}
```

If the Workspace's lockfile cannot be read while resolving the setup cache
key, the Service is left `failed` and the call answers `invalid_config` with
the same `{"field":"<path>","detail":"<rule>"}` data as `session.create`.

A completed restart answers `ok`. Its `data` is the named Service's updated
`ServiceStatus`, with the same fields and meanings documented under
[session.create](#sessioncreate):

```json
{"status":"ok","data":{"name":"app","role":"app","state":"ready","endpoint":"http://127.0.0.1:32768","restart_count":0,"log_tail":"ready in 412 ms\n"}}
```

Only the named Service is stopped, removed, recreated, and started; every
other Service is left untouched. Readiness uses the same deadline and
`TESSIK_READINESS_TIMEOUT_MS` override as `session.create`; an expired
deadline answers `degraded` with that same Service status: `starting` with
`last_error` when the container is still running, or `failed` with
`last_error` when it exited before becoming ready.

Restarting a backing Service never reruns setup. Restarting the app Service
reruns setup only when the setup cache key changed (for example a lockfile
edit): the app container is re-provisioned against the new key's cache
volumes and the Setup command runs again before readiness. An unchanged key
restarts the app Service without rerunning setup.

The `restart_count` observed by supervision is preserved across a manual
restart. A runtime failure during the restart is `provision_failed`, with the
`session_id`, `step`, `service`, and `detail` data documented in
[Session errors](#session-errors), and leaves the Service `failed` with the
Session `degraded`. A setup rerun that exits nonzero is `setup_failed`, with
the `session_id`, `exit_code`, and `stderr_tail` data documented there.

## Session errors

`session.create`, `session.end`, and `service_restart` answer these domain
error codes. `service_restart` also validates its arguments: a rejected
argument is `invalid_arguments` with `{"argument":"<name>","detail":"<rule>"}`
and no restart runs. The `message` strings are illustrative.

| Stable code | `data` | Meaning |
| --- | --- | --- |
| `invalid_config` | `{"field":"<path>","detail":"<rule>"}` | The Workspace path or `tessik.toml` failed validation; no runtime command ran. |
| `runtime_unavailable` | `{"candidates":["<name>"],"remedy":"<action>"}` or `{"detail":"<reason>"}` | No usable container runtime was found, or a runtime operation failed outside provisioning. |
| `provision_failed` | `{"session_id":"<uuid>","step":"<operation>","service":"<name>","detail":"<reason>"}` | A Session resource could not be created, or a `service_restart` failed at runtime; `service` is present when one Service was involved. |
| `setup_failed` | `{"session_id":"<uuid>","exit_code":<integer>,"stderr_tail":"<text>"}` | The Setup command exited nonzero; the attempt's containers and the Session network are removed, workspace cache volumes are retained, and no completion marker is recorded, so the next Session reruns setup. |
| `service_not_found` | `{"session_id":"<uuid>","service":"<name>"}` | `service_restart` named a Service that the Session does not declare; the Session is unchanged. |

`invalid_config`:

```json
{"status":"error","error":{"code":"invalid_config","message":"invalid workspace config at `workspace`: workspace path must be absolute","data":{"field":"workspace","detail":"workspace path must be absolute"}}}
```

`runtime_unavailable` with a detection failure:

```json
{"status":"error","error":{"code":"runtime_unavailable","message":"no usable container runtime found","data":{"candidates":["podman","docker"],"remedy":"install podman or docker and put it on PATH"}}}
```

`provision_failed`:

```json
{"status":"error","error":{"code":"provision_failed","message":"failed to create service container","data":{"session_id":"7d4c3b2a-9f8e-4d6c-b5a4-132435465768","step":"create_container","service":"db","detail":"image pull failed"}}}
```

`setup_failed`:

```json
{"status":"error","error":{"code":"setup_failed","message":"setup exited with status 127","data":{"session_id":"7d4c3b2a-9f8e-4d6c-b5a4-132435465768","exit_code":127,"stderr_tail":"sh: 1: pnpm: not found"}}}
```

## Tool catalog

The catalog is defined once, in `tessik_protocol::tools`: `TOOL_COUNT` and the
`tools()` array are the only source. The MCP and SDK catalogs must derive from
that array, never duplicate it. It contains exactly thirteen entries in the
stable order below.

| Tool | Description | Required arguments |
| --- | --- | --- |
| `session_create` | Provision an Environment for a Workspace and return the ready Session. | `workspace` |
| `session_end` | End a session and release its resources. | `session_id` |
| `session_get` | Read the current state of a session. | `session_id` |
| `navigate` | Navigate the session to a URL. | `url` |
| `click` | Click the element identified by a stable accessibility ref from a snapshot. | `ref` |
| `type` | Type text into the element identified by a stable accessibility ref from a snapshot. | `ref`, `text` |
| `press` | Press a single key or key combination. | `key` |
| `wait` | Wait until the element with a stable accessibility ref reaches the expected state. | `ref`, `state` |
| `snapshot` | Capture a snapshot of the current page state. | none |
| `report` | Return the accumulated Evidence Bundle and create a Checkpoint. | none |
| `artifact_get` | Fetch an artifact by identifier. | `id` |
| `exec` | Run a command in the session environment. | `command` |
| `service_restart` | Restart a named session service. | `service` |

An empty required list means the Tool accepts no arguments; `arguments` is
still required by `tools.call` and is then `{}`. `session_create` requires an
absolute `workspace` path and accepts an optional `name` string; `snapshot`
accepts an optional `name` string; and `exec` requires a non-empty `command`
and accepts an optional `args` array of strings, an optional non-empty
`working_dir` string, and an optional positive-integer `timeout_ms`. Every
schema sets `"additionalProperties": false`.

One catalog entry on the wire:

```json
{"name":"navigate","description":"Navigate the session to a URL.","input_schema":{"type":"object","properties":{"url":{"type":"string","format":"uri"}},"required":["url"],"additionalProperties":false}}
```

- `name` is the Tool name used by `tools.call`.
- `description` is a non-empty one-line summary.
- `input_schema` is a JSON Schema object describing the Tool input.

## tools.list

`tools.list` serves the catalog. Its params are `{}`; it reads no parameters
and needs no Session, so a client can discover the Tools before creating one.
The response is an `ok` envelope whose `data.tools` is the thirteen-entry
array in catalog order, each entry shaped as above. Request and response on one
negotiated connection, one line each:

```json
{"jsonrpc":"2.0","id":6,"method":"tools.list","params":{}}
{"jsonrpc":"2.0","id":6,"result":{"status":"ok","data":{"tools":[{"name":"session_create","description":"Provision an Environment for a Workspace and return the ready Session.","input_schema":{"type":"object","properties":{"workspace":{"type":"string","description":"Absolute Workspace path."},"name":{"type":"string","description":"Optional session label."}},"required":["workspace"],"additionalProperties":false}},{"name":"session_end","description":"End a session and release its resources.","input_schema":{"type":"object","properties":{"session_id":{"type":"string","format":"uuid"}},"required":["session_id"],"additionalProperties":false}},{"name":"session_get","description":"Read the current state of a session.","input_schema":{"type":"object","properties":{"session_id":{"type":"string","format":"uuid"}},"required":["session_id"],"additionalProperties":false}},{"name":"navigate","description":"Navigate the session to a URL.","input_schema":{"type":"object","properties":{"url":{"type":"string","format":"uri"}},"required":["url"],"additionalProperties":false}},{"name":"click","description":"Click the element identified by a stable accessibility ref from a snapshot.","input_schema":{"type":"object","properties":{"ref":{"type":"string","description":"Stable accessibility ref from a snapshot."}},"required":["ref"],"additionalProperties":false}},{"name":"type","description":"Type text into the element identified by a stable accessibility ref from a snapshot.","input_schema":{"type":"object","properties":{"ref":{"type":"string","description":"Stable accessibility ref from a snapshot."},"text":{"type":"string","description":"Text to type."}},"required":["ref","text"],"additionalProperties":false}},{"name":"press","description":"Press a single key or key combination.","input_schema":{"type":"object","properties":{"key":{"type":"string","description":"Key name, e.g. Enter."}},"required":["key"],"additionalProperties":false}},{"name":"wait","description":"Wait until the element with a stable accessibility ref reaches the expected state.","input_schema":{"type":"object","properties":{"ref":{"type":"string","description":"Stable accessibility ref from a snapshot."},"state":{"type":"string","description":"Expected state, e.g. visible."}},"required":["ref","state"],"additionalProperties":false}},{"name":"snapshot","description":"Capture a snapshot of the current page state.","input_schema":{"type":"object","properties":{"name":{"type":"string","description":"Optional snapshot label."}},"required":[],"additionalProperties":false}},{"name":"report","description":"Return the accumulated Evidence Bundle and create a Checkpoint.","input_schema":{"type":"object","properties":{},"required":[],"additionalProperties":false}},{"name":"artifact_get","description":"Fetch an artifact by identifier.","input_schema":{"type":"object","properties":{"id":{"type":"string"}},"required":["id"],"additionalProperties":false}},{"name":"exec","description":"Run a command in the session environment.","input_schema":{"type":"object","properties":{"command":{"type":"string"},"args":{"type":"array","items":{"type":"string"}}},"required":["command"],"additionalProperties":false}},{"name":"service_restart","description":"Restart a named session service.","input_schema":{"type":"object","properties":{"service":{"type":"string","minLength":1}},"required":["service"],"additionalProperties":false}}]}}}
```

## tools.call

`tools.call` invokes one catalog Tool on behalf of the client.

| Param | Type | Required | Meaning |
| --- | --- | --- | --- |
| `name` | string | yes | A Tool name from the catalog. |
| `arguments` | object | yes | The Tool input; `{}` when the Tool takes no arguments. |
| `session_id` | string (UUID) | no at the envelope level | The Session to act on. Required or forbidden per the rules below. |

Validation runs in this order, and the first failure wins:

```text
params shape (invalid_params protocol error)
  -> unknown Tool (unknown_tool domain error, before any Session lookup)
  -> Session-id rule (invalid_params protocol error)
  -> session_create and session_end (handled)
  -> unknown Session for every other Tool (unknown_session domain error)
  -> exec argument validation (invalid_arguments domain error)
  -> exec in the app container (ok result, or exec_failed domain error)
  -> service_restart argument validation (invalid_arguments domain error)
  -> service_restart on the named Service (ok or degraded result, or a
     service_not_found, invalid_config, provision_failed, or setup_failed
     domain error)
  -> known Tool whose Feature has not landed (not_implemented domain error)
```

- Params shape: `name` is a string, `arguments` is a JSON object, and
  `session_id`, when present, is a UUID string. A missing `name` or
  `arguments`, a non-object `arguments`, or a non-UUID `session_id` fails with
  the `invalid_params` protocol error.
- Unknown Tool: a `name` that is not in the catalog returns `unknown_tool`
  before any Session is looked up, so an unknown Tool wins over an unknown
  Session.
- Session-id rule: `session_create` must omit `session_id`; every other Tool
  must include one. A missing or unexpected `session_id` fails with
  `invalid_params`.
- Handled Tools: `session_create` takes `workspace` and optional `name` from
  `arguments` and runs the `session.create` handler. `session_end` runs the
  `session.end` handler. Both answer the Session envelope. `exec` validates
  its arguments and runs the command in the app container, as described in
  [exec](#exec). `service_restart` validates its arguments, requires the named
  Service to exist, and runs the restart, as described in
  [service_restart](#service_restart).
- Unknown Session: every other Tool requires a Session this daemon owns. A
  valid UUID that no daemon owns returns `unknown_session`.
- Known Tool whose Feature has not landed: once the Session exists, every
  remaining Session-taking Tool other than `exec` and `service_restart`
  returns `not_implemented`.

Examples on a negotiated connection. An unknown Tool is named back in the
error data:

```json
{"jsonrpc":"2.0","id":7,"method":"tools.call","params":{"name":"not_a_tool","arguments":{}}}
{"jsonrpc":"2.0","id":7,"result":{"status":"error","error":{"code":"unknown_tool","message":"unknown tool: not_a_tool","data":{"tool":"not_a_tool"}}}}
```

A known Tool with a Session id that no daemon owns:

```json
{"jsonrpc":"2.0","id":8,"method":"tools.call","params":{"name":"navigate","arguments":{"url":"https://example.test"},"session_id":"2f5b7d9e-1c3a-4c5e-8f00-123456789abc"}}
{"jsonrpc":"2.0","id":8,"result":{"status":"error","error":{"code":"unknown_session","message":"unknown session: 2f5b7d9e-1c3a-4c5e-8f00-123456789abc","data":{"session_id":"2f5b7d9e-1c3a-4c5e-8f00-123456789abc"}}}}
```

`session_create` takes no Session id and provisions from its arguments:

```json
{"jsonrpc":"2.0","id":9,"method":"tools.call","params":{"name":"session_create","arguments":{"workspace":"/home/dev/app","name":"checkout-flow"}}}
{"jsonrpc":"2.0","id":9,"result":{"status":"ok","data":{"session_id":"7d4c3b2a-9f8e-4d6c-b5a4-132435465768","workspace":"/home/dev/app","name":"checkout-flow","state":"ready","services":[{"name":"app","role":"app","state":"ready","endpoint":"http://127.0.0.1:32768","restart_count":0,"log_tail":"ready in 412 ms\n"}]}}}
```

`session_end` routes to the `session.end` handler, which answers `ok` even for
an id this daemon does not know:

```json
{"jsonrpc":"2.0","id":10,"method":"tools.call","params":{"name":"session_end","arguments":{"session_id":"0b1a2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d"},"session_id":"0b1a2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d"}}
{"jsonrpc":"2.0","id":10,"result":{"status":"ok","data":{"session_id":"0b1a2c3d-4e5f-4a6b-8c7d-9e0f1a2b3c4d","state":"ended","services":[]}}}
```

A Session-taking Tool without `session_id` fails on the protocol channel, not
with an envelope:

```json
{"jsonrpc":"2.0","id":11,"method":"tools.call","params":{"name":"navigate","arguments":{"url":"https://example.test"}}}
{"jsonrpc":"2.0","id":11,"error":{"code":-32602,"message":"tool navigate requires a session_id","data":{"code":"invalid_params"}}}
```

The `message` strings are illustrative. The `code` values and the `data` shapes
are stable.

## exec

`exec` runs one command in the app container of a ready Session. It is a
Session-taking Tool invoked through `tools.call`, so `session_id` is required.

| Argument | Type | Required | Meaning |
| --- | --- | --- | --- |
| `command` | string | yes | The command to run; must be non-empty. |
| `args` | array of strings | no | Arguments passed after `command`; defaults to `[]`. |
| `working_dir` | string | no | Directory inside the app container; must be non-empty when given; defaults to the Workspace's Setup working directory. |
| `timeout_ms` | integer | no | Deadline in milliseconds; must be positive; defaults to 120000. |

After the Session lookup, `exec` validates its arguments. An argument name
outside the four above is rejected first and is `invalid_arguments`. The
remaining checks run in the order `command`, `args`, `working_dir`,
`timeout_ms`, and the first failure wins. A missing, non-string, or empty
`command`; a non-array `args` or any non-string element; a non-string or empty
`working_dir`; or a non-integer, zero, or negative `timeout_ms` is a domain
`invalid_arguments` error naming the argument and the rule. No command runs.

The command executes in the app container. `working_dir` is resolved inside
that container and defaults to the Setup working directory recorded for the
Workspace. The command is terminated when `timeout_ms` expires.

A command that runs to completion returns an `ok` envelope. A nonzero exit is
still `ok`; the exit code is carried in the data:

```json
{"jsonrpc":"2.0","id":12,"method":"tools.call","params":{"name":"exec","arguments":{"command":"sh","args":["-c","pnpm test"],"working_dir":"/workspace","timeout_ms":300000},"session_id":"7d4c3b2a-9f8e-4d6c-b5a4-132435465768"}}
{"jsonrpc":"2.0","id":12,"result":{"status":"ok","data":{"exit_code":1,"stdout":"RUN v3.2.1\n","stderr":"1 test failed\n"}}}
```

- `exit_code` is the process exit code.
- `stdout` and `stderr` carry at most 4096 bytes of each stream. A longer
  stream is cut near its end, and the cut is moved back to a UTF-8 character
  boundary, so a clipped tail may carry up to three extra bytes. The clipped
  stream is prefixed with `[truncated N bytes]\n`, where N is the number of
  leading bytes dropped.

An argument that fails the rules above is a domain `invalid_arguments` error;
no command runs:

```json
{"jsonrpc":"2.0","id":13,"method":"tools.call","params":{"name":"exec","arguments":{"command":"","timeout_ms":0},"session_id":"7d4c3b2a-9f8e-4d6c-b5a4-132435465768"}}
{"jsonrpc":"2.0","id":13,"result":{"status":"error","error":{"code":"invalid_arguments","message":"invalid argument `command`: must not be empty","data":{"argument":"command","detail":"must not be empty"}}}}
```

An app container that is gone or not running, or a runtime spawn, deadline, or
I/O failure, is a domain `exec_failed` error carrying the Session and the
reason:

```json
{"status":"error","error":{"code":"exec_failed","message":"exec failed: app container is not running","data":{"session_id":"7d4c3b2a-9f8e-4d6c-b5a4-132435465768","detail":"app container is not running"}}}
```

An unknown or ended Session stays `unknown_session`, as for any other
Session-taking Tool.

## Error channels

### Protocol errors

Protocol failures use the JSON-RPC `error` member. Its `data` object carries
`{"code":"<stable name>"}` plus any fields defined for that code. A
`parse_error` response carries a `null` `id`. Because every frame is decoded
as a request, both malformed JSON and valid JSON that is not a request produce
`parse_error`; `invalid_request` is reserved and is not emitted in this build.

| Stable code | JSON-RPC code | Emitted by | Meaning |
| --- | --- | --- | --- |
| `parse_error` | `-32700` | daemon | The frame is not a decodable request; id is null. |
| `invalid_request` | `-32600` | reserved | Defined for decoding, but never produced in this build. |
| `unknown_method` | `-32601` | daemon | The method name is not one of the sixteen. |
| `invalid_params` | `-32602` | daemon | Params do not match the method. |
| `internal` | `-32603` | daemon | The daemon could not produce a response. |
| `frame_too_large` | `-32001` | daemon, client | A frame exceeds the 1 MiB limit: the daemon rejects an inbound line and closes the connection; the client rejects an outbound request locally. |
| `version_mismatch` | `-32002` | daemon | The handshake is required or incompatible. |
| `io` | `-32003` | reserved | Defined for transport I/O failures, but not emitted by this build's client. |
| `timeout` | `-32004` | client | The call was not answered before its deadline; its pending entry is dropped and a late response is ignored. |
| `daemon_unavailable` | `-32005` | client | No usable connection: connecting failed, the read side failed or hit EOF, or the call was made on a closed client. |

### Domain errors

Domain failures use the `error` envelope in `result`. They are never delivered
on the protocol error channel. Ten stable codes are defined and emitted in
this build: the five Session codes in [Session errors](#session-errors) and
these five:

| Stable code | `data` | Meaning |
| --- | --- | --- |
| `not_implemented` | none | The method or Tool is known, but its Feature has not landed. Returned by the eleven unimplemented methods and by `tools.call` for a remaining Session-taking Tool once the Session exists. |
| `unknown_tool` | `{"tool":"<name>"}` | `tools.call` named a Tool that is not in the catalog. |
| `unknown_session` | `{"session_id":"<uuid>"}` | `tools.call` named a Session that no daemon owns. |
| `invalid_arguments` | `{"argument":"<name>","detail":"<rule>"}` | `tools.call` passed an argument that the Tool's input rules reject; no command ran. |
| `exec_failed` | `{"session_id":"<uuid>","detail":"<reason>"}` | `exec` could not run or complete the command: the app container is gone or not running, or the runtime spawn, deadline, or I/O failed. |

The `not_implemented` envelope for a method carries no `data`, for example:

```json
{"status":"error","error":{"code":"not_implemented","message":"method snapshot.list is not implemented in this build"}}
```

## Wire examples

Handshake request and compatible response, one line each:

```json
{"jsonrpc":"2.0","id":1,"method":"contract.version","params":{"client_protocol_major":1}}
{"jsonrpc":"2.0","id":1,"result":{"status":"ok","data":{"semver":"0.1.0","protocol_major":1,"min_client_major":1,"capabilities":["environment"]}}}
```

Incompatible handshake, one line each:

```json
{"jsonrpc":"2.0","id":1,"method":"contract.version","params":{"client_protocol_major":2}}
{"jsonrpc":"2.0","id":1,"error":{"code":-32002,"message":"client protocol major 2 is outside 1..=1","data":{"code":"version_mismatch","semver":"0.1.0","protocol_major":1,"min_client_major":1}}}
```

A known method on an unnegotiated connection is refused:

```json
{"jsonrpc":"2.0","id":2,"method":"session.create","params":{"workspace":"/home/dev/app"}}
{"jsonrpc":"2.0","id":2,"error":{"code":-32002,"message":"contract.version must be negotiated first","data":{"code":"version_mismatch","semver":"0.1.0","protocol_major":1,"min_client_major":1}}}
```

A known method with no handler after negotiation returns the result envelope:

```json
{"jsonrpc":"2.0","id":3,"method":"session.get","params":{}}
{"jsonrpc":"2.0","id":3,"result":{"status":"error","error":{"code":"not_implemented","message":"method session.get is not implemented in this build"}}}
```

Two requests pipelined on one negotiated connection, with the responses
arriving out of order:

```json
{"jsonrpc":"2.0","id":4,"method":"snapshot.list","params":{}}
{"jsonrpc":"2.0","id":5,"method":"history.sessions","params":{}}
{"jsonrpc":"2.0","id":5,"result":{"status":"error","error":{"code":"not_implemented","message":"method history.sessions is not implemented in this build"}}}
{"jsonrpc":"2.0","id":4,"result":{"status":"error","error":{"code":"not_implemented","message":"method snapshot.list is not implemented in this build"}}}
```

The client sends ids 4 and 5 before reading either response; the daemon may
answer 5 first. Each response is correlated by `id`, and the order of responses
carries no meaning.

The `message` strings are illustrative and may change. The `code` values, the
JSON-RPC numbers, and the envelope field names are stable.

## Typed client

`tessik_protocol::Client` is the typed client. One client is one multiplexed
connection: a single background reader routes responses to pending calls by
`id`, and writes are serialized through one writer. The client is `Clone`; a
clone shares the same connection and may be used from any task, and calls take
`&self`.

```text
connect(path) -> Result<Self, ProtocolError>
with_timeout(self, Duration) -> Self
version(&self) -> &ContractVersion
is_closed(&self) -> bool
request<T: DeserializeOwned>(&self, Method, Value) -> Result<Outcome<T>, ProtocolError>
request_within<T: DeserializeOwned>(&self, Method, Value, Duration) -> Result<Outcome<T>, ProtocolError>
contract_version(&self) -> Result<ContractVersion, ProtocolError>
close(self)
```

- `connect` opens the socket, sends the `contract.version` handshake with its
  compiled protocol major, awaits the response, and caches the negotiated
  version. It never returns a connection that has not been negotiated.
  `connect_or_spawn` layers spawning over `connect`; `connect` stays the pure
  operation (see [Client auto-spawn](#client-auto-spawn)).
- `with_timeout` sets the default per-call deadline for the returned client.
  The initial default is 30 seconds, so a fresh client waits at most 30
  seconds per call. `request` uses that deadline; `request_within` overrides it
  for one call.
- Request ids are positive integers allocated atomically starting at 1 on each
  connection; an id is never reused within a connection.
- When a call's deadline expires, the client removes its pending entry,
  returns the `timeout` protocol error (`-32004`), and ignores a response that
  arrives later for that id.
- Responses may arrive out of order and are matched to pending calls by `id`.
  Writes from concurrent clones are serialized.
- A domain `error` envelope decodes to an `Outcome` and is not a protocol
  error; it never affects other in-flight calls.
- If the read side fails or reaches EOF, every pending call fails with
  `daemon_unavailable` (`-32005`), the client is marked closed, and later calls
  fail immediately with `daemon_unavailable` without writing anything.
- `close` shuts the connection down and cannot fail. Teardown is awaited
  before it returns: both background tasks are stopped and joined. Other
  clones observe a closed client, and their outstanding and later calls fail
  as above.
- `is_closed` reports whether the client is closed. `version` returns the
  version cached by `connect`. `contract_version` performs the handshake again
  on the live connection and returns the negotiated version.
- An outbound request larger than `MAX_FRAME_SIZE` is rejected locally with
  `frame_too_large`; nothing is written and the connection stays usable.
- A version mismatch is a `ProtocolError` because the connection is unusable;
  it is never delivered as an envelope error.

## Versioning rules

- The Contract is versioned by semver. The daemon reports the protocol crate's
  semver as `semver`.
- Additive changes bump the minor version.
- Breaking changes bump the protocol major and ship a migration note.
- Capabilities are added additively. This build advertises `environment`.

## Daemon lifecycle

`tessikd` owns the socket and the per-user directories.

- `--socket <PATH>` and `--data-dir <PATH>` override the XDG defaults. Explicit
  paths must be absolute.
- `TESSIK_SOCKET` and `TESSIK_DATA_DIR` are the environment overrides, used
  when the corresponding flag is absent.
- The default socket is `$XDG_RUNTIME_DIR/tessik/tessikd.sock`.
- The default data directory is `$XDG_DATA_HOME/tessik`, falling back to
  `$HOME/.local/share/tessik`.
- The runtime directory is created with mode `0700`; the socket, the instance
  lock, and the pid file are mode `0600`, including when their paths are given
  explicitly.
- One daemon owns a runtime location. Before binding, the daemon takes a
  non-blocking exclusive advisory lock on `tessikd.lock` in the runtime
  directory and holds it for the process lifetime.
- When the lock is already held, the new daemon prints a diagnostic naming the
  socket and runtime directory, leaves the live daemon untouched, and exits
  with status `75` (`EX_TEMPFAIL`).
- With the lock held, the daemon writes `tessikd.pid` atomically (temp file
  plus rename) at mode `0600`, containing its own pid. The file is removed on
  clean shutdown and replaced on the next start, including after a crash.
- With the lock held, an existing path at the socket location is inspected
  before bind: a Unix socket with no listening process is stale and is
  unlinked; a Unix socket with a live listener is an error; a path that is not
  a Unix socket is an error. In both error cases the path is never deleted.
- `SIGTERM` and `SIGINT` stop the accept loop and drain in-flight connections
  for a short window, then remove the socket, remove the pid file, and release
  the instance lock, so an immediate restart on the same paths succeeds.
- The runtime directory (normally the socket's parent) is the identity of a
  daemon: daemons whose runtime directories differ contend for no lock, pid
  file, or socket, and do not interfere. An explicit `--socket` path puts the
  runtime directory at that path's parent, so two daemons started with explicit
  sockets that share a parent share the runtime directory and therefore
  contend for the instance lock and pid file by design. `--data-dir` never
  affects contention.

### Runtime directory contents

The runtime directory holds every file a daemon needs to be found and to stay
single: the socket, the instance lock, and the pid file. The names are
constants in `tessik_protocol::paths`, shared by the daemon, the client
auto-spawn, and the testkit.

| File | Purpose | Mode |
| --- | --- | --- |
| `tessikd.sock` | listening Unix socket | `0600` |
| `tessikd.lock` | instance lock, held for the daemon's lifetime | `0600` |
| `tessikd.pid` | daemon pid, written atomically after the lock is held | `0600` |
| `tessikd.spawn.lock` | cross-process client auto-spawn lock | `0600` |

The auto-spawn daemon log lives in the data directory as `daemon.log`, mode
`0600`, so a spawned daemon never inherits the client's stdio.

The spawn lock serialises client auto-spawn: it is created at mode `0600` and
is held by the winning client for the spawn-and-ready window, so only one
client spawns a daemon for a runtime directory.

## Client auto-spawn

`tessik_protocol::spawn::connect_or_spawn(paths: &ResolvedPaths, options:
&SpawnOptions)` connects to a running daemon or starts one. `Client::connect`
stays available as the pure, spawn-free operation.

`SpawnOptions` has two fields:

- `daemon_bin`: an explicit daemon path; the CLI flag is `--daemon-bin`.
- `deadline`: the readiness budget, default 10 seconds.

The daemon binary is resolved in this order: `options.daemon_bin`, then a
non-empty `TESSIKD_BIN`, then a `tessikd` sibling of the current executable,
then the first executable `tessikd` on `PATH`. With no candidate at all the
result is `daemon_unavailable` naming the remedy. An explicitly named option
or environment path that is missing or not executable is terminal and never
falls back.

Flow:

- Fast path: `Client::connect`. Any error other than `daemon_unavailable` is
  returned as is, so a version mismatch never spawns.
- The runtime and data directories are created at mode `0700` when missing. An
  existing Tessik-owned directory is restricted to `0700` even if it already
  existed; an existing directory supplied by the caller keeps its mode.
- The client opens `runtime_dir/tessikd.spawn.lock` at mode `0600` and takes a
  non-blocking exclusive lock. The winner re-checks the socket once, then
  spawns `tessikd` in its own process group with explicit `--socket` and
  `--data-dir`, `stdin` null, and stdout and stderr appended to
  `data_dir/daemon.log` (`0600`). Losers only poll and never spawn.
- The winner and the losers wait for the `contract.version` handshake until
  the deadline, polling about every 25 ms. A probe that gets a rejected
  handshake, a version mismatch above all, ends the wait immediately and its
  error is returned as is. Exit status `75` from the spawned daemon is benign:
  another instance owns the instance lock, so polling continues.
- Any other early exit and an exhausted deadline are `daemon_unavailable`; the
  deadline error names the spawn lock path, and the exit error names the exit
  status and the daemon log.
- A spawned daemon survives the client that started it: the client never kills
  it, and the child is reaped in the background.

```text
let paths = resolve(None, None, &PathInputs::from_env())?;
let client = connect_or_spawn(&paths, &SpawnOptions::default()).await?;
```
