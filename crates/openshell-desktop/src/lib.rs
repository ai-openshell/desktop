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

use std::sync::LazyLock;

use openshell_server::ComputeDriverRegistry;

/// Subcommand name used when `openshelld` re-execs itself as a supervisor.
pub const SUPERVISOR_SUBCOMMAND: &str = "supervisor";

/// Build the gateway CLI with the `openshelld` name and the linked core revision in `--version`.
#[must_use]
pub fn command() -> clap::Command {
    static LONG_VERSION: LazyLock<Option<String>> = LazyLock::new(|| {
        option_env!("OPENSHELL_DESKTOP_CORE_REV")
            .map(|rev| format!("{}\ncore: {rev}", openshell_core::VERSION))
    });

    openshell_server::cli::command()
        .name("openshelld")
        .bin_name("openshelld")
        .long_version(LONG_VERSION.as_deref())
}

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
    fn command_uses_openshelld_name_and_core_version() {
        let cmd = command();
        assert_eq!(cmd.get_name(), "openshelld");
        assert_eq!(cmd.get_bin_name(), Some("openshelld"));
        let version = format!("openshelld {}\n", openshell_core::VERSION);
        assert_eq!(cmd.render_version(), version);

        // `--version` adds the core commit that the lockfile resolves.
        let lockfile: toml::Table = include_str!("../../../Cargo.lock").parse().unwrap();
        let source = lockfile["package"]
            .as_array()
            .unwrap()
            .iter()
            .find(|package| package["name"].as_str() == Some("openshell-server"))
            .expect("openshell-server is in Cargo.lock")["source"]
            .as_str()
            .unwrap();
        let pin = source
            .rsplit_once('#')
            .expect("a git source pins a commit")
            .1;
        assert_eq!(cmd.render_long_version(), format!("{version}core: {pin}\n"));
    }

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
