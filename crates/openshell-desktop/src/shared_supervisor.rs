// SPDX-License-Identifier: Apache-2.0

//! Managed child-process multi-tenant supervisor for desktop sandboxes.
//!
//! - `openshelld` re-execs itself as a hidden child process
//!   (`_OPENSHELLD_INTERNAL_SHARED_SUPERVISOR=1`) running `SharedHost`, a pool
//!   member with an ephemeral loopback TCP runtime listener. Bootstrap config
//!   travels over stdin and the bound listener address returns over stdout, so
//!   no CLI flags are exposed and no loopback port is pre-reserved.
//! - Drivers register each sandbox generation through [`SharedSupervisor`]
//!   instead of starting a supervisor per sandbox. The sandbox runtime keeps
//!   dialing its own Unix socket; `openshelld` serves that socket and forwards
//!   each connection to the live child with the sandbox's route preface, so
//!   the socket a sandbox can reach identifies it.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use openshell_container_runtime::shared_supervisor::{
    SharedLaunch, SharedSupervisor, SharedSupervisorError, SharedSupervisorFuture,
    validated_sandbox_path, write_private_file_atomic,
};
use openshell_core::{Error, Result};
use openshell_sandbox_backend::boundary_protocol::SandboxTransport;
use openshell_sandbox_backend::runtime_routed::{encode_route_preface, new_route_handle};
use openshell_supervisor_control::{
    LaunchError, ProxyCaMaterial, RegistrationTraceContext, SandboxInstanceRegistration, SecretPem,
    SharedSupervision,
};
use openshell_supervisor_network::l7::tls::SandboxCa;
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tracing::{info, warn};

/// Set in the hidden child process's environment to enter
/// [`crate::supervisor::run_shared_from_stdin`].
pub const CHILD_ENV: &str = "_OPENSHELLD_INTERNAL_SHARED_SUPERVISOR";

const SUPERVISOR_AUTHORITY: &str = "openshell-supervisor.internal";
const RESPAWN_BACKOFF: Duration = Duration::from_secs(1);
const CHILD_READY_TIMEOUT: Duration = Duration::from_secs(10);

/// Startup inputs for [`DesktopSharedSupervisor`].
pub struct SharedSupervisorStartConfig {
    pub gateway_endpoint: String,
    pub tls_ca: Option<PathBuf>,
    pub log_level: String,
    pub ipv6_egress: openshell_core::SupervisorIpv6EgressConfig,
}

struct Instance {
    route: String,
    socket_path: PathBuf,
    proxy: SocketProxy,
}

/// Managed shared supervisor child and its per-sandbox control socket proxies.
///
/// Owned by the active compute driver rather than a process-global singleton so
/// shutdown and multi-instance tests stay isolated.
pub struct DesktopSharedSupervisor {
    supervision: SharedSupervision,
    runtime_address: watch::Receiver<Option<SocketAddr>>,
    socket_root: PathBuf,
    instances: Mutex<HashMap<String, Instance>>,
    stop: watch::Sender<bool>,
}

impl std::fmt::Debug for DesktopSharedSupervisor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DesktopSharedSupervisor")
            .field("runtime_address", &*self.runtime_address.borrow())
            .finish_non_exhaustive()
    }
}

impl Drop for DesktopSharedSupervisor {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
        let instances = std::mem::take(
            &mut *self
                .instances
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for (_, instance) in instances {
            instance.proxy.stop();
        }
    }
}

impl DesktopSharedSupervisor {
    /// Start the hidden shared supervisor child process and wait until its
    /// loopback runtime listener is bound and ready.
    pub async fn start(
        supervision: SharedSupervision,
        config: SharedSupervisorStartConfig,
    ) -> Result<Self> {
        let root = state_root();
        let socket_root = root.join("sock");
        let private = root.join("private");
        let instance_root = private.join("instances");
        for (dir, mode) in [
            (&root, 0o711),
            (&socket_root, 0o711),
            (&private, 0o700),
            (&instance_root, 0o700),
        ] {
            ensure_dir(dir, mode)?;
        }

        let token_file = private.join("supervisor-token");
        let exe = std::env::current_exe()
            .map_err(|error| Error::execution(format!("resolve openshelld path: {error}")))?;
        let (stop, stopped) = watch::channel(false);
        let (addr_tx, addr_rx) = watch::channel(None);

        let bootstrap = crate::supervisor::SharedSupervisorBootstrap {
            gateway_endpoint: config.gateway_endpoint,
            token_file: token_file.clone(),
            instance_root,
            log_level: config.log_level,
            max_instances_per_member: supervision
                .controller()
                .pool_limits()
                .max_instances_per_member(),
            ipv6_egress: config.ipv6_egress,
        };
        let spec = ChildSpec {
            exe,
            bootstrap,
            tls_ca: config.tls_ca,
        };

        // Write the initial token synchronously if the gateway already minted
        // one, then keep it current on every renewal.
        let credentials = supervision.credentials();
        if let Some(credential) = credentials.borrow().clone()
            && let Err(error) =
                write_private_file_atomic(&token_file, credential.token.expose_secret().as_bytes())
        {
            warn!(%error, "could not write initial shared supervisor token");
        }
        tokio::spawn(write_tokens(credentials, token_file, stopped.clone()));

        let initial = spec.spawn_and_wait_ready().await?;
        let runtime_address = initial.runtime_address;
        addr_tx.send_replace(Some(runtime_address));
        tokio::spawn(supervise_child(spec, initial, addr_tx, stopped));

        info!(
            %runtime_address,
            socket_root = %socket_root.display(),
            "Started the shared supervisor"
        );
        Ok(Self {
            supervision,
            runtime_address: addr_rx,
            socket_root,
            instances: Mutex::new(HashMap::new()),
            stop,
        })
    }

    fn registration(
        launch: SharedLaunch,
        route: &str,
    ) -> std::result::Result<SandboxInstanceRegistration, SharedSupervisorError> {
        let mut runtime_descriptor = launch.runtime_descriptor;
        runtime_descriptor.transport = SandboxTransport::RuntimeInitiatedRouted {
            authority: SUPERVISOR_AUTHORITY.to_string(),
            route: route.to_string(),
        };
        Ok(SandboxInstanceRegistration {
            route: route.to_string(),
            sandbox_id: launch.sandbox_id,
            sandbox_name: launch.sandbox_name,
            runtime_descriptor,
            auth: launch.auth,
            main_process_spec: launch.main_process_spec,
            workdir: launch.workdir,
            container_image: launch.container_image,
            proxy_ca: generate_proxy_ca()?,
            additional_ca_bundle: None,
            trace_context: RegistrationTraceContext::current(),
        })
    }
}

impl SharedSupervisor for DesktopSharedSupervisor {
    fn socket_dir(&self, sandbox_id: &str) -> std::result::Result<PathBuf, SharedSupervisorError> {
        validated_sandbox_path(&self.socket_root, sandbox_id)
    }

    fn prepare_socket_dir(
        &self,
        sandbox_id: &str,
    ) -> std::result::Result<PathBuf, SharedSupervisorError> {
        let dir = validated_sandbox_path(&self.socket_root, sandbox_id)?;
        ensure_dir(&dir, 0o711)
            .map_err(|error| SharedSupervisorError::Internal(error.to_string()))?;
        Ok(dir)
    }

    fn forget(&self, sandbox_id: &str) {
        self.withdraw(sandbox_id);
        if let Ok(dir) = validated_sandbox_path(&self.socket_root, sandbox_id) {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    fn launch<'a>(
        &'a self,
        launch: SharedLaunch,
        socket_path: &'a Path,
    ) -> SharedSupervisorFuture<'a, ()> {
        Box::pin(async move {
            let sandbox_id = launch.sandbox_id.clone();
            let route = new_route_handle();
            let registration = Self::registration(launch, &route)?;

            // Bind a staging socket first so any existing live socket for this
            // sandbox stays intact if placement fails.
            let staged =
                StagedSocketProxy::bind(socket_path, self.runtime_address.clone(), route.clone())?;

            if let Err(error) = self
                .supervision
                .launch(&registration, None, None, |_| async {
                    Ok::<(), std::convert::Infallible>(())
                })
                .await
            {
                staged.discard();
                return Err(match error {
                    LaunchError::Persist(never) => match never {},
                    LaunchError::Invalid(error) => SharedSupervisorError::InvalidRegistration(
                        format!("invalid shared registration: {error}"),
                    ),
                    LaunchError::Refused(error) => {
                        SharedSupervisorError::Unavailable(error.to_string())
                    }
                    LaunchError::Unplaced(reason) => SharedSupervisorError::Unavailable(reason),
                });
            }

            let proxy = match staged.commit() {
                Ok(proxy) => proxy,
                Err(error) => {
                    self.supervision.withdraw(&route);
                    return Err(error);
                }
            };

            let previous = self
                .instances
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .insert(
                    sandbox_id.clone(),
                    Instance {
                        route,
                        socket_path: socket_path.to_path_buf(),
                        proxy,
                    },
                );
            if let Some(previous) = previous {
                self.supervision.withdraw(&previous.route);
                previous.proxy.stop();
            }
            info!(sandbox_id, "Placed sandbox on the shared supervisor");
            Ok(())
        })
    }

    fn withdraw(&self, sandbox_id: &str) {
        let removed = self
            .instances
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(sandbox_id);
        if let Some(instance) = removed {
            self.supervision.withdraw(&instance.route);
            instance.proxy.stop();
            let _ = std::fs::remove_file(&instance.socket_path);
            info!(sandbox_id, "Withdrew sandbox from the shared supervisor");
        }
    }
}

/// Running per-sandbox Unix socket proxy whose stop signal tears down both the
/// accept loop and every in-flight forwarded connection.
struct SocketProxy {
    stop: watch::Sender<bool>,
}

impl SocketProxy {
    fn stop(self) {
        let _ = self.stop.send(true);
    }
}

/// A bound proxy listening on a sibling staging path, ready to be atomically
/// renamed onto the target socket path once placement succeeds.
struct StagedSocketProxy {
    staging_path: PathBuf,
    target_path: PathBuf,
    proxy: SocketProxy,
}

impl StagedSocketProxy {
    fn bind(
        target_path: &Path,
        runtime_address: watch::Receiver<Option<SocketAddr>>,
        route: String,
    ) -> std::result::Result<Self, SharedSupervisorError> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let preface = encode_route_preface(&route)
            .map_err(|error| SharedSupervisorError::InvalidRegistration(error.to_string()))?;
        let parent = target_path.parent().ok_or_else(|| {
            SharedSupervisorError::Internal(format!(
                "socket path has no parent directory: {}",
                target_path.display()
            ))
        })?;
        // Keep the staging filename short (shorter than `control.sock`) so it
        // never exceeds the 108-byte `sun_path` limit when `target_path` fits.
        let nonce = COUNTER.fetch_add(1, Ordering::Relaxed);
        let staging_path = parent.join(format!(".{nonce:x}.s"));
        let _ = std::fs::remove_file(&staging_path);

        let listener = tokio::net::UnixListener::bind(&staging_path).map_err(|error| {
            SharedSupervisorError::Unavailable(format!("bind {}: {error}", staging_path.display()))
        })?;
        // The sandbox runtime may run as any UID. The route and the sandbox's
        // pinned TLS identity, not the socket mode, authenticate the connection.
        if let Err(error) =
            std::fs::set_permissions(&staging_path, std::fs::Permissions::from_mode(0o666))
        {
            drop(listener);
            let _ = std::fs::remove_file(&staging_path);
            return Err(SharedSupervisorError::Internal(format!(
                "chmod {}: {error}",
                staging_path.display()
            )));
        }

        let (stop, stopped) = watch::channel(false);
        tokio::spawn(run_socket_proxy(
            listener,
            runtime_address,
            preface,
            stopped,
        ));
        Ok(Self {
            staging_path,
            target_path: target_path.to_path_buf(),
            proxy: SocketProxy { stop },
        })
    }

    fn commit(self) -> std::result::Result<SocketProxy, SharedSupervisorError> {
        if let Err(error) = std::fs::rename(&self.staging_path, &self.target_path) {
            let message = format!("install socket {}: {error}", self.target_path.display());
            self.discard();
            return Err(SharedSupervisorError::Internal(message));
        }
        Ok(self.proxy)
    }

    fn discard(self) {
        self.proxy.stop();
        let _ = std::fs::remove_file(&self.staging_path);
    }
}

async fn run_socket_proxy(
    listener: tokio::net::UnixListener,
    runtime_address: watch::Receiver<Option<SocketAddr>>,
    preface: Vec<u8>,
    mut stopped: watch::Receiver<bool>,
) {
    let mut connections = JoinSet::new();
    loop {
        let accepted = tokio::select! {
            () = stopped_signal(&mut stopped) => break,
            Some(_) = connections.join_next(), if !connections.is_empty() => continue,
            result = listener.accept() => result,
        };
        let mut inbound = match accepted {
            Ok((stream, _)) => stream,
            Err(error) => {
                warn!(%error, "shared supervisor socket accept failed");
                if wait_backoff(&mut stopped, Duration::from_millis(100)).await {
                    break;
                }
                continue;
            }
        };
        let Some(target) = *runtime_address.borrow() else {
            warn!("shared supervisor runtime address is not ready; dropping connection");
            continue;
        };
        let preface = preface.clone();
        connections.spawn(async move {
            let result = async {
                let mut outbound =
                    openshell_core::net::connect_tcp_nodelay_best_effort(target).await?;
                outbound.write_all(&preface).await?;
                tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await
            }
            .await;
            if let Err(error) = result {
                tracing::debug!(%error, "shared supervisor socket connection ended");
            }
        });
    }
    connections.shutdown().await;
}

fn generate_proxy_ca() -> std::result::Result<ProxyCaMaterial, SharedSupervisorError> {
    let ca = SandboxCa::generate()
        .map_err(|error| SharedSupervisorError::Internal(format!("generate proxy CA: {error}")))?;
    let private_key_pem = ca
        .private_key_pem()
        .map_err(|error| SharedSupervisorError::Internal(format!("serialize proxy CA: {error}")))?;
    Ok(ProxyCaMaterial {
        certificate_pem: ca.cert_pem().to_string(),
        private_key_pem: SecretPem::new(private_key_pem),
    })
}

/// Keep the child's token file current with the gateway's renewals.
async fn write_tokens(
    mut credentials: watch::Receiver<Option<openshell_supervisor_control::SupervisorCredential>>,
    token_file: PathBuf,
    mut stopped: watch::Receiver<bool>,
) {
    loop {
        tokio::select! {
            changed = credentials.changed() => if changed.is_err() { return },
            () = stopped_signal(&mut stopped) => return,
        }
        let current = credentials.borrow_and_update().clone();
        if let Some(credential) = current
            && let Err(error) =
                write_private_file_atomic(&token_file, credential.token.expose_secret().as_bytes())
        {
            warn!(%error, "could not write the shared supervisor token");
        }
    }
}

struct ChildSpec {
    exe: PathBuf,
    bootstrap: crate::supervisor::SharedSupervisorBootstrap,
    tls_ca: Option<PathBuf>,
}

struct RunningChild {
    child: Child,
    /// Held open for parent-liveness detection: closing stdin makes the child
    /// exit cleanly if `openshelld` exits or crashes.
    liveness: ChildStdin,
    runtime_address: SocketAddr,
}

impl ChildSpec {
    async fn spawn_and_wait_ready(&self) -> Result<RunningChild> {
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
        let ready: crate::supervisor::SharedSupervisorReady = serde_json::from_str(line.trim())
            .map_err(|error| {
                Error::execution(format!("decode shared supervisor readiness: {error}"))
            })?;

        Ok(RunningChild {
            child,
            liveness: stdin,
            runtime_address: ready.runtime_address,
        })
    }
}

async fn supervise_child(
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

async fn stopped_signal(stopped: &mut watch::Receiver<bool>) {
    let _ = stopped.wait_for(|stop| *stop).await;
}

async fn wait_backoff(stopped: &mut watch::Receiver<bool>, delay: Duration) -> bool {
    let stop_signaled = tokio::select! {
        () = stopped_signal(stopped) => true,
        () = tokio::time::sleep(delay) => false,
    };
    stop_signaled || *stopped.borrow()
}

fn state_root() -> PathBuf {
    // Short paths keep sandbox sockets under the 108-byte `sun_path` limit.
    if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|dir| !dir.is_empty()) {
        return PathBuf::from(runtime_dir).join("openshell-shared");
    }
    std::env::temp_dir().join(format!(
        "openshell-shared-{}",
        rustix::process::getuid().as_raw()
    ))
}

fn ensure_dir(path: &Path, mode: u32) -> Result<()> {
    std::fs::create_dir_all(path)
        .and_then(|()| std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)))
        .map_err(|error| Error::execution(format!("prepare {}: {error}", path.display())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt as _;

    #[tokio::test]
    async fn socket_proxy_prepends_route_preface_and_tears_down_active_connections() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("control.sock");
        let route = new_route_handle();
        let expected_preface = encode_route_preface(&route).unwrap();

        let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let upstream_addr = upstream.local_addr().unwrap();
        let (_addr_tx, addr_rx) = watch::channel(Some(upstream_addr));

        let proxy = StagedSocketProxy::bind(&socket_path, addr_rx, route)
            .unwrap()
            .commit()
            .unwrap();

        let mut client = tokio::net::UnixStream::connect(&socket_path).await.unwrap();
        let (mut server, _) = upstream.accept().await.unwrap();

        client.write_all(b"hello").await.unwrap();
        let mut received = vec![0_u8; expected_preface.len() + 5];
        server.read_exact(&mut received).await.unwrap();
        assert_eq!(
            &received[..expected_preface.len()],
            expected_preface.as_slice()
        );
        assert_eq!(&received[expected_preface.len()..], b"hello");

        // Stopping the proxy must tear down the active forwarded connection.
        proxy.stop();
        let mut buf = [0_u8; 8];
        let n = tokio::time::timeout(Duration::from_secs(2), server.read(&mut buf))
            .await
            .expect("active forwarded connection should close promptly on stop")
            .unwrap();
        assert_eq!(n, 0);
    }

    #[tokio::test]
    async fn discarding_staged_proxy_preserves_existing_live_socket() {
        let dir = tempfile::tempdir().unwrap();
        let socket_path = dir.path().join("control.sock");
        let upstream = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (_addr_tx, addr_rx) = watch::channel(Some(upstream.local_addr().unwrap()));

        let route_a = new_route_handle();
        let preface_a = encode_route_preface(&route_a).unwrap();
        let live = StagedSocketProxy::bind(&socket_path, addr_rx.clone(), route_a)
            .unwrap()
            .commit()
            .unwrap();

        // Simulate a failed placement for a new generation: stage then discard.
        let failed = StagedSocketProxy::bind(&socket_path, addr_rx, new_route_handle()).unwrap();
        failed.discard();

        // The original socket must still exist and forward traffic under route_a.
        let mut client = tokio::net::UnixStream::connect(&socket_path).await.unwrap();
        let (mut server, _) = upstream.accept().await.unwrap();
        client.write_all(b"still-alive").await.unwrap();
        let mut received = vec![0_u8; preface_a.len() + 11];
        server.read_exact(&mut received).await.unwrap();
        assert_eq!(&received[..preface_a.len()], preface_a.as_slice());
        assert_eq!(&received[preface_a.len()..], b"still-alive");

        live.stop();
    }
}
