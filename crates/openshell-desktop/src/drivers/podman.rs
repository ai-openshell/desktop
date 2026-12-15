// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! In-process Podman compute driver factory for `openshelld`.

use std::sync::Arc;

use openshell_core::telemetry::TelemetryComputeDriver;
use openshell_core::{Error, Result};
use openshell_driver_podman::config::settings_from_table;
use openshell_driver_podman::driver::detect_socket;
use openshell_driver_podman::{ComputeDriverService, PodmanComputeConfig, PodmanComputeDriver};
use openshell_server::config_file::OtlpConfig;
use openshell_server::{
    ComputeDriverBuildContext, ComputeDriverConfigContext, ComputeDriverFactory,
    ComputeDriverInstance, ComputeDriverRegistration, ComputeDriverRegistry, DriverDetection,
    DriverDetectionContext,
};

pub fn register(registry: &mut ComputeDriverRegistry) {
    let registration = ComputeDriverRegistration::new("podman", 200, None, PodmanFactory)
        .expect("first-party driver name is valid")
        .with_telemetry_category(TelemetryComputeDriver::anonymous_category("podman"))
        .with_table_detection(detect)
        .with_in_process_tracing(openshell_driver_podman::otel_tracing::TRACING);
    registry
        .install(registration)
        .expect("first-party driver names are unique");
}

fn parse_table(table: &toml::map::Map<String, toml::Value>) -> Result<PodmanComputeConfig> {
    let mut table = table.clone();
    crate::drivers::strip_gateway_owned_keys(&mut table);
    if table.remove("gateway_port").is_some() {
        tracing::warn!(
            "[openshell.drivers.podman].gateway_port is ignored: the gateway supplies its listening port; remove it"
        );
    }
    let rendered = toml::to_string(&table)
        .map_err(|error| Error::config(format!("invalid podman driver table: {error}")))?;
    settings_from_table(&rendered).map_err(Error::config)
}

fn detect(context: &DriverDetectionContext<'_>) -> DriverDetection {
    let config = match parse_table(context.table) {
        Ok(config) => config,
        Err(error) => return DriverDetection::InvalidConfig(error.to_string()),
    };
    if let Err(reason) = config
        .required_sandbox_bin_path()
        .and_then(openshell_core::driver_utils::validate_linux_elf_binary)
    {
        return DriverDetection::Unavailable(reason);
    }
    let responsive = config.socket_path.map_or_else(detect_socket, |socket| {
        openshell_core::local_api_socket::first_responsive_socket(&[socket], |response| {
            openshell_core::local_api_socket::http_response_is_success(response)
                && openshell_core::local_api_socket::contains_ascii(
                    response,
                    b"Libpod-Api-Version:",
                )
        })
    });
    if responsive.is_some() {
        DriverDetection::Available(None)
    } else {
        DriverDetection::Unavailable(
            "no responsive Podman API socket found; configure socket_path".to_string(),
        )
    }
}

#[derive(Clone, Copy)]
struct PodmanFactory;

#[async_trait::async_trait]
impl ComputeDriverFactory for PodmanFactory {
    fn supports_config_preflight(&self) -> bool {
        true
    }

    fn supports_network_supervisor_trust(&self) -> bool {
        true
    }

    fn validate_config(&self, context: ComputeDriverConfigContext<'_>) -> Result<()> {
        self.admission_policy(context)?;
        let _ = parse_table(&context.driver_table()?)?;
        Ok(())
    }

    async fn build(&self, context: ComputeDriverBuildContext<'_>) -> Result<ComputeDriverInstance> {
        crate::drivers::require_guest_tls_for_local_driver(&context, "podman")?;
        let admission = self.admission_policy(context.config_context())?;
        let mut config = parse_table(&context.config_context().driver_table()?)?;

        config.gateway_port = context.gateway_port();
        config.guest_tls_ca = context.guest_tls_ca().map(std::path::Path::to_path_buf);
        if openshell_driver_sdk::endpoint_uses_tls(&config.grpc_endpoint)
            && config.guest_tls_ca.is_none()
        {
            return Err(Error::config(
                "grpc_endpoint uses https:// but the gateway supplied no CA path",
            ));
        }
        config.allow_driver_config = admission.allow_driver_config;
        config.resource_admission = admission.resource_admission;
        config.supervisor_otlp = context
            .otlp_config()
            .map(OtlpConfig::supervisor_otlp)
            .unwrap_or_default();
        config.supervisor_gateway_name = Some(context.gateway_name().to_string());

        let driver = PodmanComputeDriver::new(config, context.network_trust_bundle().cloned())
            .await
            .map_err(|error| Error::execution(error.to_string()))?;
        let service = Arc::new(ComputeDriverService::new_in_process(driver));
        Ok(ComputeDriverInstance::InProcess(service))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inherited_settings_cannot_select_a_socket_or_change_image_defaults() {
        temp_env::with_vars(
            [
                ("OPENSHELL_PODMAN_SOCKET", Some("/inherited.sock")),
                ("OPENSHELL_SANDBOX_BIN_PATH", Some("/inherited-bin")),
                ("OPENSHELL_SUPERVISOR_IMAGE", Some("inherited-supervisor")),
            ],
            || {
                let mut table = toml::Table::new();
                let defaults = parse_table(&table).unwrap();
                assert!(defaults.socket_path.is_none());
                assert!(defaults.sandbox_bin_path.is_none());
                assert_ne!(defaults.supervisor_image, "inherited-supervisor");

                table.insert("socket_path".into(), "/configured.sock".into());
                table.insert("sandbox_bin_path".into(), "/configured-bin".into());
                let config = parse_table(&table).unwrap();
                assert_eq!(
                    config.sandbox_bin_path.unwrap(),
                    std::path::Path::new("/configured-bin")
                );
                assert_eq!(
                    config.socket_path.unwrap(),
                    std::path::Path::new("/configured.sock")
                );
            },
        );
    }
}
