#!/usr/bin/env bash
# SPDX-License-Identifier: Apache-2.0
#
# Installs OpenShell's packaged gateway on this machine, configures it to launch the VM driver under
# test, and runs OpenShell's prebuilt conformance program against the installed gateway. The machine is changed (packages, a systemd user manager, services): run it on a
# throwaway CI runner with KVM, never on a workstation.
#
# Interim: the conformance suites of the other drivers run in a tmachine guest. This does what
# tmachine's `deb` installer does for the Docker driver, on the host,
# until tmachine can describe the host it runs on.
#
# Inputs (environment):
#   OPENSHELL_DEB                 OpenShell's gateway deb
#   OPENSHELL_VM_DRIVER_BIN       the VM driver under test
#   OPENSHELL_VM_SUPERVISOR_BIN   the host supervisor, installed next to the driver
#   OPENSHELL_CONFORMANCE_BIN     OpenShell's prebuilt openshell-conformance program
#   OPENSHELL_DIR                 a checkout of ai-openshell/openshell at the commit of the inputs
#   RESULTS_DIR                   where the JUnit report goes

set -euo pipefail

: "${OPENSHELL_DEB:?}" "${OPENSHELL_VM_DRIVER_BIN:?}" "${OPENSHELL_VM_SUPERVISOR_BIN:?}"
: "${OPENSHELL_CONFORMANCE_BIN:?}" "${OPENSHELL_DIR:?}" "${RESULTS_DIR:?}"
repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"

GATEWAY_NAME=openshell
GATEWAY_PORT=17670
# A pullable image for the tests that need a Python workload, as in OpenShell's e2e/support/conformance.sh.
PYTHON_IMAGE="ghcr.io/astral-sh/uv:0.12.17-python3.12-trixie-slim@sha256:9a59bb7206905ccaae4f7dab222fbac47c125a21e5fc16f43f427cd6c940ade3"

uid="$(id -u)"
gid="$(id -g)"
tls_dir="${HOME}/.local/state/openshell/tls"
config_dir="${HOME}/.config/openshell"
state_dir="$(mktemp -d /tmp/openshell-vm-XXXXXX)"

diagnostics() {
  local status=$?
  if [ "$status" -ne 0 ]; then
    echo "=== openshell-gateway.service ===" || true
    journalctl --user -u openshell-gateway.service --no-pager 2>&1 | grep -v 'INFO request{' | tail -n 300 || true
    # The packaged preflight reports every failure as a malformed config; starting the gateway
    # directly reports the cause.
    if ! systemctl --user is-active --quiet openshell-gateway.service; then
      echo "=== openshell-gateway, started directly ==="
      (set -a; . "${config_dir}/gateway.env"; set +a
       OPENSHELL_LOCAL_TLS_DIR="$tls_dir" timeout 10 /usr/bin/openshell-gateway 2>&1 | tail -n 40) || true
    fi
    find "$state_dir" -name 'rootfs-console.log' 2>/dev/null | while IFS= read -r console; do
      echo "=== VM console log: ${console} ==="
      cat "$console" || true
    done
  fi
}
trap diagnostics EXIT

echo "==> Installing OpenShell's package and the VM driver"
sudo apt-get install -y --no-install-recommends "$OPENSHELL_DEB"
# The gateway launches the driver from driver_dir, and the driver prefers a native supervisor next
# to it.
driver_dir=/usr/local/libexec/openshell
sudo install -d "$driver_dir"
sudo install -m 0755 "$OPENSHELL_VM_DRIVER_BIN" "${driver_dir}/openshell-driver-vm"
sudo install -m 0755 "$OPENSHELL_VM_SUPERVISOR_BIN" "${driver_dir}/openshell-supervisor"

echo "==> Starting the user service manager"
sudo loginctl enable-linger "$USER"
sudo systemctl start "user@${uid}.service"
export XDG_RUNTIME_DIR="/run/user/${uid}"
export DBUS_SESSION_BUS_ADDRESS="unix:path=${XDG_RUNTIME_DIR}/bus"
for _ in $(seq 1 30); do
  [ -S "${XDG_RUNTIME_DIR}/bus" ] && break
  sleep 1
done
[ -S "${XDG_RUNTIME_DIR}/bus" ] || { echo "::error::The user service manager did not start." >&2; exit 1; }

echo "==> Configuring the gateway"
# The sandboxes need the gateway's CA, so generate the certificates before the gateway starts.
/usr/bin/openshell-gateway generate-certs --output-dir "$tls_dir" --server-san host.openshell.internal
mkdir -p "${config_dir}/gateway.d"
printf 'OPENSHELL_COMPUTE_DRIVER=vm\n' > "${config_dir}/gateway.env"
# The settings of OpenShell's own VM lane for a gateway-managed driver (e2e/rust/e2e-vm.sh).
cat > "${config_dir}/gateway.d/90-vm.toml" <<TOML
[openshell]
version = 2

[openshell.gateway]
guest_tls_ca = "${tls_dir}/ca.crt"

[openshell.drivers.vm]
grpc_endpoint = "https://host.openshell.internal:${GATEWAY_PORT}"
driver_dir = "${driver_dir}"
state_dir = "${state_dir}"
enable_bind_mounts = true
sandbox_uid = ${uid}
sandbox_gid = ${gid}
allow_driver_config = true
resource_admission = { enabled = false }
TOML

echo "==> Starting the gateway"
systemctl --user daemon-reload
systemctl --user start openshell-gateway.service
for _ in $(seq 1 60); do
  (exec 3<>"/dev/tcp/127.0.0.1/${GATEWAY_PORT}") 2>/dev/null && break
  sleep 1
done
openshell gateway add "https://127.0.0.1:${GATEWAY_PORT}" --local --name "$GATEWAY_NAME"

echo "==> Running OpenShell's conformance suite against the VM driver"
export OPENSHELL_GATEWAY="$GATEWAY_NAME"
export OPENSHELL_BIN=/usr/bin/openshell
export OPENSHELL_TEST_PYTHON_IMAGE="$PYTHON_IMAGE"
# Simultaneous VM launches crash a fresh gateway (ai-openshell/openshell#5902), as in OpenShell's
# own VM lane: run the tests one at a time.
export NEXTEST_TEST_THREADS=1
# Cold sandbox VMs take about 15 s after image preparation; allow for slower runners.
export OPENSHELL_PROVISION_TIMEOUT=180
# The known failures are this repository's (tests/unsupported.yaml), not OpenShell's.
OPENSHELL_TEST_UNSUPPORTED="$(OPENSHELL_UNSUPPORTED_FILE="${repo_root}/tests/unsupported.yaml" \
  "${OPENSHELL_DIR}/tasks/scripts/suite-unsupported.sh" vm)"
export OPENSHELL_TEST_UNSUPPORTED

"$OPENSHELL_CONFORMANCE_BIN" ready
work="$(mktemp -d)"
"$OPENSHELL_CONFORMANCE_BIN" nextest-metadata "$work"
status=0
cargo-nextest nextest run \
  --cargo-metadata "${work}/cargo-metadata.json" \
  --binaries-metadata "${work}/binaries-metadata.json" \
  --config-file "${OPENSHELL_DIR}/tests/runner/src/program-nextest.toml" \
  --profile openshell --no-tests fail || status=$?
mkdir -p "$RESULTS_DIR"
if [ -f "${work}/target/nextest/openshell/junit.xml" ]; then
  mv "${work}/target/nextest/openshell/junit.xml" "${RESULTS_DIR}/conformance-vm.xml"
fi
exit "$status"
