// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! `openshelld` — all-in-one `OpenShell` desktop daemon.
//!
//! Invoking `openshelld` starts the gateway with the compiled desktop compute
//! drivers (`podman`, `docker`, `vm`) linked in-process and auto-bootstraps
//! local mTLS + JWT PKI on a fresh machine.
//!
//! Internal process-isolation entrypoints handled before gateway startup:
//! - `_OPENSHELLD_INTERNAL_SHARED_SUPERVISOR`: runs the shared supervisor host
//!   configured over an inherited stdin pipe (no CLI subcommand).
//! - `argv[0]` basename `openshell-supervisor` or `--internal-supervisor`:
//!   runs the bundled dedicated supervisor (used by the VM driver).
//! - `--internal-run-vm` / `--internal-prepare-image`:
//!   runs the VM driver's internal launcher / image-preparation workers.

#[cfg(feature = "supervisor")]
use std::path::Path;

use miette::{IntoDiagnostic, Result};

fn main() -> Result<()> {
    #[cfg(all(unix, feature = "supervisor"))]
    if std::env::var_os(openshell_desktop::INTERNAL_SHARED_SUPERVISOR_ENV).is_some() {
        let code = openshell_desktop::supervisor::run_shared_from_stdin()?;
        std::process::exit(code);
    }

    let raw_args: Vec<String> = std::env::args().collect();

    #[cfg(feature = "supervisor")]
    if is_supervisor_argv0(raw_args.first().map(String::as_str)) {
        let code = openshell_desktop::supervisor::run(&raw_args)?;
        std::process::exit(code);
    }

    #[cfg(feature = "supervisor")]
    if raw_args.get(1).map(String::as_str) == Some(openshell_desktop::INTERNAL_SUPERVISOR_FLAG) {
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
