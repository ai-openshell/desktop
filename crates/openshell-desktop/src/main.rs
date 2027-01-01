// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! `openshelld` — all-in-one `OpenShell` desktop daemon.
//!
//! Invoking `openshelld` starts the gateway with the compiled desktop compute
//! drivers (`podman`, `docker`, `vm`) linked in-process and auto-bootstraps
//! local mTLS + JWT PKI on a fresh machine.
//!
//! Multicall entrypoints handled before gateway startup:
//! - `argv[0]` basename `openshell-supervisor` or `openshelld supervisor ...`:
//!   runs the bundled supervisor.
//! - `--internal-run-vm` / `--internal-prepare-image`:
//!   runs the VM driver's internal launcher / image-preparation workers.

#[cfg(feature = "supervisor")]
use std::path::Path;

use miette::{IntoDiagnostic, Result};

fn main() -> Result<()> {
    let raw_args: Vec<String> = std::env::args().collect();

    #[cfg(all(target_os = "linux", feature = "supervisor"))]
    if std::env::var_os(openshell_desktop::shared_supervisor::CHILD_ENV).is_some() {
        return openshell_desktop::shared_supervisor::run_shared_from_stdin();
    }

    #[cfg(feature = "supervisor")]
    if is_supervisor_argv0(raw_args.first().map(String::as_str)) {
        let code = openshell_desktop::supervisor::run(&raw_args)?;
        std::process::exit(code);
    }

    #[cfg(feature = "supervisor")]
    if raw_args.get(1).map(String::as_str) == Some(openshell_desktop::SUPERVISOR_SUBCOMMAND) {
        let code = openshell_desktop::supervisor::run(&raw_args[1..])?;
        std::process::exit(code);
    }

    #[cfg(feature = "driver-vm")]
    if openshell_driver_vm::internal_worker::is_run_vm_invocation(&raw_args) {
        // Run before creating any Tokio threads so libkrun's `fork(2)` stays
        // strictly single-threaded.
        openshell_driver_vm::internal_worker::run_vm_from_args(&raw_args)
            .map_err(|error| miette::miette!("{error}"))?;
        return Ok(());
    }

    #[cfg(feature = "driver-vm")]
    if openshell_driver_vm::internal_worker::is_prepare_image_invocation(&raw_args) {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .into_diagnostic()?;
        return runtime.block_on(async move {
            openshell_driver_vm::internal_worker::run_prepare_image_from_args(&raw_args)
                .await
                .map_err(|error| miette::miette!("{error}"))
        });
    }

    openshell_desktop::bootstrap::ensure_local_pki_if_needed(&raw_args)?;

    // Let clap print help, version and errors as openshelld before the gateway
    // parses valid arguments again under its own name.
    openshell_desktop::command().get_matches();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .into_diagnostic()?;
    runtime.block_on(openshell_server::cli::run_cli_with_compute_drivers(
        openshell_desktop::install_desktop_compute_drivers(),
    ))
}

#[cfg(feature = "supervisor")]
fn is_supervisor_argv0(argv0: Option<&str>) -> bool {
    let Some(argv0) = argv0 else {
        return false;
    };
    Path::new(argv0)
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        == Some("openshell-supervisor")
}
