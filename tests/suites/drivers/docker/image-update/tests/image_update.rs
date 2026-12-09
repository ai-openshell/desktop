// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Docker driver image updates: what the driver does with its native
//! container, workspace volume and private state when a stopped sandbox's
//! image is replaced. The gateway-level behavior (identity, SSH host key,
//! running-sandbox refusal) is covered by core's `features/image-update`
//! suite; this checks the Docker-specific half. Run it in an environment that
//! sets `persist_workspace = true`, such as `ubuntu-docker-rootful-image-update`.

use std::path::PathBuf;
use std::time::Duration;

use container_engine_support::Engine;
use serde_json::Value;
use testkit::sdk::raw::{AuthedGrpcClient, AuthedSandboxUpdatesClient, proto};
use testkit::{Context, ResultExt as _};

fn main() -> std::process::ExitCode {
    testkit::main()
}

const POLICY: &str = "version: 1
filesystem_policy:
  include_workdir: true
  read_only: [/usr, /bin, /sbin, /lib, /lib64, /etc, /app, /proc, /dev/urandom]
  read_write: [/tmp, /dev/null]
landlock:
  compatibility: best_effort
process:
  run_as_user: '1234'
  run_as_group: '1235'
network_policies: {}
";

/// The workspace owner the policy asks for; the driver records it.
const UID: u64 = 1234;
const GID: u64 = 1235;
/// The driver keeps at least this many volumes per sandbox.
const MIN_SANDBOX_VOLUMES: usize = 4;
const SENTINEL: &str = "/sandbox/session-record";

fn rpc<T>(body: T) -> tonic::Request<T> {
    let mut request = tonic::Request::new(body);
    request.set_timeout(Duration::from_secs(70));
    request
}

fn json(text: &str, what: &str) -> testkit::Result<Value> {
    serde_json::from_str(text).context(format!("parse {what}"))
}

/// The driver's private directory for one sandbox. The gateway publishes it
/// under its XDG state directory, which on the packaged Docker environments
/// is the test user's own, because the gateway runs as that user.
fn state_directory(namespace: &str, sandbox_id: &str) -> testkit::Result<PathBuf> {
    let base = match std::env::var_os("XDG_STATE_HOME") {
        Some(path) => PathBuf::from(path),
        None => PathBuf::from(
            std::env::var_os("HOME").ok_or_else(|| testkit::Error::msg("HOME is not set"))?,
        )
        .join(".local")
        .join("state"),
    };
    Ok(base
        .join("openshell")
        .join("docker-sandbox-tokens")
        .join(namespace.replace(['/', '\\'], "-"))
        .join(sandbox_id))
}

fn read_json(path: &std::path::Path) -> testkit::Result<Value> {
    let text = std::fs::read_to_string(path).context(format!("read {}", path.display()))?;
    json(&text, &path.display().to_string())
}

/// The sandbox's one native workload container, as `docker inspect` JSON.
async fn workload(engine: &Engine, sandbox_name: &str) -> testkit::Result<Value> {
    let id = engine.container_for_role(sandbox_name, "sandbox").await?;
    let inspected = engine
        .output(["inspect", "--type", "container", &id])
        .await?;
    json(&inspected, "docker inspect")?
        .get(0)
        .cloned()
        .ok_or_else(|| testkit::Error::msg("docker inspect returned no container"))
}

async fn volume_created(engine: &Engine, volume: &str) -> testkit::Result<String> {
    engine
        .output(["volume", "inspect", "--format", "{{.CreatedAt}}", volume])
        .await
}

fn workspace_volume(container: &Value) -> testkit::Result<String> {
    let volumes: Vec<_> = container["Mounts"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|mount| mount["Destination"] == "/sandbox" && mount["Type"] == "volume")
        .collect();
    testkit::ensure!(volumes.len() == 1, "expected one /sandbox volume mount");
    Ok(volumes[0]["Name"].as_str().unwrap_or_default().to_owned())
}

async fn owned_volumes(engine: &Engine, sandbox_id: &str) -> testkit::Result<Vec<String>> {
    let names = engine
        .output([
            "volume",
            "ls",
            "--quiet",
            "--filter",
            &format!(
                "label={}={sandbox_id}",
                container_engine_support::SANDBOX_ID_LABEL
            ),
        ])
        .await?;
    Ok(names.lines().map(str::to_owned).collect())
}

async fn exists(engine: &Engine, kind: &str, name: &str) -> bool {
    engine.output([kind, "inspect", name]).await.is_ok()
}

async fn get_sandbox(
    client: &mut AuthedGrpcClient,
    workspace: &str,
    name: &str,
) -> testkit::Result<proto::Sandbox> {
    client
        .get_sandbox(rpc(proto::GetSandboxRequest {
            workspace_scope: Some(proto::workspace_selector(workspace)),
            name: name.to_owned(),
        }))
        .await
        .context(format!("get sandbox {name}"))?
        .into_inner()
        .sandbox
        .ok_or_else(|| testkit::Error::msg(format!("the response for sandbox {name} has none")))
}

/// Stop can still be followed by driver-watch status writes. Refresh the
/// version on a definite conflict, without retrying anything else.
async fn update_stopped_sandbox(
    client: &mut AuthedGrpcClient,
    updates: &mut AuthedSandboxUpdatesClient,
    workspace: &str,
    name: &str,
    image: &str,
) -> testkit::Result<proto::Sandbox> {
    const ATTEMPTS: u32 = 20;
    for attempt in 1..=ATTEMPTS {
        let current = get_sandbox(client, workspace, name).await?;
        let version = current
            .metadata
            .as_ref()
            .map_or(0, |metadata| metadata.resource_version);
        let request = proto::UpdateSandboxRequest {
            workspace_scope: Some(proto::workspace_selector(workspace)),
            name: name.to_owned(),
            image: Some(image.to_owned()),
            expected_resource_version: version,
            request_id: uuid::Uuid::new_v4().to_string(),
            ..Default::default()
        };
        match updates.update_sandbox(rpc(request)).await {
            Ok(response) => {
                return response
                    .into_inner()
                    .sandbox
                    .ok_or_else(|| testkit::Error::msg("the update response has no sandbox"));
            }
            Err(error) => {
                let conflict = error.code() == tonic::Code::Aborted
                    && testkit::sdk::SdkError::from_status(error.clone())
                        .error_details()
                        .is_some_and(|details| {
                            details
                                .error_info()
                                .is_some_and(|info| info.reason == "RESOURCE_VERSION_CONFLICT")
                        });
                testkit::ensure!(
                    conflict && attempt < ATTEMPTS,
                    "update the image of sandbox {name}: {error}"
                );
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
    unreachable!("the last attempt returns or fails")
}

async fn expect_workspace(sandbox: &testkit::Sandbox, version: &str) -> testkit::Result {
    sandbox
        .exec([
            "/bin/sh",
            "-c",
            &format!("cat /app/version; cat {SENTINEL}"),
        ])
        .await?
        .expect_stdout(&format!("{version}\npreserved-session"))?;
    Ok(())
}

/// Replacing the image of a stopped sandbox replaces the native container and
/// keeps the workspace volume and its recorded owner. Starting rotates the
/// runtime descriptor, and a start that finds only the old descriptor (an
/// interrupted publication) repairs it from the bootstrap. Deleting removes
/// the container, every sandbox-owned volume and the private state directory.
#[testkit::test]
async fn image_update_replaces_container_and_keeps_workspace(cx: &mut Context) -> testkit::Result {
    cx.expect_compute_driver("docker").await?;
    let engine = Engine::from_env()?;
    let selected = testkit::Gateway::from_env()?;
    let workspace = selected.workspace.as_str();
    let gateway = selected.connect().await?;
    let mut client = gateway.raw_grpc();
    let mut updates = gateway.raw_sandbox_updates();

    let image_a = engine
        .build_test_image(
            cx,
            "update-a",
            &format!(
                "FROM {}\nUSER 0:0\nRUN mkdir -p /app && echo A > /app/version\n",
                testkit::base_image()
            ),
        )
        .await?;
    let image_b = engine
        .build_test_image(
            cx,
            "update-b",
            &format!(
                "FROM {}\nUSER 0:0\nRUN mkdir -p /app && echo B > /app/version\n",
                testkit::base_image()
            ),
        )
        .await?;

    let sandbox = cx
        .cli_sandbox("img")
        .image(&image_a.tag)
        .policy_yaml(POLICY)
        .command(["/bin/sh", "-c", "exec sleep 86400"])
        .create_ready()
        .await?;
    let id = sandbox.id().to_owned();
    let before = workload(&engine, sandbox.name()).await?;
    let namespace = before["Config"]["Labels"]["openshell.ai/sandbox-namespace"]
        .as_str()
        .ok_or_else(|| testkit::Error::msg("the workload has no sandbox-namespace label"))?
        .to_owned();
    let state = state_directory(&namespace, &id)?;
    let descriptor = state.join("runtime-descriptor.json");
    let volume = workspace_volume(&before)?;
    let record = read_json(&state.join("workspace-storage.json"))?;
    testkit::ensure!(
        record["sandbox_id"] == id,
        "workspace record names the sandbox"
    );
    testkit::ensure!(
        record["volume_identity"]["name"] == volume,
        "record names the volume"
    );
    testkit::ensure!(
        record["uid"] == UID && record["gid"] == GID,
        "record owner is {UID}:{GID}"
    );
    let created = volume_created(&engine, &volume).await?;

    sandbox
        .exec([
            "/bin/sh",
            "-c",
            &format!(
                "test \"$(id -u):$(id -g)\" = {UID}:{GID}; printf preserved-session > {SENTINEL}"
            ),
        ])
        .await?
        .success()?;

    sandbox.stop().await?;
    update_stopped_sandbox(
        &mut client,
        &mut updates,
        workspace,
        sandbox.name(),
        &image_b.tag,
    )
    .await?;

    let replaced = workload(&engine, sandbox.name()).await?;
    testkit::ensure!(
        replaced["Id"] != before["Id"],
        "the native container was replaced"
    );
    testkit::ensure!(
        replaced["Image"] != before["Image"],
        "the container runs a new image"
    );
    testkit::ensure!(
        workspace_volume(&replaced)? == volume,
        "the workspace volume is reused"
    );
    testkit::ensure!(
        replaced["State"]["Running"] == false,
        "the replacement starts stopped"
    );

    sandbox.start().await?;
    sandbox.wait_ready().await?;
    expect_workspace(&sandbox, "B").await?;
    testkit::ensure!(
        volume_created(&engine, &volume).await? == created,
        "the workspace volume was not recreated"
    );

    // Each start rotates the runtime descriptor.
    sandbox.stop().await?;
    let previous_text = std::fs::read_to_string(&descriptor).context("read descriptor")?;
    let previous = json(&previous_text, "runtime descriptor")?;
    sandbox.start().await?;
    sandbox.wait_ready().await?;
    let current = read_json(&descriptor)?;
    testkit::ensure!(
        current["generation"] != previous["generation"],
        "a start rotates the descriptor generation"
    );

    // Recreate an interrupted publication: only the old descriptor survived.
    sandbox.stop().await?;
    std::fs::write(&descriptor, &previous_text).context("restore the old descriptor")?;
    sandbox.start().await?;
    sandbox.wait_ready().await?;
    expect_workspace(&sandbox, "B").await?;
    let repaired = read_json(&descriptor)?;
    let bootstrap = read_json(&state.join("boundary-bootstrap.json"))?;
    testkit::ensure!(
        repaired["generation"] != previous["generation"],
        "descriptor was repaired"
    );
    testkit::ensure!(
        repaired["generation"] == bootstrap["generation"],
        "generation matches bootstrap"
    );
    testkit::ensure!(
        repaired["session_id"] == bootstrap["session_id"],
        "session matches bootstrap"
    );
    testkit::ensure!(
        repaired["provisioning_evidence"] == bootstrap["provisioning_evidence"],
        "provisioning evidence matches bootstrap"
    );

    let retained = owned_volumes(&engine, &id).await?;
    testkit::ensure!(
        retained.contains(&volume) && retained.len() >= MIN_SANDBOX_VOLUMES,
        "expected the workspace and at least {MIN_SANDBOX_VOLUMES} owned volumes, found {retained:?}"
    );

    let native_id = replaced["Id"].as_str().unwrap_or_default().to_owned();
    sandbox.delete().await?;
    sandbox.expect_absent().await?;
    testkit::ensure!(
        !exists(&engine, "container", &native_id).await,
        "native container removed"
    );
    testkit::ensure!(
        !exists(&engine, "volume", &volume).await,
        "workspace volume removed"
    );
    testkit::ensure!(
        owned_volumes(&engine, &id).await?.is_empty(),
        "every sandbox-owned volume was removed"
    );
    testkit::ensure!(!state.exists(), "the private state directory was removed");
    Ok(())
}
