// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

#[cfg(not(test))]
fn main() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../Cargo.lock");
    println!("cargo:rerun-if-changed={path}");
    let lockfile = std::fs::read_to_string(path)
        .unwrap_or_else(|err| panic!("failed to read workspace lockfile {path}: {err}"));
    if let Some(rev) = core_revision(&lockfile) {
        println!("cargo:rustc-env=OPENSHELL_DESKTOP_CORE_REV={rev}");
    }
}

fn core_revision(lockfile: &str) -> Option<&str> {
    let server = lockfile.split("[[package]]").find(|package| {
        package
            .lines()
            .any(|line| line == "name = \"openshell-server\"")
    })?;
    let source = server
        .lines()
        .find_map(|line| line.strip_prefix("source = \"git+"))?;
    let (_, commit) = source.strip_suffix('"')?.rsplit_once('#')?;
    Some(commit)
}

#[cfg(test)]
mod tests {
    use super::core_revision;

    const COMMIT: &str = "0123456789abcdef0123456789abcdef01234567";
    const SERVER: &str = r#"[[package]]
name = "openshell-server"
source = "git+https://example.org/core?rev=main#0123456789abcdef0123456789abcdef01234567"
"#;

    #[test]
    fn uses_the_resolved_git_commit() {
        assert_eq!(core_revision(SERVER), Some(COMMIT));
    }

    #[test]
    fn local_server_has_no_revision_even_when_the_next_package_uses_git() {
        let lockfile = r#"[[package]]
name = "openshell-server"
version = "0.0.0"

[[package]]
name = "openshell-supervisor"
source = "git+https://example.org/core#aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
"#;
        assert_eq!(core_revision(lockfile), None);
    }

    #[test]
    fn skips_a_similarly_named_package() {
        let other = r#"[[package]]
name = "openshell-server-extra"
source = "git+https://example.org/extra#bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
"#;
        assert_eq!(core_revision(&format!("{other}\n{SERVER}")), Some(COMMIT));
    }
}
