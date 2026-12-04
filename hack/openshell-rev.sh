#!/usr/bin/env bash
# SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

# openshell-rev.sh: the ai-openshell/openshell commit this repository is pinned to.
#
# Usage: openshell-rev.sh [print|check|bump <sha>]
#
# The pin is the `rev` of the OpenShell git dependencies in every Cargo.toml (the root workspace
# and the test workspaces under tests/), which Cargo.lock resolves to a full commit SHA. The
# workflows take the commit for tmachine and the test-inputs bundle from here, so there is no
# other copy to keep in step.
#
#   print       (default) check, then print the commit.
#   check       exit non-zero, naming the file and value, unless every Cargo.toml dependency has a
#               `rev` of a full commit SHA, every Cargo.lock resolves OpenShell to that SHA, and all
#               of them are the same commit.
#   bump <sha>  move the pin to the full commit SHA <sha>: set the `rev` of every OpenShell git
#               dependency in every Cargo.toml, let cargo re-resolve each Cargo.lock (this needs
#               network access), then check. Other dependencies stay at their locked versions
#               unless the new OpenShell commit needs different ones.
#
# <sha> needs a published test-inputs bundle (see CONTRIBUTING.md, OpenShell versions).
set -euo pipefail

usage() {
  echo "usage: ${0##*/} [print|check|bump <sha>]" >&2
  exit 2
}

mode="${1:-print}"
case "$mode" in
print | check) [ $# -le 1 ] || usage ;;
bump) [ $# -eq 2 ] || usage ;;
*) usage ;;
esac

cd "$(git rev-parse --show-toplevel)"

# Matches the repository with or without a .git suffix.
repo='https://github\.com/ai-openshell/openshell(\.git)?'
sha='[0-9a-f]{40}'

errors=0
fail() {
  echo "error: $*" >&2
  errors=$((errors + 1))
}

# Sets $rev to the pinned commit, and fails (counting in $errors) on anything that disagrees.
read_pins() {
  errors=0
  rev=""
  # "<file> <sha>" for every pin found.
  local pins=() manifest lock line sources pin file value first=""

  while IFS= read -r manifest; do
    # Every dependency on the OpenShell repository must be pinned to a full SHA: a tag, branch or
    # short revision would make the commit ambiguous for the workflows.
    while IFS= read -r line; do
      if [[ $line =~ rev[[:space:]]*=[[:space:]]*\"($sha)\" ]]; then
        pins+=("$manifest ${BASH_REMATCH[1]}")
      else
        fail "$manifest: an OpenShell git dependency has no rev of a full commit SHA: $line"
      fi
    done < <(grep -E "git[[:space:]]*=[[:space:]]*\"$repo\"" "$manifest" | grep -vE '^[[:space:]]*(#|repository[[:space:]]*=)' || true)
  done < <(git ls-files '*Cargo.toml')

  while IFS= read -r lock; do
    while IFS= read -r sources; do
      [ -n "$sources" ] || continue
      pins+=("$lock $sources")
    done < <(grep -oE "git[+]${repo}[^\"]*#${sha}" "$lock" | sed -E 's/.*#//' | sort -u)
  done < <(git ls-files '*Cargo.lock')

  if [ ${#pins[@]} -eq 0 ]; then
    fail "no OpenShell git dependency found in any Cargo.toml"
  fi

  for pin in ${pins[@]+"${pins[@]}"}; do
    file="${pin% *}"
    value="${pin##* }"
    if [ -z "$rev" ]; then
      rev="$value"
      first="$file"
    elif [ "$value" != "$rev" ]; then
      fail "$file pins OpenShell at $value, but $first pins it at $rev"
    fi
  done

  if [ "$errors" -ne 0 ]; then
    echo "the OpenShell pins disagree; see CONTRIBUTING.md (OpenShell versions)" >&2
    return 1
  fi
}

# Sets the rev of the OpenShell git dependencies in every Cargo.toml, then lets cargo re-resolve
# every Cargo.lock. Each lockfile's directory is a workspace root; the member crates of a
# workspace share its lockfile.
bump() {
  local new="$1" manifest tmp lock

  if ! [[ $new =~ ^$sha$ ]]; then
    echo "error: '$new' is not a full (40 hex digits, lowercase) commit SHA" >&2
    exit 2
  fi

  while IFS= read -r manifest; do
    tmp=$(mktemp)
    sed -E "\\,^[^#]*git[[:space:]]*=[[:space:]]*\"$repo\",s/(rev[[:space:]]*=[[:space:]]*\")[^\"]*(\")/\\1$new\\2/" "$manifest" >"$tmp"
    # cat keeps the file's mode.
    cat "$tmp" >"$manifest"
    rm -f "$tmp"
  done < <(git ls-files '*Cargo.toml')

  while IFS= read -r lock; do
    echo "updating $lock" >&2
    # Not --locked: cargo rewrites the lockfile for the new rev, and keeps the rest as locked.
    cargo metadata --format-version 1 --manifest-path "$(dirname "$lock")/Cargo.toml" >/dev/null
  done < <(git ls-files '*Cargo.lock')
}

if [ "$mode" = bump ]; then
  bump "$2"
  read_pins
  if [ "$rev" != "$2" ]; then
    echo "error: the pins are at $rev after the bump, not $2" >&2
    exit 1
  fi
  echo "OpenShell pinned at $rev; review the diff and run the checks (mise run ci)" >&2
  exit 0
fi

read_pins || exit 1

if [ "$mode" = print ]; then
  echo "$rev"
fi
