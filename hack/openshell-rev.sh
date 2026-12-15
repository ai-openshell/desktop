#!/usr/bin/env bash
# SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0

# Read the OpenShell revision used by tmachine and the test-inputs bundle.
set -euo pipefail

mode="${1:-print}"
case "$mode" in
print | check) ;;
*)
  echo "usage: ${0##*/} [print|check]" >&2
  exit 2
  ;;
esac

cd "$(git rev-parse --show-toplevel)"

rev=$(jq -er '.nodes[.nodes[.root].inputs.openshell].locked.rev' flake.lock)
if ! [[ $rev =~ ^[0-9a-f]{40}$ ]]; then
  echo "error: invalid OpenShell revision in flake.lock: $rev" >&2
  exit 1
fi

if [ "$mode" = print ]; then
  echo "$rev"
fi
