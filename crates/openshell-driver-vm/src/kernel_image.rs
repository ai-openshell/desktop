// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Fetches the guest kernel from an OCI image.
//!
//! The operator names a kernel with `kernel_path` (a host file) or
//! `kernel_image` (an OCI image holding one). A path always wins. The image is
//! fetched into the driver's state directory, cached by layer digest, and the
//! cached file then serves as `kernel_path`, so `PinnedKernel` verifies it like
//! any other kernel.

use std::path::{Path, PathBuf};

use oci_client::Reference;
use openshell_container_runtime::oci_binary::{
    DEFAULT_MAX_KERNEL_BYTES, Entry, FetchedFile, FileSpec, fetch_layer_file,
    host_oci_architecture, registry_auth_for, registry_client,
};

use crate::kernel_format::check_kernel_bytes;

/// Directory under the driver's state directory that caches fetched kernels.
const CACHE_DIR: &str = "guest-kernel";

/// The name of the kernel file inside the image layer for `arch`
/// (`std::env::consts::ARCH` spelling): `bzImage` on `x86_64`, `Image` on
/// aarch64. The layer also holds `vmlinux` and `vmlinux.config`.
fn kernel_file_name(arch: &str) -> Result<&'static str, String> {
    match arch {
        "x86_64" => Ok("bzImage"),
        "aarch64" => Ok("Image"),
        other => Err(format!("no guest kernel is defined for {other}")),
    }
}

/// Parse `kernel_image` as an OCI reference. Nothing touches the network.
///
/// # Errors
///
/// Fails when `image` is not a valid OCI reference.
pub fn parse_kernel_image(image: &str) -> Result<Reference, String> {
    image
        .parse()
        .map_err(|error| format!("invalid kernel_image '{image}': {error}"))
}

/// Fetch the kernel for this host from the OCI image `image` into `cache_base`
/// and return the cached file.
///
/// # Errors
///
/// Fails when the reference is invalid, the host architecture has no kernel,
/// or the fetch or the format check fails.
pub async fn fetch_kernel_image(image: &str, cache_base: &Path) -> Result<PathBuf, String> {
    let reference = parse_kernel_image(image)?;
    let name = kernel_file_name(std::env::consts::ARCH)?;
    let cache_path = |digest: &str| {
        cache_base
            .join(CACHE_DIR)
            .join(digest.replace(':', "-"))
            .join(name)
    };
    let FetchedFile { path, .. } = fetch_layer_file(
        &registry_client(host_oci_architecture()),
        &reference,
        &registry_auth_for(reference.registry()),
        &FileSpec {
            what: "kernel image",
            entry: Entry::Named(name),
            max_bytes: DEFAULT_MAX_KERNEL_BYTES,
            mode: 0o644,
            cache_path: &cache_path,
            validate: &|bytes| {
                check_kernel_bytes(std::env::consts::ARCH, bytes)
                    .map_err(|error| format!("guest kernel: {error}"))
            },
        },
    )
    .await
    .map_err(|error| format!("kernel_image '{image}': {error}"))?;
    Ok(path)
}

/// Check that a kernel source is configured, without fetching.
///
/// A path must name a bootable kernel. An image must parse as an OCI reference;
/// it is fetched only when the driver starts.
///
/// # Errors
///
/// Fails when neither source is set, or a set path is not a bootable kernel.
pub fn validate_kernel_source(
    kernel_path: Option<&Path>,
    kernel_image: Option<&str>,
) -> Result<(), String> {
    match (kernel_path, kernel_image) {
        (None, Some(image)) => parse_kernel_image(image).map(|_| ()),
        (Some(path), _) => crate::runtime::validate_kernel_path(Some(path)).map(|_| ()),
        (None, None) => Err(
            "a guest kernel is required: set kernel_path to a host kernel file, \
             or kernel_image to an OCI image holding one, in [openshell.drivers.vm] \
             (or pass --kernel-image)"
                .to_string(),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_kernel_file_depends_on_the_architecture() {
        assert_eq!(kernel_file_name("x86_64").unwrap(), "bzImage");
        assert_eq!(kernel_file_name("aarch64").unwrap(), "Image");
        assert!(kernel_file_name("riscv64").is_err());
    }

    #[test]
    fn an_invalid_reference_is_named() {
        let error = parse_kernel_image("Not A Ref").unwrap_err();
        assert!(error.contains("invalid kernel_image"), "{error}");
    }

    #[test]
    fn an_image_satisfies_the_source_only_when_no_path_is_set() {
        validate_kernel_source(None, Some("quay.io/example/kernel:1")).unwrap();
        for bad in ["", "   ", "Not A Ref"] {
            let error = validate_kernel_source(None, Some(bad)).unwrap_err();
            assert!(error.contains("invalid kernel_image"), "{bad:?}: {error}");
        }
        let absent = Path::new("/nonexistent/kernel");
        assert!(
            validate_kernel_source(Some(absent), Some("quay.io/example/kernel:1")).is_err(),
            "an explicit path is validated even when an image is also set"
        );
        let error = validate_kernel_source(None, None).unwrap_err();
        assert!(error.contains("kernel_path"), "{error}");
        assert!(error.contains("kernel_image"), "{error}");
    }
}
