// SPDX-License-Identifier: Apache-2.0

use std::fs;
use std::os::unix::process::ExitStatusExt;
use std::sync::Arc;
use std::time::Duration;

use openshell_container_runtime::shared_supervisor::{
    SharedControlEndpoint, SharedLaunch, SharedSupervisor, SharedSupervisorError,
};
use openshell_core::jwt::SupervisorAuthBundle;
use openshell_core::proto::compute::v1::DriverSandbox;
use openshell_core::sandbox_env::MainProcessConfig;
use openshell_sandbox_backend::boundary_protocol::{SandboxRuntimeDescriptor, SandboxTransport};
use tokio::process::Child;
use tonic::Status;
use tracing::warn;

#[derive(Debug)]
pub enum SandboxSupervision {
    Dedicated {
        child: Child,
        liveness: Option<fs::File>,
    },
    Shared {
        supervisor: Arc<dyn SharedSupervisor>,
        sandbox_id: String,
    },
}

impl SandboxSupervision {
    pub(crate) fn try_wait(&mut self) -> Result<Option<std::process::ExitStatus>, std::io::Error> {
        match self {
            Self::Dedicated { child, .. } => child.try_wait(),
            Self::Shared { .. } => Ok(None),
        }
    }

    pub(crate) async fn terminate_within(&mut self, grace: Duration) -> Result<(), std::io::Error> {
        match self {
            Self::Dedicated { child, liveness } => {
                let supervisor_pid = child.id();
                let result = crate::driver::terminate_vm_process_within(child, grace)
                    .await
                    .inspect(|status| {
                        // An orderly shutdown returns the workload's exit code, which
                        // can be nonzero even after the guest acknowledges termination.
                        if status.signal().is_some() {
                            warn!(
                                ?supervisor_pid,
                                %status,
                                "VM host supervisor was terminated by a signal; guest filesystem flush was not confirmed and recent writes may be lost"
                            );
                        }
                    })
                    .map(|_| ());
                liveness.take();
                result
            }
            Self::Shared {
                supervisor,
                sandbox_id,
            } => {
                let confirmed = supervisor
                    .withdraw_within(sandbox_id, grace)
                    .await
                    .unwrap_or(false);
                if !confirmed {
                    warn!(
                        %sandbox_id,
                        ?grace,
                        "VM shared supervisor teardown did not confirm orderly shutdown; guest filesystem flush was not confirmed and recent writes may be lost"
                    );
                }
                Ok(())
            }
        }
    }

    pub(crate) async fn terminate_on_vm_exit(&mut self) {
        match self {
            Self::Dedicated { child, liveness } => {
                let _ = crate::driver::terminate_vm_process(child).await;
                liveness.take();
            }
            Self::Shared {
                supervisor,
                sandbox_id,
            } => {
                supervisor.withdraw(sandbox_id);
            }
        }
    }
}

pub fn status_from_shared_error(error: SharedSupervisorError) -> Status {
    match error {
        SharedSupervisorError::InvalidSandboxId(message)
        | SharedSupervisorError::InvalidRegistration(message) => Status::invalid_argument(message),
        SharedSupervisorError::Unavailable(message) => Status::unavailable(message),
        SharedSupervisorError::Internal(message) => Status::internal(message),
    }
}

fn control_endpoint(transport: &SandboxTransport) -> Result<SharedControlEndpoint, Status> {
    match transport {
        SandboxTransport::RuntimeInitiatedUnix { socket_path } => {
            Ok(SharedControlEndpoint::Unix(socket_path.clone()))
        }
        #[cfg(target_os = "linux")]
        SandboxTransport::RuntimeInitiatedVsock { guest_cid, port } => {
            Ok(SharedControlEndpoint::Vsock {
                guest_cid: *guest_cid,
                port: *port,
            })
        }
        _ => Err(Status::failed_precondition(
            "VM sandbox transport is not supported by the shared supervisor",
        )),
    }
}

/// Place a VM sandbox (libkrun Unix socket or QEMU vsock) on the shared
/// supervisor.
pub async fn launch(
    shared: &Arc<dyn SharedSupervisor>,
    sandbox: &DriverSandbox,
    runtime_descriptor: SandboxRuntimeDescriptor,
    auth: SupervisorAuthBundle,
) -> Result<SandboxSupervision, Status> {
    let endpoint = control_endpoint(&runtime_descriptor.transport)?;
    let main_process_spec = MainProcessConfig::encode_driver_spec(sandbox.spec.as_ref())
        .map_err(|error| Status::internal(format!("encode main process spec: {error}")))?;
    let container_image = sandbox
        .spec
        .as_ref()
        .and_then(|spec| spec.template.as_ref())
        .map(|template| template.image.clone())
        .unwrap_or_default();
    shared
        .launch(
            SharedLaunch {
                sandbox_id: sandbox.id.clone(),
                sandbox_name: sandbox.name.clone(),
                runtime_descriptor,
                auth,
                main_process_spec,
                workdir: Some("/sandbox".to_string()),
                container_image,
            },
            endpoint,
        )
        .await
        .map_err(status_from_shared_error)?;
    Ok(SandboxSupervision::Shared {
        supervisor: Arc::clone(shared),
        sandbox_id: sandbox.id.clone(),
    })
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;

    #[test]
    fn control_endpoint_maps_libkrun_unix_and_qemu_vsock() {
        let unix = control_endpoint(&SandboxTransport::RuntimeInitiatedUnix {
            socket_path: PathBuf::from("/tmp/os-test/sb/control.sock"),
        })
        .expect("libkrun runtime-initiated unix transport is supported");
        assert_eq!(
            unix,
            SharedControlEndpoint::Unix(PathBuf::from("/tmp/os-test/sb/control.sock"))
        );

        #[cfg(target_os = "linux")]
        {
            let vsock = control_endpoint(&SandboxTransport::RuntimeInitiatedVsock {
                guest_cid: 4,
                port: 5504,
            })
            .expect("QEMU runtime-initiated vsock transport is supported on Linux");
            assert_eq!(
                vsock,
                SharedControlEndpoint::Vsock {
                    guest_cid: 4,
                    port: 5504,
                }
            );
        }
    }
}
