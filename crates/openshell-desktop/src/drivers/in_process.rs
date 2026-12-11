// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! In-memory `tokio::io::duplex` tonic gRPC transport for compiled-in desktop
//! compute drivers.

#[cfg(any(
    feature = "driver-docker",
    feature = "driver-podman",
    feature = "driver-vm"
))]
use std::sync::{Mutex, OnceLock};
#[cfg(any(
    feature = "driver-docker",
    feature = "driver-podman",
    feature = "driver-vm"
))]
use std::time::Duration;

use hyper_util::rt::TokioIo;
use openshell_core::{Error, Result};
#[cfg(any(
    feature = "driver-docker",
    feature = "driver-podman",
    feature = "driver-vm"
))]
use openshell_server::{AcquiredRemoteDriverEndpoint, ComputeDriverInstance};
use opentelemetry::propagation::TextMapPropagator as _;
use opentelemetry::trace::TraceContextExt as _;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use tokio::io::DuplexStream;
use tokio::sync::oneshot;
use tokio_stream::wrappers::UnboundedReceiverStream;
use tonic::service::Routes;
use tonic::transport::{Channel, Endpoint, Server, Uri};
use tower_http::trace::MakeSpan;
use tracing_opentelemetry::OpenTelemetrySpanExt as _;

/// Buffer size for each in-memory duplex connection between the gateway and a
/// compiled-in compute driver.
const IN_PROCESS_DUPLEX_BUFFER_BYTES: usize = 64 * 1024;

#[cfg(any(
    feature = "driver-docker",
    feature = "driver-podman",
    feature = "driver-vm"
))]
const IN_PROCESS_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

#[cfg(any(
    feature = "driver-docker",
    feature = "driver-podman",
    feature = "driver-vm"
))]
struct InProcessServerHandle {
    driver_name: &'static str,
    shutdown_tx: Option<oneshot::Sender<()>>,
    server: tokio::task::JoinHandle<()>,
}

#[cfg(any(
    feature = "driver-docker",
    feature = "driver-podman",
    feature = "driver-vm"
))]
fn active_servers() -> &'static Mutex<Vec<InProcessServerHandle>> {
    static SERVERS: OnceLock<Mutex<Vec<InProcessServerHandle>>> = OnceLock::new();
    SERVERS.get_or_init(|| Mutex::new(Vec::new()))
}

/// Serve `routes` on an in-memory `tokio::io::duplex` transport and return a
/// `ComputeDriverInstance` wired to it over the public protobuf gRPC contract.
///
/// The background tonic server intentionally stays callable across the
/// gateway's `shutdown_rx` signal so `cleanup_on_shutdown()` can complete its
/// `StopSandbox` sweep before the transport is torn down. It exits when every
/// clone of the returned channel drops (closing `incoming` and the duplex
/// connections) or when [`shutdown_in_process_servers`] signals shutdown after
/// the gateway has finished stopping.
#[cfg(any(feature = "driver-docker", feature = "driver-podman"))]
pub async fn serve_in_process_grpc(
    driver_name: &'static str,
    routes: Routes,
) -> Result<ComputeDriverInstance> {
    serve_in_process_grpc_with_cleanup(driver_name, routes, || {}).await
}

/// Like `serve_in_process_grpc`, running `on_shutdown` once the in-process
/// tonic server has drained and exited.
#[cfg(any(
    feature = "driver-docker",
    feature = "driver-podman",
    feature = "driver-vm"
))]
pub async fn serve_in_process_grpc_with_cleanup(
    driver_name: &'static str,
    routes: Routes,
    on_shutdown: impl FnOnce() + Send + 'static,
) -> Result<ComputeDriverInstance> {
    let (channel, shutdown_tx, server) =
        connect_in_process_grpc(driver_name, routes, on_shutdown).await?;
    let mut servers = active_servers()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    servers.push(InProcessServerHandle {
        driver_name,
        shutdown_tx: Some(shutdown_tx),
        server,
    });
    Ok(ComputeDriverInstance::ManagedRemote(
        AcquiredRemoteDriverEndpoint::unmanaged(driver_name, channel),
    ))
}

/// Drain every running in-process compute driver gRPC server and run its
/// shutdown cleanup before Tokio runtime teardown.
///
/// Call this only after the gateway (including its `cleanup_on_shutdown()`
/// `StopSandbox` sweep) has returned.
#[cfg(any(
    feature = "driver-docker",
    feature = "driver-podman",
    feature = "driver-vm"
))]
pub async fn shutdown_in_process_servers() {
    let servers = {
        let mut guard = active_servers()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::mem::take(&mut *guard)
    };
    for mut handle in servers {
        if let Some(shutdown_tx) = handle.shutdown_tx.take() {
            let _ = shutdown_tx.send(());
        }
        match tokio::time::timeout(IN_PROCESS_SHUTDOWN_TIMEOUT, handle.server).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                tracing::warn!(
                    driver = handle.driver_name,
                    error = %error,
                    "in-process compute driver gRPC server task failed during shutdown"
                );
            }
            Err(_) => {
                tracing::warn!(
                    driver = handle.driver_name,
                    timeout_secs = IN_PROCESS_SHUTDOWN_TIMEOUT.as_secs(),
                    "timed out waiting for in-process compute driver gRPC server shutdown"
                );
            }
        }
    }
}

async fn connect_in_process_grpc(
    driver_name: &'static str,
    routes: Routes,
    on_shutdown: impl FnOnce() + Send + 'static,
) -> Result<(Channel, oneshot::Sender<()>, tokio::task::JoinHandle<()>)> {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<std::io::Result<DuplexStream>>();
    let incoming = UnboundedReceiverStream::new(rx);
    let (shutdown_tx, shutdown_rx) = oneshot::channel();

    let server = tokio::spawn(async move {
        if let Err(error) = Server::builder()
            .layer(
                openshell_otel::compute_driver_rpc_layer()
                    .make_span_with(InProcessComputeDriverRpcSpan),
            )
            .add_routes(routes)
            .serve_with_incoming_shutdown(incoming, async move {
                if shutdown_rx.await.is_err() {
                    // Only an explicit shutdown send tears down the server early;
                    // dropping the sender falls back to `incoming` closing once
                    // every `Channel` clone drops.
                    std::future::pending::<()>().await;
                }
            })
            .await
        {
            tracing::error!(
                driver = driver_name,
                error = %error,
                "in-process compute driver gRPC server exited with error"
            );
        }
        on_shutdown();
    });

    let channel = Endpoint::from_static("http://in-process.invalid")
        .connect_with_connector(tower::service_fn(move |_: Uri| {
            let tx = tx.clone();
            async move {
                let (client, server) = tokio::io::duplex(IN_PROCESS_DUPLEX_BUFFER_BYTES);
                tx.send(Ok(server)).map_err(|_| {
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
        })?;

    Ok((channel, shutdown_tx, server))
}

/// Mirror of [`openshell_otel::ComputeDriverRpcSpan`] emitting server spans
/// under [`openshell_otel::IN_PROCESS_COMPUTE_DRIVER_TARGET`] so in-process
/// tonic RPC server spans are exported under the selected driver's OTLP service
/// name rather than the gateway's.
///
/// TODO(ai-openshell/openshell#6510): replace with
/// `openshell_otel::in_process_compute_driver_rpc_layer()` once available
/// upstream so the `rpc.*` / `otel.*` span schema has a single source of truth.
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
            &openshell_otel::HeaderMapExtractor::new(request.headers()),
        );
        if parent.span().span_context().is_valid() {
            let _ = span.set_parent(parent);
        }
        span
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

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
    use opentelemetry::trace::SpanKind;
    use opentelemetry_sdk::trace::{InMemorySpanExporterBuilder, SdkTracerProvider};
    use tonic::{Request, Response, Status};
    use tracing::Instrument as _;
    use tracing_subscriber::layer::SubscriberExt as _;

    #[derive(Clone, Default)]
    struct StubComputeDriver {
        stop_calls: Arc<AtomicUsize>,
    }

    #[tonic::async_trait]
    impl ComputeDriverConfigurationUpdates for StubComputeDriver {
        async fn update_sandbox_configuration(
            &self,
            _request: Request<UpdateSandboxConfigurationRequest>,
        ) -> std::result::Result<Response<UpdateSandboxConfigurationResponse>, Status> {
            Ok(Response::new(UpdateSandboxConfigurationResponse::default()))
        }
    }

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
            Ok(Response::new(GetCapabilitiesResponse::default()))
        }

        async fn validate_sandbox_create(
            &self,
            request: Request<ValidateSandboxCreateRequest>,
        ) -> std::result::Result<Response<ValidateSandboxCreateResponse>, Status> {
            if request.into_inner().sandbox.is_none() {
                return Err(Status::invalid_argument("sandbox is required"));
            }
            Ok(Response::new(ValidateSandboxCreateResponse::default()))
        }

        async fn create_sandbox(
            &self,
            _request: Request<CreateSandboxRequest>,
        ) -> std::result::Result<Response<CreateSandboxResponse>, Status> {
            let backend = tracing::info_span!(
                target: "openshell_driver_test::compute",
                "driver.operation"
            );
            drop(backend.enter());
            drop(backend);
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
            self.stop_calls.fetch_add(1, Ordering::SeqCst);
            Ok(Response::new(StopSandboxResponse::default()))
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

    #[tokio::test]
    async fn in_process_grpc_stays_callable_through_stop_sweep_and_cleans_up_after_release() {
        let cleaned_up = Arc::new(AtomicBool::new(false));
        let cleaned_up_flag = Arc::clone(&cleaned_up);
        let stub = StubComputeDriver::default();
        let stop_calls = Arc::clone(&stub.stop_calls);
        let routes = Routes::new(ComputeDriverServer::new(stub.clone()))
            .add_service(ComputeDriverConfigurationUpdatesServer::new(stub));

        let (channel, _shutdown_tx, server) = connect_in_process_grpc("stub", routes, move || {
            cleaned_up_flag.store(true, Ordering::SeqCst);
        })
        .await
        .expect("in-process gRPC channel connects");

        let mut compute = ComputeDriverClient::new(channel.clone());
        compute
            .get_capabilities(GetCapabilitiesRequest::default())
            .await
            .expect("ComputeDriver RPC succeeds over in-process duplex channel");

        let mut updates = ComputeDriverConfigurationUpdatesClient::new(channel);
        updates
            .update_sandbox_configuration(UpdateSandboxConfigurationRequest::default())
            .await
            .expect(
                "ComputeDriverConfigurationUpdates RPC succeeds over in-process duplex channel",
            );

        // Simulate gateway shutdown firing before `cleanup_on_shutdown()` runs
        // its final `StopSandbox` sweep. Keeping the client connected must keep
        // the driver callable and defer cleanup until the transport is released.
        let (gateway_shutdown_tx, _gateway_shutdown_rx) = tokio::sync::watch::channel(false);
        let _ = gateway_shutdown_tx.send(true);
        tokio::task::yield_now().await;
        assert!(
            !cleaned_up.load(Ordering::SeqCst),
            "driver cleanup must not run before the stop sweep completes"
        );

        compute
            .stop_sandbox(StopSandboxRequest::default())
            .await
            .expect("StopSandbox sweep RPC reaches the in-process driver after gateway shutdown");
        assert_eq!(stop_calls.load(Ordering::SeqCst), 1);

        // Releasing all channel handles closes the duplex transport and runs
        // server shutdown cleanup without needing an external shutdown signal.
        drop(compute);
        drop(updates);
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("in-process server stops promptly after transport release")
            .expect("in-process server task exits cleanly");
        assert!(
            cleaned_up.load(Ordering::SeqCst),
            "shutdown cleanup should run once the transport is released"
        );
    }

    #[tokio::test]
    async fn in_process_grpc_explicit_shutdown_drains_idle_client_and_runs_cleanup() {
        let cleaned_up = Arc::new(AtomicBool::new(false));
        let cleaned_up_flag = Arc::clone(&cleaned_up);
        let routes = Routes::new(ComputeDriverServer::new(StubComputeDriver::default()));

        let (channel, shutdown_tx, server) = connect_in_process_grpc("stub", routes, move || {
            cleaned_up_flag.store(true, Ordering::SeqCst);
        })
        .await
        .expect("in-process gRPC channel connects");

        // Hold an idle client clone open (mirroring background gateway tasks
        // that retain `Arc<ServerState>` past `run_gateway` return) and verify
        // explicit shutdown still drains the server and executes cleanup.
        let mut compute = ComputeDriverClient::new(channel);
        compute
            .get_capabilities(GetCapabilitiesRequest::default())
            .await
            .expect("initial RPC opens HTTP/2 duplex connection");

        let _ = shutdown_tx.send(());
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("explicit shutdown drains idle duplex server promptly")
            .expect("in-process server task exits cleanly");
        assert!(
            cleaned_up.load(Ordering::SeqCst),
            "explicit shutdown should run cleanup before runtime teardown"
        );
        drop(compute);
    }

    #[tokio::test]
    async fn in_process_grpc_preserves_driver_rpc_server_boundary_and_trace_context() {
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

        let routes = Routes::new(ComputeDriverServer::new(StubComputeDriver::default()));
        let (channel, _shutdown_tx, server) = connect_in_process_grpc("test", routes, || {})
            .await
            .expect("in-process gRPC channel connects");

        let mut client =
            ComputeDriverClient::with_interceptor(channel, openshell_otel::TraceContextInterceptor);

        let create_client_span = tracing::info_span!(
            target: "openshell_server::compute",
            "driver",
            otel.name = "openshell.compute.v1.ComputeDriver/CreateSandbox",
            otel.kind = "client"
        );
        async {
            client
                .create_sandbox(CreateSandboxRequest::default())
                .await
                .expect("CreateSandbox RPC succeeds");

            let unrelated = tracing::info_span!(
                target: "openshell_driver_kubernetes::compute",
                "kubernetes.operation"
            );
            drop(unrelated.enter());
            drop(unrelated);
        }
        .instrument(create_client_span)
        .await;

        let validate_client_span = tracing::info_span!(
            target: "openshell_server::compute",
            "driver",
            otel.name = "openshell.compute.v1.ComputeDriver/ValidateSandboxCreate",
            otel.kind = "client"
        );
        client
            .validate_sandbox_create(ValidateSandboxCreateRequest { sandbox: None })
            .instrument(validate_client_span)
            .await
            .expect_err("missing sandbox should fail");

        drop(client);
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("in-process server stops before flushing spans")
            .expect("in-process server task exits cleanly");

        gateway_provider.force_flush().expect("flush gateway");
        driver_provider.force_flush().expect("flush driver");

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
        assert!(server_span.attributes.iter().any(|attr| {
            attr.key.as_str() == "rpc.method"
                && attr.value.to_string() == "openshell.compute.v1.ComputeDriver/CreateSandbox"
        }));
        assert!(
            server_span
                .attributes
                .iter()
                .all(|attr| attr.key.as_str() != "rpc.service"),
            "RPC semantic conventions integrate the service into rpc.method"
        );
        assert!(server_span.attributes.iter().any(|attr| {
            attr.key.as_str() == "rpc.response.status_code" && attr.value.to_string() == "OK"
        }));

        assert!(
            gateway_spans
                .iter()
                .any(|span| span.name == "kubernetes.operation"),
            "unrelated driver targets must remain gateway spans"
        );
        assert!(
            driver_spans
                .iter()
                .all(|span| span.name != "kubernetes.operation"),
            "the selected driver provider must not claim unrelated driver spans"
        );
        assert!(
            gateway_spans
                .iter()
                .all(|span| span.name != "driver.operation"),
            "the gateway provider must not claim the selected driver's backend spans"
        );
        assert!(
            driver_spans
                .iter()
                .any(|span| span.name == "driver.operation"),
            "the selected driver provider must export backend spans from the selected driver"
        );

        let failed = driver_spans
            .iter()
            .find(|span| {
                span.name == "openshell.compute.v1.ComputeDriver/ValidateSandboxCreate"
                    && span.span_kind == SpanKind::Server
            })
            .expect("driver exporter should contain failed ValidateSandboxCreate server span");
        assert!(matches!(
            failed.status,
            opentelemetry::trace::Status::Error { .. }
        ));
        assert!(failed.attributes.iter().any(|attr| {
            attr.key.as_str() == "rpc.response.status_code"
                && attr.value.to_string() == "INVALID_ARGUMENT"
        }));

        gateway_provider.shutdown().expect("shutdown gateway");
        driver_provider.shutdown().expect("shutdown driver");
    }
}
