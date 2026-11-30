# Product Brief: Tessik

- **Owner:** Tyler, Founder / Product & Engineering
- **Status:** Draft, revised 2026-11-30 after product-design review and decision rounds. V1 scope is set; the roadmap beyond V1 is not.
- **Target Launch / Key Milestones:** TBD. V1 is the closed verification loop described in section 3.
- **Stakeholders:** Product, Engineering, Security, early agent-builder users

## 1. Overview & Purpose

- **Summary:** Tessik is the execution and verification infrastructure for autonomous software development. It gives coding agents a controlled, multi-service development environment and the tools to run, observe, and verify their work. It is not another coding agent, an IDE, an orchestration framework, or a hosted agent runtime.
- **Positioning:** Tessik is runtime infrastructure for autonomous software engineering: agent-agnostic, environment-first, and built to make agent-driven work observable, reproducible, and contained.
- **Name:** Tessik is the product name. "Agentic development environment" is the category, used generically. Canonical domain: `tessik.dev`. Trademark clearance is a pre-launch gate.
- **Strategic alignment:** Agent performance is limited not only by code-generation ability but by the quality of the feedback and verification available to the agent. A model-agnostic environment layer improves any harness built on top of it and evolves independently of any model or framework.

## 2. Problem & Opportunity

- **Problem statement:** Most coding agents have only a shell and file edits. They write code but cannot observe whether it works, so they loop or guess at fixes. Adding tools naively creates two further problems: context bloat from large tool schemas and verbose outputs, and security exposure, because app code, dependencies, browser content, and tool inputs are untrusted and any callable tool is reachable by prompt injection.
- **Target audience:**
  - Individual agent developers building custom agents or using a terminal harness.
  - Development teams standardizing observable, controlled environments for agent-driven work.
  - Enterprise organizations needing policy, auditability, and governance.
  - **Starting audience (validated by dogfooding):** individual developers and small teams. First harness: omp. Claude Code follows. This remains a market hypothesis to validate, not an established conclusion.
- **Opportunity / value:** Agent work is moving from autocomplete to autonomous multi-step tasks, and verification is the main lever on quality. Solving execution, evidence, isolation, and lifecycle once behind a stable contract saves every agent builder from rebuilding them, and becomes infrastructure that other agent products build on.

## 3. V1 Scope & Proposed Solution

**V1 thesis:** one closed loop, delivered end to end. The Agent edits code in the Workspace. Tessik boots the app and its backing Services inside an isolated Environment, waits for readiness, and lets the Agent drive a browser through primitive Tools. Tessik returns compact evidence: console errors, failed requests, per-Service status, log tails, and screenshot Handles. The Agent fixes the work and re-verifies. The Session ends explicitly or idles out, with its history retained.

### 3.1 Conceptual layers

- **Agent:** the model-driven actor whose work Tessik supports. Tessik never reasons, plans, or decides for it.
- **Harness:** the loop that plans, calls Tools, and decides what to do next. It runs outside Tessik.
- **Contract:** the versioned JSON-RPC schema that every Integration Surface shares.
- **Daemon:** the per-user process that owns Sessions, Environments, the audit log, and the Artifact store.
- **Integration Surfaces:** CLI, MCP server over stdio, and TypeScript SDK. All are clients of the Contract; none implements capability logic.
- **Capabilities and Tools:** browser interaction, workspace and execution, and evidence. One Tool per operation.
- **Environment:** one or more containers, the Workspace, and the Services supervised inside them.
- **Isolation boundary:** the container runtime plus Policy.

### 3.2 Environment, isolation, and execution

- One container set per Session. Multi-service apps are first class (ADR-0007).
- Services are declared in `tessik.toml` with image, command, published ports, readiness probe, environment, and dependency order. The supervisor starts them. The Agent never starts ad hoc sidecars, because untracked processes cannot be supervised, reclaimed, snapshotted, or replayed.
- Linux x86_64 only in V1. Podman rootless is preferred; Docker is supported. There is no hosted execution.
- The Workspace lives on the host and is bind-mounted read-write, so the Agent keeps its own editing tools. Dependency and build directories live in container-local volumes, not on the host mount.
- `tessik.toml` also declares the setup command (install and build) and the app URL. Setup runs inside the container and is cached by lockfile hash.
- **Boundary statement:** anything Tessik starts or executes is contained. Commands the Harness runs on the host are outside Tessik and remain the user's responsibility. The zero-escape metric covers Tessik-started and Tessik-executed processes only.
- Base image per runtime family in V1: Node 22 with Chromium. Other runtimes are post-V1.
- Readiness, health, logs, and evidence are per-Service. The verification report names the failing Service.

### 3.3 Browser interaction and evidence

- Primitives only: `navigate`, `click`, `type`, `press`, `wait`, `snapshot`. The Agent acts on stable refs from an accessibility-tree snapshot and never authors CSS selectors. There is no declarative flow DSL. The recorded primitive call log plus Checkpoints is the replay basis (ADR-0006).
- Per-call results are compact: status, URL, title, console errors and failed requests that are new since the Session's previous call, available refs, and Service health. Default result cap around 4 KB, with an explicit truncation marker and a Handle to the full Artifact.
- `report` returns the accumulated Evidence Bundle since the previous `report`: console errors, failed requests, per-Service status and log tails, and screenshot Handles. It also creates a Checkpoint, so evidence windows and rollback points align.
- Large outputs are Artifacts behind Handles: screenshots, full accessibility trees, process and proxy logs. Handle lifetime is tied to the Session; Artifacts are retained under the retention rules.

### 3.4 Tools (thirteen)

`session_create`, `session_end`, `session_get`, `navigate`, `click`, `type`, `press`, `wait`, `snapshot`, `report`, `artifact_get`, `exec`, `service_restart`.

Semantics:

- `session_create` blocks until every Service is ready, default 180 seconds. On timeout it returns a degraded status with per-Service state and log Handles instead of failing, so the Agent can diagnose.
- `exec` runs one command inside the app container under run-phase egress. It captures exit code, stdout, and stderr, with tails inline and full output as Handles.
- `service_restart` restarts a Service and waits for readiness. If dependency manifests changed, it re-runs the declared setup command, which is the only path with registry egress.
- `report` creates a Checkpoint. There is no separate checkpoint Tool.
- Restore is deliberately not an Agent Tool.

### 3.5 Session lifecycle

- Sessions are created and ended explicitly. The Environment survives harness disconnects and is re-attached with `session_get` by Session id.
- Idle timeout defaults to 30 minutes and is configurable. Concurrent Sessions are allowed, each with its own container set. The daemon reclaims expired Sessions.

### 3.6 Workspace state and history

- Tessik owns Snapshots: at Session start and at each `report` Checkpoint, stored as file manifests over a content-addressed store. The user's git history is untouched; git is not the rollback mechanism (ADR-0003).
- Snapshots are files only. Process state is not captured.
- History is a public, read-only surface through the CLI and SDK: Sessions, events, Artifacts, Snapshots, and diffs.
- Snapshot restore is available through the CLI and SDK for humans and eval resets, and is deliberately not an Agent Tool, so an Agent cannot silently rewind evidence.
- Retention: the append-only event log (every Tool call with its Policy decision, every lifecycle transition, every Checkpoint), Artifacts, and Snapshots live in the daemon's local data directory. Default retention is 14 days, size-capped with least-recently-used eviction, with `tessik gc` and explicit Session deletion. No telemetry leaves the machine.

### 3.7 Policy, egress, and security

- Fixed boundary properties in V1: workspace-only host mount, no host network, no credential injection, no arbitrary host commands, and no git push.
- Egress is phase-based. Setup allows the package registries for the declared runtime family. Run denies everything except loopback and hosts declared by the user.
- The egress allowlist is the only user-configurable Policy in V1. It lives in user-level config outside the Workspace, keyed by Workspace path. The Agent can propose egress but never grant it. Every proxied request is logged.
- There are no interactive approvals and no credential broker in V1. They arrive with the first capability that crosses the boundary, such as git push or credentialed API calls. This is a deliberate V1 scope cut, not an oversight.
- Untrusted inputs: app code, dependencies, browser content, and Tool arguments. Prompt injection is mitigated by containment, egress control, and the absence of boundary-crossing capabilities.

### 3.8 Interfaces and SDK

- The daemon owns state. The MCP server is a stdio bridge; the CLI and the TypeScript SDK are clients (ADR-0002, ADR-0005).
- The Contract is JSON-RPC and versioned. Additive changes bump the minor version; breaking changes bump the major version with a migration note.
- The SDK exposes Sessions, Tools, Handles, and history reads. It contains no orchestration helpers.
- The MCP surface stays at thirteen Tools to keep schemas small. Large payloads travel by Handle.
- First integration target: omp. Claude Code follows.

### 3.9 Distribution and license

- Prebuilt static Linux x86_64 binaries for the daemon, CLI, and MCP server, installed by a checksum-verified curl script. `cargo install` is the from-source path. The TypeScript SDK ships on npm. An optional systemd user unit is provided.
- No Tessik container image, no hosted image builds, and no distro packages in V1.
- License: Apache-2.0. A commercial layer for governance and hosted features may come later; the core is not license-gated.
- Naming: binary, crate, and npm package `tessik`; canonical domain `tessik.dev`. Trademark clearance is required before public distribution.

### 3.10 Extensibility

- V1 exposes only built-in Capabilities. There is no plugin protocol and no wrapping of other MCP servers. The Contract, not a plugin ABI, is the extension seam.

### 3.11 Out of scope for V1

- Language servers, debuggers, and test runners as first-class Capabilities.
- Visual regression, multi-browser matrices, and responsive viewport matrices.
- Declarative flow DSLs.
- Interactive approvals, credential broker, git push, and credentialed egress.
- Plugins and third-party Tools.
- Hosted execution, multi-tenant service, macOS, and Windows.
- Agent-visible Snapshot restore.
- Runtime families beyond Node.
- A human-facing GUI with panels.

### 3.12 Decisions recorded

- ADR-0001: V1 is one closed verification loop.
- ADR-0002: a session daemon owns state; MCP and CLI are adapters.
- ADR-0003: Tessik owns Workspace Snapshots.
- ADR-0004: supervision is not orchestration.
- ADR-0005: three surfaces, one Contract.
- ADR-0006: browser primitives over an accessibility tree.
- ADR-0007: multi-service Environments in V1.

## 4. Success Metrics & Validation

- **Primary metric:** task completion rate for the same Agent and model on the same tasks. Baseline: shell and ordinary file editing. Tessik condition: the baseline plus Tessik.
- **Pre-registered falsification rule (before the first baseline run):** the thesis is supported only if completion is strictly higher with Tessik and token consumption is no worse than 10 percent higher. Iterations, wall clock, and cost are reported but do not gate. Zero escapes is required. If completion does not improve, the thesis is falsified for V1 and scope is reworked rather than explained away.
- **Secondary / guardrail metrics:** regression rate, attempts or iterations per task, token consumption, wall-clock completion time and tool-call overhead, cost per successful task, and sandbox escape or Policy violation incidents (target zero, scoped as in 3.2).
- **Validation approach:** a purpose-built fixture web app with at least one backing Service, and a fixed corpus of 10 to 15 browser-observable tasks (seeded bugs and small features). The eval runner is V1 scope and dogfoods the SDK. The shell-only baseline runs first. Capability ablations (shell plus browser evidence, shell plus execution) follow. The goal is evidence that validates or challenges the thesis, not locked benchmark targets.

## 5. Market Context & Risks

- **Competitors / alternatives:** agent-first editors such as Cursor, terminal agents such as Claude Code, VS Code with Copilot agent mode, ad hoc MCP servers for browsers or debuggers, agent sandboxes, and developers assembling these tools themselves.
- **Differentiator:** agent-agnostic, multi-service isolated Environments with evidence packaging, lifecycle supervision, and auditability, without another editor or another agent.
- **Risks and assumptions:**
  - **Thesis risk:** Tessik may not materially beat a shell-only environment. Mitigation: the pre-registered falsification rule and a baseline-first corpus.
  - **Adoption risk:** developers may prefer assembling existing tools. Mitigation: open source, low-friction distribution, and a visible closed loop.
  - **Prompt injection via browser content:** containment, egress control, and no boundary-crossing capabilities in V1.
  - **Context bloat:** compact defaults, a 4 KB cap, Artifacts by Handle, and thirteen Tools.
  - **Stateful tools hang or crash:** per-Service readiness, health, crash recovery, and idle reclamation.
  - **Per-language effort:** deferred by keeping language servers and debuggers out of V1.
  - **Sandbox escape:** the container boundary, fixed egress, and a zero-escape metric scoped to Tessik processes.
  - **Container runtime dependency:** Podman or Docker is required; documented in the install path.
  - **Linux-only V1:** macOS and Windows are deferred.
  - **Naming and trademark:** `tessik.ie` (a web agency), `Tessik Systems Limited`, and the near-name `Tessic` exist. Clearance is a pre-launch gate.
  - **Assumption:** agents benefit measurably from better feedback and verification.
- **Open questions (post-V1):**
  - When do approvals and the credential broker arrive, and which boundary-crossing capability forces them first?
  - What is the scope of replay, and what does it expose to humans versus Agents?
  - Which language-intelligence and debugger capabilities justify per-language effort?
  - Does visual comparison earn its maintenance cost?
  - Is there a hosted or team offering, and for which parts?
  - Which runtime families beyond Node are required for real adoption?
  - Does the thesis hold on real applications, not only on the fixture?
  - Pricing and commercial packaging.
