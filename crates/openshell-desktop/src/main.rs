// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! `openshelld`: the `OpenShell` gateway for a desktop.
//!
//! It is the standard gateway with a zero-config local PKI. It is also the Docker, Podman and VM
//! compute drivers: installed under a driver's file name (`openshell-driver-docker` and so on,
//! as links to this file) it serves that driver, which is how the gateway's launcher starts it.
//! See [`openshell_desktop::multicall`].

use miette::IntoDiagnostic as _;

fn main() -> miette::Result<()> {
    let raw_args: Vec<String> = std::env::args().collect();
    // The VM driver's workers start on a bare process, before any runtime.
    if let Some(code) = openshell_desktop::multicall::run_worker(&raw_args) {
        std::process::exit(code);
    }
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .into_diagnostic()?
        .block_on(run(raw_args))
}

async fn run(raw_args: Vec<String>) -> miette::Result<()> {
    if let Some(code) = openshell_desktop::multicall::run_driver(&raw_args).await {
        std::process::exit(code);
    }
    // The gateway's CLI would report itself as `openshell-gateway`.
    if matches!(
        raw_args.get(1).map(String::as_str),
        Some("--version" | "-V")
    ) {
        println!("{}", openshell_desktop::version_string());
        return Ok(());
    }
    // The gateway launches the drivers as `<this file> driver <name>`, so one file carries them.
    if let Ok(executable) = std::env::current_exe() {
        openshell_gateway::set_multicall_executable(executable);
    }
    openshell_desktop::bootstrap::ensure_local_pki_if_needed(&raw_args)?;
    openshell_server::cli::run_cli_with_compute_drivers(
        openshell_gateway::install_default_compute_drivers(),
    )
    .await
}
