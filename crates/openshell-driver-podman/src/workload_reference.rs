// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Driver-owned generation bindings for the private workload reference service.

use crate::client::{ContainerInspect, PodmanClient};
use crate::container::{LABEL_MANAGED, LABEL_MANAGED_FILTER, LABEL_SANDBOX_ID};
use crate::driver::podman_volume_is_bind_backed;
use crate::isolation::{LABEL_ROLE, WORKLOAD_FILTER};
use openshell_container_runtime::workload_reference::{
    Engine, local_volume_option_names_storage, retained_mount_volume,
};
use openshell_core::ComputeDriverError;
use openshell_core::proto::compute::v1::ResolveWorkloadReferenceResponse;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use std::collections::HashSet;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read as _, Seek as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

/// Private files owned by this driver and excluded from workload mounts.
#[derive(Clone, Debug)]
pub struct ReferenceStore(PathBuf);

/// Holds a sandbox lock across an entire lifecycle operation or lookup.
#[derive(Debug)]
pub struct LockedRecord {
    file: File,
    path: PathBuf,
    writer: bool,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
struct Binding {
    sandbox_id: String,
    generation_id: String,
    container_id: String,
    run: Option<Run>,
}

#[derive(Deserialize, Serialize, PartialEq, Eq)]
struct Run {
    pid: u32,
    started_at: String,
}

fn unavailable(error: impl std::fmt::Display) -> ComputeDriverError {
    ComputeDriverError::Precondition(format!("Podman workload reference unavailable: {error}"))
}

/// Retained workloads keep their effective mounts when the driver disables new host binds.
pub async fn check_retained_workload_mounts(client: &PodmanClient) -> io::Result<()> {
    let retained = client
        .list_containers(&[LABEL_MANAGED_FILTER, WORKLOAD_FILTER])
        .await
        .map_err(io::Error::other)?;
    let mut volumes = HashSet::new();
    for workload in retained {
        let inspect = client
            .inspect_container(&workload.id)
            .await
            .map_err(io::Error::other)?;
        let mounts = inspect
            .mounts
            .ok_or_else(|| io::Error::other("missing workload mounts"))?;
        for mount in &mounts {
            // Podman bind-mounts the driver's staged executable. Only this single
            // regular file is allowed; read-only directories can expose sockets.
            if mount["Type"].as_str() == Some("bind")
                && mount["RW"].as_bool() == Some(false)
                && mount["Destination"].as_str()
                    == Some(openshell_core::driver_utils::SUPERVISOR_CONTAINER_BINARY)
                && let Some(path) = mount["Source"].as_str()
                && inspect
                    .config
                    .labels
                    .get("openshell.ai/runtime-binary-source")
                    .is_some_and(|source| source == path)
                && tokio::fs::symlink_metadata(path)
                    .await
                    .is_ok_and(|meta| meta.is_file())
            {
                continue;
            }
            if let Some(name) =
                retained_mount_volume(mount["Type"].as_str(), mount["Name"].as_str())?
            {
                volumes.insert(name.to_owned());
            }
        }
    }
    for name in volumes {
        let volume = client
            .inspect_volume(&name)
            .await
            .map_err(io::Error::other)?;
        // The driver creates its volumes with ownership flags in `o` alone, so
        // a volume that names its own storage was not made by it.
        if volume.name != name
            || volume.driver != "local"
            || podman_volume_is_bind_backed(&volume)
            || volume
                .options
                .keys()
                .any(|option| local_volume_option_names_storage(option))
        {
            return Err(io::Error::other(
                "a retained workload has an unverified volume",
            ));
        }
    }
    Ok(())
}

impl ReferenceStore {
    /// Open a private state directory, creating it on first launch.
    pub(crate) fn open(dir: PathBuf) -> io::Result<Self> {
        DirBuilder::new().recursive(true).mode(0o700).create(&dir)?;
        let meta = fs::symlink_metadata(&dir)?;
        if !meta.is_dir()
            || meta.uid() != rustix::process::geteuid().as_raw()
            || meta.mode() & 0o077 != 0
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "expected a private driver-owned directory",
            ));
        }
        Ok(Self(dir))
    }

    /// Return a process proof only while this generation matches a live local workload.
    pub(crate) async fn resolve(
        &self,
        client: &PodmanClient,
        socket: &Path,
        sandbox_id: &str,
        generation_id: &str,
    ) -> Result<ResolveWorkloadReferenceResponse, ComputeDriverError> {
        let binding = self
            .lock(sandbox_id, false)?
            .read()?
            .filter(|b| b.sandbox_id == sandbox_id && b.generation_id == generation_id)
            .ok_or_else(|| unavailable("no binding for the requested generation"))?;
        let run = binding
            .run
            .as_ref()
            .ok_or_else(|| unavailable("the generation is stopped"))?;
        if !Engine::Podman.is_local(socket).await
            || check_retained_workload_mounts(client).await.is_err()
            || inspect(client, sandbox_id, &binding.container_id).await? != *run
        {
            return Err(unavailable("the local workload has changed"));
        }
        let handle = Engine::Podman
            .capture(&binding.container_id, run.pid)
            .await
            .map_err(unavailable)?;
        if inspect(client, sandbox_id, &binding.container_id).await? != *run {
            return Err(unavailable("the workload changed during lookup"));
        }
        // Reacquire the record only after both engine requests. A stop or
        // rotation can proceed during lookup and invalidates the result.
        let current = self.lock(sandbox_id, false)?;
        if current.read()?.as_ref() != Some(&binding) {
            return Err(unavailable("the generation changed during lookup"));
        }
        handle.ensure_live().map_err(unavailable)?;
        Ok(ResolveWorkloadReferenceResponse {
            sandbox_id: binding.sandbox_id,
            generation_id: binding.generation_id,
            process: Some(handle.reference().clone()),
        })
    }

    /// Serialize create, start, stop and delete across driver processes.
    pub(crate) async fn lock_writer(
        &self,
        sandbox_id: &str,
    ) -> Result<LockedRecord, ComputeDriverError> {
        let store = self.clone();
        let sandbox_id = sandbox_id.to_owned();
        tokio::task::spawn_blocking(move || store.lock(&sandbox_id, true))
            .await
            .map_err(unavailable)?
    }

    /// Lock the current sandbox record. Checking the inode after acquiring the lock
    /// detects an open that raced with the last step of a delete.
    fn lock(&self, sandbox_id: &str, write: bool) -> Result<LockedRecord, ComputeDriverError> {
        if sandbox_id.is_empty() {
            return Err(ComputeDriverError::InvalidArgument(
                "sandbox ID is required".into(),
            ));
        }
        let path = self
            .0
            .join(format!("{:x}", Sha256::digest(sandbox_id.as_bytes())));
        loop {
            let file = OpenOptions::new()
                .read(true)
                .write(write)
                .create(write)
                .mode(0o600)
                .custom_flags(nix::libc::O_NOFOLLOW)
                .open(&path)
                .map_err(unavailable)?;
            if write {
                file.lock().map_err(unavailable)?;
            } else {
                file.try_lock_shared().map_err(unavailable)?;
            }
            let held = file.metadata().map_err(unavailable)?;
            if !held.is_file() {
                return Err(unavailable("expected a regular sandbox record"));
            }
            match fs::symlink_metadata(&path) {
                Ok(named) if (held.dev(), held.ino()) == (named.dev(), named.ino()) => {
                    return Ok(LockedRecord {
                        file,
                        path,
                        writer: write,
                    });
                }
                Err(error) if error.kind() != io::ErrorKind::NotFound => {
                    return Err(unavailable(error));
                }
                _ if !write => return Err(unavailable("the sandbox record was replaced")),
                _ => {}
            }
        }
    }
}

impl Drop for LockedRecord {
    fn drop(&mut self) {
        // An unsuccessful first provision has no binding. Reap its empty file
        // while locked. A successful delete has already unlinked its own inode.
        if self.writer
            && self
                .file
                .metadata()
                .is_ok_and(|file| file.len() == 0 && file.nlink() > 0)
        {
            let _ = fs::remove_file(&self.path);
        }
    }
}

impl LockedRecord {
    /// Preserve the authenticated generation before starting either member of the pair.
    pub(crate) fn prepare_start(
        &self,
        sandbox_id: &str,
        generation_id: &str,
        container_id: &str,
    ) -> Result<(), ComputeDriverError> {
        self.write(&Binding {
            sandbox_id: sandbox_id.to_owned(),
            generation_id: generation_id.to_owned(),
            container_id: container_id.to_owned(),
            run: None,
        })
    }

    /// A persisted start interrupted before activation must reestablish its process under driver control.
    pub(crate) fn start_unfinished(
        &self,
        sandbox_id: &str,
        generation_id: &str,
        container_id: &str,
    ) -> Result<bool, ComputeDriverError> {
        Ok(self.read()?.is_some_and(|binding| {
            binding.sandbox_id == sandbox_id
                && binding.generation_id == generation_id
                && binding.container_id == container_id
                && binding.run.is_none()
        }))
    }

    fn read(&self) -> Result<Option<Binding>, ComputeDriverError> {
        let mut file = &self.file;
        file.rewind().map_err(unavailable)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes).map_err(unavailable)?;
        if bytes.is_empty() {
            return Ok(None);
        }
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(unavailable)
    }

    fn write(&self, binding: &Binding) -> Result<(), ComputeDriverError> {
        let bytes = serde_json::to_vec(binding).map_err(unavailable)?;
        let mut file = &self.file;
        file.set_len(0).map_err(unavailable)?;
        file.rewind().map_err(unavailable)?;
        file.write_all(&bytes).map_err(unavailable)?;
        file.sync_data().map_err(unavailable)
    }

    /// Retain the authenticated generation for credential-free recovery and revoke its process.
    pub(crate) fn suspend(&self) -> Result<(), ComputeDriverError> {
        if let Ok(Some(mut binding)) = self.read() {
            binding.run = None;
            return self.write(&binding);
        }
        self.file.set_len(0).map_err(unavailable)?;
        self.file.sync_data().map_err(unavailable)
    }

    /// Unlink the binding while the delete operation still holds its exclusive lock.
    pub(crate) fn remove_after_delete(self, sandbox_id: &str) {
        if let Err(error) = fs::remove_file(&self.path) {
            tracing::warn!(%sandbox_id, %error, "Could not unlink deleted workload generation record");
        }
    }

    /// Bind a successful launch to the engine-observed init process.
    pub(crate) async fn activate(
        &self,
        client: &PodmanClient,
        sandbox_id: &str,
        generation_id: &str,
        container_id: &str,
    ) -> Result<(), ComputeDriverError> {
        // Credential-free recovery can only reactivate a generation we previously
        // provisioned for this immutable container. Legacy sandboxes wait for a fresh launch.
        if !self.read()?.is_some_and(|b| {
            b.sandbox_id == sandbox_id
                && b.generation_id == generation_id
                && b.container_id == container_id
        }) {
            return Ok(());
        }
        let run = inspect(client, sandbox_id, container_id).await?;
        self.write(&Binding {
            sandbox_id: sandbox_id.to_owned(),
            generation_id: generation_id.to_owned(),
            container_id: container_id.to_owned(),
            run: Some(run),
        })
    }
}

async fn inspect(
    client: &PodmanClient,
    sandbox_id: &str,
    container_id: &str,
) -> Result<Run, ComputeDriverError> {
    // Engine errors and malformed inspect responses can contain workload environment values.
    let inspect = client
        .inspect_container(container_id)
        .await
        .map_err(|_| unavailable("could not inspect Podman workload"))?;
    run(&inspect, sandbox_id, container_id)
}

fn run(
    inspect: &ContainerInspect,
    sandbox_id: &str,
    container_id: &str,
) -> Result<Run, ComputeDriverError> {
    let labels = &inspect.config.labels;
    let started_at = inspect.state.started_at.as_deref().unwrap_or_default();
    if container_id.len() != 64
        || !container_id.bytes().all(|b| b.is_ascii_hexdigit())
        || inspect.id != container_id
        || !inspect.state.running
        || inspect.state.status != "running"
        || started_at.is_empty()
        || labels.get(LABEL_MANAGED).map(String::as_str) != Some("true")
        || labels.get(LABEL_ROLE).map(String::as_str) != Some("sandbox")
        || labels.get(LABEL_SANDBOX_ID).map(String::as_str) != Some(sandbox_id)
    {
        return Err(unavailable(
            "expected a running managed workload with an immutable engine ID",
        ));
    }
    Ok(Run {
        pid: inspect
            .state
            .pid
            .and_then(|pid| u32::try_from(pid).ok())
            .filter(|pid| *pid != 0)
            .ok_or_else(|| unavailable("the Podman workload has no live init process"))?,
        started_at: started_at.to_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_utils::{StubResponse, spawn_podman_stub};
    use hyper::StatusCode;

    #[tokio::test]
    async fn binding_survives_driver_restart_and_recovery_requires_the_recorded_generation() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("references");
        let store = ReferenceStore::open(path.clone()).unwrap();
        let id = "ab".repeat(32);
        let inspected = serde_json::json!({
            "Id": id, "Name": "workload",
            "Config": {"Labels": {LABEL_MANAGED: "true", LABEL_SANDBOX_ID: "sandbox", LABEL_ROLE: "sandbox"}},
            "State": {"Status": "running", "Running": true, "Pid": 1234, "StartedAt": "2026-01-03T00:00:00Z"}
        }).to_string();
        let (socket, requests, stub) = spawn_podman_stub(
            "refs",
            vec![
                StubResponse::new(StatusCode::OK, inspected.clone()),
                StubResponse::new(StatusCode::OK, inspected),
            ],
        );
        let client = PodmanClient::new(socket.clone());
        let record = store.lock("sandbox", true).unwrap();
        assert!(store.lock("sandbox", false).is_err());
        record.prepare_start("sandbox", "one", &id).unwrap();
        assert!(record.start_unfinished("sandbox", "one", &id).unwrap());
        assert!(!record.start_unfinished("sandbox", "two", &id).unwrap());
        record
            .activate(&client, "sandbox", "one", &id)
            .await
            .unwrap();
        drop(record);
        let reopened = ReferenceStore::open(path).unwrap();
        let record = reopened.lock("sandbox", true).unwrap();
        let binding = record.read().unwrap().unwrap();
        assert_eq!(binding.generation_id, "one");
        assert_eq!(binding.run.unwrap().pid, 1234);
        record.suspend().unwrap();
        assert!(record.read().unwrap().unwrap().run.is_none());
        record
            .activate(&client, "sandbox", "two", &id)
            .await
            .unwrap();
        assert!(record.read().unwrap().unwrap().run.is_none());
        record
            .activate(&client, "sandbox", "one", &id)
            .await
            .unwrap();
        assert_eq!(record.read().unwrap().unwrap().run.unwrap().pid, 1234);
        drop(record);
        assert!(
            reopened
                .resolve(&client, &socket, "sandbox", "two")
                .await
                .is_err()
        );
        reopened
            .lock_writer("sandbox")
            .await
            .unwrap()
            .remove_after_delete("sandbox");
        assert!(reopened.lock("sandbox", false).is_err());
        stub.await.unwrap();
        assert_eq!(requests.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn lifecycle_writer_waits_for_a_reader_and_reopens_an_unlinked_record() {
        let tmp = tempfile::tempdir().unwrap();
        let store = ReferenceStore::open(tmp.path().join("references")).unwrap();
        let first = store.lock_writer("sandbox").await.unwrap();
        first
            .write(&Binding {
                sandbox_id: "sandbox".into(),
                generation_id: "old".into(),
                container_id: "ab".repeat(32),
                run: None,
            })
            .unwrap();
        drop(first);
        let reader = store.lock("sandbox", false).unwrap();
        let mut writer = std::pin::pin!(store.lock_writer("sandbox"));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), &mut writer)
                .await
                .is_err()
        );
        drop(reader);
        let delete = writer.await.unwrap();
        let mut next = std::pin::pin!(store.lock_writer("sandbox"));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), &mut next)
                .await
                .is_err()
        );
        delete.remove_after_delete("sandbox");
        let created = next.await.unwrap();
        assert!(created.read().unwrap().is_none());
        drop(created);
        assert_eq!(fs::read_dir(&store.0).unwrap().count(), 0);
    }

    #[test]
    fn engine_inspect_rejects_replacement_stopped_and_supervisor_processes() {
        let id = "ab".repeat(32);
        let mut inspect: ContainerInspect = serde_json::from_value(serde_json::json!({
            "Id": id, "Name": "workload",
            "Config": {"Labels": {LABEL_MANAGED: "true", LABEL_SANDBOX_ID: "sandbox", LABEL_ROLE: "sandbox"}},
            "State": {"Status": "running", "Running": true, "Pid": 1234, "StartedAt": "2026-01-03T00:00:00Z"}
        })).unwrap();
        let first = run(&inspect, "sandbox", &id).unwrap();
        assert!(run(&inspect, "other", &id).is_err());
        assert!(run(&inspect, "sandbox", &"cd".repeat(32)).is_err());
        inspect.state.started_at = Some("2026-01-03T00:01:00Z".to_owned());
        assert!(run(&inspect, "sandbox", &id).unwrap() != first);
        inspect.state.running = false;
        assert!(run(&inspect, "sandbox", &id).is_err());
        inspect.state.running = true;
        inspect.state.status = "paused".into();
        assert!(run(&inspect, "sandbox", &id).is_err());
        inspect.state.status = "running".into();
        inspect.state.pid = Some(-1);
        assert!(run(&inspect, "sandbox", &id).is_err());
        inspect.state.pid = Some(1234);
        inspect
            .config
            .labels
            .insert(LABEL_ROLE.to_owned(), "supervisor".to_owned());
        assert!(run(&inspect, "sandbox", &id).is_err());
    }

    #[tokio::test]
    async fn workload_inspection_errors_hide_engine_response_bodies() {
        let (socket, _, stub) = spawn_podman_stub(
            "ref-errors",
            vec![
                StubResponse::new(StatusCode::OK, r#"{"unexpected":"private-fixture"}"#),
                StubResponse::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    r#"{"message":"private-fixture"}"#,
                ),
            ],
        );
        let client = PodmanClient::new(socket);
        for _ in 0..2 {
            let error = inspect(&client, "sandbox", &"ab".repeat(32))
                .await
                .err()
                .unwrap();
            let status = tonic::Status::from(error);
            assert_eq!(status.code(), tonic::Code::FailedPrecondition);
            assert!(
                status
                    .message()
                    .contains("could not inspect Podman workload")
            );
            assert!(!status.message().contains("private-fixture"));
        }
        stub.await.unwrap();
    }

    #[tokio::test]
    async fn retained_workload_mounts_are_checked_after_host_binds_are_disabled() {
        for (stub_name, volume, verified) in [
            (
                "retained-owned",
                r#"{"Name":"retained","Driver":"local","Options":{"o":"uid=1000,gid=1000"}}"#,
                true,
            ),
            (
                "retained-bind",
                r#"{"Name":"retained","Driver":"local","Options":{"o":"rbind"}}"#,
                false,
            ),
            // No bind flag, yet the volume mounts the export that it names.
            (
                "retained-export",
                r#"{"Name":"retained","Driver":"local","Options":{"type":"nfs","device":":/export","o":"addr=127.0.0.1"}}"#,
                false,
            ),
        ] {
            let (socket, requests, stub) = spawn_podman_stub(
                stub_name,
                vec![
                    StubResponse::new(StatusCode::OK, r#"[{"Id":"old","State":"exited"}]"#),
                    StubResponse::new(
                        StatusCode::OK,
                        r#"{"Id":"old","Name":"workload","State":{"Status":"exited","Running":false},"Mounts":[{"Type":"volume","RW":true,"Name":"retained"}]}"#,
                    ),
                    StubResponse::new(StatusCode::OK, volume),
                ],
            );
            assert_eq!(
                check_retained_workload_mounts(&PodmanClient::new(socket))
                    .await
                    .is_ok(),
                verified,
                "{stub_name}"
            );
            stub.await.unwrap();
            // A retained workload is usually stopped, so the scan must ask for
            // stopped containers too.
            assert!(
                requests.lock().unwrap()[0].contains("all=true"),
                "{stub_name}"
            );
        }
    }
}
