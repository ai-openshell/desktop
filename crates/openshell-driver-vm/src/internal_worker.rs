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
struct InternalWorkerArgs {
    #[arg(long, default_value_t = false)]
    #[arg(conflicts_with = "internal_prepare_image")]
    internal_run_vm: bool,

    #[arg(long)]
    internal_prepare_image: Option<PathBuf>,

    #[arg(long = "vm-root-disk", alias = "vm-rootfs")]
    vm_root_disk: Option<PathBuf>,

    #[arg(long = "vm-overlay-disk")]
    vm_overlay_disk: Option<PathBuf>,

    #[arg(long = "vm-image-disk")]
    vm_image_disk: Option<PathBuf>,

    #[arg(long = "vm-kernel-image")]
    vm_kernel_image: Option<PathBuf>,

    #[arg(long)]
    vm_env: Vec<String>,

    #[arg(long)]
    vm_console_output: Option<PathBuf>,

    #[arg(long, default_value_t = 2)]
    vm_vcpus: u8,

    #[arg(long, default_value_t = 2048)]
    vm_mem_mib: u32,

    #[arg(long, default_value_t = 1)]
    vm_krun_log_level: u32,

    #[arg(long)]
    vm_backend: Option<String>,

    #[arg(long)]
    vm_gpu_bdf: Option<String>,

    #[arg(long)]
    vm_vsock_cid: Option<u32>,

    #[arg(long)]
    vm_vsock_control_port: Option<u32>,

    #[arg(long)]
    vm_vsock_control_socket: Option<PathBuf>,

    #[arg(long)]
    vm_vsock_runtime_initiated: bool,

    #[arg(long)]
    vm_mount: Vec<String>,
}

/// Dispatch before starting Tokio so libkrun forks a single-threaded process.
pub fn dispatch(args: &[String]) -> Option<Result<(), String>> {
    let flag = args.get(1)?;
    if flag != "--internal-run-vm"
        && flag != "--internal-prepare-image"
        && !flag.starts_with("--internal-prepare-image=")
    {
        return None;
    }
    Some(run_worker(args))
}

fn run_worker(args: &[String]) -> Result<(), String> {
    let parsed = InternalWorkerArgs::try_parse_from(args).map_err(|err| err.to_string())?;
    if let Some(request) = parsed.internal_prepare_image {
        return tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|error| error.to_string())?
            .block_on(run_image_preparation_worker(&request));
    }
    maybe_reexec_internal_vm_with_runtime_env()?;
    run_vm(&build_vm_launch_config(&parsed)?)
}

fn build_vm_launch_config(args: &InternalWorkerArgs) -> Result<VmLaunchConfig, String> {
    let root_disk = args
        .vm_root_disk
        .clone()
        .ok_or_else(|| "--vm-root-disk is required in internal VM mode".to_string())?;
    let overlay_disk = args
        .vm_overlay_disk
        .clone()
        .ok_or_else(|| "--vm-overlay-disk is required in internal VM mode".to_string())?;
    let image_disk = args.vm_image_disk.clone();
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
        env: args.vm_env.clone(),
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
fn maybe_reexec_internal_vm_with_runtime_env() -> Result<(), String> {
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
fn maybe_reexec_internal_vm_with_runtime_env() -> Result<(), String> {
    Ok(())
}
