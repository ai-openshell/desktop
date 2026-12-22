#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0

set -euo pipefail

pinned=$(nix eval --raw --no-update-lock-file .#openshellRev)
echo "pinned=$pinned"

gh api --paginate 'repos/ai-openshell/openshell/tags?per_page=100' |
  jq -ers --arg tag "${1:-latest}" '
    [.[][] |
      select($tag == "latest" or .name == $tag) |
      (.name | capture("^v(?<version>[0-9]+\\.[0-9]+\\.[0-9]+)(?:-pre\\.(?<pre>[1-9][0-9]*))?$")) as $v |
      {
        tag: .name,
        rev: .commit.sha,
        version: ($v.version | split(".") | map(tonumber)),
        pre: ($v.pre // "0" | tonumber)
      }
    ]
    # A stable release outranks every prerelease of the same version.
    | max_by(.version, .pre == 0, .pre) // error("No matching OpenShell release tag found")
    | "tag=\(.tag)\nrev=\(.rev)"
  '
