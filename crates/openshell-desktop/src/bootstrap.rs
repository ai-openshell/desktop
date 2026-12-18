// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Zero-config local PKI and sandbox-JWT bootstrap for `openshelld`.
//!
//! When started on a fresh desktop without explicit TLS flags or an existing
//! local PKI bundle, `openshelld` generates the standard local mTLS + JWT
//! layout under `$XDG_STATE_HOME/openshell/tls` (or `OPENSHELL_LOCAL_TLS_DIR`)
//! and installs the client bundle for `openshell` CLI auto-discovery.

use std::path::{Path, PathBuf};

use miette::{IntoDiagnostic, Result, WrapErr};
use openshell_bootstrap::pki::{PkiBundle, generate_pki};
use openshell_core::config::DEFAULT_GATEWAY_NAME;
use openshell_core::paths::{create_dir_restricted, set_file_owner_only};
use x509_parser::extensions::GeneralName;

/// The name the drivers give a sandbox for the machine the gateway runs on. The Docker and VM
/// drivers connect back to the gateway through it, and the supervisor verifies the server
/// certificate against it, so the certificate has to cover it. `OpenShell`'s default server names
/// (`openshell_bootstrap::pki::DEFAULT_SERVER_SANS`) cover it since ai-openshell/openshell#6715,
/// so `generate_pki` adds it to every new bundle; bundles an earlier openshelld wrote may lack it.
const HOST_GATEWAY_ALIAS: &str = "host.openshell.internal";

struct LocalPkiPaths {
    dir: PathBuf,
    ca: PathBuf,
    server_dir: PathBuf,
    server_cert: PathBuf,
    server_key: PathBuf,
    client_dir: PathBuf,
    client_cert: PathBuf,
    client_key: PathBuf,
    jwt_dir: PathBuf,
    jwt_signing: PathBuf,
    jwt_public: PathBuf,
    jwt_kid: PathBuf,
}

impl LocalPkiPaths {
    fn resolve(dir: &Path) -> Self {
        let server_dir = dir.join("server");
        let client_dir = dir.join("client");
        let jwt_dir = dir.join("jwt");
        Self {
            dir: dir.to_path_buf(),
            ca: dir.join("ca.crt"),
            server_cert: server_dir.join("tls.crt"),
            server_key: server_dir.join("tls.key"),
            server_dir,
            client_cert: client_dir.join("tls.crt"),
            client_key: client_dir.join("tls.key"),
            client_dir,
            jwt_signing: jwt_dir.join("signing.pem"),
            jwt_public: jwt_dir.join("public.pem"),
            jwt_kid: jwt_dir.join("kid"),
            jwt_dir,
        }
    }

    fn all_files(&self) -> [&Path; 8] {
        [
            &self.ca,
            &self.server_cert,
            &self.server_key,
            &self.client_cert,
            &self.client_key,
            &self.jwt_signing,
            &self.jwt_public,
            &self.jwt_kid,
        ]
    }
}

/// Ensure a local mTLS + JWT PKI bundle exists before starting the gateway,
/// unless the invocation explicitly opts out of local TLS defaults.
pub fn ensure_local_pki_if_needed(raw_args: &[String]) -> Result<()> {
    if should_skip_bootstrap(raw_args) {
        return Ok(());
    }

    let dir = resolve_local_tls_dir()?;
    let gateway_name = extract_gateway_name(raw_args).unwrap_or(DEFAULT_GATEWAY_NAME);
    ensure_local_pki_in(&dir, gateway_name, true)
}

fn ensure_local_pki_in(dir: &Path, gateway_name: &str, store_cli_bundle: bool) -> Result<()> {
    let paths = LocalPkiPaths::resolve(dir);
    let present = paths
        .all_files()
        .iter()
        .filter(|path| path.is_file())
        .count();

    if present == paths.all_files().len() {
        // A normal restart. A bundle generated before the certificate covered the gateway alias is
        // kept as it is: its CA key was not saved, so the certificate cannot be reissued, and a
        // new bundle would also replace the CA, the client credentials and the JWT keys and cut
        // off every client of the old CA. Sandboxes that connect back by the alias fail to verify
        // the gateway until the operator fixes the bundle. This runs before openshell-server
        // starts logging, so the notice goes to stderr.
        if server_certificate_lacks(&paths.server_cert, HOST_GATEWAY_ALIAS) {
            eprintln!("{}", legacy_bundle_notice(&paths.dir));
        }
        return Ok(());
    }
    if present != 0 {
        // The state is partial: leave the error reporting to openshell-server.
        return Ok(());
    }

    let bundle = generate_pki(&[])?;
    write_local_pki(&paths, &bundle)?;

    if store_cli_bundle {
        let _ = openshell_bootstrap::mtls::store_pki_bundle(gateway_name, &bundle);
    }

    Ok(())
}

/// What the operator is told about a complete local bundle whose server certificate does not cover
/// the gateway alias. The bundle is not touched; replacing it replaces every credential in it.
fn legacy_bundle_notice(dir: &Path) -> String {
    format!(
        "openshelld: the local server certificate in {dir} does not cover {HOST_GATEWAY_ALIAS}, so VM \
         and Docker sandboxes that connect back to the gateway by that name cannot verify it. The \
         bundle is kept as it is.\n\
         - If you manage the CA yourself, issue a server certificate under it that includes \
         {HOST_GATEWAY_ALIAS} and replace server/tls.crt and server/tls.key in it.\n\
         - To let openshelld create a new local bundle, stop it, move {dir} aside (keep it for \
         rollback) and start it again. A new bundle replaces the CA, the server and client \
         certificates and keys, and the JWT signing keys: reprovision every client with the new CA \
         and client credentials, and expect sandbox tokens signed with the old keys to stop working.",
        dir = dir.display(),
    )
}

/// Whether the certificate at `path` parses and has no DNS name `name` in its subject
/// alternative names. A certificate that can't be read or parsed is not reported as lacking it.
fn server_certificate_lacks(path: &Path, name: &str) -> bool {
    std::fs::read(path)
        .ok()
        .and_then(|pem| certificate_dns_names(&pem))
        .is_some_and(|names| !names.iter().any(|dns| dns == name))
}

/// The DNS names in the subject alternative names of the first certificate in `pem`.
fn certificate_dns_names(pem: &[u8]) -> Option<Vec<String>> {
    let (_, pem) = x509_parser::pem::parse_x509_pem(pem).ok()?;
    let certificate = pem.parse_x509().ok()?;
    let san = certificate.subject_alternative_name().ok()??;
    Some(
        san.value
            .general_names
            .iter()
            .filter_map(|name| match name {
                GeneralName::DNSName(dns) => Some((*dns).to_string()),
                _ => None,
            })
            .collect(),
    )
}

fn write_local_pki(paths: &LocalPkiPaths, bundle: &PkiBundle) -> Result<()> {
    create_dir_restricted(&paths.dir)?;
    create_dir_restricted(&paths.server_dir)?;
    create_dir_restricted(&paths.client_dir)?;
    create_dir_restricted(&paths.jwt_dir)?;

    write_file(&paths.ca, &bundle.ca_cert_pem, false)?;
    write_file(&paths.server_cert, &bundle.server_cert_pem, false)?;
    write_file(&paths.server_key, &bundle.server_key_pem, true)?;
    write_file(&paths.client_cert, &bundle.client_cert_pem, false)?;
    write_file(&paths.client_key, &bundle.client_key_pem, true)?;
    write_file(&paths.jwt_signing, &bundle.jwt_signing_key_pem, true)?;
    write_file(&paths.jwt_public, &bundle.jwt_public_key_pem, false)?;
    write_file(&paths.jwt_kid, &bundle.jwt_key_id, false)?;

    Ok(())
}

fn write_file(path: &Path, contents: &str, owner_only: bool) -> Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;

        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        if owner_only {
            options.mode(0o600);
        }
        let mut file = options
            .open(path)
            .into_diagnostic()
            .wrap_err_with(|| format!("open {}", path.display()))?;
        file.write_all(contents.as_bytes())
            .into_diagnostic()
            .wrap_err_with(|| format!("write {}", path.display()))?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, contents)
            .into_diagnostic()
            .wrap_err_with(|| format!("write {}", path.display()))?;
    }
    if owner_only {
        set_file_owner_only(path)?;
    }
    Ok(())
}

fn resolve_local_tls_dir() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("OPENSHELL_LOCAL_TLS_DIR").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(path));
    }
    Ok(openshell_core::paths::openshell_state_dir()?.join("tls"))
}

fn should_skip_bootstrap(raw_args: &[String]) -> bool {
    let args = raw_args.get(1..).unwrap_or(&[]);

    if let Some(first) = args.first().map(String::as_str)
        && matches!(
            first,
            "generate-certs" | "config" | "help" | "--help" | "-h" | "--version" | "-V"
        )
    {
        return true;
    }

    if args.iter().any(|arg| {
        matches!(arg.as_str(), "--help" | "-h" | "--version" | "-V")
            || arg == "--disable-tls"
            || arg == "--tls-cert"
            || arg.starts_with("--tls-cert=")
            || arg == "--tls-key"
            || arg.starts_with("--tls-key=")
    }) {
        return true;
    }

    if env_truthy("OPENSHELL_DISABLE_TLS")
        || std::env::var_os("OPENSHELL_TLS_CERT").is_some_and(|v| !v.is_empty())
        || std::env::var_os("OPENSHELL_TLS_KEY").is_some_and(|v| !v.is_empty())
    {
        return true;
    }

    if let Some(config_path) = resolve_config_path(args)
        && config_disables_or_overrides_tls(&config_path)
    {
        return true;
    }

    false
}

fn env_truthy(name: &str) -> bool {
    std::env::var(name).is_ok_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        )
    })
}

fn resolve_config_path(args: &[String]) -> Option<PathBuf> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--config" {
            return iter.next().map(PathBuf::from);
        }
        if let Some(value) = arg.strip_prefix("--config=") {
            return Some(PathBuf::from(value));
        }
    }
    if let Some(path) = std::env::var_os("OPENSHELL_GATEWAY_CONFIG").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(path));
    }
    openshell_core::paths::openshell_config_dir()
        .ok()
        .map(|dir| dir.join("gateway.toml"))
        .filter(|path| path.is_file())
}

fn config_disables_or_overrides_tls(path: &Path) -> bool {
    let Ok(source) = std::fs::read_to_string(path) else {
        return false;
    };
    let Ok(value) = toml::from_str::<toml::Value>(&source) else {
        return false;
    };
    let Some(gateway) = value
        .get("openshell")
        .and_then(|v| v.get("gateway"))
        .and_then(toml::Value::as_table)
    else {
        return false;
    };
    if gateway
        .get("disable_tls")
        .and_then(toml::Value::as_bool)
        .unwrap_or(false)
    {
        return true;
    }
    gateway.get("tls").is_some()
}

fn extract_gateway_name(raw_args: &[String]) -> Option<&str> {
    let mut iter = raw_args.iter().skip(1);
    while let Some(arg) = iter.next() {
        if arg == "--name" {
            return iter.next().map(String::as_str);
        }
        if let Some(value) = arg.strip_prefix("--name=") {
            return Some(value);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A bundle as an earlier openshelld generated it, before `OpenShell`'s default server names
    /// covered the gateway alias: the server certificate names only those earlier defaults.
    fn bundle_without_the_alias() -> PkiBundle {
        let mut bundle = generate_pki(&[]).unwrap();
        let names = [
            "openshell",
            "localhost",
            "host.docker.internal",
            "host.containers.internal",
        ];
        let params = rcgen::CertificateParams::new(names.map(String::from).to_vec()).unwrap();
        let key = openshell_crypto::pki::generate_keypair().unwrap();
        bundle.server_cert_pem = openshell_crypto::pki::self_signed(params, &key)
            .unwrap()
            .pem();
        bundle.server_key_pem = key.serialize_pem().unwrap();
        bundle
    }

    #[test]
    fn skip_bootstrap_for_subcommands_and_explicit_tls_flags() {
        assert!(should_skip_bootstrap(&[
            "openshelld".into(),
            "--disable-tls".into()
        ]));
        assert!(should_skip_bootstrap(&[
            "openshelld".into(),
            "config".into(),
            "preflight".into()
        ]));
        assert!(should_skip_bootstrap(&[
            "openshelld".into(),
            "generate-certs".into()
        ]));
        assert!(should_skip_bootstrap(&[
            "openshelld".into(),
            "--tls-cert=/etc/tls.crt".into()
        ]));
        assert!(should_skip_bootstrap(&[
            "openshelld".into(),
            "--help".into()
        ]));
    }

    #[test]
    fn generates_complete_pki_and_jwt_bundle_once() {
        let dir = tempfile::tempdir().unwrap();
        let tls_dir = dir.path().join("tls");

        ensure_local_pki_in(&tls_dir, "openshell", false).unwrap();

        let paths = LocalPkiPaths::resolve(&tls_dir);
        for file in paths.all_files() {
            assert!(file.is_file());
        }
        let initial_ca = std::fs::read_to_string(&paths.ca).unwrap();

        // Second call must be a no-op and preserve existing material.
        ensure_local_pki_in(&tls_dir, "openshell", false).unwrap();
        assert_eq!(std::fs::read_to_string(&paths.ca).unwrap(), initial_ca);
    }

    #[test]
    fn partial_pki_directory_is_left_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let tls_dir = dir.path().join("tls");
        std::fs::create_dir_all(&tls_dir).unwrap();
        std::fs::write(tls_dir.join("ca.crt"), "partial").unwrap();

        ensure_local_pki_in(&tls_dir, "openshell", false).unwrap();
        assert!(!tls_dir.join("server/tls.crt").exists());
    }

    #[test]
    fn server_certificate_covers_the_host_gateway_alias() {
        let dir = tempfile::tempdir().unwrap();
        let tls_dir = dir.path().join("tls");
        ensure_local_pki_in(&tls_dir, "openshell", false).unwrap();

        let pem = std::fs::read(LocalPkiPaths::resolve(&tls_dir).server_cert).unwrap();
        let names = certificate_dns_names(&pem).expect("the server certificate has DNS names");
        // The names OpenShell's defaults cover stay.
        for name in [
            HOST_GATEWAY_ALIAS,
            "host.docker.internal",
            "host.containers.internal",
        ] {
            assert!(
                names.iter().any(|dns| dns == name),
                "missing {name} in {names:?}"
            );
        }
    }

    #[test]
    fn an_existing_bundle_without_the_alias_is_preserved() {
        let dir = tempfile::tempdir().unwrap();
        let tls_dir = dir.path().join("tls");
        let paths = LocalPkiPaths::resolve(&tls_dir);

        write_local_pki(&paths, &bundle_without_the_alias()).unwrap();
        assert!(server_certificate_lacks(
            &paths.server_cert,
            HOST_GATEWAY_ALIAS
        ));
        let before: Vec<_> = paths
            .all_files()
            .iter()
            .map(|path| std::fs::read(path).unwrap())
            .collect();

        // Replacing it would also replace the CA, the client pair and the JWT keys, so every
        // file stays as it is.
        ensure_local_pki_in(&tls_dir, "openshell", false).unwrap();
        let after: Vec<_> = paths
            .all_files()
            .iter()
            .map(|path| std::fs::read(path).unwrap())
            .collect();
        assert_eq!(before, after);
    }

    #[test]
    fn the_notice_for_a_legacy_bundle_says_what_to_do_and_what_changes() {
        let dir = tempfile::tempdir().unwrap();
        let paths = LocalPkiPaths::resolve(&dir.path().join("tls"));

        let notice = legacy_bundle_notice(&paths.dir);
        for expected in [
            HOST_GATEWAY_ALIAS,
            "server/tls.crt",
            "server/tls.key",
            "move",
            "rollback",
            "client",
            "JWT",
        ] {
            assert!(notice.contains(expected), "the notice lacks {expected:?}");
        }
        assert!(!notice.contains("delete"), "the notice says to delete");
    }

    #[test]
    fn an_unreadable_server_certificate_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let tls_dir = dir.path().join("tls");
        let paths = LocalPkiPaths::resolve(&tls_dir);
        write_local_pki(&paths, &generate_pki(&[]).unwrap()).unwrap();
        std::fs::write(&paths.server_cert, "not a certificate").unwrap();

        ensure_local_pki_in(&tls_dir, "openshell", false).unwrap();
        assert_eq!(
            std::fs::read_to_string(&paths.server_cert).unwrap(),
            "not a certificate"
        );
    }
}
