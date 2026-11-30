# Product Brief: Agentic Development Environment (ADE)

- **Owner:** Tyler, Founder / Product & Engineering
- **Status:** Draft (revised after product-design review)
- **Target Launch / Key Milestones:** TBD. ADE is at the high-level product-design stage; V1 scope, roadmap, and architecture are not yet set.
- **Stakeholders:** Product, Engineering, Security, early agent-builder users

## 1. Overview & Purpose

- **Summary:** ADE is the execution and verification infrastructure for autonomous software development. It gives coding agents a controlled development environment and the tools to understand, execute, observe, and verify their work. It is not another coding agent, IDE, or orchestration framework.
- **Positioning:** ADE is the runtime infrastructure for autonomous software engineering, making agent-driven development more reliable, observable, reproducible, and secure.
- **Strategic Alignment:** Agent performance is limited not only by code-generation ability but by the quality of the feedback and verification available to the agent. A model-agnostic environment layer improves any agent or harness built on top of it, and can evolve independently of any particular model or framework.

## 2. Problem & Opportunity

- **Problem Statement:** Most coding agents have only a shell and file edits. They write code but cannot observe whether it works, so they loop or guess at fixes. Adding tools naively creates two further problems: context bloat from large tool schemas and verbose outputs, and security exposure, because browsers and debuggers handle untrusted input and any callable tool is reachable by prompt injection.
- **Target Audience:** Three groups emerged:
  - **Individual agent developers:** avoid rebuilding execution, tooling, and isolation infrastructure for custom agents.
  - **Development teams:** consistent, observable, controlled environments for agent-driven work.
  - **Enterprise organizations:** security policy, auditability, and governance for autonomous development workflows.
  - **Starting audience (hypothesis):** individual developers and small teams, who feel the pain of assembling these capabilities themselves. This is a market hypothesis to validate, not an established conclusion.
- **Opportunity / Value:** Agents are moving from autocomplete to autonomous multi-step work, and verification is the main lever on quality. A reusable environment that solves tooling, context cost, and isolation once saves every agent builder from rebuilding it, and can become infrastructure that other agent products and workflows build on.

## 3. Proposed Solution & Scope

- **High-Level Concept:** Separate the agent from the environment it works in, so different agents and harnesses can share one environment while ADE's tools evolve independently. The conceptual layers are:
  - **Agent / harness:** reasoning, planning, decisions, and orchestration (outside ADE).
  - **ADE interface:** how an agent requests capabilities and receives results.
  - **ADE runtime:** execution, workspace, process, and tool lifecycle management.
  - **Development capabilities:** language intelligence, browser interaction, testing, debugging, and related tools.
  - **Isolation boundary:** controls access to the host, filesystem, network, credentials, and other resources.
- **Integration Surfaces:** The CLI is the likely initial experience, since it is discoverable and suits terminal-oriented agents. It should not be the only surface. MCP and an SDK / API should expose the same underlying capabilities rather than becoming separate implementations.
- **Core Capabilities (product direction, not committed V1 scope):**
  - **Workspace and filesystem:** file and directory inspection, structured diffs, tracking of created, modified, and deleted files, snapshots and comparisons, artifact management, access restrictions, and reproducible workspace state. This is the foundation for rollback, comparison, and later replay.
  - **Lifecycle management:** a runtime supervisor (or equivalent) coordinating language servers, browsers, test runners, and debuggers: readiness, health monitoring, recovery from hangs and crashes, independent restart, resource reclamation, and retention rules that differ by kind of state.
  - **Verification loop (browser):** the agent implements a feature, ADE starts the app, a browser exercises workflows, ADE captures console errors, failed requests, DOM information, and screenshots, and the agent corrects and re-verifies. Capabilities to explore include DOM and accessibility-tree inspection, screenshots and visual comparison, responsive viewport testing, accessibility checks, and form validation. The opportunity is the verification loop, not browser automation in isolation.
  - **Security as a product capability:** capability-based permissions for individual actions (for example, browser.read allowed, git.push requiring approval), network controls enforced outside the agent's instructions with default-deny or allowlisted egress, credential isolation through a credential-broker model, host protection, and auditability of privileged actions and approvals. A policy engine is worth considering as a first-class concept.
  - **Execution history and replay (longer-term):** a record of commands, files changed, tests run, browser interactions, diagnostics, exit codes, and environment metadata, so a developer or another agent can investigate a failed task from evidence. The scope of replay needs further exploration.
- **Design Principles:**
  - **Agent-agnostic:** no dependence on one model, agent, or harness.
  - **Environment-first:** focus on where agents work, not on building another agent.
  - **Verification-oriented:** help agents gather evidence that their changes work.
  - **Context-conscious:** concise, structured results by default, with large artifacts available on demand.
  - **Secure by design:** treat code, dependencies, browser content, and tool inputs as potentially untrusted.
  - **Observable:** make execution, failures, state, and permissions understandable.
  - **Reproducible:** preserve enough execution and workspace information to investigate results.
  - **Extensible:** let capabilities and integration surfaces evolve without coupling to one implementation.
- **Out of Scope (Non-Goals):**
  - Another coding agent, IDE, or orchestration framework.
  - Hosting or running the agent itself.
  - A human-facing GUI with panels.
  - A finalized V1, roadmap, system architecture, or benchmark targets at this stage.

## 4. Success Metrics & KPIs

- **Primary Metric:** Whether ADE materially improves agent-driven development versus a shell-only environment, measured as task completion rate for the same agent and model on the same tasks. Baseline: shell and ordinary file editing. ADE condition: the baseline plus selected ADE capabilities.
- **Secondary / Guardrail Metrics:**
  - Regression rate.
  - Number of attempts or iterations per task.
  - Token consumption, which should not grow versus baseline.
  - Wall-clock completion time and tool-call overhead.
  - Cost per successful task.
  - Sandbox escape or policy-violation incidents (target: zero).
- **Validation Approach:** Also compare capabilities individually (shell plus LSP, shell plus browser, a broader ADE environment) to learn which ones drive better outcomes. The goal now is evidence that validates or challenges the thesis, not locked benchmark targets.

## 5. Market Context & Risks

- **Competitors / Alternatives:** Agent-first editors such as Cursor 3 (Agents Window, worktrees, background agents), terminal agents such as Claude Code, VS Code with Copilot Agent Mode, ad hoc MCP servers for browsers or debuggers, and developers assembling these tools themselves. Differentiator: environment-first and agent-agnostic, with security, observability, and reproducibility built in rather than a human editor or another agent.
- **Risks & Assumptions:**
  - **Thesis risk:** ADE may not materially beat a shell-only environment. Mitigation: validate against a baseline first, capability by capability.
  - **Adoption risk:** developers may prefer assembling existing tools, and the individual-developer starting audience is unvalidated.
  - **Prompt injection via browser content:** mitigation through untrusted-input handling, network controls, and approval gates.
  - **Context bloat:** mitigation through concise defaults and on-demand large artifacts.
  - **Stateful tools can hang or crash:** mitigation through explicit lifecycle management.
  - **Per-language effort** for language-server and debugger support.
  - **Assumption:** agents benefit measurably from better feedback and verification.
- **Open Questions:**
  - What is the smallest compelling experience that demonstrates ADE's value?
  - Which agent workflows show the greatest gap between code generation and verification?
  - Which capabilities are essential to the core concept, and which are optional extensions?
  - What should an agent be able to observe about its environment?
  - What state should persist between tool calls, tasks, or sessions?
  - How should users understand and control permissions?
  - What level of execution history is valuable to developers?
  - Which agent frameworks and harnesses best represent the intended audience?
  - What would make developers adopt ADE instead of assembling existing tools?
  - Which parts are most valuable as a local environment, and which might justify hosted infrastructure?
