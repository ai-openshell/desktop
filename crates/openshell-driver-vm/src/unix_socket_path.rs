// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::io;
use std::path::Path;

/// Longest Unix socket pathname, excluding the terminating NUL.
pub(crate) const MAX_LEN: usize = if cfg!(target_os = "linux") { 107 } else { 103 };

/// Validate the pathname before callers create directories or remove sockets.
pub(crate) fn check(path: &Path) -> io::Result<()> {
    let len = path.as_os_str().len();
    if len <= MAX_LEN {
        return Ok(());
    }
    Err(io::Error::new(
        io::ErrorKind::InvalidInput,
        format!(
            "Unix socket path '{}' is {len} bytes, over the {MAX_LEN}-byte limit on this platform",
            path.display()
        ),
    ))
}
