// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Look up the live workload through the engine and the driver's generation record.

use std::collections::HashSet;
use std::io;

use bollard::query_parameters::ListContainersOptionsBuilder;
use openshell_container_runtime::workload_reference::{
    Engine, local_volume_option_names_storage, retained_mount_volume,
};
use openshell_core::proto::compute::v1::compute_driver_workload_references_server::ComputeDriverWorkloadReferences;
use openshell_core::proto::compute::v1::{
    ResolveWorkloadReferenceRequest, ResolveWorkloadReferenceResponse,
};
use tonic::{Request, Response, Status};

use super::{
    ComputeDriverService, DockerComputeDriver, LABEL_ISOLATION_ROLE, LABEL_ISOLATION_ROLE_SANDBOX,
    LABEL_MANAGED_BY, LABEL_MANAGED_BY_VALUE, SandboxRuntimeDescriptor,
    docker_volume_is_bind_backed, label_filters, read_docker_runtime_descriptor,
};

/// Container IDs can survive a restart. Require all three driver-owned fields
/// before using an engine PID as evidence for the requested sandbox.
pub fn matches_provisioned_workload(
    record: &SandboxRuntimeDescriptor,
    sandbox_id: &str,
    generation: &str,
    container_id: &str,
) -> bool {
    record.boundary_id == sandbox_id
        && record.generation == generation
        && record
            .resource_claims
            .get("docker.container_id")
            .is_some_and(|id| id == container_id)
}

/// Whether a named volume is storage that the engine itself keeps.
///
/// The driver creates its volumes without options, so a `local` volume that
/// names its own storage was not made by it.
pub fn is_engine_private_volume(volume: &bollard::models::Volume, name: &str) -> bool {
    volume.name == name
        && volume.driver == "local"
        && !docker_volume_is_bind_backed(volume)
        && !volume
            .options
            .keys()
            .any(|option| local_volume_option_names_storage(option))
}

impl DockerComputeDriver {
    /// Operator-enabled host binds can expose the driver's provisioning record
    /// to a workload. Only offer evidence while that state remains driver-owned.
    pub(super) async fn supports_workload_references(&self) -> bool {
        !self.config.enable_bind_mounts
            && Engine::Docker.is_local(&self.engine_socket).await
            && self.check_retained_workload_mounts().await.is_ok()
    }

    // Check all managed workloads on this engine, including stopped containers
    // and other sandbox namespaces that could retain a writable host mount.
    async fn check_retained_workload_mounts(&self) -> io::Result<()> {
        let filters = label_filters([
            format!("{LABEL_MANAGED_BY}={LABEL_MANAGED_BY_VALUE}"),
            format!("{LABEL_ISOLATION_ROLE}={LABEL_ISOLATION_ROLE_SANDBOX}"),
        ]);
        let retained = self
            .docker
            .list_containers(Some(
                ListContainersOptionsBuilder::default()
                    .all(true)
                    .filters(&filters)
                    .build(),
            ))
            .await
            .map_err(io::Error::other)?;
        let mut volumes = HashSet::new();
        for workload in &retained {
            let mounts = workload
                .mounts
                .as_ref()
                .ok_or_else(|| io::Error::other("missing workload mounts"))?;
            for mount in mounts {
                if let Some(volume) = retained_mount_volume(
                    mount.typ.as_ref().map(AsRef::as_ref),
                    mount.name.as_deref(),
                )? {
                    volumes.insert(volume);
                }
            }
        }
        for name in volumes {
            let volume = self
                .docker
                .inspect_volume(name)
                .await
                .map_err(io::Error::other)?;
            if !is_engine_private_volume(&volume, name) {
                return Err(io::Error::other(
                    "a retained workload has an unverified volume",
                ));
            }
        }
        Ok(())
    }

    async fn current_workload(
        &self,
        request: &ResolveWorkloadReferenceRequest,
    ) -> Result<(String, u32), Status> {
        let summary = self
            .find_managed_container_summary(&request.sandbox_id, &request.name)
            .await
            .map_err(|_| {
                Status::failed_precondition("could not identify a unique Docker workload")
            })?
            .ok_or_else(|| Status::not_found("Docker workload no longer exists"))?;
        let id = summary
            .id
            .ok_or_else(|| Status::failed_precondition("Docker workload has no identity"))?;
        let descriptor = read_docker_runtime_descriptor(&request.sandbox_id, &self.config)
            .await
            .map_err(|_| Status::failed_precondition("could not read Docker generation record"))?
            .ok_or_else(|| {
                Status::failed_precondition("Docker workload has no generation record")
            })?;
        if !matches_provisioned_workload(
            &descriptor,
            &request.sandbox_id,
            &request.generation_id,
            &id,
        ) {
            return Err(Status::failed_precondition(
                "Docker workload generation has changed",
            ));
        }
        let inspect = self
            .docker
            .inspect_container(&id, None)
            .await
            .map_err(|_| Status::unavailable("could not inspect Docker workload"))?;
        let pid = inspect
            .state
            .filter(|state| {
                state.running == Some(true)
                    && state.restarting != Some(true)
                    && state.paused != Some(true)
            })
            .and_then(|state| state.pid)
            .and_then(|pid| u32::try_from(pid).ok())
            .filter(|pid| *pid != 0)
            .ok_or_else(|| {
                Status::failed_precondition("Docker workload has no live init process")
            })?;
        Ok((id, pid))
    }
}

#[tonic::async_trait]
impl ComputeDriverWorkloadReferences for ComputeDriverService {
    async fn resolve_workload_reference(
        &self,
        request: Request<ResolveWorkloadReferenceRequest>,
    ) -> Result<Response<ResolveWorkloadReferenceResponse>, Status> {
        let request = request.into_inner();
        if request.sandbox_id.is_empty() || request.generation_id.is_empty() {
            return Err(Status::invalid_argument(
                "sandbox_id and generation_id are required",
            ));
        }
        if !self.driver.supports_workload_references().await {
            return Err(Status::failed_precondition(
                "workload references require a local Linux Docker daemon with host binds disabled",
            ));
        }
        let workload = self.driver.current_workload(&request).await?;
        let process = Engine::Docker
            .capture(&workload.0, workload.1)
            .await
            .map_err(|_| Status::failed_precondition("cannot verify Docker workload process"))?;
        // Provisioning may rotate the generation or replace the container while
        // procfs is being read. Hold the original pidfd through the second lookup.
        if self.driver.current_workload(&request).await? != workload {
            return Err(Status::failed_precondition(
                "Docker workload changed during lookup",
            ));
        }
        process
            .ensure_live()
            .map_err(|_| Status::failed_precondition("Docker workload process exited"))?;
        Ok(Response::new(ResolveWorkloadReferenceResponse {
            sandbox_id: request.sandbox_id,
            generation_id: request.generation_id,
            process: Some(process.reference().clone()),
        }))
    }
}
