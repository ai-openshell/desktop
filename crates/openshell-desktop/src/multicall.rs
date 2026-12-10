// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! `openshelld` as a multicall binary: the compute drivers are commands of the one file.
//!
//! The gateway starts a compute driver by resolving the file `openshell-driver-<name>` and
//! running it with `serve` or `preflight`. Installing `openshelld` under those names, as links,
//! makes the gateway launch `openshelld` itself, which serves the driver it was called as. A
//! driver keeps its own process and gRPC boundary; only the file is shared.
//!
//! The name is taken from `argv[0]`, which the launcher sets to the path it resolved, so the link
//! name is visible even when the link is a symlink. The VM driver's workers are different: the
//! driver re-executes `current_exe()`, which the operating system may resolve to `openshelld`
//! itself, so they are recognised by their first flag instead of by name.

use std::path::Path;

/// A compute driver that `openshelld` can serve.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Driver {
    Docker,
    Podman,
    Vm,
}

impl Driver {
    /// The file name the gateway looks for.
    #[must_use]
    pub const fn binary_name(self) -> &'static str {
        match self {
            Self::Docker => "openshell-driver-docker",
            Self::Podman => "openshell-driver-podman",
            Self::Vm => "openshell-driver-vm",
        }
    }

    /// The driver whose short name is `name` (`docker`, `podman` or `vm`).
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        [Self::Docker, Self::Podman, Self::Vm]
            .into_iter()
            .find(|driver| driver.binary_name().strip_prefix("openshell-driver-") == Some(name))
    }

    /// The driver `argv[0]` names, if it names one.
    #[must_use]
    pub fn from_arg0(arg0: &str) -> Option<Self> {
        let name = Path::new(arg0).file_name()?.to_str()?;
        [Self::Docker, Self::Podman, Self::Vm]
            .into_iter()
            .find(|driver| driver.binary_name() == name)
    }
}

/// Serve the driver `args[0]` names and return the process exit code, or `None` when `openshelld`
/// was not called by a driver's name and should run as the gateway.
///
/// `args` is the whole command line. A driver file takes the commands the gateway sends it,
/// `serve` and `preflight`, and `--version`; anything else is a usage error rather than a fall
/// through to the gateway.
pub async fn run_driver(args: &[String]) -> Option<i32> {
    // `openshelld driver <name> <command>` is the same as running the file `openshell-driver-<name>`
    // with `<command>`: the form a launcher uses when it can run a program with arguments.
    let renamed;
    let args = if args.get(1).map(String::as_str) == Some("driver") {
        let driver = Driver::from_name(args.get(2)?)?;
        renamed = std::iter::once(driver.binary_name().to_string())
            .chain(args.iter().skip(3).cloned())
            .collect::<Vec<_>>();
        &renamed[..]
    } else {
        args
    };
    let driver = Driver::from_arg0(args.first()?)?;
    if matches!(args.get(1).map(String::as_str), Some("--version" | "-V")) {
        println!("{}", crate::version_string());
        return Some(0);
    }
    let served = match driver {
        #[cfg(feature = "docker")]
        Driver::Docker => openshell_driver_docker::serve::dispatch(args).await,
        #[cfg(feature = "podman")]
        Driver::Podman => openshell_driver_podman::serve::dispatch(args).await,
        #[cfg(feature = "vm")]
        Driver::Vm => openshell_driver_vm::serve::dispatch(args).await,
        #[allow(unreachable_patterns)]
        _ => {
            eprintln!(
                "openshelld was built without the {} driver",
                driver.binary_name()
            );
            return Some(1);
        }
    };
    Some(served.unwrap_or_else(|| {
        eprintln!(
            "usage: {} (serve | preflight | --version)",
            driver.binary_name()
        );
        2
    }))
}

/// Run one of the VM driver's workers when `args` asks for one and return the process exit code.
///
/// It is synchronous and must run before any runtime exists.
#[must_use]
pub fn run_worker(args: &[String]) -> Option<i32> {
    #[cfg(feature = "vm")]
    {
        openshell_driver_vm::worker::dispatch(args)
    }
    #[cfg(not(feature = "vm"))]
    {
        let _ = args;
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_driver_is_named_by_the_file_name_in_arg0() {
        for (arg0, driver) in [
            ("openshell-driver-docker", Driver::Docker),
            (
                "/usr/libexec/openshell/openshell-driver-podman",
                Driver::Podman,
            ),
            ("./openshell-driver-vm", Driver::Vm),
        ] {
            assert_eq!(Driver::from_arg0(arg0), Some(driver), "{arg0}");
        }
    }

    #[test]
    fn other_names_run_the_gateway() {
        for arg0 in [
            "openshelld",
            "/usr/bin/openshelld",
            "openshell-driver-other",
            "openshell-driver-docker.exe",
            "",
        ] {
            assert_eq!(Driver::from_arg0(arg0), None, "{arg0}");
        }
    }

    #[test]
    fn a_driver_has_a_short_name() {
        assert_eq!(Driver::from_name("docker"), Some(Driver::Docker));
        assert_eq!(Driver::from_name("vm"), Some(Driver::Vm));
        assert_eq!(Driver::from_name("openshell-driver-docker"), None);
        assert_eq!(Driver::from_name("kubernetes"), None);
    }

    #[test]
    fn binary_names_are_the_ones_the_gateway_resolves() {
        for driver in [Driver::Docker, Driver::Podman, Driver::Vm] {
            assert_eq!(Driver::from_arg0(driver.binary_name()), Some(driver));
        }
    }

    #[tokio::test]
    async fn the_gateway_is_not_a_driver() {
        assert_eq!(
            run_driver(&["openshelld".into(), "serve".into()]).await,
            None
        );
    }

    #[tokio::test]
    async fn a_driver_rejects_commands_it_is_not_given() {
        let args = ["openshell-driver-docker".to_string(), "--bogus".to_string()];
        assert_eq!(run_driver(&args).await, Some(2));
    }

    #[tokio::test]
    async fn the_driver_command_is_the_same_as_the_driver_name() {
        let args = ["openshelld", "driver", "docker", "--bogus"].map(String::from);
        assert_eq!(run_driver(&args).await, Some(2));
        let args = ["openshelld", "driver", "kubernetes", "serve"].map(String::from);
        assert_eq!(run_driver(&args).await, None);
    }

    #[test]
    fn only_the_worker_flags_start_a_worker() {
        assert_eq!(run_worker(&["openshelld".into()]), None);
        assert_eq!(run_worker(&["openshelld".into(), "serve".into()]), None);
    }
}
