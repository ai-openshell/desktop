// SPDX-License-Identifier: Apache-2.0

//! Shared supervisor mode: the hosting process's shared supervisor replaces
//! the per-sandbox supervisor container.
//!
//! The record a dedicated supervisor keeps inside its container (restart
//! metadata, runtime descriptor, and auth bundle) is stored in a Podman-owned
//! private per-sandbox directory so restarts can reuse or refresh it without
//! leaking storage concerns into the cross-driver [`SharedSupervisor`] trait.

use std::fmt;
use std::path::{Path, PathBuf};

use openshell_container_runtime::shared_supervisor::{
    SharedControlEndpoint, SharedLaunch, SharedSupervisor, SharedSupervisorError, ensure_dir_mode,
    prepare_runtime_state_root, runtime_state_root, validate_owned_dir, validated_sandbox_path,
    write_private_file_atomic,
};
use openshell_core::ComputeDriverError;
use openshell_core::jwt::{SandboxLaunchAuthentication, SupervisorAuthBundle};
use openshell_core::sandbox_generation::SandboxGenerationId;
use openshell_sandbox_backend::boundary_protocol::SandboxRuntimeDescriptor;
use serde::{Deserialize, Serialize};

use crate::driver::PodmanComputeDriver;
use crate::isolation::RestartMetadata;

const STATE_DIR_NAME: &str = "openshell-podman-shared";
const LAUNCH_FILE: &str = "launch.json";
/// The runtime dials this socket below the bind-mounted control directory.
pub const SOCKET_NAME: &str = "control.sock";

/// Everything needed to place one generation on the shared supervisor again.
#[derive(Serialize, Deserialize)]
pub struct StoredLaunch {
    pub(crate) restart: RestartMetadata,
    pub(crate) runtime_descriptor: SandboxRuntimeDescriptor,
    pub(crate) auth: SupervisorAuthBundle,
    pub(crate) sandbox_name: String,
    pub(crate) main_process_spec: String,
    pub(crate) workdir: String,
    pub(crate) container_image: String,
}

impl fmt::Debug for StoredLaunch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredLaunch")
            .field("sandbox_name", &self.sandbox_name)
            .field("generation", &self.restart.generation)
            .finish_non_exhaustive()
    }
}

pub fn driver_error(error: SharedSupervisorError) -> ComputeDriverError {
    match error {
        SharedSupervisorError::InvalidSandboxId(msg) => ComputeDriverError::InvalidArgument(msg),
        SharedSupervisorError::InvalidRegistration(msg) => ComputeDriverError::Precondition(msg),
        SharedSupervisorError::Unavailable(msg) | SharedSupervisorError::Internal(msg) => {
            ComputeDriverError::Message(format!("shared supervisor: {msg}"))
        }
    }
}

/// Prepare the daemon-owned root directory for Podman shared launch records.
pub fn prepare_state_root() -> Result<PathBuf, ComputeDriverError> {
    prepare_runtime_state_root(STATE_DIR_NAME, 0o700, None).map_err(|error| {
        ComputeDriverError::Message(format!("prepare Podman shared state root: {error}"))
    })
}

fn launch_record_path(state_root: &Path, sandbox_id: &str) -> Result<PathBuf, ComputeDriverError> {
    ensure_dir_mode(state_root, 0o700).map_err(|error| {
        ComputeDriverError::Message(format!("prepare {}: {error}", state_root.display()))
    })?;
    let dir = validated_sandbox_path(state_root, sandbox_id).map_err(driver_error)?;
    ensure_dir_mode(&dir, 0o700).map_err(|error| {
        ComputeDriverError::Message(format!("prepare {}: {error}", dir.display()))
    })?;
    Ok(dir.join(LAUNCH_FILE))
}

impl StoredLaunch {
    /// Keep this generation's record for later restarts.
    pub(crate) fn save(
        &self,
        state_root: &Path,
        sandbox_id: &str,
    ) -> Result<(), ComputeDriverError> {
        let path = launch_record_path(state_root, sandbox_id)?;
        let bytes = serde_json::to_vec(self).map_err(|error| {
            ComputeDriverError::Message(format!("encode shared launch record: {error}"))
        })?;
        write_private_file_atomic(&path, &bytes).map_err(|error| {
            ComputeDriverError::Message(format!("write shared launch record: {error}"))
        })
    }

    /// The record of the sandbox's current generation.
    pub(crate) fn load(state_root: &Path, sandbox_id: &str) -> Result<Self, ComputeDriverError> {
        validate_owned_dir(state_root).map_err(|error| {
            ComputeDriverError::Precondition(format!(
                "shared supervisor state root {}: {error}",
                state_root.display()
            ))
        })?;
        let dir = validated_sandbox_path(state_root, sandbox_id).map_err(driver_error)?;
        validate_owned_dir(&dir).map_err(|error| {
            ComputeDriverError::Precondition(format!(
                "shared supervisor launch directory {}: {error}",
                dir.display()
            ))
        })?;
        let path = dir.join(LAUNCH_FILE);
        if let Ok(meta) = std::fs::symlink_metadata(&path)
            && meta.file_type().is_symlink()
        {
            return Err(ComputeDriverError::Precondition(format!(
                "refusing to read symlinked shared launch record {}",
                path.display()
            )));
        }
        let bytes = std::fs::read(&path).map_err(|error| {
            ComputeDriverError::Precondition(format!(
                "shared supervisor launch record {}: {error}",
                path.display()
            ))
        })?;
        serde_json::from_slice(&bytes).map_err(|error| {
            ComputeDriverError::Message(format!("decode shared launch record: {error}"))
        })
    }

    /// Remove any stored launch record for a deleted or aborted sandbox.
    pub(crate) fn forget(state_root: Option<&Path>, sandbox_id: &str) {
        let fallback;
        let root = if let Some(root) = state_root {
            root
        } else {
            fallback = runtime_state_root(STATE_DIR_NAME);
            &fallback
        };
        if validate_owned_dir(root).is_ok()
            && let Ok(dir) = validated_sandbox_path(root, sandbox_id)
            && validate_owned_dir(&dir).is_ok()
        {
            let _ = std::fs::remove_dir_all(dir);
        }
    }

    /// Place the recorded generation on the shared supervisor.
    pub(crate) async fn launch(
        self,
        shared: &dyn SharedSupervisor,
        sandbox_id: &str,
    ) -> Result<(), ComputeDriverError> {
        let socket_path = shared
            .prepare_socket_dir(sandbox_id)
            .map_err(driver_error)?
            .join(SOCKET_NAME);
        shared
            .launch(
                SharedLaunch {
                    sandbox_id: sandbox_id.to_string(),
                    sandbox_name: self.sandbox_name,
                    runtime_descriptor: self.runtime_descriptor,
                    auth: self.auth,
                    main_process_spec: self.main_process_spec,
                    workdir: Some(self.workdir),
                    container_image: self.container_image,
                },
                SharedControlEndpoint::Unix(socket_path),
            )
            .await
            .map_err(driver_error)
    }
}

/// Start a stopped workload on the shared supervisor, refreshing its
/// generation when the gateway sent new credentials, and rolling back the
/// placement if container startup fails.
pub async fn start_shared(
    driver: &PodmanComputeDriver,
    shared: &dyn SharedSupervisor,
    state_root: &Path,
    sandbox_id: &str,
    container_id: &str,
    generation: &SandboxGenerationId,
    launch_authentication: Option<&SandboxLaunchAuthentication>,
) -> Result<(), ComputeDriverError> {
    shared.withdraw(sandbox_id);
    let mut stored = StoredLaunch::load(state_root, sandbox_id)?;
    if let Some(launch_authentication) = launch_authentication {
        let archives =
            crate::isolation::bootstrap_archives(crate::isolation::BootstrapArchivesInput {
                runtime_initiated: true,
                sandbox_id,
                container_id,
                generation: generation.as_str(),
                host_gateway_ip: driver
                    .config
                    .resolved_host_gateway_ip()
                    .map_err(ComputeDriverError::from)?,
                identity: &stored.restart.workload_identity,
                allow_extra_supplementary_groups:
                    crate::isolation::allow_extra_supplementary_groups(
                        driver.config.userns.as_deref(),
                        stored.restart.allow_extra_supplementary_groups,
                    ),
                child_env: stored.restart.child_env.clone(),
                launch_authentication,
            })?;
        driver
            .client
            .copy_to_container(
                container_id,
                crate::isolation::CHANNEL_ROOT,
                archives.channel,
            )
            .await?;
        stored.restart = archives.restart_metadata;
        stored.runtime_descriptor = archives.runtime_descriptor;
        stored.auth = launch_authentication.supervisor.clone();
        stored.save(state_root, sandbox_id)?;
    } else if stored.restart.generation != generation.as_str() {
        return Err(ComputeDriverError::Precondition(format!(
            "Podman sandbox is already provisioned for generation {}",
            stored.restart.generation
        )));
    }

    stored.launch(shared, sandbox_id).await?;
    let started = async {
        driver.client.verify_isolation_fence(container_id).await?;
        driver.client.start_container(container_id).await?;
        Ok::<(), ComputeDriverError>(())
    }
    .await;
    if started.is_err() {
        shared.withdraw(sandbox_id);
    }
    started
}
