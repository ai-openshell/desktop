// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! In-process Podman compute driver factory for `openshelld`.

use openshell_core::proto::compute::v1::compute_driver_server::ComputeDriverServer;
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
use tonic::service::Routes;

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
    let mut config = settings_from_table(&rendered).map_err(Error::config)?;
    if let Ok(path) = std::env::var("OPENSHELL_PODMAN_SOCKET")
        && !path.trim().is_empty()
    {
        config.socket_path = Some(path.into());
    }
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
            "no responsive Podman API socket found; set OPENSHELL_PODMAN_SOCKET or configure socket_path"
                .to_string(),
        )
    }
}

fn requires_dedicated_supervisor(config: &PodmanComputeConfig) -> bool {
    config.https_proxy.is_some()
        || config.proxy_ca_bundle.is_some()
        || config.additional_ca_bundle.is_some()
        || config.provider_spiffe_workload_api_socket.is_some()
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

    fn uses_shared_supervision(&self, context: ComputeDriverConfigContext<'_>) -> Result<bool> {
        let config = parse_table(&context.driver_table()?)?;
        Ok(crate::drivers::shared_supervisor_eligible(
            &context,
            requires_dedicated_supervisor(&config),
        ))
    }

    fn validate_config(&self, context: ComputeDriverConfigContext<'_>) -> Result<()> {
        self.admission_policy(context)?;
        let _ = parse_table(&context.driver_table()?)?;
        Ok(())
    }

    async fn build(&self, context: ComputeDriverBuildContext<'_>) -> Result<ComputeDriverInstance> {
        let config = parse_table(&context.config_context().driver_table()?)?;
        let driver = self.build_driver(&context, config, None).await?;
        Ok(serve_grpc(driver))
    }

    async fn build_with_configuration_updates(
        &self,
        context: ComputeDriverBuildContext<'_>,
    ) -> Result<(
        ComputeDriverInstance,
        Option<openshell_server::SharedComputeDriverConfigurationUpdates>,
    )> {
        let config = parse_table(&context.config_context().driver_table()?)?;
        let shared = crate::drivers::start_shared_supervisor(
            &context,
            requires_dedicated_supervisor(&config),
            config.ipv6_egress_config(),
        )
        .await?;
        let use_in_process = shared.is_some();
        let driver = self.build_driver(&context, config, shared).await?;
        Ok(crate::drivers::finish_driver_instance(
            driver,
            use_in_process,
            false,
            ComputeDriverService::new,
            serve_grpc,
        ))
    }
}

fn serve_grpc(driver: PodmanComputeDriver) -> ComputeDriverInstance {
    let routes = Routes::new(ComputeDriverServer::new(ComputeDriverService::new(driver)));
    super::in_process::serve_in_process_grpc("podman", routes, || {})
}

impl PodmanFactory {
    async fn build_driver(
        &self,
        context: &ComputeDriverBuildContext<'_>,
        mut config: PodmanComputeConfig,
        shared_supervisor: Option<
            std::sync::Arc<dyn openshell_container_runtime::shared_supervisor::SharedSupervisor>,
        >,
    ) -> Result<PodmanComputeDriver> {
        crate::drivers::require_guest_tls_for_local_driver(context, "podman")?;
        let admission = self.admission_policy(context.config_context())?;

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
        if let Ok(image) = std::env::var(openshell_core::config::SANDBOX_RUNTIME_IMAGE_ENV)
            && !image.trim().is_empty()
        {
            config.sandbox_runtime_image = image;
        }
        if let Ok(image) = std::env::var(openshell_core::config::SUPERVISOR_IMAGE_ENV)
            && !image.trim().is_empty()
        {
            config.supervisor_image = image;
        }
        config.supervisor_otlp = context
            .otlp_config()
            .map(OtlpConfig::supervisor_otlp)
            .unwrap_or_default();
        config.supervisor_gateway_name = Some(context.gateway_name().to_string());
        config.shared_supervisor = shared_supervisor;

        PodmanComputeDriver::new(config, context.network_trust_bundle().cloned())
            .await
            .map_err(|error| Error::execution(error.to_string()))
    }
}
