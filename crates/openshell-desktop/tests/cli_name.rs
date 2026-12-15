// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::process::Command;

fn assert_usage(output: &str) {
    let mut usage = output.lines().filter(|line| line.starts_with("Usage:"));
    assert!(
        usage
            .clone()
            .any(|line| line == "Usage: openshelld" || line.starts_with("Usage: openshelld ")),
        "missing openshelld usage line:\n{output}"
    );
    assert!(
        usage.all(|line| !line.contains("openshell-gateway")),
        "gateway name in usage:\n{output}"
    );
}

#[test]
fn help_and_argument_errors_use_openshelld_name() -> std::io::Result<()> {
    let home = tempfile::tempdir()?;
    let run = |args: &[&str]| {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_openshelld"));
        for (key, _) in std::env::vars_os() {
            if key.as_encoded_bytes().starts_with(b"OPENSHELL_") {
                cmd.env_remove(key);
            }
        }
        for key in ["HOME", "XDG_CONFIG_HOME", "XDG_STATE_HOME", "XDG_DATA_HOME"] {
            cmd.env(key, home.path());
        }
        cmd.current_dir(home.path()).args(args).output()
    };

    let help = run(&["--help"])?;
    assert!(help.status.success(), "{help:?}");
    assert_usage(&String::from_utf8_lossy(&help.stdout));

    // Skip first-start PKI bootstrap before clap rejects the unknown flag.
    let error = run(&["--disable-tls", "--bad-flag"])?;
    assert!(
        error.status.code().is_some_and(|code| code != 0),
        "{error:?}"
    );
    let stderr = String::from_utf8_lossy(&error.stderr);
    assert!(stderr.contains("--bad-flag"), "{error:?}");
    assert_usage(&stderr);

    assert!(
        home.path().read_dir()?.next().is_none(),
        "openshelld wrote to the temporary home: {help:?} {error:?}"
    );
    Ok(())
}
