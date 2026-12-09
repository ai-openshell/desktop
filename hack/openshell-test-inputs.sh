#!/usr/bin/env bash
# SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

# openshell-test-inputs.sh: check that OpenShell published the test-inputs bundle for a commit.
#
# Usage: openshell-test-inputs.sh <sha>
#
# Asks GHCR for the manifest of ghcr.io/ai-openshell/openshell/test-inputs:<sha> without pulling
# it. The package is private to ai-openshell/openshell, so the request needs a token that can read
# it: GHCR_TOKEN (read:packages, or a GITHUB_TOKEN of a repository the package grants access), or
# else the token of the `gh` login. The token is passed to curl on stdin, never on its command line.
#
# Exit status:
#   0  the bundle exists
#   2  usage: <sha> is not a full 40-character commit SHA
#   3  no bundle for <sha>: OpenShell has no Release Dev or Branch E2E run of that commit
#   4  authentication or authorization failed: the token can't read the package
#   5  any other failure (network, registry error)
set -euo pipefail

sha=${1:-}
if [ $# -ne 1 ] || ! [[ $sha =~ ^[0-9a-f]{40}$ ]]; then
  echo "usage: ${0##*/} <full 40-character lowercase commit SHA>" >&2
  exit 2
fi

registry=${GHCR_REGISTRY:-ghcr.io}
repository=${TEST_INPUTS_REPOSITORY:-ai-openshell/openshell/test-inputs}
ref="$registry/$repository:$sha"

token=${GHCR_TOKEN:-}
if [ -z "$token" ] && command -v gh >/dev/null; then
  token=$(gh auth token 2>/dev/null || true)
fi
if [ -z "$token" ]; then
  echo "error: no token to read $ref: set GHCR_TOKEN or log in with gh" >&2
  exit 4
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# curl reads its options from stdin so the token stays out of the process list. Prints the HTTP
# status, or 000 when the request never got one.
request() { # <config> <url> <output>
  printf '%s\n' "$1" | curl --config - --silent --show-error --location --max-time 60 \
    --retry 3 --retry-connrefused --output "$3" --write-out '%{http_code}' "$2" 2>"$tmp/curl.err" ||
    true
}

# Trade the token for a registry token scoped to pulling this repository. GHCR answers a token it
# rejects with 401 or 403.
status=$(request "user = \"x-access-token:$token\"" \
  "https://$registry/token?scope=repository:$repository:pull&service=$registry" "$tmp/token.json")
case $status in
200) ;;
401 | 403)
  echo "error: GHCR refused the token for $repository (HTTP $status): it needs read:packages, or the package must grant this repository access" >&2
  exit 4
  ;;
*)
  echo "error: could not get a GHCR token for $repository (HTTP $status): $(cat "$tmp/curl.err" "$tmp/token.json" 2>/dev/null | head -c 300)" >&2
  exit 5
  ;;
esac
registry_token=$(sed -nE 's/.*"token"[[:space:]]*:[[:space:]]*"([^"]+)".*/\1/p' "$tmp/token.json")
if [ -z "$registry_token" ]; then
  echo "error: GHCR's token response for $repository has no token" >&2
  exit 5
fi

accept='application/vnd.oci.image.manifest.v1+json, application/vnd.oci.image.index.v1+json, application/vnd.docker.distribution.manifest.v2+json, application/vnd.docker.distribution.manifest.list.v2+json'
status=$(request "header = \"Authorization: Bearer $registry_token\"
header = \"Accept: $accept\"
head" "https://$registry/v2/$repository/manifests/$sha" "$tmp/manifest")
case $status in
200)
  echo "$ref exists"
  ;;
404)
  echo "error: $ref does not exist: OpenShell publishes it from Release Dev runs on main and from Branch E2E runs, so pick a commit that has one or ask for one in OpenShell" >&2
  exit 3
  ;;
401 | 403)
  echo "error: the token can't read $ref (HTTP $status): it needs read:packages, or the package must grant this repository access" >&2
  exit 4
  ;;
*)
  echo "error: GHCR answered HTTP $status for $ref: $(head -c 300 "$tmp/curl.err" 2>/dev/null)" >&2
  exit 5
  ;;
esac
