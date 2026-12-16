// SPDX-License-Identifier: Apache-2.0

//! Hidden re-exec child process protocol and lifecycle supervision for the
//! shared supervisor host.
//!
//! Both ends of the bootstrap wire protocol live here: the parent spawns
//! `openshelld` with [`CHILD_ENV`] set, writes one [`SharedSupervisorBootstrap`]
//! JSON line to stdin, and reads one [`SharedSupervisorReady`] JSON line from
//! stdout carrying the ephemerally bound loopback runtime listener address.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use miette::IntoDiagnostic as _;
use openshell_core::{Error, Result};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::watch;
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::Layer as _;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;

use super::{stopped_signal, wait_backoff};

/// Set in the hidden child process's environment to enter
/// [`run_shared_from_stdin`].
pub const CHILD_ENV: &str = "_OPENSHELLD_INTERNAL_SHARED_SUPERVISOR";

const RESPAWN_BACKOFF: Duration = Duration::from_secs(1);
const CHILD_READY_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_SHARED_BOOTSTRAP_BYTES: usize = 64 * 1024;

#[derive(Serialize, Deserialize)]
pub struct SharedSupervisorBootstrap {
    pub gateway_endpoint: String,
    pub token_file: PathBuf,
    pub instance_root: PathBuf,
    pub log_level: String,
    pub max_instances_per_member: usize,
    pub ipv6_egress: openshell_core::SupervisorIpv6EgressConfig,
}

#[derive(Serialize, Deserialize)]
struct SharedSupervisorReady {
    runtime_address: SocketAddr,
}

pub struct ChildSpec {
    pub exe: PathBuf,
    pub bootstrap: SharedSupervisorBootstrap,
    pub tls_ca: Option<PathBuf>,
}

pub struct RunningChild {
    child: Child,
    /// Held open for parent-liveness detection: closing stdin makes the child
    /// exit cleanly if `openshelld` exits or crashes.
    liveness: ChildStdin,
    pub runtime_address: SocketAddr,
}

impl ChildSpec {
    pub async fn spawn_and_wait_ready(&self) -> Result<RunningChild> {
        let mut command = Command::new(&self.exe);
        command
            .env(CHILD_ENV, "1")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .kill_on_drop(true);
        if let Some(ca) = &self.tls_ca {
            command.env(openshell_core::sandbox_env::TLS_CA, ca);
        }
        let mut child = command
            .spawn()
            .map_err(|error| Error::execution(format!("spawn shared supervisor child: {error}")))?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| Error::execution("missing piped stdin on shared supervisor child"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| Error::execution("missing piped stdout on shared supervisor child"))?;

        let mut encoded = serde_json::to_vec(&self.bootstrap).map_err(|error| {
            Error::execution(format!("encode shared supervisor bootstrap: {error}"))
        })?;
        encoded.push(b'\n');
        stdin.write_all(&encoded).await.map_err(|error| {
            Error::execution(format!("write shared supervisor bootstrap: {error}"))
        })?;
        stdin.flush().await.map_err(|error| {
            Error::execution(format!("flush shared supervisor bootstrap: {error}"))
        })?;

        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let read = tokio::time::timeout(CHILD_READY_TIMEOUT, reader.read_line(&mut line))
            .await
            .map_err(|_| {
                Error::execution(format!(
                    "shared supervisor child did not report readiness within {CHILD_READY_TIMEOUT:?}"
                ))
            })?
            .map_err(|error| {
                Error::execution(format!("read shared supervisor readiness: {error}"))
            })?;
        if read == 0 {
            return Err(Error::execution(
                "shared supervisor child exited before reporting its runtime address",
            ));
        }
        let ready: SharedSupervisorReady = serde_json::from_str(line.trim()).map_err(|error| {
            Error::execution(format!("decode shared supervisor readiness: {error}"))
        })?;

        Ok(RunningChild {
            child,
            liveness: stdin,
            runtime_address: ready.runtime_address,
        })
    }
}

pub async fn supervise_child(
    spec: ChildSpec,
    initial: RunningChild,
    addr_tx: watch::Sender<Option<SocketAddr>>,
    mut stopped: watch::Receiver<bool>,
) {
    let mut current = Some(initial);
    loop {
        let mut running = if let Some(running) = current.take() {
            running
        } else {
            match spec.spawn_and_wait_ready().await {
                Ok(running) => {
                    info!(
                        runtime_address = %running.runtime_address,
                        "Respawned the shared supervisor"
                    );
                    addr_tx.send_replace(Some(running.runtime_address));
                    running
                }
                Err(error) => {
                    warn!(%error, "could not restart the shared supervisor; retrying");
                    if wait_backoff(&mut stopped, RESPAWN_BACKOFF).await {
                        return;
                    }
                    continue;
                }
            }
        };

        tokio::select! {
            status = running.child.wait() => {
                warn!(?status, "shared supervisor exited; restarting");
            }
            () = stopped_signal(&mut stopped) => {
                let _ = running.child.start_kill();
                let _ = running.child.wait().await;
                return;
            }
        }
        drop(running.liveness);
        if wait_backoff(&mut stopped, RESPAWN_BACKOFF).await {
            return;
        }
    }
}

/// Entrypoint for the hidden shared supervisor child process.
pub fn run_shared_from_stdin() -> miette::Result<()> {
    use std::io::{BufRead as _, Read as _, Write as _};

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

    let nat64_prefixes = bootstrap
        .ipv6_egress
        .parsed_nat64_prefixes()
        .map_err(|error| miette::miette!("invalid shared supervisor nat64_prefixes: {error}"))?;
    let policy_dns_ipv6_egress = bootstrap
        .ipv6_egress
        .policy_dns_ipv6_egress
        .unwrap_or_default();

    openshell_ocsf::register_trace_correlation_extractor(
        openshell_otel::current_ocsf_trace_correlation,
    );
    openshell_crypto::tls::ensure_default_provider();

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .into_diagnostic()?;

    runtime.block_on(async move {
        let console_filter = EnvFilter::try_from_default_env()
            .unwrap_or_else(|_| EnvFilter::new(&bootstrap.log_level));
        let console_layer = tracing_subscriber::fmt::layer()
            .with_writer(std::io::stderr)
            .with_ansi(false)
            .with_filter(console_filter);

        tracing_subscriber::registry()
            .with(console_layer)
            .with(openshell_supervisor_process::log_push::LogPushLayer::thread_bound())
            .with(
                openshell_ocsf::OcsfShorthandLayer::new(
                    openshell_supervisor::sandbox_instance_host::SandboxInstanceDenialWriter,
                )
                .with_non_ocsf(false)
                .with_filter(tracing_subscriber::filter::LevelFilter::INFO),
            )
            .init();

        let limits = openshell_supervisor_control::PoolLimits::new(
            bootstrap.max_instances_per_member,
            openshell_supervisor_control::DEFAULT_MAX_MEMBERS_PER_GATEWAY,
        )
        .into_diagnostic()?;

        let host = openshell_supervisor::shared_host::SharedHost::start(
            openshell_supervisor::shared_host::SharedHostConfig {
                gateway_endpoint: bootstrap.gateway_endpoint.clone(),
                instance_root: bootstrap.instance_root,
                runtime_listen: SocketAddr::from(([127, 0, 0, 1], 0)),
                removal_grace: openshell_supervisor_control::INSTANCE_REMOVAL_GRACE,
                attach_request_timeout: Duration::from_secs(300),
                pool: openshell_supervisor::shared_host::PoolIdentity {
                    member_id: "openshelld".to_string(),
                    runtime_address: SocketAddr::from(([127, 0, 0, 1], 1)),
                },
                limits,
                policy_dns_ipv6_egress,
                nat64_prefixes,
            },
        )?;

        let runtime_address = host.runtime_addr();
        let ready = SharedSupervisorReady { runtime_address };
        let mut stdout = std::io::stdout().lock();
        let mut encoded = serde_json::to_vec(&ready).into_diagnostic()?;
        encoded.push(b'\n');
        stdout.write_all(&encoded).into_diagnostic()?;
        stdout.flush().into_diagnostic()?;
        drop(stdout);

        info!(%runtime_address, "Shared supervisor ready");

        let (stop, stopped) = watch::channel(false);
        let attachment = tokio::spawn(openshell_supervisor::shared_host::attach_to_gateway(
            host.clone(),
            openshell_supervisor::shared_host::GatewayLink {
                endpoint: bootstrap.gateway_endpoint,
                token_file: bootstrap.token_file,
                limits,
                identity_token_file: None,
            },
            async move {
                let mut stopped = stopped;
                let _ = stopped.wait_for(|stop| *stop).await;
            },
        ));

        // The parent holds our stdin open; EOF means it exited or crashed.
        let parent_gone = tokio::task::spawn_blocking(move || {
            let mut sink = [0_u8; 64];
            while matches!(reader.read(&mut sink), Ok(n) if n > 0) {}
        });
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .into_diagnostic()?;
        tokio::select! {
            _ = parent_gone => {}
            _ = terminate.recv() => {}
        }
        stop.send_replace(true);
        let _ = attachment.await;
        host.shut_down().await;
        Ok(())
    })
}
