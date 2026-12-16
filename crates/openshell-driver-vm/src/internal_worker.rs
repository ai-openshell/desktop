// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Internal worker entrypoints spawned by [`crate::VmDriver`].
//!
//! Both `openshell-driver-vm` and composite binaries such as `openshelld`
//! dispatch `--internal-run-vm` and `--internal-prepare-image` through this
//! module so VM launcher and image preparation subprocesses behave identically.

use std::path::PathBuf;

use clap::Parser;

use crate::driver::run_image_preparation_worker;
use crate::runtime::{VmBackend, VmLaunchConfig, VmMount, VsockPortMap, run_vm};

/// CLI arguments passed when re-executing the host binary as an internal VM
/// launcher or image preparation worker.
#[derive(Parser, Debug)]
#[command(name = "openshell-vm-worker")]
pub struct InternalWorkerArgs {
    #[arg(long, default_value_t = false)]
    pub internal_run_vm: bool,

    #[arg(long)]
    pub internal_prepare_image: Option<PathBuf>,

    #[arg(long = "vm-root-disk", alias = "vm-rootfs")]
    pub vm_root_disk: Option<PathBuf>,

    #[arg(long = "vm-overlay-disk")]
    pub vm_overlay_disk: Option<PathBuf>,

    #[arg(long = "vm-image-disk")]
    pub vm_image_disk: Option<PathBuf>,

    #[arg(long = "vm-kernel-image")]
    pub vm_kernel_image: Option<PathBuf>,

    #[arg(long)]
    pub vm_exec: Option<String>,

    #[arg(long = "vm-arg")]
    pub vm_arg: Vec<String>,

    #[arg(long, default_value = "/")]
    pub vm_workdir: String,

    #[arg(long)]
    pub vm_env: Vec<String>,

    #[arg(long)]
    pub vm_console_output: Option<PathBuf>,

    #[arg(long, default_value_t = 2)]
    pub vm_vcpus: u8,

    #[arg(long, default_value_t = 2048)]
    pub vm_mem_mib: u32,

    #[arg(long, default_value_t = 1)]
    pub vm_krun_log_level: u32,

    #[arg(long)]
    pub vm_backend: Option<String>,

    #[arg(long)]
    pub vm_gpu_bdf: Option<String>,

    #[arg(long)]
    pub vm_vsock_cid: Option<u32>,

    #[arg(long)]
    pub vm_vsock_control_port: Option<u32>,

    #[arg(long)]
    pub vm_vsock_control_socket: Option<PathBuf>,

    #[arg(long)]
    pub vm_vsock_runtime_initiated: bool,

    #[arg(long)]
    pub vm_mount: Vec<String>,
}

/// Whether `args` invokes the internal VM launcher worker.
#[must_use]
pub fn is_run_vm_invocation(args: &[String]) -> bool {
    args.get(1).is_some_and(|arg| arg == "--internal-run-vm")
}

/// Whether `args` invokes the internal image preparation worker.
#[must_use]
pub fn is_prepare_image_invocation(args: &[String]) -> bool {
    args.get(1).is_some_and(|arg| {
        arg == "--internal-prepare-image" || arg.starts_with("--internal-prepare-image=")
    })
}

/// Parse `args` and execute the internal VM launcher synchronously.
///
/// Running this before initializing a multi-threaded Tokio runtime keeps
/// `libkrun`'s `fork(2)` strictly single-threaded.
pub fn run_vm_from_args(args: &[String]) -> Result<(), String> {
    let parsed = InternalWorkerArgs::try_parse_from(args).map_err(|err| err.to_string())?;
    maybe_reexec_internal_vm_with_runtime_env()?;
    let config = build_vm_launch_config(&parsed)?;
    run_vm(&config)
}

/// Parse `args` and execute the internal image preparation worker.
pub async fn run_prepare_image_from_args(args: &[String]) -> Result<(), String> {
    let parsed = InternalWorkerArgs::try_parse_from(args).map_err(|err| err.to_string())?;
    let request = parsed
        .internal_prepare_image
        .ok_or_else(|| "--internal-prepare-image path is required".to_string())?;
    run_image_preparation_worker(&request).await
}

pub fn build_vm_launch_config(args: &InternalWorkerArgs) -> Result<VmLaunchConfig, String> {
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
        args: args.vm_arg.clone(),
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

pub fn parse_vm_mount_arg(arg: &str) -> Result<VmMount, String> {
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
pub fn maybe_reexec_internal_vm_with_runtime_env() -> Result<(), String> {
    use std::os::unix::process::CommandExt as _;

    const REEXEC_ENV: &str = "__OPENSHELL_DRIVER_VM_REEXEC";

    if std::env::var_os(REEXEC_ENV).is_some() {
        return Ok(());
    }

    let runtime_dir = crate::configured_runtime_dir()?;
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
    let exe = std::env::current_exe().map_err(|err| format!("resolve current exe: {err}"))?;
    let args: Vec<String> = std::env::args().skip(1).collect();

    let err = std::process::Command::new(exe)
        .args(&args)
        .env("DYLD_LIBRARY_PATH", &joined)
        .env(crate::VM_RUNTIME_DIR_ENV, runtime_dir)
        .env(REEXEC_ENV, "1")
        .exec();
    Err(format!("failed to re-exec with runtime env: {err}"))
}

#[cfg(not(target_os = "macos"))]
#[allow(clippy::unnecessary_wraps)]
pub fn maybe_reexec_internal_vm_with_runtime_env() -> Result<(), String> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn build_vm_launch_config_forwards_guest_init_args() {
        let parsed = InternalWorkerArgs::try_parse_from([
            "openshelld",
            "--internal-run-vm",
            "--vm-root-disk",
            "/tmp/root.ext4",
            "--vm-overlay-disk",
            "/tmp/overlay.ext4",
            "--vm-exec",
            "/opt/openshell/bin/openshell-sandbox",
            "--vm-arg",
            "vm-init",
            "--vm-console-output",
            "/tmp/console.log",
        ])
        .expect("bundled worker accepts --vm-arg");

        let config = build_vm_launch_config(&parsed).expect("launch config");
        assert_eq!(config.exec_path, "/opt/openshell/bin/openshell-sandbox");
        assert_eq!(config.args, vec!["vm-init".to_string()]);
    }
}
