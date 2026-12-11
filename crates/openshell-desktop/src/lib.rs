// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! All-in-one `OpenShell` desktop daemon composition.
//!
//! `openshelld` composes the backend-agnostic `openshell-server` gateway, the
//! desktop compute drivers (`podman`, `docker`, `vm`) linked in-process, and
//! the `openshell-supervisor` runtime into a single executable.

// `defaults-without-telemetry` is an alias for the default feature set minus
// `telemetry`. Adding it on top of the defaults would otherwise produce a
// telemetry-on build that reads as telemetry-free. Fail the build instead.
#[cfg(all(feature = "telemetry", feature = "defaults-without-telemetry"))]
compile_error!(
    "features `telemetry` and `defaults-without-telemetry` are mutually exclusive; \
     build a telemetry-free daemon with `--no-default-features --features defaults-without-telemetry`"
);

pub mod bootstrap;
mod drivers;
#[cfg(all(target_os = "linux", feature = "supervisor"))]
pub mod shared_supervisor;
#[cfg(feature = "supervisor")]
pub mod supervisor;

use openshell_server::ComputeDriverRegistry;

/// Internal environment marker used when `openshelld` execs itself as the
/// memory-isolated shared supervisor process (configured over stdin pipe).
pub const INTERNAL_SHARED_SUPERVISOR_ENV: &str = "_OPENSHELLD_INTERNAL_SHARED_SUPERVISOR";

/// Internal flag used by the VM driver when execing `openshelld` as a
/// dedicated per-VM supervisor process.
pub const INTERNAL_SUPERVISOR_FLAG: &str = "--internal-supervisor";

/// Install all compiled desktop compute drivers into a gateway registry.
#[must_use]
pub fn install_desktop_compute_drivers() -> ComputeDriverRegistry {
    let mut registry = ComputeDriverRegistry::new();
    drivers::install(&mut registry);
    registry
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_registry_contains_compiled_drivers() {
        let expected: Vec<&str> = vec![
            #[cfg(feature = "driver-docker")]
            "docker",
            #[cfg(feature = "driver-podman")]
            "podman",
            #[cfg(feature = "driver-vm")]
            "vm",
        ];
        assert_eq!(
            install_desktop_compute_drivers()
                .installed_driver_names()
                .collect::<Vec<_>>(),
            expected
        );
    }
}
