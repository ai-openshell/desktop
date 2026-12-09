#!/usr/bin/env bash
# SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

# open-openshell-bump-pr.sh: open the pull request that moves the OpenShell pin to <sha>.
#
# Usage: open-openshell-bump-pr.sh <sha> [--dry-run] [--base <ref>]
#
# Run from the root of a clone of this repository whose `origin` is ai-openshell/desktop. In order:
#
#   1. Checks that ghcr.io/ai-openshell/openshell/test-inputs:<sha> exists (openshell-test-inputs.sh,
#      with GHCR_TOKEN) and that <sha> is on ai-openshell/openshell main; stops with status 3 when
#      the bundle is missing and 4 when the token can't read it.
#   2. Stops, successfully, when there is nothing to do: the base pins <sha> already, a pull request
#      from branch openshell-pin/<sha> exists (open, closed or merged; a closed one is never
#      reopened), or another open pull request has the short SHA and "OpenShell pin" in its title.
#   3. When branch openshell-pin/<sha> exists on origin without a pull request (an earlier run
#      pushed it and then failed), checks that it is exactly one pin-only commit with the pin at
#      <sha>, and opens the pull request for it.
#   4. Otherwise builds the branch from origin/main (or --base) in a temporary worktree with
#      hack/openshell-bump.sh, checks that only Cargo.toml and Cargo.lock files changed, commits
#      "build(deps): bump the OpenShell pin to <short>" with a sign-off, pushes the branch (never
#      forced) and opens the pull request against main.
#
# Running it again after any failure is safe: each run starts from what exists on GitHub. --dry-run
# makes every check and the commit, reports where a real run would stop, prints the pull request,
# and writes nothing to GitHub; the local branch is removed again.
#
# GH_TOKEN (the bump App's token in CI) writes the branch and the pull request; without it, gh's
# login is used. OPENSHELL_READ_TOKEN, when set, is used instead for reading ai-openshell/openshell.
# The commit's author and committer come from the Git configuration. Needs gh, git and cargo.
set -euo pipefail

desktop_repo=${DESKTOP_REPO:-ai-openshell/desktop}
openshell_repo=${OPENSHELL_REPO:-ai-openshell/openshell}

usage() {
  echo "usage: ${0##*/} <sha> [--dry-run] [--base <ref>]" >&2
  exit 2
}

sha=
dry=0
base=origin/main
while [ $# -gt 0 ]; do
  case $1 in
  --dry-run) dry=1; shift ;;
  --base) base=${2:?--base needs a ref}; shift 2 ;;
  -*) usage ;;
  *) [ -z "$sha" ] || usage; sha=$1; shift ;;
  esac
done
[[ $sha =~ ^[0-9a-f]{40}$ ]] || {
  echo "error: '$sha' is not a full 40-character lowercase commit SHA" >&2
  usage
}
short=${sha:0:8}
branch="openshell-pin/$sha"
title="build(deps): bump the OpenShell pin to $short"

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
# The scripts of this checkout do the work, in the worktree of the base (they act on the
# repository of the current directory), so a fix to them applies to every base.
hack="$(cd "$here/.." && pwd)"

die() {
  echo "error: $*" >&2
  exit 1
}

# A condition that ends a real run successfully. A dry run reports it and goes on, so that it
# still exercises the bump.
stop() {
  if [ "$dry" -eq 1 ]; then
    echo "dry-run: a real run would stop here: $*"
  else
    echo "$*"
    exit 0
  fi
}

[ "$(git rev-parse --show-toplevel)" = "$(pwd -P)" ] || die "run this from the root of the clone"

openshell_api() {
  if [ -n "${OPENSHELL_READ_TOKEN:-}" ]; then
    GH_TOKEN=$OPENSHELL_READ_TOKEN gh api "$@"
  else
    gh api "$@"
  fi
}

# 1. The commit is usable.
status=0
"$hack/openshell-test-inputs.sh" "$sha" || status=$?
case $status in
0) ;;
3) echo "error: no published test-inputs bundle for $sha; not opening a pull request" >&2; exit 3 ;;
4) echo "error: could not authenticate to GHCR to look for the test-inputs bundle of $sha" >&2; exit 4 ;;
*) echo "error: looking for the test-inputs bundle of $sha failed" >&2; exit "$status" ;;
esac

if ! cmp=$(openshell_api "repos/$openshell_repo/compare/main...$sha" --jq .status 2>&1); then
  grep -qE 'HTTP (404|422)' <<<"$cmp" && die "$sha is not a commit of $openshell_repo"
  die "comparing $sha with $openshell_repo main failed: $cmp"
fi
case $cmp in
identical | behind) ;;
*) die "$sha is not on $openshell_repo main (compare status: $cmp); pin only commits of main" ;;
esac

# 2. Nothing to do, or a pull request for it exists.
prev=$(gh pr list -R "$desktop_repo" --head "$branch" --state all --json number,state,url \
  --jq '.[0] | select(.) | "#\(.number) (\(.state | ascii_downcase), \(.url))"')
[ -z "$prev" ] || stop "Pull request $prev exists for $branch already; not opening another."

others=$(gh pr list -R "$desktop_repo" --state open --search "$short in:title" \
  --json number,title,url,headRefName \
  --jq ".[] | select(.headRefName != \"$branch\") | select(.title | test(\"openshell pin\"; \"i\")) | \"#\\(.number) \\(.url)\"")
[ -z "$others" ] || stop "An open pull request proposes $short already: $(tr '\n' ' ' <<<"$others")"

git fetch --quiet origin main
git rev-parse --verify --quiet "$base^{commit}" >/dev/null || die "base $base is not a commit"

work=$(mktemp -d)
wt="$work/wt"
cleanup() {
  git worktree remove --force "$wt" >/dev/null 2>&1 || true
  rm -rf "$work"
}
trap cleanup EXIT

git worktree add --quiet --detach "$wt" "$base"
old=$(cd "$wt" && "$hack/openshell-rev.sh")
if [ "$old" = "$sha" ]; then
  echo "$base pins OpenShell at $sha already; nothing to do."
  exit 0
fi

# A pin-only change: Cargo.toml and Cargo.lock files and nothing else, in one commit, with every
# pin at <sha>. Run in the worktree at that commit.
check_pin_only() { # <base commit>
  local files
  [ "$(git rev-list --count "$1..HEAD")" = 1 ] || die "$branch is not one commit on $1"
  files=$(git diff --name-only "$1" HEAD)
  [ -n "$files" ] || die "$branch changes nothing"
  if grep -vE '(^|/)Cargo\.(toml|lock)$' <<<"$files"; then
    die "$branch changes the files above besides Cargo.toml and Cargo.lock"
  fi
  [ "$("$hack/openshell-rev.sh")" = "$sha" ] || die "$branch does not pin OpenShell at $sha"
  git log -1 --format=%B | grep -q '^Signed-off-by: ' || die "$branch's commit has no sign-off"
}

# 3. Reuse a branch an earlier run pushed; 4. or build it.
reused=0
if [ -n "$(git ls-remote --heads origin "refs/heads/$branch")" ]; then
  echo "Branch $branch exists on origin without a pull request; checking it."
  git fetch --quiet origin "+refs/heads/$branch:refs/remotes/origin/$branch"
  (
    cd "$wt"
    git checkout --quiet --detach "refs/remotes/origin/$branch"
    check_pin_only "$(git merge-base HEAD "$base")"
  )
  reused=1
else
  (
    cd "$wt"
    # The bundle was checked above.
    "$hack/openshell-bump.sh" "$sha" --skip-test-inputs-check
    git add -A
    git commit --quiet --signoff -m "$title" \
      -m "Move the OpenShell pin from $old to $sha, the commit of ai-openshell/openshell main whose test-inputs bundle the Driver Build and Test workflow uses." \
      -m "Only the Cargo.toml pins and the OpenShell packages in the Cargo.lock files change."
    check_pin_only "$(git rev-parse "$base")"
  )
fi
head=$(git -C "$wt" rev-parse HEAD)

# The pull request body.
upstream_prs=$(openshell_api "repos/$openshell_repo/commits/$sha/pulls" \
  --jq '[.[] | "\(.html_url)"] | join(", ")' 2>/dev/null || true)
open_proposals=$(gh pr list -R "$desktop_repo" --state open --limit 200 --json number,headRefName \
  --jq "[.[] | select(.headRefName | startswith(\"openshell-pin/\")) | select(.headRefName != \"$branch\") | \"#\\(.number)\"] | join(\", \")")
body="$work/body.md"
{
  echo "Moves the OpenShell pin from \`$old\` to \`$sha\`."
  echo
  echo "- OpenShell: [\`$short\`](https://github.com/$openshell_repo/commit/$sha) on main${upstream_prs:+, from $upstream_prs}"
  echo "- Changes since the old pin: https://github.com/$openshell_repo/compare/$old...$sha"
  echo "- Test inputs: \`ghcr.io/ai-openshell/openshell/test-inputs:$sha\` (checked before this pull request was opened)"
  if [ -n "$open_proposals" ]; then
    echo "- Other open pin proposals: $open_proposals"
  fi
  echo
  echo "Only the Cargo.toml pins and the Cargo.lock files change, as \`hack/openshell-bump.sh $sha\` makes them; \`hack/openshell-rev.sh check\` passes."
  echo "The checks of this pull request build and test the drivers against the new commit."
  echo
  echo '```'
  git -C "$wt" diff --stat "$head^" "$head"
  echo '```'
  if [ -n "${GITHUB_RUN_ID:-}" ]; then
    echo
    echo "Opened by ${GITHUB_SERVER_URL:-https://github.com}/${GITHUB_REPOSITORY:-$desktop_repo}/actions/runs/$GITHUB_RUN_ID."
  fi
} >"$body"

echo "Proposal: $title"
git -C "$wt" log -1 --format='  %h %an <%ae>%n  %s'
git -C "$wt" diff --stat "$head^" "$head" | tail -1 | sed 's/^/  /'

if [ "$dry" -eq 1 ]; then
  echo
  if [ "$reused" -eq 1 ]; then
    echo "dry-run: would open a pull request from the existing $branch ($head):"
  else
    echo "dry-run: would push $head to $branch and open:"
  fi
  echo "PR title: $title"
  echo "PR body:"
  sed 's/^/  | /' "$body"
  echo
  echo "dry-run: nothing written to GitHub."
  exit 0
fi

if [ "$reused" -eq 0 ]; then
  # Never forced: when the branch appeared meanwhile, the push fails and the next run reuses it.
  git -C "$wt" push --quiet origin "$head:refs/heads/$branch"
fi
url=$(gh pr create -R "$desktop_repo" --base main --head "$branch" --title "$title" --body-file "$body")
echo "Opened $url"
