// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! In-process registration of the desktop compute drivers over tonic gRPC.

#[cfg(feature = "driver-docker")]
mod docker;
#[cfg(any(
    feature = "driver-docker",
    feature = "driver-podman",
    feature = "driver-vm"
))]
mod in_process;
#[cfg(feature = "driver-podman")]
mod podman;
#[cfg(feature = "driver-vm")]
mod vm;

use std::sync::Arc;

use openshell_container_runtime::shared_supervisor::SharedSupervisor;
use openshell_core::{Error, Result, SupervisorIpv6EgressConfig};
use openshell_server::{
    ComputeDriverBuildContext, ComputeDriverConfigContext, ComputeDriverInstance,
    ComputeDriverRegistry, DriverWatchStream, SharedComputeDriverConfigurationUpdates,
};

/// Install every compiled desktop driver into `registry`.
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
pub fn strip_gateway_owned_keys(table: &mut toml::map::Map<String, toml::Value>) {
    for key in ["allow_driver_config", "resource_admission", "driver_dir"] {
        table.remove(key);
    }
}

pub fn require_guest_tls_for_local_driver(
    context: &ComputeDriverBuildContext<'_>,
    driver_name: &str,
) -> Result<()> {
    if context.gateway_tls_enabled() && context.guest_tls_ca().is_none() {
        return Err(Error::config(format!(
            "gateway TLS requires guest_tls_ca in [openshell.gateway] when using the {driver_name} compute driver"
        )));
    }
    Ok(())
}

/// Whether this driver configuration will use the shared supervisor (used for
/// `ComputeDriverFactory::uses_shared_supervision` preflight).
#[cfg(all(target_os = "linux", feature = "supervisor"))]
pub fn shared_supervisor_eligible(
    context: &ComputeDriverConfigContext<'_>,
    requires_dedicated_supervisor: bool,
) -> bool {
    context.gateway_tls_enabled() && !requires_dedicated_supervisor
}

#[cfg(not(all(target_os = "linux", feature = "supervisor")))]
pub fn shared_supervisor_eligible(
    _context: &ComputeDriverConfigContext<'_>,
    _requires_dedicated_supervisor: bool,
) -> bool {
    false
}

/// Start the shared supervisor for this driver build when eligible.
///
/// Returns `Ok(None)` to keep a dedicated supervisor per sandbox when gateway
/// TLS is disabled (the supervisor token travels only over TLS), when the
/// driver configures features not yet supported by shared mode (upstream proxy,
/// additional CA bundles, provider SPIFFE sockets, or supervisor OTLP export),
/// or on non-Linux builds.
#[cfg(all(target_os = "linux", feature = "supervisor"))]
pub async fn start_shared_supervisor(
    context: &ComputeDriverBuildContext<'_>,
    requires_dedicated_supervisor: bool,
    ipv6_egress: SupervisorIpv6EgressConfig,
) -> Result<Option<Arc<dyn SharedSupervisor>>> {
    if !context.gateway_tls_enabled()
        || requires_dedicated_supervisor
        || context.network_trust_bundle().is_some()
        || context.otlp_config().is_some()
    {
        return Ok(None);
    }
    let address = context.gateway_bind_address();
    let host = if address.ip().is_unspecified() {
        "127.0.0.1".to_string()
    } else if address.is_ipv6() {
        format!("[{}]", address.ip())
    } else {
        address.ip().to_string()
    };
    let supervisor = crate::shared_supervisor::DesktopSharedSupervisor::start(
        context.shared_supervision(),
        crate::shared_supervisor::SharedSupervisorStartConfig {
            gateway_endpoint: format!("https://{host}:{}", address.port()),
            tls_ca: context.guest_tls_ca().map(std::path::Path::to_path_buf),
            log_level: context.gateway_log_level().to_string(),
            ipv6_egress,
        },
    )
    .await?;
    Ok(Some(Arc::new(supervisor)))
}

#[cfg(not(all(target_os = "linux", feature = "supervisor")))]
pub async fn start_shared_supervisor(
    _context: &ComputeDriverBuildContext<'_>,
    _requires_dedicated_supervisor: bool,
    _ipv6_egress: SupervisorIpv6EgressConfig,
) -> Result<Option<Arc<dyn SharedSupervisor>>> {
    Ok(None)
}

/// Register `driver` in the gateway process, which the pinned gateway
/// requires before it shares its supervisor coordinator with a driver.
pub fn in_process<D>(
    driver: Arc<D>,
    supports_configuration_updates: bool,
) -> (
    ComputeDriverInstance,
    Option<SharedComputeDriverConfigurationUpdates>,
)
where
    D: openshell_core::compute::ComputeDriver<WatchSandboxesStream = DriverWatchStream>
        + Send
        + Sync
        + 'static,
{
    let updates: Option<SharedComputeDriverConfigurationUpdates> = supports_configuration_updates
        .then(|| {
            let coerced: SharedComputeDriverConfigurationUpdates = driver.clone();
            coerced
        });
    (ComputeDriverInstance::InProcess(driver), updates)
}
