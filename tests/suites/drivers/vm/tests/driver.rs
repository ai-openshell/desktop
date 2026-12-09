// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

#[path = "driver/additional_ca.rs"]
mod additional_ca;
#[path = "driver/filesystem.rs"]
mod filesystem;
#[path = "driver/identity.rs"]
mod identity;
#[path = "driver/rootfs_tar.rs"]
mod rootfs_tar;

fn main() -> std::process::ExitCode {
    testkit::main()
}
