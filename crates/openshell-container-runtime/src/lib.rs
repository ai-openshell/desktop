// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Code shared by the `OpenShell` desktop compute drivers.

use std::path::PathBuf;

use openshell_core::config::{DEFAULT_SUPERVISOR_IMAGE_REPO, resolve_supervisor_image_tag};

pub mod podman_socket;

#[must_use]
pub fn docker_socket_candidates() -> Vec<PathBuf> {
    let mut candidates = vec![PathBuf::from("/var/run/docker.sock")];
    if let Some(home) = std::env::var_os("HOME") {
        candidates.push(PathBuf::from(home).join(".docker/run/docker.sock"));
    }
    if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        candidates.push(PathBuf::from(runtime_dir).join("docker.sock"));
    }
    candidates
}

// The core default helpers also consult the daemon environment. Only the
// build-time tag should affect an image omitted from the driver table.
fn image_tag() -> String {
    resolve_supervisor_image_tag(&[
        option_env!("OPENSHELL_IMAGE_TAG").unwrap_or(""),
        option_env!("IMAGE_TAG").unwrap_or(""),
        env!("CARGO_PKG_VERSION"),
    ])
}

#[must_use]
pub fn default_supervisor_image() -> String {
    format!("{DEFAULT_SUPERVISOR_IMAGE_REPO}:{}", image_tag())
}
