// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! `openshelld`: the `OpenShell` gateway for a desktop.
//!
//! It is the standard gateway with a zero-config local PKI. The Docker, Podman and VM compute
//! drivers run as the gateway-launched `openshell-driver-*` binaries installed next to it.

#[tokio::main]
async fn main() -> miette::Result<()> {
    let raw_args: Vec<String> = std::env::args().collect();
    // The gateway's CLI would report itself as `openshell-gateway`.
    if matches!(
        raw_args.get(1).map(String::as_str),
        Some("--version" | "-V")
    ) {
        println!("{}", openshell_desktop::version_string());
        return Ok(());
    }
    openshell_desktop::bootstrap::ensure_local_pki_if_needed(&raw_args)?;
    openshell_server::cli::run_cli_with_compute_drivers(
        openshell_gateway::install_default_compute_drivers(),
    )
    .await
}
