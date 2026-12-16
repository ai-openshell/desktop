// SPDX-License-Identifier: Apache-2.0

//! Shared supervisor placement for Docker sandboxes.

use std::path::Path;
use std::sync::Arc;

use openshell_container_runtime::shared_supervisor::{
    SharedLaunch, SharedSupervisor, SharedSupervisorError,
};
use openshell_core::proto::compute::v1::DriverSandbox;
use tonic::Status;

use crate::{
    BOUNDARY_CONTROL_MOUNT_PATH, BOUNDARY_SOCKET_MOUNT_PATH, DockerControlProcess,
    DockerDriverRuntimeConfig, MAIN_PROCESS_SPEC_FILE, SUPERVISOR_AUTH_BUNDLE_FILE,
    WORKSPACE_ROOT_FILE, docker_boundary_state_dir, read_docker_runtime_descriptor, sandbox_image,
};

pub fn status_from_shared_error(error: SharedSupervisorError) -> Status {
    match error {
        SharedSupervisorError::InvalidSandboxId(msg) => Status::invalid_argument(msg),
        SharedSupervisorError::InvalidRegistration(msg) => Status::failed_precondition(msg),
        SharedSupervisorError::Unavailable(msg) => Status::unavailable(msg),
        SharedSupervisorError::Internal(msg) => Status::internal(msg),
    }
}

/// Place a started sandbox on the shared supervisor, which then serves the
/// control socket the runtime already dials.
pub async fn launch(
    shared: Arc<dyn SharedSupervisor>,
    sandbox: &DriverSandbox,
    config: &DockerDriverRuntimeConfig,
) -> Result<DockerControlProcess, Status> {
    let directory = docker_boundary_state_dir(sandbox, config)?;
    let runtime_descriptor = read_docker_runtime_descriptor(&sandbox.id, config)
        .await?
        .ok_or_else(|| {
            Status::failed_precondition("Docker sandbox runtime descriptor is missing")
        })?;
    let auth = serde_json::from_slice(
        &tokio::fs::read(directory.join(SUPERVISOR_AUTH_BUNDLE_FILE))
            .await
            .map_err(|error| {
                Status::failed_precondition(format!("read supervisor auth: {error}"))
            })?,
    )
    .map_err(|_| Status::internal("decode Docker supervisor auth"))?;
    let main_process_spec = tokio::fs::read_to_string(directory.join(MAIN_PROCESS_SPEC_FILE))
        .await
        .map_err(|error| Status::internal(format!("read Docker main process spec: {error}")))?;
    let workspace_root = tokio::fs::read_to_string(directory.join(WORKSPACE_ROOT_FILE))
        .await
        .map_err(|error| Status::internal(format!("read Docker workspace root: {error}")))?;

    // The runtime dials the socket below the bind-mounted control directory.
    let relative = Path::new(BOUNDARY_SOCKET_MOUNT_PATH)
        .strip_prefix(BOUNDARY_CONTROL_MOUNT_PATH)
        .map_err(|_| Status::internal("Docker control socket is outside its mount"))?;
    let socket_path = shared
        .prepare_socket_dir(&sandbox.id)
        .map_err(status_from_shared_error)?
        .join(relative);
    if let Some(parent) = socket_path.parent() {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::create_dir_all(parent)
            .and_then(|()| std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o711)))
            .map_err(|error| Status::internal(format!("prepare shared socket dir: {error}")))?;
    }

    shared
        .launch(
            SharedLaunch {
                sandbox_id: sandbox.id.clone(),
                sandbox_name: sandbox.name.clone(),
                runtime_descriptor,
                auth,
                main_process_spec,
                workdir: Some(workspace_root.trim().to_string()),
                container_image: sandbox_image(sandbox).unwrap_or_default(),
            },
            &socket_path,
        )
        .await
        .map_err(status_from_shared_error)?;

    Ok(DockerControlProcess::Shared {
        supervisor: shared,
        sandbox_id: sandbox.id.clone(),
    })
}
