// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! In-process microVM compute driver factory for `openshelld`.

use openshell_core::proto::compute::v1::compute_driver_server::ComputeDriverServer;
use openshell_core::telemetry::TelemetryComputeDriver;
use openshell_core::{Error, Result};
use openshell_driver_vm::settings::{VmSettings, settings_with_environment};
<<<<<<< HEAD
use openshell_driver_vm::{VmDriver, VmDriverConfig, configured_kernel_image};
=======
use openshell_driver_vm::{
    VmDriver, VmDriverConfig, configured_runtime_dir, validate_runtime_dir,
    validate_sandbox_bin_path,
};
>>>>>>> 77b29c2 (feat(vm)!: require sandbox_bin_path)
use openshell_server::config_file::OtlpConfig;
use openshell_server::{
    ComputeDriverBuildContext, ComputeDriverConfigContext, ComputeDriverFactory,
    ComputeDriverInstance, ComputeDriverRegistration, ComputeDriverRegistry, DriverDetection,
    DriverDetectionContext,
};
use tonic::service::RoutesBuilder;

pub fn register(registry: &mut ComputeDriverRegistry) {
    let registration = ComputeDriverRegistration::new("vm", 400, None, VmFactory)
        .expect("first-party driver name is valid")
        .with_telemetry_category(TelemetryComputeDriver::anonymous_category("vm"))
        .with_table_detection(detect)
        .with_in_process_tracing(openshell_driver_vm::otel_tracing::TRACING);
    registry
        .install(registration)
        .expect("first-party driver names are unique");
}

fn parse_table(table: &toml::map::Map<String, toml::Value>) -> Result<VmSettings> {
    let mut table = table.clone();
    crate::drivers::strip_gateway_owned_keys(&mut table);
    let rendered = toml::to_string(&table)
        .map_err(|error| Error::config(format!("invalid vm driver table: {error}")))?;
    settings_with_environment(&rendered, &|name| std::env::var(name).ok())
        .map_err(|error| Error::config(error.to_string()))
}

fn detect(context: &DriverDetectionContext<'_>) -> DriverDetection {
    let settings = match parse_table(context.table) {
        Ok(settings) => settings,
        Err(error) => return DriverDetection::InvalidConfig(error.to_string()),
    };
    if let Err(reason) = validate_sandbox_bin_path(settings.sandbox_bin_path.as_deref()) {
        return DriverDetection::Unavailable(reason);
    }

    #[cfg(target_os = "linux")]
    if let Err(error) = std::fs::OpenOptions::new().read(true).open("/dev/kvm") {
        return DriverDetection::Unavailable(format!("KVM is not accessible at /dev/kvm: {error}"));
    }

    match configured_kernel_image() {
        Ok(_) => DriverDetection::Available(None),
        Err(reason) => DriverDetection::Unavailable(reason),
    }
}

fn gpu_settings_from_env() -> Result<(bool, u32, u8)> {
    let enabled = std::env::var("OPENSHELL_VM_GPU").is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        )
    });
    let mem_mib = match std::env::var("OPENSHELL_VM_GPU_MEM_MIB") {
        Ok(raw) => raw.parse::<u32>().map_err(|error| {
            Error::config(format!("invalid OPENSHELL_VM_GPU_MEM_MIB '{raw}': {error}"))
        })?,
        Err(_) => 8192,
    };
    let vcpus = match std::env::var("OPENSHELL_VM_GPU_VCPUS") {
        Ok(raw) => raw.parse::<u8>().map_err(|error| {
            Error::config(format!("invalid OPENSHELL_VM_GPU_VCPUS '{raw}': {error}"))
        })?,
        Err(_) => 4,
    };
    Ok((enabled, mem_mib, vcpus))
}

#[derive(Clone, Copy)]
struct VmFactory;

#[async_trait::async_trait]
impl ComputeDriverFactory for VmFactory {
    fn supports_config_preflight(&self) -> bool {
        true
    }

    async fn preflight_host_tools(
        &self,
        cancellation: tokio::sync::watch::Receiver<bool>,
    ) -> Result<Vec<String>> {
        openshell_core::e2fsprogs::preflight(cancellation)
            .await
            .map_err(Error::config)
    }

    fn supports_network_supervisor_trust(&self) -> bool {
        true
    }

    fn validate_config(&self, context: ComputeDriverConfigContext<'_>) -> Result<()> {
        self.admission_policy(context)?;
        let _ = parse_table(&context.driver_table()?)?;
        let _ = gpu_settings_from_env()?;
        Ok(())
    }

    async fn build(&self, context: ComputeDriverBuildContext<'_>) -> Result<ComputeDriverInstance> {
        crate::drivers::require_guest_tls_for_local_driver(&context, "vm")?;
        let admission = self.admission_policy(context.config_context())?;
        let settings = parse_table(&context.config_context().driver_table()?)?;
        let (gpu_enabled, gpu_mem_mib, gpu_vcpus) = gpu_settings_from_env()?;

        let tls_enabled = context.guest_tls_ca().is_some();
        let grpc_endpoint = if settings.grpc_endpoint.trim().is_empty() {
            let scheme = if tls_enabled { "https" } else { "http" };
            format!("{scheme}://127.0.0.1:{}", context.gateway_port())
        } else {
            settings.grpc_endpoint
        };
        if openshell_driver_sdk::endpoint_uses_tls(&grpc_endpoint) && !tls_enabled {
            return Err(Error::config(
                "grpc_endpoint uses https:// but the gateway supplied no CA path",
            ));
        }

        let current_exe = std::env::current_exe()
            .map_err(|error| Error::execution(format!("resolve openshelld path: {error}")))?;
        let trust = context.network_trust_bundle();
        let config = VmDriverConfig {
            allow_driver_config: admission.allow_driver_config,
            resource_admission: admission.resource_admission,
            grpc_endpoint,
            supervisor_otlp: context
                .otlp_config()
                .map(OtlpConfig::supervisor_otlp)
                .unwrap_or_default(),
            supervisor_gateway_name: Some(context.gateway_name().to_string()),
            state_dir: settings.state_dir,
            launcher_bin: Some(current_exe.clone()),
            default_image: settings.default_image,
            bootstrap_image: settings.bootstrap_image,
            sandbox_bin_path: settings.sandbox_bin_path,
            bootstrap_extraction_max_bytes: settings.bootstrap_extraction_max_bytes,
            log_level: context.gateway_log_level().to_string(),
            krun_log_level: settings.krun_log_level,
            vcpus: settings.vcpus,
            mem_mib: settings.mem_mib,
            overlay_disk_mib: settings.overlay_disk_mib,
            guest_tls_ca: context.guest_tls_ca().map(std::path::Path::to_path_buf),
            guest_tls_cert: None,
            guest_tls_key: None,
            additional_ca_bundle: trust.map(|bundle| bundle.artifact_path().to_path_buf()),
            additional_ca_digest: trust.map(|bundle| bundle.digest().to_string()),
            additional_ca_certificate_count: trust
                .map(openshell_core::NetworkSupervisorTrustBundle::certificate_count),
            additional_ca_snapshot: None,
            upstream_proxy: settings.upstream_proxy,
            proxy_ca_bundle: settings.proxy_ca_bundle,
            ipv6_egress: settings.ipv6_egress,
            provider_spiffe_workload_api_tcp_endpoint: settings
                .provider_spiffe_workload_api_tcp_endpoint,
            provider_spiffe_allow_guest_tcp: settings.provider_spiffe_allow_guest_tcp,
            gpu_enabled,
            gpu_mem_mib,
            gpu_vcpus,
            sandbox_uid: settings.sandbox_uid,
            sandbox_gid: settings.sandbox_gid,
            rootfs_tar_staging_dir: settings.rootfs_tar_staging_dir,
            rootfs_tar_max_bytes: settings.rootfs_tar_max_bytes,
            enable_bind_mounts: settings.enable_bind_mounts,
        };

        #[cfg(all(target_os = "linux", feature = "supervisor"))]
        let (shared_socket_path, shared_guard): (
            Option<std::path::PathBuf>,
            Option<Box<dyn std::any::Any + Send + Sync>>,
        ) = if context.gateway_tls_enabled() && context.gateway_launch_signing_enabled() {
            let shared_host =
                crate::drivers::start_shared_supervisor(&context, config.guest_tls_ca.as_deref())
                    .await?;
            let socket_path = shared_host.socket_path().to_path_buf();
            (Some(socket_path), Some(Box::new(shared_host)))
        } else {
            (None, None)
        };
        #[cfg(not(all(target_os = "linux", feature = "supervisor")))]
        let (shared_socket_path, shared_guard): (
            Option<std::path::PathBuf>,
            Option<Box<dyn std::any::Any + Send + Sync>>,
        ) = (None, None);

        let driver = VmDriver::new(config).await.map_err(Error::execution)?;
        #[cfg(feature = "supervisor")]
        let driver = driver.with_host_supervisor_command(
            current_exe,
            vec![crate::INTERNAL_SUPERVISOR_FLAG.to_string()],
        );
        let driver = if let Some(socket_path) = shared_socket_path {
            driver.with_shared_supervisor_socket_path(socket_path)
        } else {
            driver
        };
        let mut routes = RoutesBuilder::default();
        routes.add_service(ComputeDriverServer::new(driver));
        crate::drivers::serve_in_process_grpc_with_guard("vm", routes.routes(), shared_guard).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_driver_is_unavailable_when_the_sandbox_binary_is_unusable() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("openshell-sandbox");
        std::fs::write(&script, b"#!/bin/sh\n").unwrap();
        let mut table = toml::map::Map::new();
        table.insert(
            "sandbox_bin_path".to_string(),
            script.to_str().unwrap().into(),
        );

        let detection = detect(&DriverDetectionContext {
            table: &table,
            driver_dir: None,
            gateway_log_level: "info",
        });

        let DriverDetection::Unavailable(reason) = detection else {
            panic!("a non-ELF sandbox binary must make the driver unavailable");
        };
        assert!(reason.contains("sandbox_bin_path"), "{reason}");
        assert!(reason.contains("not a Linux ELF executable"), "{reason}");
    }
}
