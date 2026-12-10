// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Desktop-specific startup for the `openshelld` gateway.

pub mod bootstrap;
pub mod multicall;

/// What `openshelld --version` prints: this binary's version and commit, and the gateway it is
/// built on.
///
/// The gateway's own `--version` reports `openshell-gateway`, so this is how a package or a log
/// tells `openshelld` from the stock gateway, and which `desktop` commit it came from.
#[must_use]
pub fn version_string() -> String {
    format_version(
        env!("CARGO_PKG_VERSION"),
        env!("OPENSHELLD_COMMIT"),
        openshell_core::VERSION,
    )
}

fn format_version(version: &str, commit: &str, gateway_version: &str) -> String {
    format!("openshelld {version} ({commit}) on openshell-gateway {gateway_version}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_names_openshelld_its_commit_and_the_gateway() {
        assert_eq!(
            format_version("1.2.3", "0123456ab", "0.1.0-dev.4+gabcdef123"),
            "openshelld 1.2.3 (0123456ab) on openshell-gateway 0.1.0-dev.4+gabcdef123"
        );
    }

    #[test]
    fn version_starts_with_the_binary_name() {
        assert!(version_string().starts_with("openshelld "));
    }
}
