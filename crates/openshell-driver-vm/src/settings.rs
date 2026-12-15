// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The operator's `[openshell.drivers.vm]` table.

use std::path::PathBuf;

use openshell_core::UpstreamProxyConfig;

/// Why a driver table was rejected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError(pub String);

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConfigError {}

/// Operator-written settings for the VM driver.
///
/// `driver_dir` is gateway-owned: the gateway reads and removes it before it
/// forwards the table, so it is not accepted here.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(default, deny_unknown_fields)]
#[allow(clippy::struct_excessive_bools)]
pub struct VmSettings {
    /// Working directory for VM driver sandbox state.
    pub state_dir: PathBuf,
    pub runtime_dir: Option<PathBuf>,
    pub supervisor_bin_path: Option<PathBuf>,
    pub image_pull_concurrency: Option<std::num::NonZeroUsize>,
    pub registry_username: Option<String>,
    pub registry_token_file: Option<PathBuf>,
    pub gpu: bool,
    pub gpu_mem_mib: u32,
    pub gpu_vcpus: u8,
    /// Default sandbox image the driver should use when a request omits one.
    pub default_image: String,
    /// Optional override of the gateway gRPC endpoint the sandbox guest
    /// connects back to, for custom network or NAT setups. Unset, it defaults
    /// from the gateway context. The gateway supplies the gateway port and CA.
    pub grpc_endpoint: String,
    /// Bootstrap image used to boot and prepare VM sandbox target images.
    pub bootstrap_image: String,
    /// Host path to the static Linux `openshell-sandbox` binary installed in
    /// every guest. The driver needs it to start, but the table parses
    /// without it so the gateway can report the driver as unavailable.
    pub sandbox_bin_path: Option<PathBuf>,
    /// Per-image byte limit for host extraction of registry bootstrap layers.
    pub bootstrap_extraction_max_bytes: Option<std::num::NonZeroU64>,
    /// libkrun log level used by the VM driver helper.
    pub krun_log_level: u32,
    /// Default vCPU count for VM sandboxes.
    pub vcpus: u8,
    /// Default memory allocation for VM sandboxes, in MiB.
    pub mem_mib: u32,
    /// Writable overlay disk size for each VM sandbox, in MiB.
    pub overlay_disk_mib: u64,
    /// Optional UID override for the VM guest sandbox account.
    pub sandbox_uid: Option<u32>,
    /// Optional GID override for the VM guest sandbox account.
    pub sandbox_gid: Option<u32>,
    /// Directory shared with the gateway for request-scoped rootfs tar staging.
    pub rootfs_tar_staging_dir: Option<PathBuf>,
    /// Maximum accepted rootfs tar size, in bytes, before and after decompression.
    pub rootfs_tar_max_bytes: Option<u64>,
    /// Corporate forward-proxy settings. Flattening preserves the shared
    /// local-driver TOML field names.
    #[serde(flatten)]
    pub upstream_proxy: UpstreamProxyConfig,
    /// PEM CA bundle trusted for the corporate proxy and for server
    /// certificates re-signed by a TLS-intercepting proxy.
    pub proxy_ca_bundle: Option<PathBuf>,
    /// Policy DNS IPv6 egress mode and NAT64 prefixes for the host-side
    /// supervisors.
    #[serde(flatten)]
    pub ipv6_egress: openshell_core::SupervisorIpv6EgressConfig,
    /// Explicit guest-reachable SPIFFE Workload API TCP listener. VM guests
    /// cannot receive a host UNIX socket, so this requires acknowledgement.
    pub provider_spiffe_workload_api_tcp_endpoint: Option<String>,
    pub provider_spiffe_allow_guest_tcp: bool,
    /// Allow bind-mounting host directories into VM sandboxes.
    pub enable_bind_mounts: bool,
}

impl VmSettings {
    /// Default working directory for VM driver state.
    #[must_use]
    pub fn default_state_dir() -> PathBuf {
        openshell_core::paths::openshell_state_dir().map_or_else(
            |_| PathBuf::from("target/openshell-vm-driver"),
            |dir| dir.join("vm-driver"),
        )
    }

    /// Checks that need neither the gateway context nor the backend.
    fn validate(&self) -> Result<(), ConfigError> {
        for (key, path) in [
            ("runtime_dir", &self.runtime_dir),
            ("supervisor_bin_path", &self.supervisor_bin_path),
            ("registry_token_file", &self.registry_token_file),
        ] {
            if path.as_ref().is_some_and(|p| p.as_os_str().is_empty()) {
                return Err(ConfigError(format!("{key} must not be empty")));
            }
        }
        self.ipv6_egress.validate().map_err(ConfigError)?;
        if !self.grpc_endpoint.trim().is_empty() {
            openshell_driver_sdk::validate_grpc_endpoint(&self.grpc_endpoint)
                .map_err(ConfigError)?;
        }
        if self.bootstrap_image.trim().is_empty() && self.default_image.trim().is_empty() {
            return Err(ConfigError(
                "bootstrap_image or default_image is required when using the vm compute driver; sandbox images cannot be used as VM bootstrap images".to_string(),
            ));
        }
        let range = openshell_policy::MIN_SANDBOX_UID..=openshell_policy::MAX_SANDBOX_UID;
        for (field, value) in [
            ("sandbox_uid", self.sandbox_uid),
            ("sandbox_gid", self.sandbox_gid),
        ] {
            if let Some(value) = value
                && !range.contains(&value)
            {
                return Err(ConfigError(format!(
                    "{field} {value} is outside the allowed range [{}, {}]",
                    openshell_policy::MIN_SANDBOX_UID,
                    openshell_policy::MAX_SANDBOX_UID
                )));
            }
        }
        if self
            .rootfs_tar_staging_dir
            .as_ref()
            .is_some_and(|path| path.as_os_str().is_empty())
        {
            return Err(ConfigError(
                "rootfs_tar_staging_dir must not be empty when set".to_string(),
            ));
        }
        if self
            .sandbox_bin_path
            .as_ref()
            .is_some_and(|path| path.as_os_str().is_empty())
        {
            return Err(ConfigError(
                "sandbox_bin_path must not be empty when set".to_string(),
            ));
        }
        if self.rootfs_tar_max_bytes == Some(0) {
            return Err(ConfigError(
                "rootfs_tar_max_bytes must be greater than zero when set".to_string(),
            ));
        }
        self.upstream_proxy.validate().map_err(ConfigError)?;
        if let Some(path) = self.proxy_ca_bundle.as_ref() {
            if path.as_os_str().is_empty() {
                return Err(ConfigError(
                    "proxy_ca_bundle must not be empty when set".to_string(),
                ));
            }
            if self.upstream_proxy.https_proxy.is_none() {
                return Err(ConfigError(
                    "proxy_ca_bundle is set but no https_proxy is configured".to_string(),
                ));
            }
        }
        if let Some(endpoint) = self.provider_spiffe_workload_api_tcp_endpoint.as_deref() {
            openshell_core::driver_utils::validate_guest_spiffe_tcp_endpoint(
                endpoint,
                self.provider_spiffe_allow_guest_tcp,
            )
            .map_err(ConfigError)?;
        } else if self.provider_spiffe_allow_guest_tcp {
            return Err(ConfigError(
                "provider_spiffe_allow_guest_tcp is set but no provider_spiffe_workload_api_tcp_endpoint is configured".to_string(),
            ));
        }
        Ok(())
    }
}

impl Default for VmSettings {
    fn default() -> Self {
        Self {
            state_dir: Self::default_state_dir(),
            runtime_dir: None,
            supervisor_bin_path: None,
            image_pull_concurrency: None,
            registry_username: None,
            registry_token_file: None,
            gpu: false,
            gpu_mem_mib: 8192,
            gpu_vcpus: 4,
            default_image: openshell_core::image::default_sandbox_image(),
            grpc_endpoint: String::new(),
            bootstrap_image: String::new(),
            sandbox_bin_path: None,
            bootstrap_extraction_max_bytes: None,
            krun_log_level: 1,
            vcpus: 2,
            mem_mib: 2048,
            overlay_disk_mib: 4096,
            sandbox_uid: None,
            sandbox_gid: None,
            rootfs_tar_staging_dir: None,
            rootfs_tar_max_bytes: None,
            upstream_proxy: UpstreamProxyConfig::default(),
            proxy_ca_bundle: None,
            ipv6_egress: openshell_core::SupervisorIpv6EgressConfig::default(),
            provider_spiffe_workload_api_tcp_endpoint: None,
            provider_spiffe_allow_guest_tcp: false,
            enable_bind_mounts: false,
        }
    }
}

/// Parse and validate the driver table. An empty table is valid and selects
/// the defaults.
pub fn settings_from_table(table: &str) -> Result<VmSettings, ConfigError> {
    let mut settings: VmSettings = toml::from_str(table)
        .map_err(|error| ConfigError(format!("invalid vm driver table: {error}")))?;
    if settings.state_dir.as_os_str().is_empty() {
        settings.state_dir = VmSettings::default_state_dir();
    }
    settings.validate()?;
    Ok(settings)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_empty_table_selects_the_defaults() {
        let settings = settings_from_table("").unwrap();
        assert_eq!(settings.vcpus, 2);
        assert_eq!(settings.mem_mib, 2048);
        assert!(settings.grpc_endpoint.is_empty());
    }

    #[test]
    fn host_settings_come_from_the_vm_table() {
        let settings = settings_from_table(
            r#"
            gpu = true
            gpu_vcpus = 8
            gpu_mem_mib = 16384
            runtime_dir = "/opt/vm"
            supervisor_bin_path = "/opt/supervisor"
            image_pull_concurrency = 6
            registry_username = "reader"
            registry_token_file = "/run/secrets/registry"
            "#,
        )
        .unwrap();
        assert!(settings.gpu);
        assert_eq!(settings.gpu_vcpus, 8);
        assert_eq!(settings.gpu_mem_mib, 16384);
        assert_eq!(settings.registry_username.as_deref(), Some("reader"));
        assert!(settings_from_table("image_pull_concurrency = 0").is_err());
    }

    #[test]
    fn existing_operator_keys_are_accepted() {
        let settings = settings_from_table(
            r#"
            state_dir = "/var/lib/openshell/vm"
            default_image = "example.test/sandbox:1"
            bootstrap_image = "example.test/bootstrap:1"
            grpc_endpoint = "https://gateway.test:8080"
            krun_log_level = 3
            vcpus = 4
            mem_mib = 4096
            overlay_disk_mib = 8192
            sandbox_uid = 10001
            sandbox_gid = 10001
            https_proxy = "http://proxy.test:3128"
            proxy_ca_bundle = "/etc/openshell/proxy-ca.pem"
            enable_bind_mounts = true
            "#,
        )
        .unwrap();
        assert_eq!(settings.vcpus, 4);
        assert_eq!(settings.sandbox_uid, Some(10001));
        assert_eq!(
            settings.upstream_proxy.https_proxy.as_deref(),
            Some("http://proxy.test:3128")
        );
    }

    #[test]
    fn ipv6_egress_settings_are_accepted_and_validated() {
        let settings = settings_from_table(
            "policy_dns_ipv6_egress = \"disabled\"\nnat64_prefixes = [\"2001:db8:64::/96\"]",
        )
        .unwrap();
        assert_eq!(settings.ipv6_egress.nat64_prefixes, ["2001:db8:64::/96"]);
        assert!(settings_from_table("nat64_prefixes = [\"not-a-prefix\"]").is_err());
    }

    #[test]
    fn an_explicit_table_false_is_kept_and_still_needs_its_setting() {
        let error = settings_from_table("proxy_auth_allow_insecure = false").unwrap_err();
        assert!(
            error.to_string().contains("proxy_auth_allow_insecure"),
            "{error}"
        );
    }

    #[test]
    fn sandbox_bin_path_is_an_operator_key_and_must_not_be_empty() {
        let settings =
            settings_from_table("sandbox_bin_path = \"/opt/openshell-sandbox\"").unwrap();
        assert_eq!(
            settings.sandbox_bin_path,
            Some("/opt/openshell-sandbox".into())
        );
        assert_eq!(settings_from_table("").unwrap().sandbox_bin_path, None);

        let error = settings_from_table("sandbox_bin_path = \"\"").unwrap_err();
        assert!(error.0.contains("sandbox_bin_path"), "{error}");
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let error = settings_from_table("vcpu = 4").unwrap_err();
        assert!(error.0.contains("vcpu"), "{error}");
    }

    #[test]
    fn gateway_supplied_values_are_not_driver_keys() {
        for key in [
            "guest_tls_ca = \"/ca.pem\"",
            "gateway_port = 8080",
            "allow_driver_config = true",
            "resource_admission = {}",
        ] {
            assert!(settings_from_table(key).is_err(), "accepted: {key}");
        }
    }

    #[test]
    fn grpc_endpoint_is_checked_for_syntax_and_scheme() {
        settings_from_table("grpc_endpoint = \"https://gw.test:8443\"").unwrap();
        for bad in ["ftp://gw.test:1", "gw.test:8080", "http://"] {
            assert!(
                settings_from_table(&format!("grpc_endpoint = \"{bad}\"")).is_err(),
                "accepted: {bad}"
            );
        }
    }

    #[test]
    fn the_gateway_owned_driver_dir_is_not_a_driver_key() {
        assert!(settings_from_table(r#"driver_dir = "/opt/drivers""#).is_err());
    }

    #[test]
    fn invalid_values_are_rejected() {
        for table in [
            "sandbox_uid = 0",
            "rootfs_tar_max_bytes = 0",
            "bootstrap_extraction_max_bytes = 0",
            "rootfs_tar_staging_dir = \"\"",
            "proxy_ca_bundle = \"/ca.pem\"",
            "provider_spiffe_allow_guest_tcp = true",
            "default_image = \"\"\nbootstrap_image = \"\"",
        ] {
            assert!(settings_from_table(table).is_err(), "accepted: {table}");
        }
    }

    #[test]
    fn a_proxy_exclusion_without_a_proxy_names_the_keys() {
        let error = settings_from_table("no_proxy = \"10.0.0.0/8\"").unwrap_err();
        assert!(error.0.contains("no_proxy"), "{error}");
        assert!(error.0.contains("https_proxy"), "{error}");
    }

    #[test]
    fn an_empty_state_dir_selects_the_default() {
        assert_eq!(
            settings_from_table("state_dir = \"\"").unwrap().state_dir,
            VmSettings::default_state_dir()
        );
    }
}
