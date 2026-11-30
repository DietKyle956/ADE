# Tessik

[![CI](https://github.com/DietKyle956/ADE/actions/workflows/ci.yml/badge.svg?branch=working)](https://github.com/DietKyle956/ADE/actions/workflows/ci.yml)

Tessik is the execution and verification infrastructure for autonomous software
development. It is not another coding agent, IDE, or orchestration framework.

See [`Product Brief Tessik.md`](Product%20Brief%20Tessik.md) for the product
definition. V1 scope is set; implementation is in progress. See
[`docs/contract.md`](docs/contract.md) for the wire Contract: transport, result
envelope, and version negotiation.

## Development

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --all-targets
cargo build --workspace
./scripts/init.sh
```

`./scripts/init.sh` runs the same checks plus `cargo fetch`. The commands above
cover every workspace member under `crates/`.

### Container tests

Container tests need a real container runtime, so they are separated from the
ordinary suite:

- A container test is a test function whose name starts with `container_`.
- It must carry `#[ignore = "requires container runtime"]`.
- A plain `cargo test --workspace --all-targets` run skips them.
- CI's Docker job runs only the marked tests:
  `cargo test --workspace --all-targets -- --ignored container_`. The
  `container_` name prefix is the filter that ties a test to that job.

F1 currently has no container tests.

## Branches

- `main`: released history. A human merges the `working` -> `main` promotion PR.
- `working`: integration branch. Feature PRs merge here automatically once CI
  passes.
- `ADE-<n>-<slug>`: one branch per Curved issue, branched from `working`. The
  Curved project key remains `ADE` after the product rename.

See `AGENTS.md` for the full agent workflow.
