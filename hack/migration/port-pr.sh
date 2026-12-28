#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0

# port-pr.sh: port an open ai-openshell/openshell PR that touches the driver
# paths into this repository, keeping every commit with its original author,
# date, and Signed-off-by trailer.
#
# Usage: port-pr.sh [options] <core-pr-number>
#        port-pr.sh --continue [options] <core-pr-number>
#
# Options:
#   --base <ref>     branch the port starts from (default: origin/main)
#   --core <url>     core repository to fetch from
#                    (default: https://github.com/ai-openshell/openshell.git)
#   --changes <text> what the port changed besides the move, for the PR body
#                    (default: nothing, the paths are the same in both repos).
#                    Saved with the port, so --continue keeps it unless it is
#                    given again.
#   --push           push port-core-<n> and open a draft PR (default: stop after
#                    the local branch and print the PR body for review)
#   --check          run fmt, clippy and tests on the crates the PR touches.
#                    This executes the PR's code, so it is refused on the first
#                    run: review the branch, then add --check to --continue.
#   --continue       finish a port after resolving a failed `git am`, or after
#                    reviewing the branch
#
# Run it from the root of a clean clone of this repository.
#
# Steps:
#   1. Refuse if port-core-<n> already exists. Fetch the PR head and the core
#      base branch into refs/port-src/<n>/. Refuse a PR whose commits include a
#      merge, which format-patch would drop: port it by hand.
#   2. format-patch the PR commits (merge-base..head) limited to the paths in
#      hack/migration/paths.txt. They are identical in core and here, so the
#      patches need no rewriting.
#   3. Copy this script and the files it runs later into the git directory
#      (port-src/<n>/trusted), then git am --3way onto port-core-<n> from
#      --base. From here on the working tree holds the upstream patches, so
#      --continue runs only from that trusted copy; the script prints its path.
#      On a conflict, resolve it, run `git am --continue`, then run the trusted
#      copy with --continue.
#   4. Only with --continue --check, after the branch has been reviewed: cargo
#      fmt --check, clippy (-D warnings) and test for the crates the PR touches,
#      against the core revision this repository pins. Cargo runs the PR's
#      code (build scripts, proc macros, tests) with the porter's access, so
#      nothing before this step runs it. A PR that needs a newer core API
#      fails here; the script does not work around it.
#   5. With --push: push the branch and open a draft PR with a body from
#      port-pr-body.md.
#
# Files the PR changes outside those paths are not ported and are listed in the
# PR body. The core PR is never commented on, labeled, or closed.
set -euo pipefail

core_repo=ai-openshell/openshell
desktop_repo=ai-openshell/desktop

base=origin/main
core_url=https://github.com/ai-openshell/openshell.git
changes='Nothing else was changed: the crate paths are the same in both repositories, so the patches applied as they are.'
push=0
build=0
changes_given=0
cont=0
pr=

usage() {
  sed -n '2,/^set -euo/p' "${BASH_SOURCE[0]}" | sed '$d; s/^# \{0,1\}//' >&2
  exit 2
}

while [ $# -gt 0 ]; do
  case $1 in
  --base) base=${2:?--base needs a ref}; shift 2 ;;
  --core) core_url=${2:?--core needs a URL}; shift 2 ;;
  --changes) changes=${2:?--changes needs text}; changes_given=1; shift 2 ;;
  --push) push=1; shift ;;
  --check) build=1; shift ;;
  --continue) cont=1; shift ;;
  -h | --help) usage ;;
  -*) echo "ERROR: unknown option $1" >&2; usage ;;
  *) [ -z "$pr" ] || usage; pr=$1; shift ;;
  esac
done
case $pr in '' | *[!0-9]*) usage ;; esac

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd -P)"
body_tmpl="$here/port-pr-body.md"
branch="port-core-$pr"
src="refs/port-src/$pr"
state_dir="$(git rev-parse --git-path "port-src/$pr")"

die() { echo "ERROR: $*" >&2; exit 1; }

# Once git am has applied the upstream patches, the working tree is not
# trusted: a patch can replace any script in it, this one included. The first
# run therefore copies everything it runs later into the git directory, which
# git am never writes, before it switches branches. The PR body is rendered
# with that copy, and --continue runs only from it.
trusted_files=(hack/migration/port-pr.sh hack/migration/port-pr-body.md
  hack/migration/fill-template.sh hack/migration/template.jq)
trusted="$state_dir/trusted"
# The trusted copy of this script, as an absolute path to type.
trusted_cmd() { echo "$(cd "$trusted/hack/migration" && pwd -P)/port-pr.sh"; }
require_trusted() {
  [ -d "$trusted/hack/migration" ] ||
    die "no trusted copy of the port scripts for #$pr in $trusted; start the port again"
  [ "$here" = "$(cd "$trusted/hack/migration" && pwd -P)" ] ||
    die "the working tree holds the upstream patches and is not trusted; run $(trusted_cmd) instead"
}

for tool in git gh jq; do
  command -v "$tool" >/dev/null 2>&1 || die "$tool is not installed"
done
if [ "$build" -eq 1 ]; then
  [ "$cont" -eq 1 ] ||
    die "--check runs the PR's code with your access; port without it, review the branch, then run the trusted copy with --continue --check"
  command -v cargo >/dev/null 2>&1 || die "cargo is not installed"
fi
[ -f "$body_tmpl" ] || die "$body_tmpl is missing"
[ "$(git rev-parse --show-toplevel)" = "$(pwd -P)" ] ||
  die "run this from the root of the desktop clone"

if [ "$cont" -eq 0 ]; then
  [ -z "$(git status --porcelain --untracked-files=no)" ] ||
    die "the working tree is not clean"
  # Before anything is fetched or replaced: an earlier port of this PR keeps
  # its saved state, so its trusted continuation still works.
  if git rev-parse --verify --quiet "refs/heads/$branch" >/dev/null; then
    msg="$branch already exists, so #$pr is already ported here."
    if [ -d "$trusted/hack/migration" ]; then
      msg="$msg To finish it: $(trusted_cmd) --continue [--push] $pr"
    fi
    die "$msg To start over: git branch -D $branch"
  fi
  git rev-parse --verify --quiet "$base^{commit}" >/dev/null || die "$base does not exist"
  paths_list=$(git show "$base:hack/migration/paths.txt" 2>/dev/null) ||
    die "$base has no hack/migration/paths.txt"

  meta=$(gh pr view "$pr" -R "$core_repo" \
    --json state,baseRefName,headRefOid,title,url,author)
  state=$(jq -r .state <<<"$meta")
  [ "$state" = OPEN ] || die "$core_repo#$pr is $state, only open PRs are ported"
  core_base=$(jq -r .baseRefName <<<"$meta")
  head_oid=$(jq -r .headRefOid <<<"$meta")

  echo "Fetching $core_repo#$pr ($head_oid) and $core_base ..."
  git fetch --quiet --no-tags "$core_url" \
    "+refs/pull/$pr/head:$src/head" "+refs/heads/$core_base:$src/base"
  [ "$(git rev-parse "$src/head")" = "$head_oid" ] ||
    die "fetched head does not match $head_oid; the PR changed during the fetch, rerun"
  mb=$(git merge-base "$src/base" "$src/head")
  # format-patch drops merge commits, and with them any conflict resolution
  # they hold, so a port of such a range could succeed with that change missing.
  [ -z "$(git rev-list --merges "$mb..$src/head")" ] ||
    die "$core_repo#$pr has merge commits; port it from linear history (rebase the core PR) or by hand"

  rm -rf "$state_dir"
  mkdir -p "$state_dir/patches"
  [ "$changes_given" -eq 0 ] || printf '%s' "$changes" >"$state_dir/changes.txt"
  # The trusted copy, from the files of this run, before anything is applied.
  for f in "${trusted_files[@]}"; do
    [ -f "$f" ] || die "$f is missing"
    mkdir -p "$trusted/$(dirname "$f")"
    cp -p "$f" "$trusted/$f"
  done
  printf '%s\n' "$paths_list" >"$state_dir/paths.txt"
  jq . <<<"$meta" >"$state_dir/meta.json"
  echo "$mb" >"$state_dir/merge-base"

  paths=()
  while IFS= read -r p; do [ -z "$p" ] || paths+=("$p"); done <"$state_dir/paths.txt"
  # Files the PR changes that are not under a moved path.
  git diff --name-only "$mb" "$src/head" |
    awk 'NR == FNR { p[++n] = $0; next }
      { for (i = 1; i <= n; i++) if ($0 == p[i] || index($0, p[i] "/") == 1) next; print }' \
      "$state_dir/paths.txt" - >"$state_dir/outside.txt"

  # --no-signoff: a format.signoff=true config would add the porter's sign-off
  # to every commit; only the original trailers are kept.
  git format-patch --quiet --no-signoff -o "$state_dir/patches" \
    "$mb..$src/head" -- "${paths[@]}"
  set -- "$state_dir"/patches/*.patch
  [ -e "$1" ] || die "$core_repo#$pr has no commits that touch the moved paths"
  echo "Patches: $# (merge base $(git rev-parse --short "$mb"))"
  if [ -s "$state_dir/outside.txt" ]; then
    echo "Not ported (outside the moved paths):"
    sed 's/^/  /' "$state_dir/outside.txt"
  fi

  git switch --quiet -c "$branch" "$base"
  git rev-parse HEAD >"$state_dir/start"
  if ! git am --quiet --3way "$@"; then
    again="$(trusted_cmd) --continue"
    [ "$base" = origin/main ] || again="$again --base $base"
    [ "$push" -eq 0 ] || again="$again --push"
    cat >&2 <<EOF

git am stopped on a conflict. Resolve it, then run these commands; the
scripts in the working tree now come from the upstream PR, so use the
trusted copy:
  git add <files>
  git am --continue
  $again $pr
To give up: git am --abort && git switch - && git branch -D $branch
EOF
    exit 1
  fi
else
  require_trusted
  [ -f "$state_dir/meta.json" ] || die "no port of #$pr is in progress"
  [ "$(git branch --show-current)" = "$branch" ] || die "switch to $branch first"
  [ ! -d "$(git rev-parse --git-path rebase-apply)" ] ||
    die "git am is still in progress; run git am --continue first"
  meta=$(cat "$state_dir/meta.json")
  # The note saved with the port, unless this run gives a new one.
  if [ "$changes_given" -eq 1 ]; then
    printf '%s' "$changes" >"$state_dir/changes.txt"
  elif [ -f "$state_dir/changes.txt" ]; then
    changes=$(cat "$state_dir/changes.txt")
  fi
fi

start=$(cat "$state_dir/start")
ncommits=$(git rev-list --count "$start..HEAD")
[ "$ncommits" -gt 0 ] || die "no commits were applied"

pin=$(sed -n 's/^openshell-core = .*rev = "\([0-9a-f]*\)".*/\1/p' Cargo.toml | head -n 1)
[ -n "$pin" ] || die "no openshell-core rev in Cargo.toml"

# The crates the port touches, from the paths it changed.
crates=$(git diff --name-only "$start" HEAD | sed -n 's#^crates/\([^/]*\)/.*#\1#p' | sort -u)
checks='not run: they execute the PR code, so they are run only on request after review.'
if [ "$build" -eq 1 ]; then
  pflags=()
  for c in $crates; do pflags+=(-p "$c"); done
  if [ "${#pflags[@]}" -gt 0 ]; then
    echo "Checking $(echo "$crates" | tr '\n' ' ') ..."
    {
      cargo fmt --check "${pflags[@]}" &&
        cargo clippy "${pflags[@]}" --all-targets -- -D warnings &&
        cargo test "${pflags[@]}"
    } || die "fmt, clippy or tests failed on $branch. If the change needs a core API newer than $pin, say so in the PR instead of working around it; otherwise fix it with a new commit and rerun with --continue"
    checks="\`cargo fmt --check\`, \`cargo clippy --all-targets -- -D warnings\` and \`cargo test\` passed for $(echo "$crates" | sed 's/.*/`&`/' | paste -sd, - | sed 's/,/, /g')."
  else
    checks='no crate changed, so no cargo check ran.'
  fi
fi

# Render the PR body.
title=$(jq -r .title <<<"$meta")
url=$(jq -r .url <<<"$meta")
author=$(jq -r .author.login <<<"$meta")
head_oid=$(jq -r .headRefOid <<<"$meta")
commits=$(git log --reverse --format='- %h %s (%an)' "$start..HEAD")
if [ -s "$state_dir/outside.txt" ]; then
  outside=$(printf 'These files are outside the moved paths and are not part of this PR:\n\n'; sed 's/^/- `/; s/$/`/' "$state_dir/outside.txt")
else
  outside='The PR changed only moved paths, so nothing was left out.'
fi
body="$state_dir/body.md"
# The trusted copy renders the body (the working tree holds the PR's files).
# Commit subjects and author names come from the core PR; fill-template.sh
# inserts them as is and never scans them again for placeholders.
"$trusted/hack/migration/fill-template.sh" "$trusted/hack/migration/port-pr-body.md" \
  CORE_PR="$core_repo#$pr" CORE_URL="$url" AUTHOR="@$author" HEAD_OID="$head_oid" \
  CHANGES="$changes" COMMITS="$commits" OUTSIDE="$outside" PIN="$pin" CHECKS="$checks" >"$body"

echo
echo "Branch $branch: $ncommits commit(s) on $(git rev-parse --short "$start")"
git log --format='  %h %an <%ae>  %s' "$start..HEAD"
echo
echo "PR title: $title"
echo "PR body ($body):"
sed 's/^/  | /' "$body"

if [ "$push" -eq 0 ]; then
  echo
  again="$(trusted_cmd) --continue"
  [ "$base" = origin/main ] || again="$again --base $base"
  echo "Review the branch and body, then open the PR with the trusted copy:"
  echo "  $again --push $pr"
  echo "Cargo checks were not run. They execute the PR's code, so add --check to"
  echo "--continue only once you trust it:"
  echo "  $again --check $pr"
  exit 0
fi

git push --quiet -u origin "$branch"
gh pr create -R "$desktop_repo" --draft --base main --head "$branch" \
  --title "$title" --body-file "$body"
