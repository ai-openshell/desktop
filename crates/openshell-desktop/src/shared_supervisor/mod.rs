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
mod selinux;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use openshell_container_runtime::shared_supervisor::{
    MAX_SHARED_SOCKET_ROOT_BYTES, SHARED_SUPERVISOR_STATE_DIR_NAME, SharedControlEndpoint,
    SharedLaunch, SharedSupervisor, SharedSupervisorError, SharedSupervisorFuture, ensure_dir_mode,
    prepare_runtime_state_root, validate_owned_dir, validated_sandbox_path,
    write_private_file_atomic,
};
use openshell_core::{Error, Result};
use openshell_sandbox_backend::boundary_protocol::SandboxTransport;
use openshell_sandbox_backend::runtime_routed::new_route_handle;
use openshell_supervisor_control::{
    LaunchError, ProxyCaMaterial, RegistrationTraceContext, SandboxInstanceRegistration, SecretPem,
    SharedSupervision, SupervisorHostController,
};
use openshell_supervisor_network::l7::tls::SandboxCa;
use tokio::sync::watch;
use tracing::{info, warn};

pub use self::child::{CHILD_ENV, run_shared_from_stdin};
use self::child::{ChildControl, ChildSpec, SharedSupervisorBootstrap, supervise_child};
use self::proxy::{ControlProxy, StagedControlProxy};

const SUPERVISOR_AUTHORITY: &str = "openshell-supervisor.internal";
/// Bound on waiting for the local shared supervisor child to attach to the
/// gateway when a create or start arrives right after startup or respawn.
const PLACEMENT_READY_TIMEOUT: Duration = Duration::from_secs(10);
const PLACEMENT_READY_POLL: Duration = Duration::from_millis(50);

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
    child_control: watch::Receiver<Option<Arc<ChildControl>>>,
    socket_root: PathBuf,
    token_file: PathBuf,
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
        let _ = std::fs::remove_file(&self.token_file);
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
        static TOKEN_FILE_SEQ: AtomicU64 = AtomicU64::new(0);

        let root = prepare_runtime_state_root(
            SHARED_SUPERVISOR_STATE_DIR_NAME,
            0o711,
            Some(MAX_SHARED_SOCKET_ROOT_BYTES),
        )
        .map_err(|error| {
            Error::execution(format!("prepare shared supervisor state root: {error}"))
        })?;
        let socket_root = root.join("s");
        let private = root.join("p");
        let instance_root = private.join("i");
        for (dir, mode) in [
            (&socket_root, 0o711),
            (&private, 0o700),
            (&instance_root, 0o700),
        ] {
            ensure_dir_mode(dir, mode)
                .map_err(|error| Error::execution(format!("prepare {}: {error}", dir.display())))?;
        }

        let seq = TOKEN_FILE_SEQ.fetch_add(1, Ordering::Relaxed);
        let token_file = private.join(format!("supervisor-token-{}-{seq}", std::process::id()));
        let exe = std::env::current_exe()
            .map_err(|error| Error::execution(format!("resolve openshelld path: {error}")))?;
        let (stop, stopped) = watch::channel(false);
        let (addr_tx, addr_rx) = watch::channel(None);
        let (control_tx, control_rx) = watch::channel(None);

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
        tokio::spawn(write_tokens(
            credentials,
            token_file.clone(),
            stopped.clone(),
        ));

        let initial = spec.spawn_and_wait_ready().await?;
        let runtime_address = initial.runtime_address;
        addr_tx.send_replace(Some(runtime_address));
        control_tx.send_replace(Some(Arc::clone(&initial.control)));
        tokio::spawn(supervise_child(spec, initial, addr_tx, control_tx, stopped));

        info!(
            %runtime_address,
            socket_root = %socket_root.display(),
            "Started the shared supervisor"
        );
        Ok(Self {
            supervision,
            runtime_address: addr_rx,
            child_control: control_rx,
            socket_root,
            token_file,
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

    fn bind_control_proxy(
        &self,
        endpoint: SharedControlEndpoint,
        route: String,
    ) -> std::result::Result<StagedControlProxy, SharedSupervisorError> {
        // Only Docker and Podman bind-mount a directory under this root.
        let container_socket = matches!(
            &endpoint,
            SharedControlEndpoint::Unix(path) if path.starts_with(&self.socket_root)
        );
        let bind = || StagedControlProxy::bind(endpoint, self.runtime_address.clone(), route);
        if container_socket {
            selinux::bind_container_socket(bind)
        } else {
            bind()
        }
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
        validate_owned_dir(&self.socket_root).map_err(|error| {
            SharedSupervisorError::Internal(format!(
                "validate {}: {error}",
                self.socket_root.display()
            ))
        })?;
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
            let staged = self.bind_control_proxy(endpoint, route.clone())?;

            if let Err(error) = launch_with_readiness(
                &self.supervision,
                &registration,
                self.stop.subscribe(),
                PLACEMENT_READY_TIMEOUT,
            )
            .await
            {
                staged.discard();
                return Err(error);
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

    fn withdraw_within(
        &self,
        sandbox_id: &str,
        grace: Duration,
    ) -> SharedSupervisorFuture<'_, bool> {
        let sandbox_id = sandbox_id.to_string();
        Box::pin(async move {
            let removed = self
                .instances
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&sandbox_id);
            let Some(instance) = removed else {
                return Ok(true);
            };
            // Keep the control endpoint open while the shared supervisor stops
            // the workload and receives any guest flush acknowledgment. Queue
            // the removal waiter before withdrawing so the child observes the
            // hosted route before reconciliation removes it.
            let control = self.child_control.borrow().clone();
            let waiter = control
                .as_ref()
                .and_then(|control| control.begin_wait_removed(instance.route.clone()));
            self.supervision.withdraw(&instance.route);
            let confirmed = match (control, waiter) {
                (Some(control), Some((id, rx))) => control.finish_wait_removed(id, rx, grace).await,
                _ => false,
            };
            instance.proxy.stop();
            info!(
                sandbox_id,
                confirmed, "Withdrew sandbox from the shared supervisor"
            );
            Ok(confirmed)
        })
    }
}

fn is_placement_not_ready(controller: &SupervisorHostController, reason: &str) -> bool {
    controller.placement().is_none()
        || reason.contains("no shared supervisor replica is attached")
        || reason.contains("not ready to place sandbox instances")
}

async fn launch_with_readiness(
    supervision: &SharedSupervision,
    registration: &SandboxInstanceRegistration,
    mut stopped: watch::Receiver<bool>,
    timeout: Duration,
) -> std::result::Result<(), SharedSupervisorError> {
    registration.validate().map_err(|error| {
        SharedSupervisorError::InvalidRegistration(format!("invalid shared registration: {error}"))
    })?;
    let deadline = tokio::time::Instant::now() + timeout;
    let mut membership = supervision.controller().membership_changes();

    loop {
        match supervision
            .launch(registration, None, None, |_| async {
                Ok::<(), std::convert::Infallible>(())
            })
            .await
        {
            Ok(()) => return Ok(()),
            Err(LaunchError::Persist(never)) => match never {},
            Err(LaunchError::Invalid(error)) => {
                return Err(SharedSupervisorError::InvalidRegistration(format!(
                    "invalid shared registration: {error}"
                )));
            }
            Err(LaunchError::Refused(error)) => {
                return Err(SharedSupervisorError::Unavailable(error.to_string()));
            }
            Err(LaunchError::Unplaced(reason)) => {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if !is_placement_not_ready(supervision.controller(), &reason) || remaining.is_zero()
                {
                    return Err(SharedSupervisorError::Unavailable(reason));
                }
                let wait = remaining.min(PLACEMENT_READY_POLL);
                tokio::select! {
                    _ = membership.changed() => {}
                    () = tokio::time::sleep(wait) => {}
                    () = stopped_signal(&mut stopped) => {
                        return Err(SharedSupervisorError::Unavailable(reason));
                    }
                }
            }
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use openshell_core::jwt::{CredentialEpoch, SecretJwt, SessionRotation, SupervisorAuthBundle};
    use openshell_core::sandbox_env::MainProcessConfig;
    use openshell_core::sandbox_generation::SandboxGenerationId;
    use openshell_core::sandbox_session::SandboxSessionId;
    use openshell_isolation_interface::contract::{ProvisioningEvidence, ResolvedWorkloadIdentity};
    use openshell_sandbox_backend::boundary_protocol::{
        SandboxRuntimeDescriptor, SandboxTlsClientConfig, generate_sandbox_tls_material,
    };
    use openshell_supervisor_control::coordinator::{
        ActivationRequest, InstancePlacement, PlacementFuture, PlacementRequest,
        PreparationRelease, PreparationRequest, PreparationRetirement, PreparationRevision,
        PreparedRuntime,
    };

    use super::*;

    #[derive(Debug)]
    struct MockPlacement {
        attached: AtomicBool,
        full: AtomicBool,
        attempts: AtomicUsize,
        first_attempt: tokio::sync::Notify,
    }

    impl MockPlacement {
        fn new(attached: bool, full: bool) -> Arc<Self> {
            Arc::new(Self {
                attached: AtomicBool::new(attached),
                full: AtomicBool::new(full),
                attempts: AtomicUsize::new(0),
                first_attempt: tokio::sync::Notify::new(),
            })
        }
    }

    impl InstancePlacement for MockPlacement {
        fn place_launch(&self, _request: PlacementRequest) -> PlacementFuture {
            let attempt = self.attempts.fetch_add(1, Ordering::SeqCst);
            if attempt == 0 {
                self.first_attempt.notify_one();
            }
            let attached = self.attached.load(Ordering::SeqCst);
            let full = self.full.load(Ordering::SeqCst);
            Box::pin(async move {
                if !attached {
                    return Err("no shared supervisor replica is attached to the gateway".into());
                }
                if full {
                    return Err("sandbox capacity reached; add supervisors".into());
                }
                Ok(())
            })
        }

        fn prepare_runtime(&self, _request: PreparationRequest) -> PlacementFuture {
            Box::pin(async { Ok(()) })
        }

        fn prepared_runtimes(
            &self,
            _workspace: String,
            _routes: Vec<String>,
        ) -> PlacementFuture<Vec<PreparedRuntime>> {
            Box::pin(async { Ok(Vec::new()) })
        }

        fn release_preparation(
            &self,
            _revision: PreparationRevision,
        ) -> PlacementFuture<PreparationRelease> {
            Box::pin(async { Ok(PreparationRelease::Released) })
        }

        fn retire_preparation(
            &self,
            _retirement: PreparationRetirement,
        ) -> PlacementFuture<PreparationRelease> {
            Box::pin(async { Ok(PreparationRelease::Released) })
        }

        fn activate_runtime(
            &self,
            _request: ActivationRequest,
        ) -> PlacementFuture<openshell_supervisor_control::proto::SandboxInstanceAssignment>
        {
            Box::pin(async { Err("unused".into()) })
        }

        fn recorded(&self) -> PlacementFuture<BTreeMap<String, i64>> {
            Box::pin(async { Ok(BTreeMap::new()) })
        }

        fn record_recovered(
            &self,
            _assignment: openshell_supervisor_control::proto::SandboxInstanceAssignment,
            _member: Option<String>,
        ) -> PlacementFuture {
            Box::pin(async { Ok(()) })
        }
    }

    fn test_registration(sandbox_id: &str) -> SandboxInstanceRegistration {
        let route = new_route_handle();
        let generation = SandboxGenerationId::parse("generation-1").expect("valid generation");
        let session_id = SandboxSessionId::new();
        let tls = generate_sandbox_tls_material(session_id).expect("generate test TLS");
        SandboxInstanceRegistration {
            route: route.clone(),
            sandbox_id: sandbox_id.to_string(),
            sandbox_name: sandbox_id.to_string(),
            runtime_descriptor: SandboxRuntimeDescriptor {
                boundary_id: sandbox_id.to_string(),
                generation: generation.as_str().to_string(),
                session_id,
                transport: SandboxTransport::RuntimeInitiatedRouted {
                    authority: SUPERVISOR_AUTHORITY.to_string(),
                    route,
                },
                tls: SandboxTlsClientConfig {
                    server_name: tls.server_name,
                    trust_anchor_pem: tls.trust_anchor_pem,
                },
                workload_identity: ResolvedWorkloadIdentity::new(
                    1000,
                    1000,
                    Vec::new(),
                    "test:latest".to_string(),
                    "sha256:test".to_string(),
                )
                .expect("valid workload identity"),
                host_gateway_ip: Some(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST)),
                resource_claims: BTreeMap::new(),
                provisioning_evidence: ProvisioningEvidence::from_enforcement_evidence(
                    "generation-1",
                    b"outer-fence",
                )
                .expect("valid provisioning evidence"),
            },
            auth: SupervisorAuthBundle {
                session_id,
                runtime_generation: generation,
                session_rotation: SessionRotation::new(1).expect("valid rotation"),
                auth_epoch: CredentialEpoch::new(1).expect("valid epoch"),
                gateway_token: SecretJwt::parse("gateway.token.value").expect("valid token"),
                gateway_expires_at: 4_102_444_800,
                sandbox_token: SecretJwt::parse("sandbox.token.value").expect("valid token"),
                sandbox_expires_at: 4_102_444_800,
                ssh_host_private_key: None,
                traces_otlp_headers: None,
                ocsf_otlp_headers: None,
                agent_otlp_headers: None,
                metrics: None,
                otlp_tls: Vec::new(),
                traces_otlp_tls: None,
                ocsf_otlp_tls: None,
                agent_otlp_tls: None,
            },
            main_process_spec: MainProcessConfig::encode_driver_spec(None).unwrap(),
            workdir: Some("/sandbox".to_string()),
            container_image: "test:latest".to_string(),
            proxy_ca: generate_proxy_ca().unwrap(),
            additional_ca_bundle: None,
            trace_context: None,
        }
    }

    #[tokio::test]
    async fn launch_waits_for_member_attachment_and_fails_promptly_when_full() {
        openshell_crypto::tls::ensure_default_provider();
        let supervision = SharedSupervision::new();
        let placement = MockPlacement::new(false, false);
        supervision
            .controller()
            .install_placement(placement.clone());
        let (_stop, stopped) = watch::channel(false);

        let registration = test_registration("sb-delayed-attach");
        let releaser = placement.clone();
        let release_task = tokio::spawn(async move {
            releaser.first_attempt.notified().await;
            tokio::time::sleep(Duration::from_millis(80)).await;
            releaser.attached.store(true, Ordering::SeqCst);
        });

        launch_with_readiness(
            &supervision,
            &registration,
            stopped.clone(),
            Duration::from_secs(2),
        )
        .await
        .expect("launch should succeed once the local member attaches within the deadline");
        release_task.await.unwrap();
        assert!(
            placement.attempts.load(Ordering::SeqCst) >= 2,
            "launch should retry placement while waiting for attachment"
        );

        // Once attached, a full-pool refusal must fail immediately rather than
        // waiting for the attachment timeout.
        placement.full.store(true, Ordering::SeqCst);
        let full_registration = test_registration("sb-full-pool");
        let started = tokio::time::Instant::now();
        let error = launch_with_readiness(
            &supervision,
            &full_registration,
            stopped,
            Duration::from_secs(5),
        )
        .await
        .unwrap_err();
        assert!(matches!(error, SharedSupervisorError::Unavailable(_)));
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "full-pool errors must return promptly, took {:?}",
            started.elapsed()
        );
    }
}
