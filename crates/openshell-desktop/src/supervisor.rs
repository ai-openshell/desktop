// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Bundled `openshell-supervisor` internal entrypoints inside `openshelld`.
//!
//! Dispatched via `_OPENSHELLD_INTERNAL_SHARED_SUPERVISOR` (stdin-pipe
//! bootstrap for the memory-isolated shared supervisor host) or via
//! `--internal-supervisor` / `argv[0] == "openshell-supervisor"` for dedicated
//! per-VM supervision.

#![forbid(unsafe_code)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use clap::{Parser, ValueEnum};
use miette::{IntoDiagnostic, Result};
use openshell_core::jwt::{
    OtlpExportCredentials, OtlpTlsMaterial, SecretOtlpHeaders, SupervisorAuthBundle,
};
use openshell_core::sandbox_env::OtlpProtocol;
use openshell_isolation_interface::contract::BackendDescriptor;
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::{Layer as _, layer::SubscriberExt as _, util::SubscriberInitExt as _};

const DEBUG_RPC_SUBCOMMAND: &str = "debug-rpc";
const HEALTH_SUBCOMMAND: &str = "health";
const SERVICE_NAME: &str = "openshell-supervisor";
const MAX_BOUNDARY_LAUNCH_BYTES: usize = 1024 * 1024;
#[cfg(unix)]
const MAX_SHARED_BOOTSTRAP_BYTES: usize = 16 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
enum SupervisorRole {
    /// Attach an Isolation Backend and supervise one sandbox generation.
    #[default]
    IsolationBackend,
    /// Run only the explicit HTTP/CONNECT network proxy.
    NetworkProxy,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, ValueEnum)]
enum PolicyDnsIpv6EgressArg {
    #[default]
    Auto,
    Enabled,
    Disabled,
}

impl From<PolicyDnsIpv6EgressArg> for openshell_supervisor_network::run::PolicyDnsIpv6Egress {
    fn from(value: PolicyDnsIpv6EgressArg) -> Self {
        match value {
            PolicyDnsIpv6EgressArg::Auto => Self::Auto,
            PolicyDnsIpv6EgressArg::Enabled => Self::Enabled,
            PolicyDnsIpv6EgressArg::Disabled => Self::Disabled,
        }
    }
}

fn parse_nat64_prefix(
    raw: &str,
) -> std::result::Result<openshell_supervisor_network::run::Nat64Prefix, String> {
    raw.parse()
}

#[derive(Parser, Debug)]
#[command(name = "openshell-supervisor health")]
struct HealthArgs {
    /// Private supervisor readiness socket.
    #[arg(long, env = "OPENSHELL_HEALTH_SOCKET_PATH")]
    socket: PathBuf,
}

/// Bootstrap payload written as the first JSON line over stdin when
/// `openshelld` execs itself as the memory-isolated shared supervisor process.
#[cfg(unix)]
#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub struct SharedSupervisorBootstrap {
    /// Gateway gRPC endpoint to attach to.
    pub gateway_endpoint: String,
    /// Unix domain socket path where sandbox runtimes connect.
    pub runtime_socket: PathBuf,
    /// Private directory for per-instance supervisor sockets.
    pub instance_root: PathBuf,
    /// Log level filter.
    pub log_level: String,
}

/// Subsequent JSON-line token update streamed over the private stdin pipe
/// whenever the gateway mints or rotates the shared supervisor JWT.
#[cfg(unix)]
#[derive(serde::Serialize, serde::Deserialize)]
pub struct SharedSupervisorTokenUpdate {
    /// Gateway-minted supervisor JWT.
    pub token: String,
}

#[derive(Parser, Debug)]
#[command(name = "openshell-supervisor")]
#[command(version = openshell_core::VERSION)]
#[command(about = "OpenShell policy and workload supervisor (bundled in openshelld)")]
#[allow(clippy::struct_excessive_bools)]
struct Args {
    /// Supervisor responsibility to run.
    #[arg(long, value_enum, default_value_t)]
    role: SupervisorRole,

    /// Command to execute as the canonical workload process.
    #[arg(trailing_var_arg = true)]
    command: Vec<String>,

    #[arg(long, short)]
    workdir: Option<String>,

    #[arg(long, short, default_value = "0")]
    timeout: u64,

    #[arg(long, short = 'i')]
    interactive: bool,

    #[arg(long, env = openshell_core::sandbox_env::SANDBOX_ID)]
    sandbox_id: Option<String>,

    #[arg(long, env = openshell_core::sandbox_env::SANDBOX)]
    sandbox: Option<String>,

    #[arg(long, env = openshell_core::sandbox_env::ENDPOINT)]
    openshell_endpoint: Option<String>,

    #[arg(long, env = "OPENSHELL_POLICY_RULES")]
    policy_rules: Option<String>,

    #[arg(long, env = "OPENSHELL_POLICY_DATA")]
    policy_data: Option<String>,

    #[arg(long, env = openshell_core::sandbox_env::SSH_SOCKET_PATH)]
    ssh_socket_path: Option<String>,

    #[arg(long, default_value = "warn", env = openshell_core::sandbox_env::LOG_LEVEL)]
    log_level: String,

    #[arg(long, env = openshell_core::sandbox_env::OTLP_ENDPOINT)]
    otlp_endpoint: Option<String>,

    #[arg(long, env = openshell_core::sandbox_env::OTLP_PROTOCOL, default_value_t)]
    otlp_protocol: OtlpProtocol,

    #[arg(long, env = openshell_core::sandbox_env::OTLP_OCSF_ENDPOINT)]
    otlp_ocsf_endpoint: Option<String>,

    #[arg(long, env = openshell_core::sandbox_env::OTLP_OCSF_PROTOCOL, default_value_t)]
    otlp_ocsf_protocol: OtlpProtocol,

    #[arg(long, env = openshell_core::sandbox_env::OTLP_AGENT_ENDPOINT)]
    otlp_agent_endpoint: Option<String>,

    #[arg(long, env = openshell_core::sandbox_env::OTLP_AGENT_PROTOCOL, default_value_t)]
    otlp_agent_protocol: OtlpProtocol,

    #[arg(long, env = openshell_core::sandbox_env::GATEWAY_NAME)]
    gateway_name: Option<String>,

    #[arg(long, env = "OPENSHELL_HEALTH_SOCKET_PATH")]
    health_socket_path: Option<PathBuf>,

    #[arg(long, env = "OPENSHELL_HEALTH_PORT")]
    health_port: Option<u16>,

    #[arg(long)]
    upstream_proxy: Option<String>,

    #[arg(long)]
    upstream_proxy_dial_ip: Option<std::net::IpAddr>,

    #[arg(long)]
    upstream_no_proxy: Option<String>,

    #[arg(long)]
    upstream_proxy_auth_file: Option<String>,

    #[arg(long)]
    upstream_proxy_auth_allow_insecure: bool,

    #[arg(long)]
    upstream_proxy_connect_by_hostname: bool,

    #[arg(long)]
    upstream_proxy_ca_bundle: Option<String>,

    #[arg(long)]
    additional_ca_bundle: Option<String>,

    #[arg(long, value_enum, default_value_t)]
    policy_dns_ipv6_egress: PolicyDnsIpv6EgressArg,

    #[arg(long = "nat64-prefix", value_parser = parse_nat64_prefix)]
    nat64_prefixes: Vec<openshell_supervisor_network::run::Nat64Prefix>,

    #[arg(long)]
    backend_descriptor_file: Option<PathBuf>,

    #[arg(long)]
    isolation_backends_file: Option<PathBuf>,

    #[arg(long)]
    boundary_launch_file: Option<PathBuf>,

    #[arg(long)]
    auth_bundle_file: Option<PathBuf>,

    #[arg(long)]
    listen: Option<std::net::SocketAddr>,

    #[arg(long)]
    tls_dir: Option<PathBuf>,

    #[arg(long, hide = true)]
    main_exit_marker: Option<PathBuf>,

    #[arg(long, hide = true)]
    parent_liveness_stdin: bool,

    #[arg(
        long,
        env = "OPENSHELL_ATTACH_REQUEST_TIMEOUT_SECONDS",
        default_value = "300",
        value_parser = clap::value_parser!(u64).range(1..=86_400)
    )]
    attach_request_timeout_seconds: u64,
}

/// Run the bundled supervisor with `raw_args` where `raw_args[0]` is the
/// supervisor program name (for example `"openshell-supervisor"` or
/// `"supervisor"`).
pub fn run(raw_args: &[String]) -> Result<i32> {
    if raw_args.get(1).map(String::as_str) == Some(DEBUG_RPC_SUBCOMMAND) {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .into_diagnostic()?;
        return runtime.block_on(async move {
            openshell_crypto::tls::ensure_default_provider();
            openshell_supervisor_process::debug_rpc::run(
                &raw_args[2..],
                openshell_core::extension_protocol::capabilities_if(
                    openshell_core::extension_protocol::POLICY_CEDAR_V1,
                    false,
                ),
            )
            .await
        });
    }

    if raw_args.get(1).map(String::as_str) == Some(HEALTH_SUBCOMMAND) {
        let args = HealthArgs::parse_from(&raw_args[1..]);
        openshell_supervisor::check_control_readiness(&args.socket)?;
        return Ok(0);
    }

    openshell_ocsf::register_trace_correlation_extractor(
        openshell_otel::current_ocsf_trace_correlation,
    );

    let args = Args::parse_from(raw_args);
    validate_role_arguments(&args)?;
    openshell_crypto::tls::ensure_default_provider();
    arm_parent_liveness(args.parent_liveness_stdin)?;
    validate_main_exit_marker(args.main_exit_marker.as_deref())?;

    let isolation_inputs = if args.role == SupervisorRole::IsolationBackend {
        let admitted_backend =
            std::env::var(openshell_core::sandbox_env::ADMITTED_ISOLATION_BACKEND)
                .map_err(|_| miette::miette!("driver must supply an admitted isolation backend"))?;
        let setup = backend_setup(&args, &admitted_backend)?;
        let descriptor = backend_descriptor(&args, &admitted_backend)?;
        let auth = auth_bundle(&args)?;
        let credentials = openshell_core::grpc_client::GatewayCredentials::from_auth_bundle(&auth)?;
        Some((setup, descriptor, auth, admitted_backend, credentials))
    } else {
        None
    };

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .into_diagnostic()?;

    let console_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(&args.log_level));
    let export_config = |endpoint| openshell_otel::OtlpExportConfig {
        endpoint,
        service_name: openshell_otel::ServiceName::Fixed(SERVICE_NAME),
        service_version: Some(openshell_core::VERSION),
        resource_attributes: supervisor_resource_attributes(
            args.sandbox_id.as_deref(),
            args.gateway_name.as_deref(),
        ),
    };
    let settings = bundle_export_settings(
        isolation_inputs.as_ref().map(|(_, _, auth, _, _)| auth),
        args.otlp_protocol,
        args.otlp_ocsf_protocol,
    );
    let (otlp_provider, otlp_setup_error) = runtime.block_on(async {
        start_trace_export(
            args.otlp_endpoint.as_deref().map(export_config),
            settings.traces,
        )
    });
    let (ocsf_export, ocsf_setup_error) = runtime.block_on(async {
        start_ocsf_export(
            args.otlp_ocsf_endpoint.as_deref().map(export_config),
            settings.ocsf,
        )
    });
    let otlp_layer_provider = otlp_provider.clone();
    let ocsf_layer = ocsf_export.as_ref().map(openshell_otel::OcsfOtlp::layer);

    let exit_code = runtime.block_on(async move {
        openshell_crypto::tls::ensure_default_provider();
        let log_push_state = if let (Some(sandbox_id), Some(endpoint), Some(credentials)) = (
            &args.sandbox_id,
            &args.openshell_endpoint,
            isolation_inputs
                .as_ref()
                .map(|(_, _, _, _, credentials)| credentials),
        ) {
            let (tx, handle) = openshell_supervisor_process::log_push::spawn_log_push_task(
                openshell_core::grpc_client::GatewayEndpoint::new(
                    endpoint.as_str(),
                    credentials.clone(),
                ),
                sandbox_id.clone(),
            );
            let layer =
                openshell_supervisor_process::log_push::LogPushLayer::new(sandbox_id.clone(), tx);
            Some((layer, handle))
        } else {
            None
        };
        let push_layer = log_push_state.as_ref().map(|(layer, _)| layer.clone());
        let _log_push_handle = log_push_state.map(|(_, handle)| handle);
        let ocsf_enabled = Arc::new(AtomicBool::new(false));

        let console_layer = tracing_subscriber::fmt::layer()
            .with_writer(std::io::stderr)
            .with_ansi(false)
            .with_filter(console_filter);

        tracing_subscriber::registry()
            .with(console_layer)
            .with(push_layer)
            .with(ocsf_layer)
            .with(
                otlp_layer_provider
                    .as_ref()
                    .map(|provider| openshell_otel::layer(provider, SERVICE_NAME))
                    .with_filter(openshell_otel::supervisor_span_filter(&args.log_level)),
            )
            .init();

        if let Some(error) = otlp_setup_error {
            warn!(%error, "OTLP exporting could not be started; continuing without it");
        } else if let Some(endpoint) = &args.otlp_endpoint {
            info!(endpoint, protocol = %args.otlp_protocol, "OTLP exporting enabled");
        }
        if let Some(error) = ocsf_setup_error {
            warn!(%error, "OTLP OCSF export could not be started; continuing without it");
        } else if let Some(endpoint) = &args.otlp_ocsf_endpoint {
            info!(endpoint, protocol = %args.otlp_ocsf_protocol, "OTLP OCSF export enabled");
        }

        let workdir = args.workdir.clone();
        let (command, interactive, await_main_process_attachment) = if !args.command.is_empty() {
            (args.command, args.interactive, false)
        } else if let Ok(json) = std::env::var(openshell_core::sandbox_env::MAIN_PROCESS_SPEC) {
            let config = openshell_core::sandbox_env::MainProcessConfig::decode(&json)
                .map_err(|error| miette::miette!("{error}"))?;
            (
                config.command,
                config.tty,
                config.await_main_process_attachment,
            )
        } else {
            let config = openshell_core::sandbox_env::MainProcessConfig::scratch();
            (
                config.command,
                config.tty,
                config.await_main_process_attachment,
            )
        };

        let upstream_proxy_args = openshell_supervisor_network::upstream_proxy::UpstreamProxyArgs {
            https_proxy: args.upstream_proxy,
            proxy_dial_ip: args.upstream_proxy_dial_ip,
            no_proxy: args.upstream_no_proxy,
            proxy_auth_file: args.upstream_proxy_auth_file,
            proxy_auth_allow_insecure: args.upstream_proxy_auth_allow_insecure,
            proxy_connect_by_hostname: args.upstream_proxy_connect_by_hostname,
            proxy_ca_bundle: args.upstream_proxy_ca_bundle,
        };

        match args.role {
            SupervisorRole::IsolationBackend => {
                info!(command = ?command, "Starting bundled sandbox supervision");
                let Some((
                    backend_setup,
                    backend_descriptor,
                    auth_bundle,
                    admitted_backend,
                    gateway_credentials,
                )) = isolation_inputs
                else {
                    return Err(miette::miette!(
                        "isolation-backend role started without validated runtime inputs"
                    ));
                };
                let app_host = openshell_supervisor::app_listener::Config::from_env()?
                    .map(openshell_supervisor::app_listener::Config::bind)
                    .transpose()?
                    .map(openshell_supervisor::app_listener::BoundListener::start);
                let config = openshell_supervisor::SandboxInstanceConfig {
                    app_router: app_host
                        .as_ref()
                        .map(openshell_supervisor::app_listener::HostHandle::router),
                    command,
                    workdir,
                    timeout_secs: args.timeout,
                    interactive,
                    await_main_process_attachment,
                    sandbox_id: args.sandbox_id,
                    sandbox: args.sandbox,
                    container_image: std::env::var(openshell_core::sandbox_env::CONTAINER_IMAGE)
                        .unwrap_or_default(),
                    container_image_uid: std::env::var(
                        openshell_core::sandbox_env::CONTAINER_IMAGE_UID,
                    )
                    .ok()
                    .filter(|uid| !uid.trim().is_empty()),
                    openshell_endpoint: args.openshell_endpoint,
                    gateway_home: None,
                    policy_rules: args.policy_rules,
                    policy_data: args.policy_data,
                    ssh_socket_path: args.ssh_socket_path,
                    shared_ssh_socket: openshell_supervisor::shared_ssh_socket_from_env(),
                    upstream_proxy_args,
                    additional_ca_bundle: args.additional_ca_bundle,
                    policy_dns_ipv6_egress: args.policy_dns_ipv6_egress.into(),
                    nat64_prefixes: args.nat64_prefixes,
                    backend_descriptor,
                    auth_bundle,
                    admitted_isolation_backend: Some(admitted_backend),
                    main_exit_marker: args.main_exit_marker,
                    attach_request_timeout: std::time::Duration::from_secs(
                        args.attach_request_timeout_seconds,
                    ),
                    trace_context: openshell_supervisor::trace_context_from_environment(),
                    provider_identity:
                        openshell_supervisor_network::run::ProviderIdentitySource::WorkloadApi(
                            std::env::var_os(
                                openshell_core::sandbox_env::PROVIDER_SPIFFE_WORKLOAD_API_SOCKET,
                            )
                            .filter(|path| !path.is_empty())
                            .map(PathBuf::from),
                        ),
                    proxy_tls: openshell_supervisor_network::run::ProxyTlsFiles::from_environment(),
                    takeover: None,
                    supervisor_recovery_timeout_secs: None,
                    otlp_agent_endpoint: args.otlp_agent_endpoint.clone(),
                    otlp_agent_protocol: args.otlp_agent_protocol,
                };
                let bindings = openshell_supervisor::SandboxInstanceBindings::dedicated(
                    &config,
                    gateway_credentials,
                    openshell_ocsf::OcsfJsonSettings {
                        enabled: ocsf_enabled,
                    },
                );
                let result = Box::pin(openshell_supervisor::run_sandbox_with_backend(
                    backend_setup.as_ref(),
                    config,
                    bindings,
                    args.health_socket_path,
                    args.health_port,
                ))
                .await;
                supervisor_exit(result)
            }
            SupervisorRole::NetworkProxy => {
                let listen = args.listen.unwrap_or_else(|| ([127, 0, 0, 1], 3128).into());
                let (Some(policy_rules), Some(policy_data)) = (args.policy_rules, args.policy_data)
                else {
                    return Err(miette::miette!(
                        "network-proxy role started without validated policy files"
                    ));
                };
                Box::pin(openshell_supervisor::run_network_proxy(
                    listen,
                    policy_rules,
                    policy_data,
                    args.tls_dir,
                    upstream_proxy_args,
                    args.additional_ca_bundle,
                    args.nat64_prefixes,
                ))
                .await
            }
        }
    });

    if let Some(export) = ocsf_export {
        runtime.block_on(export.shutdown());
    }
    if let Some(provider) = otlp_provider
        && let Err(error) = provider.shutdown()
    {
        warn!(%error, "OTLP tracer provider shutdown failed");
    }

    exit_code
}

/// Run the memory-isolated shared supervisor host configured over `stdin`.
///
/// Reads one JSON-line [`SharedSupervisorBootstrap`] payload, then spawns a
/// reader thread that streams [`SharedSupervisorTokenUpdate`] lines into an
/// in-memory watch channel and exits immediately on EOF (parent death).
#[cfg(unix)]
pub fn run_shared_from_stdin() -> Result<i32> {
    use std::io::{BufRead as _, Read as _};

    let mut reader = std::io::BufReader::new(std::io::stdin());
    let mut line = String::new();
    reader
        .by_ref()
        .take(MAX_SHARED_BOOTSTRAP_BYTES as u64 + 1)
        .read_line(&mut line)
        .map_err(|error| miette::miette!("read shared supervisor bootstrap from stdin: {error}"))?;
    if line.is_empty() {
        return Err(miette::miette!(
            "shared supervisor stdin closed before bootstrap payload"
        ));
    }
    if line.len() > MAX_SHARED_BOOTSTRAP_BYTES {
        return Err(miette::miette!(
            "shared supervisor bootstrap payload exceeds {MAX_SHARED_BOOTSTRAP_BYTES} bytes"
        ));
    }
    let bootstrap: SharedSupervisorBootstrap = serde_json::from_str(line.trim())
        .map_err(|error| miette::miette!("decode shared supervisor bootstrap payload: {error}"))?;

    let (token_tx, token_rx) =
        tokio::sync::watch::channel::<Option<openshell_core::jwt::SecretJwt>>(None);
    std::thread::Builder::new()
        .name("supervisor-stdin-control".to_string())
        .spawn(move || {
            let mut buf = String::new();
            loop {
                buf.clear();
                match reader
                    .by_ref()
                    .take(MAX_SHARED_BOOTSTRAP_BYTES as u64 + 1)
                    .read_line(&mut buf)
                {
                    Ok(0) | Err(_) => std::process::exit(1),
                    Ok(_) => {
                        if buf.len() > MAX_SHARED_BOOTSTRAP_BYTES {
                            continue;
                        }
                        let trimmed = buf.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if let Ok(update) =
                            serde_json::from_str::<SharedSupervisorTokenUpdate>(trimmed)
                            && let Ok(jwt) = openshell_core::jwt::SecretJwt::parse(update.token)
                        {
                            let _ = token_tx.send(Some(jwt));
                        }
                    }
                }
            }
        })
        .into_diagnostic()?;

    run_shared_host(bootstrap, token_rx)
}

#[cfg(unix)]
fn run_shared_host(
    args: SharedSupervisorBootstrap,
    token_rx: tokio::sync::watch::Receiver<Option<openshell_core::jwt::SecretJwt>>,
) -> Result<i32> {
    use std::net::SocketAddr;
    use std::time::Duration;

    use openshell_supervisor::shared_host::{
        GatewayLink, PoolIdentity, RuntimeListen, SharedHost, SharedHostConfig, TokenSource,
        attach_to_gateway,
    };
    use openshell_supervisor_control::{
        DEFAULT_MAX_INSTANCES_PER_MEMBER, DEFAULT_MAX_MEMBERS_PER_GATEWAY, INSTANCE_REMOVAL_GRACE,
        PoolLimits,
    };

    openshell_crypto::tls::ensure_default_provider();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .into_diagnostic()?;

    let console_filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(&args.log_level));
    let console_layer = tracing_subscriber::fmt::layer()
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .with_filter(console_filter);
    tracing_subscriber::registry().with(console_layer).init();

    let limits = PoolLimits::new(
        DEFAULT_MAX_INSTANCES_PER_MEMBER,
        DEFAULT_MAX_MEMBERS_PER_GATEWAY,
    )
    .map_err(|error| miette::miette!("shared supervisor pool limits: {error}"))?;
    let pool = PoolIdentity {
        member_id: "openshelld-local".to_string(),
        runtime_address: SocketAddr::from(([127, 0, 0, 1], 1)),
    };

    runtime.block_on(async move {
        let host = SharedHost::start(SharedHostConfig {
            gateway_endpoint: args.gateway_endpoint.clone(),
            instance_root: args.instance_root,
            runtime_listen: RuntimeListen::Unix(args.runtime_socket.clone()),
            removal_grace: INSTANCE_REMOVAL_GRACE,
            attach_request_timeout: Duration::from_secs(30),
            pool,
            limits,
            policy_dns_ipv6_egress: openshell_supervisor_network::run::PolicyDnsIpv6Egress::Auto,
            nat64_prefixes: Vec::new(),
        })
        .map_err(|error| miette::miette!("start shared supervisor host: {error}"))?;

        info!(
            socket = %args.runtime_socket.display(),
            "Shared supervisor child process ready"
        );

        let link = GatewayLink {
            endpoint: args.gateway_endpoint,
            token_source: TokenSource::Watch(token_rx),
            limits,
            identity_token_file: None,
        };
        attach_to_gateway(host, link, shared_host_shutdown()).await;
        Ok(0)
    })
}

#[cfg(unix)]
async fn shared_host_shutdown() {
    let mut sigterm =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        () = async {
            if let Some(signal) = sigterm.as_mut() {
                signal.recv().await;
            } else {
                std::future::pending::<()>().await;
            }
        } => {}
    }
}

#[cfg(unix)]
fn arm_parent_liveness(enabled: bool) -> Result<()> {
    use std::io::Read as _;
    if !enabled {
        return Ok(());
    }
    std::thread::Builder::new()
        .name("supervisor-parent-liveness".to_string())
        .spawn(move || {
            let mut stream = std::io::stdin().lock();
            let mut byte = [0_u8; 1];
            loop {
                match stream.read(&mut byte) {
                    Ok(0) | Err(_) => std::process::exit(1),
                    Ok(_) => {}
                }
            }
        })
        .map(|_| ())
        .into_diagnostic()
}

#[cfg(not(unix))]
fn arm_parent_liveness(enabled: bool) -> Result<()> {
    if enabled {
        return Err(miette::miette!(
            "parent liveness stdin is unsupported on this platform"
        ));
    }
    Ok(())
}

fn backend_descriptor(args: &Args, admitted_backend: &str) -> Result<BackendDescriptor> {
    let path = args.backend_descriptor_file.as_deref().ok_or_else(|| {
        miette::miette!("--backend-descriptor-file is required for --role=isolation-backend")
    })?;
    let payload = std::fs::read(path)
        .map_err(|error| miette::miette!("read backend descriptor {}: {error}", path.display()))?;
    Ok(BackendDescriptor {
        backend_name: admitted_backend.to_string(),
        payload,
    })
}

fn read_boundary_launch(
    path: &Path,
) -> Result<openshell_sandbox_backend::delegated::DelegatedLaunch> {
    use std::io::Read as _;
    let file = std::fs::File::open(path)
        .map_err(|error| miette::miette!("read boundary launch metadata: {error}"))?;
    let mut bytes = Vec::new();
    file.take(MAX_BOUNDARY_LAUNCH_BYTES as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| miette::miette!("read boundary launch metadata: {error}"))?;
    if bytes.len() > MAX_BOUNDARY_LAUNCH_BYTES {
        return Err(miette::miette!("boundary launch metadata exceeds 1 MiB"));
    }
    serde_json::from_slice(&bytes)
        .map_err(|error| miette::miette!("decode boundary launch metadata: {error}"))
}

fn backend_setup(
    args: &Args,
    admitted_backend: &str,
) -> Result<Box<dyn openshell_supervisor::backend_setup::BackendSetup>> {
    use openshell_supervisor::backend_setup::{BackendRegistrations, OpenShellBackendSetup};
    let registrations = match &args.isolation_backends_file {
        Some(path) => {
            let bytes = std::fs::read(path).map_err(|error| {
                miette::miette!("read isolation backend registrations: {error}")
            })?;
            let registrations: BackendRegistrations =
                serde_json::from_slice(&bytes).map_err(|error| {
                    miette::miette!("decode isolation backend registrations: {error}")
                })?;
            registrations.validate()?;
            registrations
        }
        None => BackendRegistrations::default(),
    };
    if admitted_backend == openshell_sandbox_backend::BACKEND_NAME {
        if args.boundary_launch_file.is_some() {
            return Err(miette::miette!(
                "--boundary-launch-file is only valid for a registered external backend"
            ));
        }
        return Ok(Box::new(OpenShellBackendSetup));
    }
    if !registrations
        .backends
        .iter()
        .any(|backend| backend.name == admitted_backend)
    {
        return Err(miette::miette!(
            "isolation backend {admitted_backend:?} is not registered"
        ));
    }
    let path = args.boundary_launch_file.as_ref().ok_or_else(|| {
        miette::miette!("--boundary-launch-file is required for a registered external backend")
    })?;
    let launch = read_boundary_launch(path)?;
    Ok(Box::new(registrations.resolve(admitted_backend, launch)?))
}

fn auth_bundle(args: &Args) -> Result<SupervisorAuthBundle> {
    let path = args.auth_bundle_file.as_deref().ok_or_else(|| {
        miette::miette!("--auth-bundle-file is required for --role=isolation-backend")
    })?;
    let bytes = std::fs::read(path).map_err(|error| {
        miette::miette!(
            "read supervisor authentication bundle {}: {error}",
            path.display()
        )
    })?;
    let bundle = serde_json::from_slice::<SupervisorAuthBundle>(&bytes)
        .map_err(|error| miette::miette!("decode supervisor authentication bundle: {error}"))?;
    bundle
        .validate()
        .map_err(|error| miette::miette!("validate supervisor authentication bundle: {error}"))?;
    Ok(bundle)
}

fn validate_role_arguments(args: &Args) -> Result<()> {
    match args.role {
        SupervisorRole::IsolationBackend => {
            if args.backend_descriptor_file.is_none() {
                return Err(miette::miette!(
                    "--backend-descriptor-file is required for --role=isolation-backend"
                ));
            }
            if args.auth_bundle_file.is_none() {
                return Err(miette::miette!(
                    "--auth-bundle-file is required for --role=isolation-backend"
                ));
            }
            if args.listen.is_some() {
                return Err(miette::miette!(
                    "--listen is only valid with --role=network-proxy"
                ));
            }
            if args.tls_dir.is_some() {
                return Err(miette::miette!(
                    "--tls-dir is only valid with --role=network-proxy"
                ));
            }
        }
        SupervisorRole::NetworkProxy => {
            if args.isolation_backends_file.is_some()
                || args.boundary_launch_file.is_some()
                || args.backend_descriptor_file.is_some()
                || args.auth_bundle_file.is_some()
                || args.sandbox_id.is_some()
                || args.sandbox.is_some()
                || args.openshell_endpoint.is_some()
                || args.ssh_socket_path.is_some()
                || args.health_socket_path.is_some()
                || args.health_port.is_some()
                || args.main_exit_marker.is_some()
                || args.parent_liveness_stdin
            {
                return Err(miette::miette!(
                    "--role=network-proxy does not use sandbox identity, gateway, runtime, or process-control arguments"
                ));
            }
            if !args.command.is_empty()
                || args.workdir.is_some()
                || args.interactive
                || args.timeout != 0
            {
                return Err(miette::miette!(
                    "--role=network-proxy does not launch or manage a workload"
                ));
            }
            if args.policy_rules.is_none() || args.policy_data.is_none() {
                return Err(miette::miette!(
                    "--policy-rules and --policy-data are required for --role=network-proxy"
                ));
            }
        }
    }
    Ok(())
}

fn validate_main_exit_marker(marker: Option<&Path>) -> Result<()> {
    if let Some(marker) = marker
        && !marker.is_absolute()
    {
        return Err(miette::miette!(
            "--main-exit-marker must be an absolute path"
        ));
    }
    Ok(())
}

#[derive(Clone, Copy, Default)]
struct BundleExportSettings<'a> {
    traces: ExportSettings<'a>,
    ocsf: ExportSettings<'a>,
}

fn bundle_export_settings(
    auth: Option<&SupervisorAuthBundle>,
    traces_protocol: OtlpProtocol,
    ocsf_protocol: OtlpProtocol,
) -> BundleExportSettings<'_> {
    fn settings(
        protocol: OtlpProtocol,
        credentials: OtlpExportCredentials<'_>,
    ) -> ExportSettings<'_> {
        ExportSettings {
            protocol,
            headers: credentials.headers.map(SecretOtlpHeaders::expose_secret),
            tls: credentials.tls,
        }
    }
    BundleExportSettings {
        traces: settings(
            traces_protocol,
            auth.map(SupervisorAuthBundle::traces_otlp)
                .unwrap_or_default(),
        ),
        ocsf: settings(
            ocsf_protocol,
            auth.map(SupervisorAuthBundle::ocsf_otlp)
                .unwrap_or_default(),
        ),
    }
}

#[derive(Clone, Copy, Default)]
struct ExportSettings<'a> {
    protocol: OtlpProtocol,
    headers: Option<&'a str>,
    tls: Option<&'a OtlpTlsMaterial>,
}

fn target(
    config: &openshell_otel::OtlpExportConfig<'_>,
    settings: ExportSettings<'_>,
) -> std::result::Result<openshell_otel::OtlpTarget, openshell_otel::SetupError> {
    let transport = openshell_otel::CollectorTransport {
        protocol: settings.protocol.into(),
        headers: settings
            .headers
            .map(openshell_otel::parse_otlp_headers)
            .unwrap_or_default(),
        tls: settings
            .tls
            .map(OtlpTlsMaterial::otlp_tls)
            .transpose()?
            .unwrap_or_default(),
    };
    Ok(openshell_otel::OtlpTarget::new(config)?.with_transport(&transport))
}

fn start_ocsf_export(
    config: Option<openshell_otel::OtlpExportConfig<'_>>,
    settings: ExportSettings<'_>,
) -> (
    Option<openshell_otel::OcsfOtlp>,
    Option<openshell_otel::SetupError>,
) {
    let Some(config) = config else {
        return (None, None);
    };
    let started = target(&config, settings).and_then(|target| {
        Ok(openshell_otel::OcsfOtlp::start(
            target.log_exporter()?,
            target.resource().clone(),
        ))
    });
    match started {
        Ok(export) => (Some(export), None),
        Err(error) => (None, Some(error)),
    }
}

fn start_trace_export(
    config: Option<openshell_otel::OtlpExportConfig<'_>>,
    settings: ExportSettings<'_>,
) -> (
    Option<openshell_otel::SdkTracerProvider>,
    Option<openshell_otel::SetupError>,
) {
    match config.map(|config| target(&config, settings)?.tracer_provider()) {
        None => (None, None),
        Some(Ok(provider)) => (Some(provider), None),
        Some(Err(error)) => (None, Some(error)),
    }
}

fn supervisor_resource_attributes(
    sandbox_id: Option<&str>,
    gateway_name: Option<&str>,
) -> Vec<opentelemetry::KeyValue> {
    sandbox_id
        .map(|id| opentelemetry::KeyValue::new("openshell.sandbox.id", id.to_string()))
        .into_iter()
        .chain(openshell_otel::gateway_resource_attributes(
            gateway_name,
            None,
        ))
        .collect()
}

fn supervisor_exit(result: Result<i32>) -> Result<i32> {
    use openshell_core::driver_utils::SUPERVISOR_EXIT_WORKSPACE_VALIDATION_FAILED;
    match result {
        Ok(SUPERVISOR_EXIT_WORKSPACE_VALIDATION_FAILED) => Ok(1),
        Err(error)
            if error
                .downcast_ref::<openshell_supervisor::WorkspaceValidationFailed>()
                .is_some() =>
        {
            error!(error = ?error, "Image workspace validation failed");
            Ok(SUPERVISOR_EXIT_WORKSPACE_VALIDATION_FAILED)
        }
        other => other,
    }
}
