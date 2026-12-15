// SPDX-License-Identifier: Apache-2.0

//! How the Podman driver delivers the gateway's additional destination CA to
//! a sandbox's supervisor, in the environment's user-namespace mode.
//!
//! The environment configures the gateway with an additional CA
//! (`openshell.supervisor.network.additional_ca_bundle`). OpenShell's
//! `features/additional-ca` suite checks that sandbox egress trusts it.

use container_engine_support::Engine;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use testkit::{Context, Error, Gateway, ResultExt as _};

fn main() -> std::process::ExitCode {
    testkit::main()
}

/// Where the supervisor reads the additional CA.
const ADDITIONAL_CA_PATH: &str = "/etc/openshell/tls/additional/ca-bundle.pem";
/// Where the supervisor reads the gateway's mTLS CA when it is bind-mounted.
const GATEWAY_CA_PATH: &str = "/etc/openshell/tls/client/ca.crt";
/// The prefix of the secret that carries the gateway's mTLS CA when user
/// namespaces remap UIDs.
const GATEWAY_CA_SECRET_PREFIX: &str = "openshell-tls-ca-";

/// The supervisor gets the additional CA in a read-only mount of its own and
/// is told where it is. For a TLS gateway it also gets the gateway's CA, as a
/// separate mount or a secret depending on the user-namespace mode.
#[testkit::test]
async fn supervisor_gets_additional_ca_beside_gateway_ca(cx: &mut Context) -> testkit::Result {
    cx.expect_compute_driver("podman").await?;
    let gateway_uses_tls = Gateway::from_env()?.endpoint.starts_with("https://");
    let engine = Engine::from_env()?;
    let sandbox = cx
        .sandbox("aca")
        .command(["sleep", "infinity"])
        .create_ready()
        .await?;
    let supervisor = engine
        .container_for_role(sandbox.name(), "supervisor")
        .await?;

    let mounts: Vec<Mount> = inspect_json(&engine, &supervisor, "{{json .Mounts}}").await?;
    let additional = one_read_only_at(&mounts, ADDITIONAL_CA_PATH)?;
    match mounts
        .iter()
        .find(|mount| mount.destination == GATEWAY_CA_PATH)
    {
        Some(gateway) => {
            testkit::ensure!(
                gateway_uses_tls,
                "a plaintext gateway should not mount a CA at {GATEWAY_CA_PATH}: {mounts:#?}"
            );
            testkit::ensure!(
                gateway.source != additional.source,
                "the gateway's CA and the additional CA should come from different files: \
                 {mounts:#?}"
            );
        }
        None => {
            let secrets: Option<Vec<Secret>> =
                inspect_json(&engine, &supervisor, "{{json .Config.Secrets}}").await?;
            let secrets = secrets.unwrap_or_default();
            let has_gateway_ca_secret = secrets
                .iter()
                .any(|secret| secret.name.starts_with(GATEWAY_CA_SECRET_PREFIX));
            testkit::ensure!(
                has_gateway_ca_secret == gateway_uses_tls,
                "with no CA mount at {GATEWAY_CA_PATH}, the supervisor should get a \
                 {GATEWAY_CA_SECRET_PREFIX}* secret only for a TLS gateway \
                 (TLS: {gateway_uses_tls}); mounts: {mounts:#?}; secrets: {secrets:?}"
            );
        }
    }

    let command: Option<Vec<String>> =
        inspect_json(&engine, &supervisor, "{{json .Config.Cmd}}").await?;
    let command = command.unwrap_or_default();
    testkit::ensure!(
        flag_values(&command, "--additional-ca-bundle") == [ADDITIONAL_CA_PATH],
        "the supervisor command should pass --additional-ca-bundle {ADDITIONAL_CA_PATH} once: \
         {command:?}"
    );
    Ok(())
}

/// A container mount, as `container inspect` reports it.
#[derive(Debug, Deserialize)]
struct Mount {
    #[serde(rename = "Source")]
    source: String,
    #[serde(rename = "Destination")]
    destination: String,
    #[serde(rename = "RW")]
    rw: bool,
}

/// A Podman secret a container gets.
#[derive(Debug, Deserialize)]
struct Secret {
    #[serde(rename = "Name")]
    name: String,
}

/// `container inspect --format format` for `id`, where `format` prints JSON.
async fn inspect_json<T: DeserializeOwned>(
    engine: &Engine,
    id: &str,
    format: &str,
) -> testkit::Result<T> {
    let output = engine.inspect_container(id, format).await?;
    serde_json::from_str(output.trim()).context(format!("parse {format} of {id}"))
}

/// The one mount at `destination`. Fails unless there is exactly one and it
/// is read-only.
fn one_read_only_at<'a>(mounts: &'a [Mount], destination: &str) -> testkit::Result<&'a Mount> {
    let at: Vec<_> = mounts
        .iter()
        .filter(|mount| mount.destination == destination)
        .collect();
    match at.as_slice() {
        [mount] if !mount.rw => Ok(mount),
        _ => Err(Error::msg(format!(
            "expected one read-only mount at {destination}: {mounts:#?}"
        ))),
    }
}

/// The values `command` passes for `flag` (`<flag> <value>`), in order.
fn flag_values<'a>(command: &'a [String], flag: &str) -> Vec<&'a str> {
    command
        .windows(2)
        .filter(|pair| pair[0] == flag)
        .map(|pair| pair[1].as_str())
        .collect()
}
