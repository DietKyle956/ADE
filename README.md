# ADE

[![CI](https://github.com/DietKyle956/ADE/actions/workflows/ci.yml/badge.svg?branch=working)](https://github.com/DietKyle956/ADE/actions/workflows/ci.yml)

Agentic Development Environment: execution and verification infrastructure for
autonomous software development. ADE is not another coding agent, IDE, or
orchestration framework.

See [`Product Brief Agentic Development Environment (ADE).md`](Product%20Brief%20Agentic%20Development%20Environment%20%28ADE%29.md)
for the product definition. V1 scope, roadmap, and architecture are not set yet.

## Development

```sh
cargo build
cargo test --all-targets
./scripts/init.sh
```

## Branches

- `main`: released history. A human merges the `working` -> `main` promotion PR.
- `working`: integration branch. Feature PRs merge here automatically once CI
  passes.
- `ADE-<n>-<slug>`: one branch per Curved issue, branched from `working`.

See `AGENTS.md` for the full agent workflow.
