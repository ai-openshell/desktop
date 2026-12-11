// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! In-process registration of the desktop compute drivers over tonic gRPC.

#[cfg(feature = "driver-docker")]
mod docker;
#[cfg(feature = "driver-podman")]
mod podman;
#[cfg(feature = "driver-vm")]
mod vm;

use std::pin::Pin;
use std::task::{Context, Poll};

use hyper_util::rt::TokioIo;
use openshell_core::{Error, Result};
use openshell_server::{
    AcquiredRemoteDriverEndpoint, ComputeDriverBuildContext, ComputeDriverInstance,
    ComputeDriverRegistry,
};
use tokio::io::{AsyncRead, AsyncWrite, DuplexStream, ReadBuf};
use tokio_stream::wrappers::UnboundedReceiverStream;
use tonic::service::Routes;
use tonic::transport::server::Connected;
use tonic::transport::{Endpoint, Server, Uri};

/// Buffer size for each in-memory duplex connection between the gateway and a
/// compiled-in compute driver.
const IN_PROCESS_DUPLEX_BUFFER_BYTES: usize = 64 * 1024;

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

/// Serve `routes` on an in-memory `tokio::io::duplex` transport and return a
/// `ComputeDriverInstance` wired to it over the public protobuf gRPC contract.
pub async fn serve_in_process_grpc(
    driver_name: &'static str,
    routes: Routes,
) -> Result<ComputeDriverInstance> {
    serve_in_process_grpc_with_guard(driver_name, routes, None).await
}

/// Like [`serve_in_process_grpc`], holding `guard` alive for the lifetime of
/// the in-process gRPC server task.
pub async fn serve_in_process_grpc_with_guard(
    driver_name: &'static str,
    routes: Routes,
    guard: Option<Box<dyn std::any::Any + Send + Sync>>,
) -> Result<ComputeDriverInstance> {
    let channel = connect_in_process_grpc(driver_name, routes, guard).await?;
    Ok(ComputeDriverInstance::ManagedRemote(
        AcquiredRemoteDriverEndpoint::unmanaged(driver_name, channel),
    ))
}

#[cfg(all(target_os = "linux", feature = "supervisor"))]
pub async fn start_shared_supervisor(
    context: &ComputeDriverBuildContext<'_>,
    tls_ca_path: Option<&std::path::Path>,
) -> Result<crate::shared_supervisor::DesktopSharedSupervisor> {
    let addr = context.gateway_bind_address();
    let scheme = if context.gateway_tls_enabled() {
        "https"
    } else {
        "http"
    };
    let host = if addr.ip().is_unspecified() {
        "127.0.0.1".to_string()
    } else if addr.ip().is_ipv6() {
        format!("[{}]", addr.ip())
    } else {
        addr.ip().to_string()
    };
    let gateway_endpoint = format!("{scheme}://{host}:{}", addr.port());
    let supervision = context.shared_supervision();
    crate::shared_supervisor::DesktopSharedSupervisor::start(
        &supervision,
        gateway_endpoint,
        tls_ca_path,
    )
    .await
}

async fn connect_in_process_grpc(
    driver_name: &'static str,
    routes: Routes,
    guard: Option<Box<dyn std::any::Any + Send + Sync>>,
) -> Result<tonic::transport::Channel> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<std::io::Result<InProcessDuplex>>();
    let incoming = UnboundedReceiverStream::new(rx);

    tokio::spawn(async move {
        let _guard = guard;
        if let Err(error) = Server::builder()
            .layer(openshell_otel::compute_driver_rpc_layer())
            .add_routes(routes)
            .serve_with_incoming(incoming)
            .await
        {
            tracing::error!(
                driver = driver_name,
                error = %error,
                "in-process compute driver gRPC server exited with error"
            );
        }
    });

    Endpoint::from_static("http://in-process.invalid")
        .connect_with_connector(tower::service_fn(move |_: Uri| {
            let tx = tx.clone();
            async move {
                let (client, server) = tokio::io::duplex(IN_PROCESS_DUPLEX_BUFFER_BYTES);
                tx.send(Ok(InProcessDuplex(server))).map_err(|_| {
                    std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "in-process compute driver gRPC server stopped",
                    )
                })?;
                Ok::<_, std::io::Error>(TokioIo::new(client))
            }
        }))
        .await
        .map_err(|error| {
            Error::execution(format!(
                "connect to in-process {driver_name} gRPC server: {error}"
            ))
        })
}

struct InProcessDuplex(DuplexStream);

impl Connected for InProcessDuplex {
    type ConnectInfo = ();

    fn connect_info(&self) -> Self::ConnectInfo {}
}

impl AsyncRead for InProcessDuplex {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

impl AsyncWrite for InProcessDuplex {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use openshell_core::proto::compute::v1::compute_driver_configuration_updates_client::ComputeDriverConfigurationUpdatesClient;
    use openshell_core::proto::compute::v1::compute_driver_configuration_updates_server::{
        ComputeDriverConfigurationUpdates, ComputeDriverConfigurationUpdatesServer,
    };
    use openshell_core::proto::compute::v1::{
        UpdateSandboxConfigurationRequest, UpdateSandboxConfigurationResponse,
    };
    use tonic::service::RoutesBuilder;
    use tonic::{Request, Response, Status};

    struct StubUpdates;

    #[tonic::async_trait]
    impl ComputeDriverConfigurationUpdates for StubUpdates {
        async fn update_sandbox_configuration(
            &self,
            _request: Request<UpdateSandboxConfigurationRequest>,
        ) -> std::result::Result<Response<UpdateSandboxConfigurationResponse>, Status> {
            Ok(Response::new(UpdateSandboxConfigurationResponse::default()))
        }
    }

    #[tokio::test]
    async fn in_process_grpc_round_trips_proto_rpc() {
        let mut routes = RoutesBuilder::default();
        routes.add_service(ComputeDriverConfigurationUpdatesServer::new(StubUpdates));

        let channel = connect_in_process_grpc("stub", routes.routes(), None)
            .await
            .expect("in-process gRPC channel connects");

        let mut client = ComputeDriverConfigurationUpdatesClient::new(channel);
        client
            .update_sandbox_configuration(UpdateSandboxConfigurationRequest::default())
            .await
            .expect("proto RPC succeeds over in-process duplex channel");
    }
}
