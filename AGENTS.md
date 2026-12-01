# AGENTS.md

Tessik is the execution and verification infrastructure for autonomous software
development. This is a Rust workspace. Read `Product Brief Tessik.md` for product
context; V1 scope is set in the brief and implementation is in progress.

The Curved project key remains `ADE` after the product rename; issue keys and
branch names keep the `ADE-` prefix.

This file is the startup path and the hard constraints. It is a directory page,
not a manual. Keep it accurate; do not let it drift from the automation in
`.github/workflows/`.

## Startup Workflow

Before writing code:

1. Confirm the working directory with `pwd` and the branch with
   `git branch --show-current`.
2. Read this file, then the product brief.
3. Pull the next task from Curved: `curved ready ADE`, then
   `curved claim ADE`. The claim is exclusive; do not work an unclaimed issue.
4. Review recent commits with `git log --oneline -5`.
5. Run `./scripts/init.sh` and confirm the baseline is green.
6. Read the claimed issue with `curved issue show ADE-<n>`.

If the baseline is already failing, fix that first. Do not stack feature work on
a broken starting state. Never claim a second issue while one is active.

## Branch And Merge Workflow

`main` is the released history. `working` is the integration branch. All work
lands through pull requests.

The required loop for every task:

1. Branch from `working`, never from `main` and never commit directly to
   `working`: `git switch working && git pull --ff-only && git switch -c ADE-<n>-<slug>`.
   `curved git-branch ADE-<n>` uses the same `<KEY>-<slug>` shape.
2. Do the work, committing in focused steps. Keep `./scripts/init.sh` green.
3. Push the feature branch: `git push -u origin ADE-<n>-<slug>`.
4. Open the pull request against `working`:
   `gh pr create --base working --head ADE-<n>-<slug>`.
   The PR body MUST be generated with `/skill:pr`. This is not optional.
5. CI runs on every PR targeting `working`. The `Auto-merge to working`
   workflow waits for the required `CI` check, merges the PR with a merge
   commit, and opens the promotion PR in the same run. Do not merge the
   feature PR by hand and do not enable auto-merge manually; a new push
   supersedes the in-flight auto-merge run.
6. The promotion PR (`working` -> `main`) is the human gate: never merge it,
   never approve it, never enable auto-merge on it. A human merges it. If the
   promotion PR is missing after a merge, run
   `gh workflow run promote.yml --ref working`.
7. Submit the Curved issue for review with evidence after the promotion PR
   exists: `curved review ADE-<n> "<summary>"`.

Hard rules:

- Repository-level GitHub auto-merge is disabled. The `Auto-merge to working`
  workflow owns the merge; `gh pr merge --auto` is not the path and will fail.
- NEVER push to `main`. `.githooks/pre-push` refuses it, and `CI` still checks
  the result. Only a human merges `working` into `main`.
- `main` accepts merge commits only. `scripts/check-main-merge.sh` runs on every
  push to `main` and fails on a direct or squashed commit. Merge the promotion
  PR with a merge commit.
- Never squash or rebase the `working` -> `main` PR. Repository settings allow
  merge commits only, but a `--no-verify` or API push can still break this.
- Feature branches are deleted after merge. Do not reuse a merged branch name.

```text
main                  released history, human-approved merges only
  ^
  |  promotion PR (human merges)
working               integration branch, CI-gated
  ^
  |  feature PR (auto-merged when CI is green)
ADE-<n>-<slug>        one branch per Curved issue
```

## Working Rules

- Work on exactly one Curved issue at a time. Never create local TODO,
  backlog, or story files; Curved is the issue tracker.
- Keep changes inside the claimed issue scope unless a blocker forces a narrow
  supporting fix. Record scope changes on the issue.
- Do not silently change verification rules, CI checks, or branch protection
  while implementing a feature.
- Every behavior change needs evidence: the test, command, or scenario that ran
  and what it printed. Record it on the issue, not only in chat.
- Prefer durable repo artifacts over chat summaries.

## Rust Conventions

- Format with `cargo fmt --all`. Do not hand-format code.
- Lint with `cargo clippy --workspace --all-targets -- -D warnings`; warnings are
  errors in CI.
- Tests are `cargo test --workspace --all-targets`. Add tests for behavior,
  boundaries, invariants, transitions, and error paths. Do not test wiring or
  tautologies.
- Container tests need a real runtime, so keep them out of the ordinary run: a
  container test is a test function named `container_<something>` and carries
  `#[ignore = "requires container runtime"]`. A plain
  `cargo test --workspace --all-targets` skips them; CI's Docker job runs
  `cargo test --workspace --all-targets -- --ignored container_`, and the
  `container_` name prefix is its filter. The first `container_`-prefixed
  ignored test lives in `crates/tessik-daemon/tests/session_container.rs`; it
  exercises Session provisioning and teardown plus the setup-cache
  real-runtime skip and rerun, and CI's Docker job selects it through that
  filter.
- `crates/` is the source tree, one directory per workspace member. Generated
  output goes to `target/`, which is gitignored.

## Verification

`./scripts/init.sh` is the full baseline, and every step is workspace-wide: it
prints recent commits, runs `cargo fetch`, then `cargo build --workspace`, then
`cargo fmt --all -- --check`,
`cargo clippy --workspace --all-targets -- -D warnings`, and
`cargo test --workspace --all-targets`.
`./scripts/init.sh --no-install` re-runs only checks and build, offline.

Before reporting done, run `./scripts/clean-state.sh`. It re-runs the baseline
and scans for conflict markers, debug leftovers, skipped tests, temporary
artifacts, and a dirty tree; it is safe to run repeatedly.

## Definition Of Done

A task is done only when all of the following are true:

- the target behavior is implemented and the claimed issue is the only one in
  flight
- `./scripts/init.sh` and `./scripts/clean-state.sh` pass
- the feature PR is merged into `working` through CI and auto-merge
- the `working` -> `main` promotion PR is open for human review
- evidence is recorded on the Curved issue and the issue is submitted for
  review

## End Of Session

1. Record the verified state, open risks, and next step on the Curved issue.
2. Commit and push any remaining work on the feature branch.
3. Ensure auto-merge is enabled on the feature PR and the promotion PR exists
   once `working` has moved.
4. Run `./scripts/clean-state.sh`.
5. Leave the repo in a state where the next session can run
   `./scripts/init.sh` immediately.
