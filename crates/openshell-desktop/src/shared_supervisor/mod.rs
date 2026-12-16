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
//!   dialing its own control endpoint (a per-sandbox Unix socket or guest-scoped
//!   host vsock port); `openshelld` serves that endpoint and forwards each
//!   connection to the live child with the sandbox's route preface, so the
//!   endpoint a sandbox can reach identifies it.

mod child;
mod proxy;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use openshell_container_runtime::shared_supervisor::{
    SharedControlEndpoint, SharedLaunch, SharedSupervisor, SharedSupervisorError,
    SharedSupervisorFuture, ensure_dir_mode, runtime_state_root_bounded, validated_sandbox_path,
    write_private_file_atomic,
};
use openshell_core::{Error, Result};
use openshell_sandbox_backend::boundary_protocol::SandboxTransport;
use openshell_sandbox_backend::runtime_routed::new_route_handle;
use openshell_supervisor_control::{
    LaunchError, ProxyCaMaterial, RegistrationTraceContext, SandboxInstanceRegistration, SecretPem,
    SharedSupervision,
};
use openshell_supervisor_network::l7::tls::SandboxCa;
use tokio::sync::watch;
use tracing::{info, warn};

pub use self::child::{CHILD_ENV, run_shared_from_stdin};
use self::child::{ChildSpec, SharedSupervisorBootstrap, supervise_child};
use self::proxy::{ControlProxy, StagedControlProxy};

const SUPERVISOR_AUTHORITY: &str = "openshell-supervisor.internal";
/// Worst-case suffix below the shared supervisor root is
/// `/s/<36-byte-uuid>/control.sock` (52 bytes) or
/// `/p/i/rt-<32-hex>/ssh.sock` (49 bytes). Keep the root short enough that
/// every Unix socket path stays below Linux's 108-byte `sun_path` limit.
const MAX_SOCKET_ROOT_BYTES: usize = 50;

/// Startup inputs for [`DesktopSharedSupervisor`].
pub struct SharedSupervisorStartConfig {
    pub gateway_endpoint: String,
    pub tls_ca: Option<PathBuf>,
    pub additional_ca_bundle: Option<String>,
    pub log_level: String,
    pub ipv6_egress: openshell_core::SupervisorIpv6EgressConfig,
}

struct Instance {
    route: String,
    proxy: ControlProxy,
}

/// Managed shared supervisor child and its per-sandbox control proxies.
///
/// Owned by the active compute driver rather than a process-global singleton so
/// shutdown and multi-instance tests stay isolated.
pub struct DesktopSharedSupervisor {
    supervision: SharedSupervision,
    runtime_address: watch::Receiver<Option<SocketAddr>>,
    socket_root: PathBuf,
    additional_ca_bundle: Option<String>,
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
        let root = runtime_state_root_bounded("os-s", Some(MAX_SOCKET_ROOT_BYTES));
        let socket_root = root.join("s");
        let private = root.join("p");
        let instance_root = private.join("i");
        for (dir, mode) in [
            (&root, 0o711),
            (&socket_root, 0o711),
            (&private, 0o700),
            (&instance_root, 0o700),
        ] {
            ensure_dir_mode(dir, mode)
                .map_err(|error| Error::execution(format!("prepare {}: {error}", dir.display())))?;
        }

        let token_file = private.join("supervisor-token");
        let exe = std::env::current_exe()
            .map_err(|error| Error::execution(format!("resolve openshelld path: {error}")))?;
        let (stop, stopped) = watch::channel(false);
        let (addr_tx, addr_rx) = watch::channel(None);

        let bootstrap = SharedSupervisorBootstrap {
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
            additional_ca_bundle: config.additional_ca_bundle,
            instances: Mutex::new(HashMap::new()),
            stop,
        })
    }

    fn registration(
        &self,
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
            additional_ca_bundle: self.additional_ca_bundle.clone(),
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
        ensure_dir_mode(&dir, 0o711).map_err(|error| {
            SharedSupervisorError::Internal(format!("prepare {}: {error}", dir.display()))
        })?;
        Ok(dir)
    }

    fn forget(&self, sandbox_id: &str) {
        self.withdraw(sandbox_id);
        if let Ok(dir) = validated_sandbox_path(&self.socket_root, sandbox_id) {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    fn launch(
        &self,
        launch: SharedLaunch,
        endpoint: SharedControlEndpoint,
    ) -> SharedSupervisorFuture<'_, ()> {
        Box::pin(async move {
            let sandbox_id = launch.sandbox_id.clone();
            let route = new_route_handle();
            let registration = self.registration(launch, &route)?;

            // Bind the new endpoint before placement so any existing live
            // endpoint for this sandbox stays intact if placement fails.
            let staged =
                StagedControlProxy::bind(endpoint, self.runtime_address.clone(), route.clone())?;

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
                .insert(sandbox_id.clone(), Instance { route, proxy });
            if let Some(previous) = previous {
                self.supervision.withdraw(&previous.route);
                previous.proxy.stop_without_unlink();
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
            info!(sandbox_id, "Withdrew sandbox from the shared supervisor");
        }
    }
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

pub(crate) async fn stopped_signal(stopped: &mut watch::Receiver<bool>) {
    let _ = stopped.wait_for(|stop| *stop).await;
}

pub(crate) async fn wait_backoff(stopped: &mut watch::Receiver<bool>, delay: Duration) -> bool {
    let stop_signaled = tokio::select! {
        () = stopped_signal(stopped) => true,
        () = tokio::time::sleep(delay) => false,
    };
    stop_signaled || *stopped.borrow()
}
