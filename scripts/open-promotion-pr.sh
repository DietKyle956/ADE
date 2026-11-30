#!/usr/bin/env bash
# Open or refresh the promotion pull request from the integration branch.
#
# Called by .github/workflows/promote.yml on a push to the integration branch
# and by .github/workflows/auto-merge.yml after it merges a feature PR.
#
# The promotion PR is never auto-merged. It exists so a human makes the final
# call on what reaches the released branch.
#
# Usage: scripts/open-promotion-pr.sh [base] [head]
# Defaults: base=main, head=working.

set -euo pipefail

BASE="${1:-main}"
HEAD="${2:-working}"

if [ -n "${GH_REPO:-}" ]; then
  repo_args=(--repo "$GH_REPO")
else
  repo_args=()
fi

open_pr="$(gh pr list "${repo_args[@]}" --base "$BASE" --head "$HEAD" --state open --json number --jq '.[0].number // empty')"
if [ -n "$open_pr" ]; then
  echo "A $HEAD -> $BASE promotion PR is already open (#$open_pr); it will pick up new commits."
  exit 0
fi

git fetch --no-tags origin \
  "+refs/heads/$BASE:refs/remotes/origin/$BASE" \
  "+refs/heads/$HEAD:refs/remotes/origin/$HEAD"

ahead="$(git rev-list --count "origin/$BASE..origin/$HEAD")"
if [ "$ahead" = "0" ]; then
  echo "$HEAD is not ahead of $BASE; nothing to promote."
  exit 0
fi

body="$(mktemp)"
trap 'rm -f "$body"' EXIT

{
  echo "## Summary"
  echo
  echo "Automated promotion of \`$HEAD\` into \`$BASE\`."
  echo
  echo "\`CI\` gates the feature pull requests that produced these commits."
  echo "This pull request requires a human merge; auto-merge is intentionally"
  echo "disabled, and \`main\` accepts merge commits only."
  echo
  echo "<details><summary>Commits</summary>"
  echo
  git log --format='- %h %s' "origin/$BASE..origin/$HEAD"
  echo
  echo "</details>"
} > "$body"

# A push-triggered run and the auto-merge run can both reach this point. If the
# other one won, the create fails with "already exists"; treat that as success.
if ! create_out="$(gh pr create "${repo_args[@]}" \
  --base "$BASE" \
  --head "$HEAD" \
  --title "Promote $HEAD to $BASE" \
  --body-file "$body" 2>&1)"; then
  if [ -n "$(gh pr list "${repo_args[@]}" --base "$BASE" --head "$HEAD" --state open --json number --jq '.[0].number // empty')" ]; then
    echo "Another run opened the $HEAD -> $BASE promotion PR first."
    exit 0
  fi
  printf '%s\n' "$create_out" >&2
  exit 1
fi
printf '%s\n' "$create_out"
