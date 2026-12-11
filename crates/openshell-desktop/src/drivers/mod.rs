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
use opentelemetry::propagation::{Extractor, TextMapPropagator as _};
use opentelemetry::trace::TraceContextExt as _;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use tokio::io::{AsyncRead, AsyncWrite, DuplexStream, ReadBuf};
use tokio_stream::wrappers::UnboundedReceiverStream;
use tonic::service::Routes;
use tonic::transport::server::Connected;
use tonic::transport::{Endpoint, Server, Uri};
use tower_http::trace::MakeSpan;
use tracing_opentelemetry::OpenTelemetrySpanExt as _;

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
    let channel = connect_in_process_grpc(driver_name, routes).await?;
    Ok(ComputeDriverInstance::ManagedRemote(
        AcquiredRemoteDriverEndpoint::unmanaged(driver_name, channel),
    ))
}

async fn connect_in_process_grpc(
    driver_name: &'static str,
    routes: Routes,
) -> Result<tonic::transport::Channel> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<std::io::Result<InProcessDuplex>>();
    let incoming = UnboundedReceiverStream::new(rx);

    tokio::spawn(async move {
        if let Err(error) = Server::builder()
            .layer(
                openshell_otel::compute_driver_rpc_layer()
                    .make_span_with(InProcessComputeDriverRpcSpan),
            )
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

/// Creates a bounded server span targeted at
/// [`openshell_otel::IN_PROCESS_COMPUTE_DRIVER_TARGET`] so in-process tonic
/// RPC server spans are exported under the selected driver's OTLP service name
/// rather than the gateway's.
#[derive(Debug, Clone, Copy)]
struct InProcessComputeDriverRpcSpan;

impl<B> MakeSpan<B> for InProcessComputeDriverRpcSpan {
    fn make_span(&mut self, request: &http::Request<B>) -> tracing::Span {
        let rpc = openshell_otel::compute_driver_rpc_operation(request.uri().path());
        let span = tracing::info_span!(
            target: openshell_otel::IN_PROCESS_COMPUTE_DRIVER_TARGET,
            "driver_rpc",
            otel.name = rpc.map_or("grpc", |rpc| rpc.operation),
            otel.kind = "server",
            otel.status_code = tracing::field::Empty,
            rpc.system.name = "grpc",
            rpc.method = rpc.map_or("_OTHER", |rpc| rpc.operation),
            rpc.response.status_code = tracing::field::Empty,
            error.type = tracing::field::Empty,
        );
        let parent = TraceContextPropagator::new().extract_with_context(
            &opentelemetry::Context::new(),
            &HeaderMapExtractor(request.headers()),
        );
        if parent.span().span_context().is_valid() {
            let _ = span.set_parent(parent);
        }
        span
    }
}

struct HeaderMapExtractor<'a>(&'a http::HeaderMap);

impl Extractor for HeaderMapExtractor<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(|value| value.to_str().ok())
    }

    fn keys(&self) -> Vec<&str> {
        self.0.keys().map(http::HeaderName::as_str).collect()
    }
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
    use openshell_core::proto::compute::v1::compute_driver_client::ComputeDriverClient;
    use openshell_core::proto::compute::v1::compute_driver_configuration_updates_client::ComputeDriverConfigurationUpdatesClient;
    use openshell_core::proto::compute::v1::compute_driver_configuration_updates_server::{
        ComputeDriverConfigurationUpdates, ComputeDriverConfigurationUpdatesServer,
    };
    use openshell_core::proto::compute::v1::compute_driver_server::{
        ComputeDriver, ComputeDriverServer,
    };
    use openshell_core::proto::compute::v1::{
        AuthenticateSandboxRequest, AuthenticateSandboxResponse, CreateSandboxRequest,
        CreateSandboxResponse, DeleteSandboxRequest, DeleteSandboxResponse, DeleteWorkspaceRequest,
        DeleteWorkspaceResponse, EnsureWorkspaceRequest, EnsureWorkspaceResponse,
        GetCapabilitiesRequest, GetCapabilitiesResponse, GetSandboxRequest, GetSandboxResponse,
        ListSandboxesRequest, ListSandboxesResponse, StartSandboxRequest, StartSandboxResponse,
        StopSandboxRequest, StopSandboxResponse, SuspendSandboxRequest, SuspendSandboxResponse,
        UpdateSandboxConfigurationRequest, UpdateSandboxConfigurationResponse,
        ValidateSandboxCreateRequest, ValidateSandboxCreateResponse, WatchSandboxesEvent,
        WatchSandboxesRequest,
    };
    use opentelemetry::propagation::Injector;
    use opentelemetry::trace::SpanKind;
    use opentelemetry_sdk::trace::{InMemorySpanExporterBuilder, SdkTracerProvider};
    use tonic::metadata::{MetadataKey, MetadataMap, MetadataValue};
    use tonic::service::RoutesBuilder;
    use tonic::{Request, Response, Status};
    use tracing::Instrument as _;
    use tracing_subscriber::layer::SubscriberExt as _;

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

    struct StubComputeDriver;

    #[tonic::async_trait]
    impl ComputeDriver for StubComputeDriver {
        type WatchSandboxesStream =
            tokio_stream::Empty<std::result::Result<WatchSandboxesEvent, Status>>;

        async fn authenticate_sandbox(
            &self,
            _request: Request<AuthenticateSandboxRequest>,
        ) -> std::result::Result<Response<AuthenticateSandboxResponse>, Status> {
            Err(Status::unimplemented("unused in test"))
        }

        async fn get_capabilities(
            &self,
            _request: Request<GetCapabilitiesRequest>,
        ) -> std::result::Result<Response<GetCapabilitiesResponse>, Status> {
            Err(Status::unimplemented("unused in test"))
        }

        async fn validate_sandbox_create(
            &self,
            _request: Request<ValidateSandboxCreateRequest>,
        ) -> std::result::Result<Response<ValidateSandboxCreateResponse>, Status> {
            Err(Status::unimplemented("unused in test"))
        }

        async fn create_sandbox(
            &self,
            _request: Request<CreateSandboxRequest>,
        ) -> std::result::Result<Response<CreateSandboxResponse>, Status> {
            Ok(Response::new(CreateSandboxResponse::default()))
        }

        async fn get_sandbox(
            &self,
            _request: Request<GetSandboxRequest>,
        ) -> std::result::Result<Response<GetSandboxResponse>, Status> {
            Err(Status::unimplemented("unused in test"))
        }

        async fn list_sandboxes(
            &self,
            _request: Request<ListSandboxesRequest>,
        ) -> std::result::Result<Response<ListSandboxesResponse>, Status> {
            Err(Status::unimplemented("unused in test"))
        }

        async fn stop_sandbox(
            &self,
            _request: Request<StopSandboxRequest>,
        ) -> std::result::Result<Response<StopSandboxResponse>, Status> {
            Err(Status::unimplemented("unused in test"))
        }

        async fn start_sandbox(
            &self,
            _request: Request<StartSandboxRequest>,
        ) -> std::result::Result<Response<StartSandboxResponse>, Status> {
            Err(Status::unimplemented("unused in test"))
        }

        async fn suspend_sandbox(
            &self,
            _request: Request<SuspendSandboxRequest>,
        ) -> std::result::Result<Response<SuspendSandboxResponse>, Status> {
            Err(Status::unimplemented("unused in test"))
        }

        async fn delete_sandbox(
            &self,
            _request: Request<DeleteSandboxRequest>,
        ) -> std::result::Result<Response<DeleteSandboxResponse>, Status> {
            Err(Status::unimplemented("unused in test"))
        }

        async fn watch_sandboxes(
            &self,
            _request: Request<WatchSandboxesRequest>,
        ) -> std::result::Result<Response<Self::WatchSandboxesStream>, Status> {
            Err(Status::unimplemented("unused in test"))
        }

        async fn ensure_workspace(
            &self,
            _request: Request<EnsureWorkspaceRequest>,
        ) -> std::result::Result<Response<EnsureWorkspaceResponse>, Status> {
            Err(Status::unimplemented("unused in test"))
        }

        async fn delete_workspace(
            &self,
            _request: Request<DeleteWorkspaceRequest>,
        ) -> std::result::Result<Response<DeleteWorkspaceResponse>, Status> {
            Err(Status::unimplemented("unused in test"))
        }
    }

    struct MetadataInjector<'a>(&'a mut MetadataMap);

    impl Injector for MetadataInjector<'_> {
        fn set(&mut self, key: &str, value: String) {
            if let (Ok(key), Ok(value)) = (
                MetadataKey::from_bytes(key.as_bytes()),
                MetadataValue::try_from(value),
            ) {
                self.0.insert(key, value);
            }
        }
    }

    #[tokio::test]
    async fn in_process_grpc_round_trips_proto_rpc() {
        let mut routes = RoutesBuilder::default();
        routes.add_service(ComputeDriverConfigurationUpdatesServer::new(StubUpdates));

        let channel = connect_in_process_grpc("stub", routes.routes())
            .await
            .expect("in-process gRPC channel connects");

        let mut client = ComputeDriverConfigurationUpdatesClient::new(channel);
        client
            .update_sandbox_configuration(UpdateSandboxConfigurationRequest::default())
            .await
            .expect("proto RPC succeeds over in-process duplex channel");
    }

    #[tokio::test]
    async fn in_process_grpc_create_sandbox_exports_server_span_under_driver_service() {
        const DRIVER_TRACING: openshell_otel::ComputeDriverTracing =
            openshell_otel::ComputeDriverTracing::new(
                "openshell-driver-test",
                "openshell_driver_test",
            );

        let _tracing_lock = openshell_otel_test_support::tracing_test_lock().await;
        let gateway_exporter = InMemorySpanExporterBuilder::new().build();
        let gateway_provider = SdkTracerProvider::builder()
            .with_simple_exporter(gateway_exporter.clone())
            .build();
        let driver_exporter = InMemorySpanExporterBuilder::new().build();
        let driver_provider = SdkTracerProvider::builder()
            .with_simple_exporter(driver_exporter.clone())
            .build();
        let dispatch = tracing::Dispatch::new(
            tracing_subscriber::registry()
                .with(openshell_otel::layer_excluding_target_prefixes(
                    &gateway_provider,
                    "openshell-gateway",
                    DRIVER_TRACING.in_process_targets(),
                ))
                .with(DRIVER_TRACING.in_process_layer(&driver_provider)),
        );
        let _dispatch = tracing::dispatcher::set_default(&dispatch);

        {
            let mut routes = RoutesBuilder::default();
            routes.add_service(ComputeDriverServer::new(StubComputeDriver));
            let channel = connect_in_process_grpc("test", routes.routes())
                .await
                .expect("in-process gRPC channel connects");

            let client_span = tracing::info_span!(
                target: "openshell_server::compute",
                "driver",
                otel.name = "openshell.compute.v1.ComputeDriver/CreateSandbox",
                otel.kind = "client"
            );
            async {
                let mut request = Request::new(CreateSandboxRequest::default());
                TraceContextPropagator::new().inject_context(
                    &tracing::Span::current().context(),
                    &mut MetadataInjector(request.metadata_mut()),
                );
                let mut client = ComputeDriverClient::new(channel);
                client
                    .create_sandbox(request)
                    .await
                    .expect("CreateSandbox RPC succeeds");
            }
            .instrument(client_span)
            .await;
        }
        // Let tonic finish closing the in-memory server stream and drop its span.
        tokio::task::yield_now().await;

        let _ = gateway_provider.force_flush();
        let _ = driver_provider.force_flush();

        let gateway_spans = gateway_exporter
            .get_finished_spans()
            .expect("gateway spans");
        let driver_spans = driver_exporter.get_finished_spans().expect("driver spans");

        let client_span = gateway_spans
            .iter()
            .find(|span| {
                span.name == "openshell.compute.v1.ComputeDriver/CreateSandbox"
                    && span.span_kind == SpanKind::Client
            })
            .expect("gateway exporter should contain CreateSandbox client span");
        assert!(
            !gateway_spans
                .iter()
                .any(|span| span.span_kind == SpanKind::Server),
            "gateway exporter must not receive the driver server span"
        );

        let server_span = driver_spans
            .iter()
            .find(|span| {
                span.name == "openshell.compute.v1.ComputeDriver/CreateSandbox"
                    && span.span_kind == SpanKind::Server
            })
            .expect("driver exporter should contain CreateSandbox server span");
        assert_eq!(
            server_span.span_context.trace_id(),
            client_span.span_context.trace_id(),
            "client and server spans must share the same trace ID"
        );
        assert_eq!(
            server_span.parent_span_id,
            client_span.span_context.span_id(),
            "driver server span must be parented to the gateway client span"
        );
    }
}
