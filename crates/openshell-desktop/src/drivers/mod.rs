// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! In-process registration of the desktop compute drivers over tonic gRPC.

#[cfg(feature = "driver-docker")]
mod docker;
#[allow(dead_code)]
mod in_process;
#[cfg(feature = "driver-podman")]
mod podman;
#[cfg(feature = "driver-vm")]
mod vm;

#[allow(unused_imports)]
pub use in_process::{serve_in_process_grpc, serve_in_process_grpc_with_cleanup};

use openshell_server::ComputeDriverRegistry;

/// Install every compiled desktop driver into `registry`.
#[allow(unused_variables, clippy::needless_pass_by_ref_mut)]
pub fn install(registry: &mut ComputeDriverRegistry) {
    #[cfg(feature = "driver-podman")]
    podman::register(registry);
    #[cfg(feature = "driver-docker")]
    docker::register(registry);
    #[cfg(feature = "driver-vm")]
    vm::register(registry);
}

/// Strip gateway-owned keys from a driver's TOML table before passing it to the
/// driver's own strict table parser.
#[allow(dead_code)]
pub fn strip_gateway_owned_keys(table: &mut toml::map::Map<String, toml::Value>) {
    for key in ["allow_driver_config", "resource_admission", "driver_dir"] {
        table.remove(key);
    }
}

#[allow(dead_code)]
pub fn require_guest_tls_for_local_driver(
    context: &openshell_server::ComputeDriverBuildContext<'_>,
    driver_name: &str,
) -> openshell_core::Result<()> {
    if context.gateway_tls_enabled() && context.guest_tls_ca().is_none() {
        return Err(openshell_core::Error::config(format!(
            "gateway TLS requires guest_tls_ca in [openshell.gateway] when using the {driver_name} compute driver"
        )));
    }
    Ok(())
}
