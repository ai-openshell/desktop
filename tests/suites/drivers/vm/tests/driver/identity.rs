// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::time::Duration;

use testkit::sdk::SandboxPhase;
use testkit::{Context, Error, Sandbox, ensure};

// VM stop terminates the guest without flushing its page cache. Flush the
// fixture before readiness so the restart checks durable content and ownership.
const MAIN: &str = r#"
set -eu
if [ ! -f /sandbox/canonical-identity ]; then
    printf '%s:%s\n' "$(id -u)" "$(id -g)" > /sandbox/canonical-identity
    sync
fi
exec sleep infinity
"#;

fn policy(user: &str, group: &str) -> String {
    format!(
        r#"version: 1
filesystem_policy:
  include_workdir: true
  read_only: [/usr, /lib, /lib64, /proc, /etc, /dev/urandom]
  read_write: [/sandbox, /tmp, /dev/null]
landlock:
  compatibility: hard_requirement
process:
  run_as_user: "{user}"
  run_as_group: "{group}"
network_policies: {{}}
"#
    )
}

async fn create(cx: &Context, suffix: &str, user: &str, group: &str) -> testkit::Result<Sandbox> {
    let sandbox = cx
        .cli_sandbox(suffix)
        .policy_yaml(policy(user, group))
        .command(["sh", "-c", MAIN])
        .create_ready()
        .await?;
    sandbox
        .poll_exec(
            "the canonical main's identity file",
            Duration::from_secs(15),
            ["test", "-s", "/sandbox/canonical-identity"],
            |output| output.exit_code == 0,
        )
        .await?;
    Ok(sandbox)
}

async fn observed_identity(sandbox: &Sandbox) -> testkit::Result<(u32, u32)> {
    let output = sandbox
        .exec([
            "sh",
            "-ec",
            r#"
actual="$(id -u):$(id -g)"
canonical="$(cat /sandbox/canonical-identity)"
owner="$(stat -c %u:%g /sandbox/canonical-identity)"
if [ "$actual" != "$canonical" ] || [ "$actual" != "$owner" ]; then
    echo "exec=$actual canonical=$canonical owner=$owner" >&2
    exit 1
fi
printf '%s\n' "$actual"
"#,
        ])
        .await?
        .success()?;
    let pair = output.stdout.trim();
    let (uid, gid) = pair
        .split_once(':')
        .and_then(|(uid, gid)| Some((uid.parse().ok()?, gid.parse().ok()?)))
        .ok_or_else(|| Error::msg(format!("expected numeric UID:GID, got {pair:?}")))?;
    let status = sandbox.get_json().await?;
    let message = format!("Resolved workload UID:GID is {pair}");
    ensure!(
        status["conditions"].as_array().is_some_and(|conditions| {
            conditions.iter().any(|condition| {
                condition["type"] == "WorkloadIdentity" && condition["message"] == message
            })
        }),
        "sandbox status did not report the observed identity {pair}: {status}"
    );
    Ok((uid, gid))
}

/// The canonical process, exec, and gateway status agree on the workload
/// identity. Stopping and starting the VM preserves it and file ownership.
#[testkit::test]
async fn workload_identity_is_reported_and_survives_restart(cx: &mut Context) -> testkit::Result {
    cx.expect_compute_driver("vm").await?;
    let sandbox = create(cx, "id", "", "").await?;
    let before = observed_identity(&sandbox).await?;
    // A second file that the main command never creates distinguishes overlay
    // persistence from recreating the canonical fixture after a restart.
    sandbox
        .exec(["sh", "-ec", "touch /sandbox/before-restart; sync"])
        .await?
        .success()?;
    sandbox.stop().await?;
    sandbox
        .wait_phase(SandboxPhase::Stopped, Duration::from_secs(60))
        .await?;
    sandbox.start().await?;
    sandbox.wait_ready().await?;
    let after = observed_identity(&sandbox).await?;
    ensure!(
        before == after,
        "identity changed from {before:?} to {after:?}"
    );
    sandbox
        .exec(["stat", "-c", "%u:%g", "/sandbox/before-restart"])
        .await?
        .success()?
        .expect_stdout(&format!("{}:{}\n", before.0, before.1))?;
    Ok(())
}

/// Numeric and symbolic selectors that match the VM identity are accepted.
#[testkit::test]
async fn matching_workload_identity_selectors_are_accepted(cx: &mut Context) -> testkit::Result {
    cx.expect_compute_driver("vm").await?;
    let baseline = create(cx, "base", "", "").await?;
    let expected = observed_identity(&baseline).await?;
    baseline.delete().await?;
    let (uid, gid) = (expected.0.to_string(), expected.1.to_string());
    for (suffix, user, group) in [
        ("uid", uid.as_str(), ""),
        ("gid", "", gid.as_str()),
        ("named", "sandbox", "sandbox"),
    ] {
        let sandbox = create(cx, suffix, user, group).await?;
        let actual = observed_identity(&sandbox).await?;
        ensure!(
            actual == expected,
            "selectors {user:?}:{group:?} resolved to {actual:?}, expected {expected:?}"
        );
        sandbox.delete().await?;
    }
    Ok(())
}

/// A conflicting user or group is rejected with the resolved identity.
#[testkit::test]
async fn conflicting_workload_identity_selectors_are_rejected(cx: &mut Context) -> testkit::Result {
    cx.expect_compute_driver("vm").await?;
    let baseline = create(cx, "base", "", "").await?;
    let (uid, gid) = observed_identity(&baseline).await?;
    baseline.delete().await?;
    let wrong_uid = if uid == 10000 { "10001" } else { "10000" };
    let wrong_gid = if gid == 10000 { "10001" } else { "10000" };
    for (suffix, user, group, field) in [
        ("uid", wrong_uid, "", "run_as_user"),
        ("gid", "", wrong_gid, "run_as_group"),
    ] {
        let output = cx
            .cli_sandbox(suffix)
            .policy_yaml(policy(user, group))
            .run()
            .await?
            .failure()?
            .report_text();
        ensure!(
            output.contains(field) && output.contains(&format!("{uid}:{gid}")),
            "rejection must name {field} and the resolved identity {uid}:{gid}:\n{output}"
        );
    }
    Ok(())
}
