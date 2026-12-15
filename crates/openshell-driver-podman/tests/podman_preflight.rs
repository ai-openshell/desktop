// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::time::Duration;

use openshell_driver_podman::PodmanComputeDriver;
use openshell_driver_podman::config::settings_from_table;

#[test]
fn unreachable_podman_socket_fails_with_the_configured_path() {
    let directory = tempfile::tempdir().unwrap();
    let socket = directory.path().join("missing.sock");
    let binary = directory.path().join("openshell-sandbox");
    std::fs::write(&binary, b"\x7fELFtest").unwrap();
    let config = settings_from_table(&format!(
        "socket_path = '{}'\nsandbox_bin_path = '{}'",
        socket.display(),
        binary.display()
    ))
    .unwrap();

    temp_env::with_var("XDG_DATA_HOME", Some(directory.path()), || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .build()
            .unwrap()
            .block_on(async {
                let error = tokio::time::timeout(
                    Duration::from_secs(30),
                    PodmanComputeDriver::new(config, None),
                )
                .await
                .expect("Podman connection retries should be bounded")
                .unwrap_err()
                .to_string();

                assert!(error.contains("connection error"), "{error}");
                assert!(error.contains(socket.to_str().unwrap()), "{error}");
            });
    });
}
