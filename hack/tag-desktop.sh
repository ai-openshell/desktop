#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0

set -euo pipefail

openshell_pin() {
  git show "$1:flake.lock" | jq -e '.nodes[.nodes[.root].inputs.openshell]'
}

if [[ "$GITHUB_EVENT_NAME" == push ]]; then
  previous=$(openshell_pin "$BEFORE" | jq -r '.original.ref // ""')
  pin=$(openshell_pin "$GITHUB_SHA")
  tag=$(jq -er '.original.ref' <<< "$pin")
  if [[ "$previous" == "$tag" ]]; then
    echo "OpenShell tag unchanged at $tag"
    exit 0
  fi
else
  tag=$REQUESTED_TAG
fi

if [[ ! "$tag" =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-pre\.[1-9][0-9]*)?$ ]]; then
  echo "Expected vX.Y.Z or vX.Y.Z-pre.N" >&2
  exit 1
fi

ref="refs/tags/$tag"
if [[ "$GITHUB_EVENT_NAME" == push ]]; then
  rev=$(jq -er '.locked.rev' <<< "$pin")
  # An annotated upstream tag resolves to its peeled commit.
  upstream=$(git ls-remote --exit-code https://github.com/ai-openshell/openshell.git "$ref" "$ref^{}" |
    awk '$2 ~ /\^\{\}$/ { peeled = $1 } { sha = $1 } END { print peeled ? peeled : sha }')
  if [[ "$upstream" != "$rev" ]]; then
    echo "OpenShell $tag points to $upstream, expected $rev" >&2
    exit 1
  fi
fi

if git show-ref --verify --quiet "$ref"; then
  existing=$(git rev-parse "$ref^{commit}")
  if [[ "$existing" != "$GITHUB_SHA" ]]; then
    echo "Refusing to move Desktop $tag from $existing to $GITHUB_SHA" >&2
    exit 1
  fi
  echo "Desktop $tag already points to $existing"
  exit 0
fi

git -c user.name='github-actions[bot]' \
  -c user.email='41898282+github-actions[bot]@users.noreply.github.com' \
  tag -a "$tag" "$GITHUB_SHA" -m "OpenShell Desktop $tag"
git -c credential.helper='!gh auth git-credential' push origin "$ref"
