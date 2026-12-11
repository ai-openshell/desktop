// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! In-process Docker compute driver factory for `openshelld`.

use openshell_core::proto::compute::v1::compute_driver_configuration_updates_server::ComputeDriverConfigurationUpdatesServer;
use openshell_core::proto::compute::v1::compute_driver_server::ComputeDriverServer;
use openshell_core::telemetry::TelemetryComputeDriver;
use openshell_core::{Error, Result};
use openshell_driver_docker::launch::settings_from_table;
use openshell_driver_docker::{
    ComputeDriverService, DockerComputeConfig, DockerComputeDriver, detect_socket,
};
use openshell_server::config_file::OtlpConfig;
use openshell_server::{
    ComputeDriverBuildContext, ComputeDriverConfigContext, ComputeDriverFactory,
    ComputeDriverInstance, ComputeDriverRegistration, ComputeDriverRegistry, DriverDetection,
    DriverDetectionContext,
};
use tonic::service::RoutesBuilder;

pub fn register(registry: &mut ComputeDriverRegistry) {
    let registration = ComputeDriverRegistration::new("docker", 300, None, DockerFactory)
        .expect("first-party driver name is valid")
        .with_telemetry_category(TelemetryComputeDriver::anonymous_category("docker"))
        .with_table_detection(detect)
        .with_in_process_tracing(openshell_driver_docker::otel_tracing::TRACING);
    registry
        .install(registration)
        .expect("first-party driver names are unique");
}

fn parse_table(table: &toml::map::Map<String, toml::Value>) -> Result<DockerComputeConfig> {
    let mut table = table.clone();
    crate::drivers::strip_gateway_owned_keys(&mut table);
    let rendered = toml::to_string(&table)
        .map_err(|error| Error::config(format!("invalid docker driver table: {error}")))?;
    let mut config = settings_from_table(&rendered).map_err(Error::config)?;
    config.override_sandbox_bin_path(
        std::env::var_os("OPENSHELL_SANDBOX_BIN_PATH").map(std::path::PathBuf::from),
    );
    Ok(config)
}

fn detect(context: &DriverDetectionContext<'_>) -> DriverDetection {
    let config = match parse_table(context.table) {
        Ok(config) => config,
        Err(error) => return DriverDetection::InvalidConfig(error.to_string()),
    };
    let responsive = config.socket_path.map_or_else(detect_socket, |socket| {
        openshell_core::local_api_socket::first_responsive_socket(&[socket], |response| {
            openshell_core::local_api_socket::http_response_is_success(response)
                && openshell_core::local_api_socket::contains_ascii(response, b"Api-Version:")
                && !openshell_core::local_api_socket::contains_ascii(
                    response,
                    b"Libpod-Api-Version:",
                )
        })
    });
    if responsive.is_some() {
        DriverDetection::Available(None)
    } else {
        DriverDetection::Unavailable(
            "no responsive Docker API socket found; set DOCKER_HOST or configure socket_path"
                .to_string(),
        )
    }
}

#[derive(Clone, Copy)]
struct DockerFactory;

#[async_trait::async_trait]
impl ComputeDriverFactory for DockerFactory {
    fn supports_config_preflight(&self) -> bool {
        true
    }

    fn supports_network_supervisor_trust(&self) -> bool {
        true
    }

    fn validate_config(&self, context: ComputeDriverConfigContext<'_>) -> Result<()> {
        self.admission_policy(context)?;
        if context.gateway_bind_address().port() == 0 {
            return Err(Error::config(
                "docker compute driver requires a fixed non-zero gateway bind port",
            ));
        }
        let _ = parse_table(&context.driver_table()?)?;
        Ok(())
    }

    async fn build(&self, context: ComputeDriverBuildContext<'_>) -> Result<ComputeDriverInstance> {
        crate::drivers::require_guest_tls_for_local_driver(&context, "docker")?;
        let admission = self.admission_policy(context.config_context())?;
        let mut config = parse_table(&context.config_context().driver_table()?)?;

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
        if let Ok(image) = std::env::var(openshell_core::config::SANDBOX_RUNTIME_IMAGE_ENV)
            && !image.trim().is_empty()
        {
            config.sandbox_runtime_image = Some(image);
        }
        if let Ok(image) = std::env::var(openshell_core::config::SUPERVISOR_IMAGE_ENV)
            && !image.trim().is_empty()
        {
            config.supervisor_image = Some(image);
        }
        config.supervisor_otlp = context
            .otlp_config()
            .map(OtlpConfig::supervisor_otlp)
            .unwrap_or_default();
        config.supervisor_gateway_name = Some(context.gateway_name().to_string());

        #[cfg(all(target_os = "linux", feature = "supervisor"))]
        let shared_guard: Option<Box<dyn std::any::Any + Send + Sync>> = if context
            .gateway_tls_enabled()
            && context.gateway_launch_signing_enabled()
        {
            let shared_host =
                crate::drivers::start_shared_supervisor(&context, config.guest_tls_ca.as_deref())
                    .await?;
            config.shared_supervisor_socket_dir = Some(shared_host.socket_dir().to_path_buf());
            Some(Box::new(shared_host))
        } else {
            None
        };
        #[cfg(not(all(target_os = "linux", feature = "supervisor")))]
        let shared_guard: Option<Box<dyn std::any::Any + Send + Sync>> = None;

        let driver = DockerComputeDriver::new(
            context.gateway_bind_address(),
            context.gateway_log_level(),
            &config,
            context.network_trust_bundle().cloned(),
        )
        .await?;
        let service = ComputeDriverService::new(driver);
        let mut routes = RoutesBuilder::default();
        routes.add_service(ComputeDriverServer::new(service.clone()));
        routes.add_service(ComputeDriverConfigurationUpdatesServer::new(service));
        crate::drivers::serve_in_process_grpc_with_guard("docker", routes.routes(), shared_guard)
            .await
    }
}
