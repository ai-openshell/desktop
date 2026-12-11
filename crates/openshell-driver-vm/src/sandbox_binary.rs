// SPDX-License-Identifier: Apache-2.0

//! The operator's `sandbox_bin_path`: the `openshell-sandbox` binary the
//! driver installs in every guest. The driver embeds no copy of its own.

use std::path::Path;

use openshell_core::driver_utils::validate_linux_elf_binary;

fn required(path: Option<&Path>) -> Result<&Path, String> {
    path.ok_or_else(|| {
        "sandbox_bin_path is required when using the vm compute driver: set it in \
         [openshell.drivers.vm], pass --sandbox-bin-path, or set OPENSHELL_SANDBOX_BIN_PATH \
         to the static Linux openshell-sandbox binary"
            .to_string()
    })
}

fn validate(path: &Path) -> Result<(), String> {
    validate_linux_elf_binary(path).map_err(|error| format!("sandbox_bin_path: {error}"))
}

/// Check that `sandbox_bin_path` is set and names a Linux ELF file.
pub fn validate_sandbox_bin_path(path: Option<&Path>) -> Result<(), String> {
    validate(required(path)?)
}

/// Read the guest sandbox binary named by `sandbox_bin_path`.
pub fn load_sandbox_binary(path: Option<&Path>) -> Result<Vec<u8>, String> {
    let path = required(path)?;
    validate(path)?;
    std::fs::read(path).map_err(|error| {
        format!(
            "sandbox_bin_path: failed to read '{}': {error}",
            path.display()
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unset_path_names_the_key_the_flag_and_the_variable() {
        for error in [
            validate_sandbox_bin_path(None).unwrap_err(),
            load_sandbox_binary(None).unwrap_err(),
        ] {
            assert!(error.contains("sandbox_bin_path is required"), "{error}");
            assert!(error.contains("--sandbox-bin-path"), "{error}");
            assert!(error.contains("OPENSHELL_SANDBOX_BIN_PATH"), "{error}");
        }
    }

    #[test]
    fn a_missing_or_non_elf_file_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("script");
        std::fs::write(&script, b"#!/bin/sh\n").unwrap();
        let absent = dir.path().join("absent");

        for path in [&script, &absent] {
            let error = validate_sandbox_bin_path(Some(path)).unwrap_err();
            assert!(error.starts_with("sandbox_bin_path: "), "{error}");
            assert!(load_sandbox_binary(Some(path)).is_err());
        }
        let error = validate_sandbox_bin_path(Some(&script)).unwrap_err();
        assert!(error.contains("not a Linux ELF executable"), "{error}");
    }

    #[test]
    fn a_linux_elf_file_is_valid_and_loads_as_its_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("openshell-sandbox");
        std::fs::write(&path, b"\x7fELFsandbox").unwrap();

        validate_sandbox_bin_path(Some(&path)).unwrap();
        assert_eq!(load_sandbox_binary(Some(&path)).unwrap(), b"\x7fELFsandbox");
    }
}
