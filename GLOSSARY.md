# Tessik

Execution and verification infrastructure for autonomous software development: it gives a coding agent a controlled environment and the tools to run, observe, and verify its work. It is not an agent, an IDE, or a task orchestrator.

## Language

**Environment**:
One isolated execution context: its containers, the Workspace, and the Services supervised inside them.
_Avoid_: sandbox (a mechanism, not the entity), runtime, instance

**Service**:
A process group in an Environment, declared in workspace config with its own image, command, ports, readiness probe, and logs.
_Avoid_: container, sidecar, dependency, process

**Session**:
One agent's bounded use of an Environment, from creation to end.
_Avoid_: run, task, workspace

**Workspace**:
The directory tree the agent edits and the app under test is built from, mounted into the Environment.
_Avoid_: project, repo (a repo may be the Workspace's content, not the concept)

**Agent**:
The model-driven actor whose work Tessik supports; Tessik never reasons, plans, or decides for it.
_Avoid_: harness, assistant, bot

**Harness**:
The loop around an Agent that plans, calls Tools, and decides what to do next; it runs outside Tessik.
_Avoid_: agent, framework

**Integration Surface**:
A way to reach Tessik's Tools: the CLI, the MCP server, or the SDK.
_Avoid_: API (that is the Contract), adapter, client

**Contract**:
The versioned RPC schema that every Integration Surface shares.
_Avoid_: protocol, interface

**Envelope**:
The single result object every Contract method returns: a `status` of `ok`,
`degraded`, or `error` with `data` or a domain `error`.
_Avoid_: response, payload, wrapper

**Capability**:
A class of operation an Agent can request, such as browser, filesystem, or language intelligence.
_Avoid_: tool (a single callable operation), feature, integration

**Tool**:
One callable operation inside a Capability, reaching the Agent over a Tessik Integration Surface.
_Avoid_: capability, command, endpoint

**Artifact**:
Output too large to return inline, such as a screenshot, full DOM, or log, stored out of band.
_Avoid_: blob, file

**Handle**:
An opaque reference that retrieves an Artifact on demand.
_Avoid_: id, token

**Evidence Bundle**:
The structured result of a `report`: console errors, failed requests, per-Service status and log tails, and screenshot Handles.
_Avoid_: report, summary, logs

**Checkpoint**:
A Snapshot taken at a `report` boundary, delimiting an evidence window.
_Avoid_: save, commit, backup

**Policy**:
The rules that decide whether a Tool invocation is allowed, denied, or requires approval.
_Avoid_: permissions (the resulting grants), rules, config

**Verification**:
Producing evidence that a change works; judgment about correctness stays with the Agent or a human.
_Avoid_: validation, testing (a means of Verification)

**Snapshot**:
A recorded state of the Workspace at a point in time, restorable and comparable.
_Avoid_: backup, commit

**Supervision**:
Keeping an Environment's processes ready, healthy, and recoverable; strictly environment-local.
_Avoid_: orchestration

**Orchestration**:
Deciding what work to do next, choosing edits or tests, and looping the Agent; explicitly outside Tessik.
_Avoid_: supervision
