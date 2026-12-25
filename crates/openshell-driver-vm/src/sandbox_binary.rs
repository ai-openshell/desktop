// SPDX-License-Identifier: Apache-2.0

//! The operator's `sandbox_runtime_path`: the `openshell-sandbox` binary the
//! driver installs in every guest. The driver embeds no copy of its own.

use std::path::Path;

use openshell_core::driver_utils::validate_linux_elf_binary;

fn required(path: Option<&Path>) -> Result<&Path, String> {
    path.ok_or_else(|| {
        "sandbox_runtime_path is required when using the vm compute driver unless \
         sandbox_runtime_image is set: set it in [openshell.drivers.vm], or pass \
         --sandbox-runtime-path pointing to the static Linux openshell-sandbox binary"
            .to_string()
    })
}

fn validate(path: &Path) -> Result<(), String> {
    validate_linux_elf_binary(path).map_err(|error| format!("sandbox_runtime_path: {error}"))
}

/// Check that a sandbox binary source is configured, without fetching.
///
/// A path must name a Linux ELF file and wins over an image. An image is
/// fetched only when the driver starts, so here it only has to parse.
pub fn validate_sandbox_source(path: Option<&Path>, image: Option<&str>) -> Result<(), String> {
    match (path, image) {
        (None, Some(image)) => {
            openshell_container_runtime::oci_binary::parse_sandbox_image(image).map(|_| ())
        }
        _ => validate_sandbox_runtime_path(path),
    }
}

/// Check that `sandbox_runtime_path` is set and names a Linux ELF file.
pub fn validate_sandbox_runtime_path(path: Option<&Path>) -> Result<(), String> {
    validate(required(path)?)
}

/// Read the guest sandbox binary named by `sandbox_runtime_path`.
pub fn load_sandbox_binary(path: Option<&Path>) -> Result<Vec<u8>, String> {
    let path = required(path)?;
    validate(path)?;
    std::fs::read(path).map_err(|error| {
        format!(
            "sandbox_runtime_path: failed to read '{}': {error}",
            path.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unset_path_names_the_key_and_the_flag() {
        for error in [
            validate_sandbox_runtime_path(None).unwrap_err(),
            load_sandbox_binary(None).unwrap_err(),
        ] {
            assert!(
                error.contains("sandbox_runtime_path is required"),
                "{error}"
            );
            assert!(error.contains("--sandbox-runtime-path"), "{error}");
        }
    }

    #[test]
    fn a_blank_or_malformed_image_is_rejected_unless_a_path_is_set() {
        for bad in [
            "",
            "   ",
            "not a reference",
            "quay.io/x@sha256:abc",
            "quay.io/x:",
        ] {
            let error = validate_sandbox_source(None, Some(bad)).unwrap_err();
            assert!(error.contains("sandbox_runtime_image"), "{bad:?}: {error}");
        }

        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join("openshell-sandbox");
        std::fs::write(&binary, b"\x7fELFsandbox").unwrap();
        validate_sandbox_source(Some(&binary), Some("not a reference")).unwrap();
    }

    #[test]
    fn an_image_satisfies_the_source_only_when_no_path_is_set() {
        validate_sandbox_source(None, Some("quay.io/example/sandbox:1")).unwrap();
        assert!(validate_sandbox_source(None, None).is_err());
        let absent = Path::new("/nonexistent/openshell-sandbox");
        assert!(
            validate_sandbox_source(Some(absent), Some("quay.io/example/sandbox:1")).is_err(),
            "an explicit path is validated even when an image is also set"
        );
    }

    #[test]
    fn a_missing_or_non_elf_file_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("script");
        std::fs::write(&script, b"#!/bin/sh\n").unwrap();
        let absent = dir.path().join("absent");

        for path in [&script, &absent] {
            let error = validate_sandbox_runtime_path(Some(path)).unwrap_err();
            assert!(error.starts_with("sandbox_runtime_path: "), "{error}");
            assert!(load_sandbox_binary(Some(path)).is_err());
        }
        let error = validate_sandbox_runtime_path(Some(&script)).unwrap_err();
        assert!(error.contains("not a Linux ELF executable"), "{error}");
    }

    #[test]
    fn a_linux_elf_file_is_valid_and_loads_as_its_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("openshell-sandbox");
        std::fs::write(&path, b"\x7fELFsandbox").unwrap();

        validate_sandbox_runtime_path(Some(&path)).unwrap();
        assert_eq!(load_sandbox_binary(Some(&path)).unwrap(), b"\x7fELFsandbox");
    }
}
