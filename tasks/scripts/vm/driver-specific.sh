#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
#
# Runs Desktop's prebuilt VM driver suite (tests/suites/drivers/vm) against openshelld with the VM
# driver (see gateway.sh for the gateway and the other inputs). The gateway also gets the additional
# destination CA that the suite checks, as a drop-in, so the conformance family never sees it.
#
# Inputs (environment), besides gateway.sh's:
#   VM_SUITE_ARCHIVE              nextest archive for tests/suites/drivers/vm
#
# Needs openssl to provision the CA, debugfs (e2fsprogs) for the suite, and Nix to run nextest.

# shellcheck disable=SC2154  # the variables gateway.sh sets
set -euo pipefail

: "${VM_SUITE_ARCHIVE:?}"
# shellcheck source=tasks/scripts/vm/gateway.sh
source "$(dirname "${BASH_SOURCE[0]}")/gateway.sh"

vm_configure_gateway

# The suite signs its own TLS server with this CA (TestCa::from_env), and the gateway hands it to
# the supervisors. A drop-in declares the schema version like every other config file.
export OPENSHELL_TEST_ADDITIONAL_CA_CERT="${work}/additional-ca.pem"
export OPENSHELL_TEST_ADDITIONAL_CA_KEY="${work}/additional-ca-key.pem"
(
  umask 077
  openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 2 \
    -keyout "$OPENSHELL_TEST_ADDITIONAL_CA_KEY" -out "$OPENSHELL_TEST_ADDITIONAL_CA_CERT" \
    -subj "/CN=OpenShell test additional CA" \
    -addext 'basicConstraints=critical,CA:TRUE' \
    -addext 'keyUsage=critical,keyCertSign,cRLSign'
)
cat > "${config_dir}/gateway.d/95-additional-ca.toml" <<TOML
[openshell]
version = 2

[openshell.supervisor.network]
additional_ca_bundle = "${OPENSHELL_TEST_ADDITIONAL_CA_CERT}"
TOML

vm_start_gateway

echo "==> Running Desktop's VM driver suite"
export OPENSHELL_TEST_VM_STATE_DIR="$state_dir"
export OPENSHELL_TEST_VM_SANDBOX_IDENTITY="${uid}:${gid}"
suite_dir="${repo_root}/tests/suites/drivers/vm"
mkdir -p "${work}/suite"
cat > "${work}/nextest.toml" <<TOML
[store]
dir = "${work}/nextest"

[profile.vm]
fail-fast = false
slow-timeout = { period = "900s", terminate-after = 1, grace-period = "10s" }

[profile.vm.junit]
path = "junit.xml"
TOML
status=0
nix shell --inputs-from "$repo_root" nixpkgs#cargo-nextest -c cargo-nextest nextest run \
  --archive-file "$VM_SUITE_ARCHIVE" --workspace-remap "$suite_dir" \
  --extract-to "${work}/suite" --config-file "${work}/nextest.toml" \
  --profile vm --test-threads 1 --no-tests fail || status=$?
report="${work}/nextest/vm/junit.xml"
if [ -f "$report" ]; then
  mv "$report" "${RESULTS_DIR}/vm-driver.xml"
elif [ "$status" -eq 0 ]; then
  echo "::error::VM suite passed but nextest did not write ${report}"
  status=1
fi
exit "$status"
