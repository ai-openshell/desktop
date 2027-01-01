// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! `SELinux` detection.

use std::io;
use std::path::Path;

/// Whether `SELinux` is enabled, enforcing or permissive.
///
/// # Errors
///
/// Returns an error when selinuxfs cannot be probed.
pub fn is_enabled() -> io::Result<bool> {
    Path::new("/sys/fs/selinux/enforce").try_exists()
}
