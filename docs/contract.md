# Contract Reference

The Contract is the versioned RPC schema shared by the CLI, the MCP server, and
the SDK. This reference describes what the current daemon implements: the
transport, the result envelope, the version handshake, and the two error
channels.

The daemon recognizes sixteen method names. In this build every one except
`contract.version` returns a `not_implemented` error envelope.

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
{"status":"ok","data":{"semver":"0.1.0","protocol_major":1,"min_client_major":1,"capabilities":[]}}
```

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

Domain failures use the `error` envelope. The only stable code defined and
emitted in this build is:

| Stable code | Meaning |
| --- | --- |
| `not_implemented` | The method is known but its feature has not landed. |

In this build every known method except `contract.version` returns:

```json
{"status":"error","error":{"code":"not_implemented","message":"method session.create is not implemented in this build"}}
```

## Wire examples

Handshake request and compatible response, one line each:

```json
{"jsonrpc":"2.0","id":1,"method":"contract.version","params":{"client_protocol_major":1}}
{"jsonrpc":"2.0","id":1,"result":{"status":"ok","data":{"semver":"0.1.0","protocol_major":1,"min_client_major":1,"capabilities":[]}}}
```

Incompatible handshake, one line each:

```json
{"jsonrpc":"2.0","id":1,"method":"contract.version","params":{"client_protocol_major":2}}
{"jsonrpc":"2.0","id":1,"error":{"code":-32002,"message":"client protocol major 2 is outside 1..=1","data":{"code":"version_mismatch","semver":"0.1.0","protocol_major":1,"min_client_major":1}}}
```

A known method on an unnegotiated connection is refused:

```json
{"jsonrpc":"2.0","id":2,"method":"session.create","params":{}}
{"jsonrpc":"2.0","id":2,"error":{"code":-32002,"message":"contract.version must be negotiated first","data":{"code":"version_mismatch","semver":"0.1.0","protocol_major":1,"min_client_major":1}}}
```

The same method after negotiation returns the result envelope:

```json
{"jsonrpc":"2.0","id":3,"method":"session.create","params":{}}
{"jsonrpc":"2.0","id":3,"result":{"status":"error","error":{"code":"not_implemented","message":"method session.create is not implemented in this build"}}}
```

Two requests pipelined on one negotiated connection, with the responses
arriving out of order:

```json
{"jsonrpc":"2.0","id":4,"method":"session.get","params":{}}
{"jsonrpc":"2.0","id":5,"method":"tools.list","params":{}}
{"jsonrpc":"2.0","id":5,"result":{"status":"error","error":{"code":"not_implemented","message":"method tools.list is not implemented in this build"}}}
{"jsonrpc":"2.0","id":4,"result":{"status":"error","error":{"code":"not_implemented","message":"method session.get is not implemented in this build"}}}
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
- Capabilities are added additively. `capabilities` is empty in this build.

## Daemon lifecycle

`tessikd` owns the socket and the per-user directories.

- `--socket <PATH>` and `--data-dir <PATH>` override the XDG defaults. Explicit
  paths must be absolute.
- `TESSIK_SOCKET` and `TESSIK_DATA_DIR` are the environment overrides, used
  when the corresponding flag is absent.
- The default socket is `$XDG_RUNTIME_DIR/tessik/tessikd.sock`.
- The default data directory is `$XDG_DATA_HOME/tessik`, falling back to
  `$HOME/.local/share/tessik`.
- The runtime directory is created with mode `0700`; the socket is mode `0600`.
- `SIGTERM` and `SIGINT` stop the accept loop, drain in-flight connections for
  a short window, and remove the socket file.

### Runtime directory contents

The runtime directory is the identity of a daemon: every process that targets
the same socket competes for the same lock, pid, and spawn-lock files. The
names are constants in `tessik_protocol::paths`, shared by the daemon, the
client auto-spawn, and the testkit.

| File | Purpose | Mode |
| --- | --- | --- |
| `tessikd.sock` | listening Unix socket | `0600` |
| `tessikd.lock` | instance lock, held for the daemon's lifetime | `0600` |
| `tessikd.pid` | daemon pid, written after the lock is held | `0600` |
| `tessikd.spawn.lock` | cross-process client auto-spawn lock | `0600` |

The auto-spawn daemon log lives in the data directory as `daemon.log`, mode
`0600`, so a spawned daemon never inherits the client's stdio.

This build creates the socket only. The instance lock and pid file arrive with
the single-instance lifecycle, and the spawn lock with client auto-spawn; the
names are fixed here so those features and their tests agree.
