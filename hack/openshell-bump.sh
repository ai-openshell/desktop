#!/usr/bin/env bash
# SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

# openshell-bump.sh: move the OpenShell pin to another ai-openshell/openshell commit.
#
# Usage: openshell-bump.sh <sha> [--skip-test-inputs-check]
#
# In the current checkout: checks that ghcr.io/ai-openshell/openshell/test-inputs:<sha> exists
# (openshell-test-inputs.sh; skip that with --skip-test-inputs-check), sets the `rev` of every
# OpenShell git dependency in every tracked Cargo.toml to <sha>, runs `cargo update` for the
# OpenShell packages only in each workspace that has a Cargo.lock, and checks the result with
# openshell-rev.sh. Nothing is committed. The Cargo.toml and Cargo.lock files must have no
# uncommitted changes, so that the diff is the bump and nothing else; each Cargo.toml must differ
# from HEAD only in the commit.
#
# Exits 0 without changes when the pin is <sha> already, and with openshell-test-inputs.sh's
# status (3 no bundle, 4 authentication) when the check fails.
set -euo pipefail

usage() {
  echo "usage: ${0##*/} <sha> [--skip-test-inputs-check]" >&2
  exit 2
}

sha=
check_inputs=1
while [ $# -gt 0 ]; do
  case $1 in
  --skip-test-inputs-check) check_inputs=0 ;;
  -*) usage ;;
  *) [ -z "$sha" ] || usage; sha=$1 ;;
  esac
  shift
done
[[ $sha =~ ^[0-9a-f]{40}$ ]] || {
  echo "error: '$sha' is not a full 40-character lowercase commit SHA" >&2
  usage
}

die() {
  echo "error: $*" >&2
  exit 1
}

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$(git rev-parse --show-toplevel)"

# Bash 3.2 (macOS) has no mapfile.
manifests=()
while IFS= read -r f; do manifests+=("$f"); done < <(git ls-files '*Cargo.toml')
locks=()
while IFS= read -r f; do locks+=("$f"); done < <(git ls-files '*Cargo.lock')
[ ${#manifests[@]} -gt 0 ] || die "no Cargo.toml is tracked"

if [ -n "$(git status --porcelain -- "${manifests[@]}" "${locks[@]}")" ]; then
  die "Cargo.toml or Cargo.lock files have uncommitted changes; commit or discard them first"
fi
# Other uncommitted changes are the caller's; the check at the end ignores them.
status_before=$(git status --porcelain)

old=$("$here/openshell-rev.sh")
if [ "$old" = "$sha" ]; then
  echo "The OpenShell pin is $sha already."
  exit 0
fi

if [ "$check_inputs" -eq 1 ]; then
  "$here/openshell-test-inputs.sh" "$sha"
fi

echo "Moving the OpenShell pin from $old to $sha."

# The same dependency lines openshell-rev.sh reads: a git dependency on the OpenShell repository,
# not a comment and not a package's `repository` field.
repo='https://github\.com/ai-openshell/openshell(\.git)?'
for manifest in "${manifests[@]}"; do
  grep -qE "git[[:space:]]*=[[:space:]]*\"$repo\"" "$manifest" || continue
  sed -E -i.bak \
    -e '/^[[:space:]]*(#|repository[[:space:]]*=)/b' \
    -e "\\%git[[:space:]]*=[[:space:]]*\"$repo\"%s/(rev[[:space:]]*=[[:space:]]*\")[0-9a-f]{40}\"/\\1$sha\"/" \
    "$manifest"
  rm -f "$manifest.bak"
  # The edit changed nothing but commits: with both commits written the same, the manifest is
  # the one at HEAD. (A comment that names the old commit keeps it.)
  if ! cmp -s <(git show "HEAD:$manifest" | sed "s/$old/$sha/g") <(sed "s/$old/$sha/g" "$manifest"); then
    die "$manifest changed beyond the OpenShell commit; see git diff"
  fi
done

# The packages each lockfile takes from the OpenShell repository: only those are updated, so
# nothing else moves except dependencies the new commit adds or drops.
openshell_packages() { # <Cargo.lock>
  awk -v repo="^\"git[+]$repo" '
    /^\[\[package\]\]/ { name = "" }
    /^name = / { name = $3; gsub(/"/, "", name) }
    /^source = / { if ($3 ~ repo) print name }
  ' "$1" | sort -u
}

for lock in "${locks[@]}"; do
  manifest="$(dirname "$lock")/Cargo.toml"
  args=()
  while IFS= read -r p; do args+=(-p "$p"); done < <(openshell_packages "$lock")
  [ ${#args[@]} -gt 0 ] || continue
  echo "Updating $lock: $(openshell_packages "$lock" | tr '\n' ' ')"
  cargo update --quiet --manifest-path "$manifest" "${args[@]}"
done

# Every lockfile is complete for its manifests, as CI's --locked builds need.
for lock in "${locks[@]}"; do
  cargo metadata --locked --format-version 1 --manifest-path "$(dirname "$lock")/Cargo.toml" >/dev/null
done

new=$("$here/openshell-rev.sh")
[ "$new" = "$sha" ] || die "after the update the pin is $new, not $sha"

# Nothing but Cargo files changed (cargo update must not, say, add a lockfile).
others=$(comm -13 <(printf '%s\n' "$status_before" | sort) <(git status --porcelain | sort) |
  awk '{ print $NF }' | grep -vE '(^|/)Cargo\.(toml|lock)$' || true)
[ -z "$others" ] || die "the update changed files other than Cargo.toml and Cargo.lock: $others"

echo "The OpenShell pin is now $sha."
git diff --stat
