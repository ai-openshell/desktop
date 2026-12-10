// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! The driver's internal worker processes.
//!
//! The compute driver re-executes its own binary to run a VM (`--internal-run-vm`) and to
//! prepare an image (`--internal-prepare-image`). [`dispatch`] recognises those invocations by
//! their first argument, so any binary that carries the driver can serve them, whatever it is
//! called. It is synchronous so a worker starts on a plain, single-threaded process before any
//! async runtime exists.

use std::path::PathBuf;

use clap::Parser;

#[cfg(target_os = "macos")]
use crate::{VM_RUNTIME_DIR_ENV, configured_runtime_dir};
use crate::{VmBackend, VmLaunchConfig, VmMount, VsockPortMap, run_vm};

/// The flags the driver passes to its workers.
#[derive(Parser, Debug)]
#[command(name = "openshell-driver-vm")]
#[allow(clippy::struct_excessive_bools)]
struct WorkerArgs {
    #[arg(long, hide = true, default_value_t = false)]
    internal_run_vm: bool,

    #[arg(long, hide = true)]
    internal_prepare_image: Option<PathBuf>,

    #[arg(long = "vm-root-disk", hide = true, alias = "vm-rootfs")]
    vm_root_disk: Option<PathBuf>,

    #[arg(long = "vm-overlay-disk", hide = true)]
    vm_overlay_disk: Option<PathBuf>,

    #[arg(long = "vm-image-disk", hide = true)]
    vm_image_disk: Option<PathBuf>,

    #[arg(long = "vm-kernel-image", hide = true)]
    vm_kernel_image: Option<PathBuf>,

    #[arg(long, hide = true)]
    vm_exec: Option<String>,

    #[arg(long, hide = true, default_value = "/")]
    vm_workdir: String,

    #[arg(long, hide = true)]
    vm_env: Vec<String>,

    #[arg(long, hide = true)]
    vm_console_output: Option<PathBuf>,

    #[arg(long, hide = true, default_value_t = 2)]
    vm_vcpus: u8,

    #[arg(long, hide = true, default_value_t = 2048)]
    vm_mem_mib: u32,

    #[arg(long, hide = true, default_value_t = 1)]
    vm_krun_log_level: u32,

    #[arg(long, hide = true)]
    vm_backend: Option<String>,

    #[arg(long, hide = true)]
    vm_gpu_bdf: Option<String>,

    #[arg(long, hide = true)]
    vm_vsock_cid: Option<u32>,

    #[arg(long, hide = true)]
    vm_vsock_control_port: Option<u32>,

    #[arg(long, hide = true)]
    vm_vsock_control_socket: Option<PathBuf>,

    #[arg(long, hide = true)]
    vm_vsock_runtime_initiated: bool,

    #[arg(long, hide = true)]
    vm_mount: Vec<String>,
}

/// Run an internal worker when the first argument asks for one and return the process exit code.
/// Any other invocation returns `None`.
#[must_use]
pub fn dispatch(args: &[String]) -> Option<i32> {
    if !matches!(
        args.get(1).map(String::as_str),
        Some("--internal-run-vm" | "--internal-prepare-image")
    ) {
        return None;
    }
    let parsed = WorkerArgs::parse_from(args);
    match run(parsed) {
        Ok(()) => Some(0),
        Err(error) => {
            eprintln!("Error: {error}");
            Some(1)
        }
    }
}

fn run(args: WorkerArgs) -> Result<(), String> {
    if let Some(request) = args.internal_prepare_image {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|error| format!("start the image preparation runtime: {error}"))?;
        return runtime.block_on(crate::driver::run_image_preparation_worker(&request));
    }
    // The VM launcher arms procguard after resolving its runtime so its libkrun worker cannot
    // outlive the launcher.
    maybe_reexec_internal_vm_with_runtime_env()?;
    let config = build_vm_launch_config(&args)?;
    run_vm(&config)
}

fn build_vm_launch_config(args: &WorkerArgs) -> Result<VmLaunchConfig, String> {
    let root_disk = args
        .vm_root_disk
        .clone()
        .ok_or_else(|| "--vm-root-disk is required in internal VM mode".to_string())?;
    let overlay_disk = args
        .vm_overlay_disk
        .clone()
        .ok_or_else(|| "--vm-overlay-disk is required in internal VM mode".to_string())?;
    let image_disk = args.vm_image_disk.clone();
    let exec_path = args
        .vm_exec
        .clone()
        .ok_or_else(|| "--vm-exec is required in internal VM mode".to_string())?;
    let console_output = args
        .vm_console_output
        .clone()
        .ok_or_else(|| "--vm-console-output is required in internal VM mode".to_string())?;

    let backend = match args.vm_backend.as_deref() {
        Some("qemu") => VmBackend::Qemu,
        Some("libkrun") | None => VmBackend::Libkrun,
        Some(other) => return Err(format!("unknown VM backend: {other}")),
    };

    let mounts = args
        .vm_mount
        .iter()
        .map(|m| parse_vm_mount_arg(m))
        .collect::<Result<Vec<_>, _>>()?;

    Ok(VmLaunchConfig {
        root_disk,
        overlay_disk,
        image_disk,
        kernel_image: args.vm_kernel_image.clone(),
        vcpus: args.vm_vcpus,
        mem_mib: args.vm_mem_mib,
        exec_path,
        args: Vec::new(),
        env: args.vm_env.clone(),
        workdir: args.vm_workdir.clone(),
        log_level: args.vm_krun_log_level,
        console_output,
        backend,
        gpu_bdf: args.vm_gpu_bdf.clone(),
        vsock_cid: args.vm_vsock_cid,
        vsock_port_map: match (
            args.vm_vsock_control_port,
            args.vm_vsock_control_socket.clone(),
        ) {
            (Some(guest_port), Some(host_socket)) => Some(VsockPortMap {
                guest_port,
                host_socket,
                host_initiated: !args.vm_vsock_runtime_initiated,
            }),
            (None, None) => None,
            _ => {
                return Err(
                    "--vm-vsock-control-port and --vm-vsock-control-socket must be set together"
                        .to_string(),
                );
            }
        },
        mounts,
    })
}

fn parse_vm_mount_arg(arg: &str) -> Result<VmMount, String> {
    // Split from the right: the driver generates the tag and mode, so a tab
    // in the source can never shift them.
    let mut parts = arg.rsplitn(3, '\t');
    let mode = parts
        .next()
        .ok_or_else(|| format!("invalid --vm-mount format: {arg}"))?;
    let tag = parts
        .next()
        .ok_or_else(|| format!("invalid --vm-mount format (missing tag): {arg}"))?;
    let source = parts
        .next()
        .ok_or_else(|| format!("invalid --vm-mount format (missing source): {arg}"))?;
    let read_only = match mode {
        "ro" => true,
        "rw" => false,
        _ => {
            return Err(format!(
                "invalid --vm-mount mode '{mode}': expected 'ro' or 'rw'"
            ));
        }
    };
    Ok(VmMount {
        host_path: PathBuf::from(source),
        tag: tag.to_string(),
        read_only,
    })
}

#[cfg(target_os = "macos")]
fn maybe_reexec_internal_vm_with_runtime_env() -> Result<(), String> {
    use std::os::unix::process::CommandExt as _;

    const REEXEC_ENV: &str = "__OPENSHELL_DRIVER_VM_REEXEC";

    if std::env::var_os(REEXEC_ENV).is_some() {
        return Ok(());
    }

    let runtime_dir = configured_runtime_dir()?;
    let runtime_str = runtime_dir.to_string_lossy();
    let needs_reexec = std::env::var_os("DYLD_LIBRARY_PATH")
        .is_none_or(|value| !value.to_string_lossy().contains(runtime_str.as_ref()));
    if !needs_reexec {
        return Ok(());
    }

    let mut dyld_paths = vec![runtime_dir.clone()];
    if let Some(existing) = std::env::var_os("DYLD_LIBRARY_PATH") {
        dyld_paths.extend(std::env::split_paths(&existing));
    }
    let joined = std::env::join_paths(&dyld_paths)
        .map_err(|err| format!("join DYLD_LIBRARY_PATH: {err}"))?;
    let exe = std::env::current_exe().map_err(|err| err.to_string())?;
    let args: Vec<String> = std::env::args().skip(1).collect();

    // Use execvp() so the current process is *replaced* by the re-exec'd
    // binary — no wrapper process sits between the compute driver and
    // the actually-running VM launcher. That avoids two problems:
    //   1. An extra process level that survives SIGKILL of the driver
    //      (the wrapper was reparenting the re-exec'd child to init).
    //   2. Signal forwarding: with a wrapper, a SIGTERM to the wrapper
    //      doesn't reach the child unless we hand-roll forwarding.
    // After exec, the child inherits our PID and our procguard arming.
    let err = std::process::Command::new(exe)
        .args(&args)
        .env("DYLD_LIBRARY_PATH", &joined)
        .env(VM_RUNTIME_DIR_ENV, runtime_dir)
        .env(REEXEC_ENV, "1")
        .exec();
    // `exec()` only returns on failure.
    Err(format!("failed to re-exec with runtime env: {err}"))
}

#[cfg(not(target_os = "macos"))]
// Signature must match the macOS variant which can fail.
#[allow(clippy::unnecessary_wraps)]
fn maybe_reexec_internal_vm_with_runtime_env() -> Result<(), String> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn parse_vm_mount_arg_parses_readonly() {
        let m = parse_vm_mount_arg("/host/src\tosfs0\tro").unwrap();
        assert_eq!(m.host_path, PathBuf::from("/host/src"));
        assert_eq!(m.tag, "osfs0");
        assert!(m.read_only);
    }

    #[test]
    fn parse_vm_mount_arg_parses_readwrite() {
        let m = parse_vm_mount_arg("/host/src\tosfs1\trw").unwrap();
        assert!(!m.read_only);
    }

    #[test]
    fn parse_vm_mount_arg_keeps_tag_and_mode_when_source_has_tab() {
        let m = parse_vm_mount_arg("/host/src\tvfs9\trw\tosfs0\tro").unwrap();
        assert_eq!(m.host_path, PathBuf::from("/host/src\tvfs9\trw"));
        assert_eq!(m.tag, "osfs0");
        assert!(m.read_only);
    }

    #[test]
    fn parse_vm_mount_arg_rejects_unknown_mode() {
        let err = parse_vm_mount_arg("/host/src\tosfs0\treadonly").unwrap_err();
        assert!(err.contains("expected 'ro' or 'rw'"));
    }

    #[test]
    fn parse_vm_mount_arg_rejects_missing_fields() {
        assert!(parse_vm_mount_arg("/host/src\tosfs0").is_err());
        assert!(parse_vm_mount_arg("/host/src").is_err());
    }
}
