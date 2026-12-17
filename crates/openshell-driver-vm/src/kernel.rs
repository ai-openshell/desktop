// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use std::fs::File;
use std::io::{self, Write};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::Arc;

use tokio::process::Command;
use tonic::Status;

#[derive(Clone)]
pub(super) struct PinnedKernel {
    pub(super) file: Arc<File>,
    pub(super) sha256: [u8; 32],
}

impl PinnedKernel {
    pub(super) fn open(path: &Path) -> Result<Self, String> {
        let file = crate::runtime::open_kernel(path)?;
        let sha256 = hash_kernel(&file, io::sink())
            .map_err(|error| format!("hash kernel_path {}: {error}", path.display()))?;
        Ok(Self {
            file: Arc::new(file),
            sha256,
        })
    }

    pub(super) fn from_stdin(sha256: [u8; 32]) -> io::Result<Self> {
        let file = File::from(io::stdin().as_fd().try_clone_to_owned()?);
        Ok(Self {
            file: Arc::new(file),
            sha256,
        })
    }

    pub(super) async fn attach(&self, command: &mut Command) -> Result<(), Status> {
        let kernel = self.clone();
        let file = tokio::task::spawn_blocking(move || kernel.verified_file())
            .await
            .map_err(|error| Status::internal(format!("verify guest kernel: {error}")))?
            .map_err(|error| {
                Status::failed_precondition(format!("verify guest kernel: {error}"))
            })?;
        command
            .arg("--vm-kernel-image")
            .arg(format!("/dev/fd/{}", file.as_raw_fd()));
        // SAFETY: only the child clears CLOEXEC. The closure keeps the file alive
        // through exec and fcntl is async-signal-safe.
        unsafe {
            command.pre_exec(move || {
                rustix::io::fcntl_setfd(&file, rustix::io::FdFlags::empty())?;
                Ok(())
            });
        }
        Ok(())
    }

    fn verified_file(&self) -> io::Result<File> {
        #[cfg(target_os = "linux")]
        let (file, digest) = (self.file.try_clone()?, hash_kernel(&self.file, io::sink())?);
        // Darwin's /dev/fd duplicates the shared offset. Give each libkrun
        // reader a private, unlinked copy so concurrent boots start at byte zero.
        #[cfg(target_os = "macos")]
        let (file, digest) = {
            use std::io::Seek;
            use std::os::unix::fs::OpenOptionsExt;
            let path = std::env::temp_dir().join(format!(
                "openshell-kernel-{}",
                super::random_boundary_token().map_err(io::Error::other)?
            ));
            let mut copy = File::options()
                .read(true)
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&path)?;
            std::fs::remove_file(path)?;
            let digest = hash_kernel(&self.file, &mut copy)?;
            copy.rewind()?;
            (copy, digest)
        };
        if digest != self.sha256 {
            return Err(io::Error::other(
                "kernel_path contents changed since VM driver startup",
            ));
        }
        Ok(file)
    }
}

fn hash_kernel(file: &File, mut output: impl Write) -> io::Result<[u8; 32]> {
    let mut digest = openshell_crypto::sha256_digest()
        .map_err(|err| io::Error::new(io::ErrorKind::Other, err))?;
    let mut offset = 0;
    let mut buffer = [0; 8192];
    loop {
        let n = file.read_at(&mut buffer, offset)?;
        if n == 0 {
            return digest
                .finish()
                .map_err(|err| io::Error::new(io::ErrorKind::Other, err));
        }
        digest
            .update(&buffer[..n])
            .map_err(|err| io::Error::new(io::ErrorKind::Other, err))?;
        output.write_all(&buffer[..n])?;
        offset += n as u64;
    }
}
