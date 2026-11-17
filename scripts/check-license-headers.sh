#!/usr/bin/env bash
# SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
# SPDX-License-Identifier: Apache-2.0
#
# Fail if a tracked source file lacks an SPDX license identifier near the top.
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
missing=0
while IFS= read -r f; do
  if ! head -n 5 "$f" | grep -q 'SPDX-License-Identifier:'; then
    echo "missing SPDX header: $f" >&2
    missing=1
  fi
done < <(git ls-files '*.rs' '*.sh' '*.toml' '*.yml' '*.yaml' ':!:Cargo.lock')
exit "$missing"
