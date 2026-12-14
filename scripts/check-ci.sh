#!/usr/bin/env bash
# ci.yml explicitly checks out the run's head_sha for pull_request and
# workflow_dispatch. A squash commit can have the same tree with a different SHA.
set -euo pipefail
cd "$(dirname "$0")/.."
tag=$(scripts/check-versions.sh "${1:?tag required}")
repo="repos/${GITHUB_REPOSITORY:?}"
head=$(git rev-parse HEAD)
tree=$(git rev-parse 'HEAD^{tree}')
[[ "$(gh api "$repo/commits/$tag" --jq '.sha')" == "$head" ]] ||
  { echo "Tag no longer points to the checkout" >&2; exit 1; }
runs=$(gh api --paginate "$repo/actions/workflows/ci.yml/runs?status=success&per_page=100" \
  --jq '.workflow_runs[] | select(.conclusion == "success") | [.event, .head_sha] | @tsv')
while read -r event sha; do
  [[ "$event" == pull_request || "$event" == workflow_dispatch ]] || continue
  [[ "$sha" =~ ^[0-9a-f]{40}$ ]] || continue
  if [[ "$sha" == "$head" ]]; then
    echo "CI passed on $head"
    exit 0
  fi
  candidate=$(git rev-parse --verify --quiet "$sha^{tree}" ||
    gh api "$repo/git/commits/$sha" --jq '.tree.sha' || true)
  if [[ "$candidate" == "$tree" ]]; then
    echo "CI passed on $sha with tree $tree"
    exit 0
  fi
done <<< "$runs"
echo "No successful CI run for tree $tree" >&2
exit 1
