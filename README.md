# Tessik

[![CI](https://github.com/DietKyle956/ADE/actions/workflows/ci.yml/badge.svg?branch=working)](https://github.com/DietKyle956/ADE/actions/workflows/ci.yml)

Tessik is the execution and verification infrastructure for autonomous software
development. It is not another coding agent, IDE, or orchestration framework.

See [`Product Brief Tessik.md`](Product%20Brief%20Tessik.md) for the product
definition. V1 scope is set; implementation is in progress.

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
- `ADE-<n>-<slug>`: one branch per Curved issue, branched from `working`. The
  Curved project key remains `ADE` after the product rename.

See `AGENTS.md` for the full agent workflow.
