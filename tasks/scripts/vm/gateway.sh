# shellcheck shell=bash disable=SC2034
# SPDX-License-Identifier: Apache-2.0
#
# Shared by conformance.sh and driver-specific.sh, which source it: runs openshelld (built here, with
# the VM driver linked in) as the gateway on this machine, with OpenShell's prebuilt CLI. A script
# calls vm_configure_gateway, may add a gateway.d drop-in of its own (every drop-in declares the
# schema version), and then calls vm_start_gateway. The machine is changed (a state directory, the
# CLI in /usr/local/bin): run it on a throwaway CI runner with KVM, never on a workstation.
#
# Interim: the suites of the other drivers run in a tmachine guest. This does on the host what
# tmachine's `binaries` installer does in the guest, until tmachine can describe the host it runs on.
#
# Inputs (environment):
#   OPENSHELLD_BIN                openshelld built with the VM driver, which is the gateway
#   OPENSHELL_CLI_BIN             OpenShell's openshell CLI, which is installed on the machine
#   OPENSHELL_SANDBOX_BIN         OpenShell's openshell-sandbox, the VM driver's sandbox runtime
#   OPENSHELL_VM_KERNEL           the guest kernel the VM driver boots (its kernel_path): a bzImage
#                                 on x86_64
#   RESULTS_DIR                   where the JUnit report goes

set -euo pipefail

: "${OPENSHELLD_BIN:?}" "${OPENSHELL_CLI_BIN:?}" "${OPENSHELL_SANDBOX_BIN:?}"
: "${OPENSHELL_VM_KERNEL:?}" "${RESULTS_DIR:?}"
chmod +x "$OPENSHELLD_BIN" "$OPENSHELL_CLI_BIN" "$OPENSHELL_SANDBOX_BIN"
repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../../.." && pwd)"

GATEWAY_NAME=openshell
GATEWAY_PORT=17670
# A pullable image for the tests that need a Python workload (testkit reads OPENSHELL_TEST_PYTHON_IMAGE).
PYTHON_IMAGE="ghcr.io/astral-sh/uv:0.12.17-python3.12-trixie-slim@sha256:9a59bb7206905ccaae4f7dab222fbac47c125a21e5fc16f43f427cd6c940ade3"

uid="$(id -u)"
gid="$(id -g)"
tls_dir="${HOME}/.local/state/openshell/tls"
config_dir="${HOME}/.config/openshell"
state_dir="$(mktemp -d /tmp/openshell-vm-XXXXXX)"
gateway_log="${state_dir}/openshelld.log"
gateway_pid=""
work="$(mktemp -d)"

cleanup() {
  local status=$?
  if [ "$status" -ne 0 ]; then
    echo "=== openshelld log ===" || true
    tail -n 300 "$gateway_log" 2>/dev/null || true
    find "$state_dir" -name 'rootfs-console.log' 2>/dev/null | while IFS= read -r console; do
      echo "=== VM console log: ${console} ==="
      cat "$console" || true
    done
  fi
  # Only the process this script started.
  if [ -n "$gateway_pid" ]; then
    kill "$gateway_pid" 2>/dev/null || true
  fi
  rm -rf -- "$work"
}
trap cleanup EXIT

vm_configure_gateway() {
  echo "==> Installing the CLI"
  sudo install -m 0755 "$OPENSHELL_CLI_BIN" /usr/local/bin/openshell

  echo "==> Configuring the gateway"
  # openshelld generates its own mTLS and JWT material under tls_dir on a fresh machine and installs
  # the client bundle the CLI discovers; the sandboxes need the CA it generates.
  mkdir -p "${config_dir}/gateway.d"
  # The settings of OpenShell's own VM lane for a gateway-managed driver (e2e/rust/e2e-vm.sh).
  cat > "${config_dir}/gateway.d/90-vm.toml" <<TOML
[openshell]
version = 2

[openshell.gateway]
guest_tls_ca = "${tls_dir}/ca.crt"

[openshell.drivers.vm]
kernel_path = "${OPENSHELL_VM_KERNEL}"
sandbox_runtime_path = "${OPENSHELL_SANDBOX_BIN}"
grpc_endpoint = "https://host.openshell.internal:${GATEWAY_PORT}"
state_dir = "${state_dir}"
enable_bind_mounts = true
sandbox_uid = ${uid}
sandbox_gid = ${gid}
allow_driver_config = true
resource_admission = { enabled = false }
TOML
}

vm_start_gateway() {
  echo "==> Starting the gateway"
  OPENSHELL_COMPUTE_DRIVER=vm OPENSHELL_SERVER_PORT="$GATEWAY_PORT" \
    OPENSHELL_LOCAL_TLS_DIR="$tls_dir" \
    nohup "$OPENSHELLD_BIN" >"$gateway_log" 2>&1 &
  gateway_pid=$!
  local ready=""
  for _ in $(seq 1 60); do
    kill -0 "$gateway_pid" 2>/dev/null || { echo "::error::openshelld exited during startup" >&2; exit 1; }
    if (exec 3<>"/dev/tcp/127.0.0.1/${GATEWAY_PORT}") 2>/dev/null; then ready=1; break; fi
    sleep 1
  done
  [ -n "$ready" ] || { echo "::error::openshelld did not listen on ${GATEWAY_PORT}" >&2; exit 1; }
  openshell gateway add "https://127.0.0.1:${GATEWAY_PORT}" --local --name "$GATEWAY_NAME"

  export OPENSHELL_GATEWAY="$GATEWAY_NAME"
  export OPENSHELL_BIN=/usr/local/bin/openshell
  export OPENSHELL_TEST_PYTHON_IMAGE="$PYTHON_IMAGE"
  # Cold sandbox VMs take about 15 s after image preparation; allow for slower runners.
  export OPENSHELL_PROVISION_TIMEOUT=180
  mkdir -p "$RESULTS_DIR"
}
