// SPDX-License-Identifier: Apache-2.0

//! How the Docker driver delivers the gateway's additional destination CA to
//! a sandbox's supervisor.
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
/// The read-only supervisor state volume, which holds the CA for TLS gateways.
const SUPERVISOR_STATE_PATH: &str = "/.openshell/supervisor";
const GATEWAY_CA_ENV: &str = "OPENSHELL_TLS_CA=/.openshell/supervisor/tls/ca.pem";

/// The supervisor gets the additional CA in a read-only mount of its own and
/// is told where it is. It gets a separate gateway CA from its state volume
/// only when the gateway uses TLS.
#[testkit::test]
async fn supervisor_gets_additional_ca_beside_gateway_ca(cx: &mut Context) -> testkit::Result {
    cx.expect_compute_driver("docker").await?;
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
    one_read_only_at(&mounts, ADDITIONAL_CA_PATH)?;
    one_read_only_at(&mounts, SUPERVISOR_STATE_PATH)
        .context("the supervisor's read-only state volume")?;

    let env: Option<Vec<String>> =
        inspect_json(&engine, &supervisor, "{{json .Config.Env}}").await?;
    let env = env.unwrap_or_default();
    if gateway_uses_tls {
        testkit::ensure!(
            env.iter().any(|var| var == GATEWAY_CA_ENV),
            "the supervisor should read the gateway's CA from its state volume ({GATEWAY_CA_ENV}): \
             {env:?}"
        );
    } else {
        testkit::ensure!(
            !env.iter().any(|var| var.starts_with("OPENSHELL_TLS_CA=")),
            "a plaintext gateway should not supply OPENSHELL_TLS_CA: {env:?}"
        );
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
    #[serde(rename = "Destination")]
    destination: String,
    #[serde(rename = "RW")]
    rw: bool,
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

/// Fails unless there is exactly one mount at `destination` and it is
/// read-only.
fn one_read_only_at(mounts: &[Mount], destination: &str) -> testkit::Result {
    let at: Vec<_> = mounts
        .iter()
        .filter(|mount| mount.destination == destination)
        .collect();
    match at.as_slice() {
        [mount] if !mount.rw => Ok(()),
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
