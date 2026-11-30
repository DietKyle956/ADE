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
- Connections are served sequentially: one response per request, in order. No
  pipelining.
- A request carries `jsonrpc`, an integer `id`, `method`, and `params`. `params`
  is an object and defaults to `{}`.
- The daemon decodes every frame as a request. A frame that is not valid JSON,
  or valid JSON that does not match the request shape, is a `parse_error` with
  a null `id`.
- A response carries `jsonrpc`, the same `id`, and exactly one of `result` or
  `error`.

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
| `frame_too_large` | `-32001` | daemon | The line exceeds the 1 MiB frame limit. |
| `version_mismatch` | `-32002` | daemon | The handshake is required or incompatible. |
| `io` | `-32003` | client | A transport read or write failed. |
| `timeout` | `-32004` | client | The request was not answered in time. |
| `daemon_unavailable` | `-32005` | client | The client could not reach the daemon. |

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

The `message` strings are illustrative and may change. The `code` values, the
JSON-RPC numbers, and the envelope field names are stable.

## Typed client

The typed client in `tessik-protocol`:

- `connect()` opens the socket, performs the handshake with its compiled
  protocol major, and caches the negotiated version. It does not return a
  connection that has not been negotiated.
- Domain outcomes decode to `Outcome<T>`.
- Protocol failures surface as `ProtocolError`.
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
