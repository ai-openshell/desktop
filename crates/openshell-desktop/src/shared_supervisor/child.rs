// SPDX-License-Identifier: Apache-2.0

//! Hidden re-exec child process protocol and lifecycle supervision for the
//! shared supervisor host.
//!
//! Both ends of the bootstrap wire protocol live here: the parent spawns
//! `openshelld` with [`CHILD_ENV`] set, writes one [`SharedSupervisorBootstrap`]
//! JSON line to stdin, and reads one [`SharedSupervisorReady`] JSON line from
//! stdout carrying the ephemerally bound loopback runtime listener address.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use miette::IntoDiagnostic as _;
use openshell_container_runtime::process_group::isolate_from_terminal_signals;
use openshell_core::{Error, Result};
use openshell_supervisor_control::SandboxInstancePhaseReport;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{info, warn};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::Layer as _;
use tracing_subscriber::layer::SubscriberExt as _;
use tracing_subscriber::util::SubscriberInitExt as _;

use crate::shared_supervisor::{stopped_signal, wait_backoff};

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

#[derive(Serialize, Deserialize)]
enum ChildCommand {
    WaitRemoved { id: u64, route: String },
}

#[derive(Serialize, Deserialize)]
enum ChildReply {
    Removed { id: u64, confirmed: bool },
}

pub struct ChildSpec {
    pub exe: PathBuf,
    pub bootstrap: SharedSupervisorBootstrap,
    pub tls_ca: Option<PathBuf>,
}

/// Control handle to the currently running shared supervisor child process.
///
/// Dropping the last clone closes the child's stdin, which signals it to exit
/// cleanly if `openshelld` exits or crashes.
pub struct ChildControl {
    commands: mpsc::UnboundedSender<ChildCommand>,
    pending: Arc<Mutex<HashMap<u64, oneshot::Sender<bool>>>>,
    next_id: AtomicU64,
}

impl ChildControl {
    /// Queue a removal waiter on the child before withdrawing the route so the
    /// child observes the hosted route before reconciliation removes it.
    pub fn begin_wait_removed(&self, route: String) -> Option<(u64, oneshot::Receiver<bool>)> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id, tx);
        if self
            .commands
            .send(ChildCommand::WaitRemoved { id, route })
            .is_err()
        {
            self.pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&id);
            return None;
        }
        Some((id, rx))
    }

    /// Wait up to `grace` for a queued removal waiter to confirm orderly
    /// teardown of its route.
    pub async fn finish_wait_removed(
        &self,
        id: u64,
        rx: oneshot::Receiver<bool>,
        grace: Duration,
    ) -> bool {
        if let Ok(Ok(confirmed)) = tokio::time::timeout(grace, rx).await {
            confirmed
        } else {
            self.pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&id);
            false
        }
    }
}

pub struct RunningChild {
    child: Child,
    pub control: Arc<ChildControl>,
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
        // Stopping a sandbox in order needs this child, so Ctrl+C on the gateway
        // must not end it first. It still exits when its stdin closes.
        isolate_from_terminal_signals(command.as_std_mut());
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

        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<ChildCommand>();
        let pending: Arc<Mutex<HashMap<u64, oneshot::Sender<bool>>>> =
            Arc::new(Mutex::new(HashMap::new()));

        tokio::spawn(async move {
            while let Some(command) = cmd_rx.recv().await {
                let Ok(mut payload) = serde_json::to_vec(&command) else {
                    continue;
                };
                payload.push(b'\n');
                if stdin.write_all(&payload).await.is_err() || stdin.flush().await.is_err() {
                    break;
                }
            }
        });

        let pending_reader = Arc::clone(&pending);
        tokio::spawn(async move {
            let mut reply_line = String::new();
            loop {
                reply_line.clear();
                match reader.read_line(&mut reply_line).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if let Ok(ChildReply::Removed { id, confirmed }) =
                            serde_json::from_str::<ChildReply>(reply_line.trim())
                            && let Some(waiter) = pending_reader
                                .lock()
                                .unwrap_or_else(std::sync::PoisonError::into_inner)
                                .remove(&id)
                        {
                            let _ = waiter.send(confirmed);
                        }
                    }
                }
            }
            pending_reader
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear();
        });

        Ok(RunningChild {
            child,
            control: Arc::new(ChildControl {
                commands: cmd_tx,
                pending,
                next_id: AtomicU64::new(1),
            }),
            runtime_address: ready.runtime_address,
        })
    }
}

pub async fn supervise_child(
    spec: ChildSpec,
    initial: RunningChild,
    addr_tx: watch::Sender<Option<SocketAddr>>,
    control_tx: watch::Sender<Option<Arc<ChildControl>>>,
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
                    control_tx.send_replace(Some(Arc::clone(&running.control)));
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
                control_tx.send_replace(None);
                let _ = running.child.start_kill();
                let _ = running.child.wait().await;
                return;
            }
        }
        control_tx.send_replace(None);
        drop(running.control);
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

        let (reply_tx, mut reply_rx) = mpsc::unbounded_channel::<ChildReply>();
        tokio::task::spawn_blocking(move || {
            let mut stdout = std::io::stdout().lock();
            while let Some(reply) = reply_rx.blocking_recv() {
                let Ok(mut payload) = serde_json::to_vec(&reply) else {
                    continue;
                };
                payload.push(b'\n');
                if stdout.write_all(&payload).is_err() || stdout.flush().is_err() {
                    break;
                }
            }
        });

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

        // The parent holds our stdin open for commands and liveness; EOF means
        // the parent exited or crashed.
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<ChildCommand>();
        tokio::task::spawn_blocking(move || {
            let mut cmd_line = String::new();
            loop {
                cmd_line.clear();
                match reader.read_line(&mut cmd_line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if let Ok(command) = serde_json::from_str::<ChildCommand>(cmd_line.trim())
                            && cmd_tx.send(command).is_err()
                        {
                            break;
                        }
                    }
                }
            }
        });

        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
                .into_diagnostic()?;
        loop {
            tokio::select! {
                command = cmd_rx.recv() => {
                    let Some(command) = command else {
                        break;
                    };
                    match command {
                        ChildCommand::WaitRemoved { id, route } => {
                            let host = host.clone();
                            let reply_tx = reply_tx.clone();
                            tokio::spawn(async move {
                                let confirmed = wait_for_route_removed(&host, &route).await;
                                let _ = reply_tx.send(ChildReply::Removed { id, confirmed });
                            });
                        }
                    }
                }
                _ = terminate.recv() => break,
            }
        }
        stop.send_replace(true);
        let _ = attachment.await;
        host.shut_down().await;
        Ok(())
    })
}

async fn wait_for_route_removed(
    host: &openshell_supervisor::shared_host::SharedHost,
    route: &str,
) -> bool {
    let mut changes = host.changes();
    let mut observed = false;
    loop {
        match host.status(route) {
            None => return observed,
            Some(status) if status.phase.is_terminal() => {
                return matches!(status.phase, SandboxInstancePhaseReport::Exited { .. });
            }
            Some(status) if status.phase == SandboxInstancePhaseReport::Stopping => {
                // Join the removal already started by `reconcile` so we learn
                // whether orderly teardown completed or timed out.
                return match host.remove(route).await {
                    Some(final_status) => {
                        matches!(
                            final_status.phase,
                            SandboxInstancePhaseReport::Exited { .. }
                        )
                    }
                    None => observed,
                };
            }
            Some(_) => {
                observed = true;
                if changes.changed().await.is_err() {
                    return false;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    /// A child that reports readiness, then runs until its stdin closes.
    async fn spawn_stand_in(dir: &std::path::Path) -> RunningChild {
        let exe = dir.join("child");
        std::fs::write(
            &exe,
            "#!/bin/sh\nread -r bootstrap\necho '{\"runtime_address\":\"127.0.0.1:1\"}'\nexec cat\n",
        )
        .unwrap();
        std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
        ChildSpec {
            exe,
            bootstrap: SharedSupervisorBootstrap {
                gateway_endpoint: "https://127.0.0.1:1".to_string(),
                token_file: dir.join("token"),
                instance_root: dir.to_path_buf(),
                log_level: "info".to_string(),
                max_instances_per_member: 1,
                ipv6_egress: openshell_core::SupervisorIpv6EgressConfig::default(),
            },
            tls_ca: None,
        }
        .spawn_and_wait_ready()
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn child_leads_its_own_process_group_and_exits_when_stdin_closes() {
        let dir = tempfile::tempdir().unwrap();
        let mut running = spawn_stand_in(dir.path()).await;

        let pid = running.child.id().unwrap().cast_signed();
        // SAFETY: `getpgid` has no memory-safety preconditions.
        #[allow(unsafe_code)]
        let group = unsafe { libc::getpgid(pid) };
        assert_eq!(group, pid, "Ctrl+C must not reach the shared supervisor");

        drop(running.control);
        tokio::time::timeout(Duration::from_secs(10), running.child.wait())
            .await
            .expect("the child must exit when the gateway closes its stdin")
            .unwrap();
    }

    #[tokio::test]
    async fn wait_for_route_removed_does_not_confirm_unobserved_route() {
        openshell_crypto::tls::ensure_default_provider();
        let dir = tempfile::tempdir().unwrap();
        let limits = openshell_supervisor_control::PoolLimits::new(
            4,
            openshell_supervisor_control::DEFAULT_MAX_MEMBERS_PER_GATEWAY,
        )
        .unwrap();
        let host = openshell_supervisor::shared_host::SharedHost::start(
            openshell_supervisor::shared_host::SharedHostConfig {
                gateway_endpoint: "https://127.0.0.1:1".to_string(),
                instance_root: dir.path().to_path_buf(),
                runtime_listen: SocketAddr::from(([127, 0, 0, 1], 0)),
                removal_grace: Duration::from_secs(1),
                attach_request_timeout: Duration::from_secs(5),
                pool: openshell_supervisor::shared_host::PoolIdentity {
                    member_id: "test-replacement".to_string(),
                    runtime_address: SocketAddr::from(([127, 0, 0, 1], 1)),
                },
                limits,
                policy_dns_ipv6_egress: openshell_core::PolicyDnsIpv6Egress::default(),
                nat64_prefixes: Vec::new(),
            },
        )
        .unwrap();

        assert!(
            !wait_for_route_removed(&host, "rt-0123456789abcdef0123456789abcdef").await,
            "a replacement child that never hosted the route must not confirm teardown"
        );
        host.shut_down().await;
    }
}
