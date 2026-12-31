#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
#
# Runs OpenShell's prebuilt conformance program, one test at a time, against openshelld with the VM
# driver (see gateway.sh for the gateway and the other inputs). The gateway has no extra settings: the
# VM driver's own suite runs against its own gateway in driver-specific.sh.
#
# Inputs (environment), besides gateway.sh's:
#   OPENSHELL_CONFORMANCE_BIN     OpenShell's prebuilt openshell-conformance program
#
# Needs mikefarah yq, which the CI runner has, to read tests/unsupported.yaml.

# shellcheck disable=SC2154  # the variables gateway.sh sets
set -euo pipefail

: "${OPENSHELL_CONFORMANCE_BIN:?}"
# shellcheck source=tasks/scripts/vm/gateway.sh
source "$(dirname "${BASH_SOURCE[0]}")/gateway.sh"
chmod +x "$OPENSHELL_CONFORMANCE_BIN"
"$OPENSHELL_CONFORMANCE_BIN" list > /dev/null

vm_configure_gateway
vm_start_gateway

echo "==> Running OpenShell's conformance suite against the VM driver"
# Simultaneous VM launches crash a fresh gateway (ai-openshell/openshell#5902); `run` starts the tests
# one at a time.
# The known failures are this repository's (tests/unsupported.yaml), as <test>=<issue>,... for the
# tests that name the `vm` environment.
OPENSHELL_TEST_UNSUPPORTED="$(env_name=vm yq -r \
  '.[] | select(.environments[] == strenv(env_name)) | .test + "=" + .issue' \
  "${repo_root}/tests/unsupported.yaml" | paste -sd, -)"
export OPENSHELL_TEST_UNSUPPORTED
if [ -n "$OPENSHELL_TEST_UNSUPPORTED" ]; then
  printf 'Unsupported tests and issues for the VM driver:\n%s\n' "$OPENSHELL_TEST_UNSUPPORTED" | tr ',' '\n'
fi

"$OPENSHELL_CONFORMANCE_BIN" ready --timeout 120
# Exits 0 when every test passed, 1 when a test failed, 2 when the tests could not run.
"$OPENSHELL_CONFORMANCE_BIN" run --junit "${RESULTS_DIR}/conformance-vm.xml"
