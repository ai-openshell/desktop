# SPDX-License-Identifier: Apache-2.0
"""Offline checks for source isolation, runtime selection, and gateway registration."""

from pathlib import Path
import json
import os
import tempfile
import tomllib
import unittest
from unittest.mock import Mock, patch

import gateway


class GatewayTests(unittest.TestCase):
    def test_wrong_architecture_workload_is_replaced_before_sandbox_launch(self):
        with (
            patch.object(
                gateway.subprocess,
                "run",
                side_effect=[
                    Mock(returncode=0, stdout="amd64\n"),
                    Mock(returncode=0, stdout="arm64\n"),
                ],
            ),
            patch.object(gateway, "run") as run,
        ):
            gateway.ensure_workload_image("podman", "ubuntu:test", "arm64", {})
            run.assert_called_once_with(
                ["podman", "pull", "--platform", "linux/arm64", "ubuntu:test"], env={}
            )
        with (
            patch.object(
                gateway.subprocess,
                "run",
                return_value=Mock(returncode=0, stdout="amd64\n"),
            ),
            patch.object(gateway, "run") as run,
        ):
            with self.assertRaisesRegex(ValueError, "native image"):
                gateway.ensure_workload_image(
                    "podman",
                    "ubuntu:test",
                    "arm64",
                    {"OPENSHELL_SANDBOX_IMAGE_PULL_POLICY": "never"},
                )
            run.assert_not_called()

    def test_detection_prefers_reachable_podman_and_falls_back_to_docker(self):
        with patch.object(
            gateway, "available", side_effect=lambda driver: driver == "docker"
        ):
            self.assertEqual(gateway.select_driver(None), "docker")
        with patch.object(gateway, "available", return_value=True):
            self.assertEqual(gateway.select_driver(None), "podman")
            self.assertEqual(gateway.select_driver("docker"), "docker")

    def test_explicit_driver_does_not_silently_fall_back(self):
        with patch.object(gateway, "available", return_value=False):
            with self.assertRaisesRegex(ValueError, "docker is unavailable"):
                gateway.select_driver("docker")
        with self.assertRaisesRegex(ValueError, "VM is not supported"):
            gateway.select_driver("vm")

    def test_local_source_is_used_without_fetching_or_changing_revisions(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            core = root / "local core"
            (core / "crates/openshell-gateway").mkdir(parents=True)
            (core / "crates/openshell-gateway/Cargo.toml").touch()
            (core / "tasks").mkdir()
            (core / "tasks/docker.toml").touch()
            with patch.object(gateway, "run") as run:
                self.assertEqual(gateway.core_source(root, str(core)), core.resolve())
                run.assert_not_called()
            with self.assertRaisesRegex(ValueError, "not a core checkout"):
                gateway.core_source(root, str(root / "missing"))

    def test_driver_workspace_uses_local_core_and_live_desktop_edits_without_changing_pins(
        self,
    ):
        root = gateway.ROOT
        originals = {
            name: (root / name).read_bytes() for name in ("Cargo.toml", "Cargo.lock")
        }
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            desktop = tmp / "desktop"
            desktop.mkdir()
            for name in ("Cargo.toml", "Cargo.lock", "rust-toolchain.toml"):
                (desktop / name).write_bytes((root / name).read_bytes())
            members = (
                "openshell-container-runtime",
                "openshell-driver-podman",
                "openshell-driver-docker",
            )
            for name in members:
                crate = desktop / "crates" / name
                crate.mkdir(parents=True)
                (crate / "Cargo.toml").write_text("# desktop manifest\n")
            source = desktop / "crates/openshell-driver-podman/local.rs"
            source.write_text("first edit")
            core = tmp / "core with spaces"
            for name, dep in tomllib.loads(originals["Cargo.toml"].decode())[
                "workspace"
            ]["dependencies"].items():
                if isinstance(dep, dict) and dep.get("git") == gateway.CORE_REPO:
                    crate = core / "crates" / name
                    crate.mkdir(parents=True)
                    (crate / "Cargo.toml").touch()
            pinned = gateway.driver_workspace(desktop, core, tmp / "pinned")
            pinned_deps = tomllib.loads((pinned / "Cargo.toml").read_text())[
                "workspace"
            ]["dependencies"]
            self.assertEqual(pinned_deps["openshell-core"]["git"], gateway.CORE_REPO)
            workspace = gateway.driver_workspace(
                desktop, core, tmp / "work", local_sdk=True
            )
            manifest = tomllib.loads((workspace / "Cargo.toml").read_text())
            dependency = manifest["workspace"]["dependencies"]["openshell-core"]
            self.assertEqual(dependency["path"], str(core / "crates/openshell-core"))
            self.assertFalse(dependency["default-features"])
            self.assertNotIn("git", dependency)
            self.assertNotIn("rev", dependency)
            self.assertNotIn(
                "crates/openshell-driver-vm", manifest["workspace"]["members"]
            )
            source.unlink()
            (source.parent / "new.rs").write_text("uncommitted edit")
            gateway.driver_workspace(desktop, core, tmp / "work", local_sdk=True)
            self.assertFalse(
                (workspace / "crates/openshell-driver-podman/local.rs").exists()
            )
            self.assertEqual(
                (workspace / "crates/openshell-driver-podman/new.rs").read_text(),
                "uncommitted edit",
            )
            for name, contents in originals.items():
                self.assertEqual((desktop / name).read_bytes(), contents)

    def test_config_escapes_values_and_keeps_credentials_private(self):
        with (
            tempfile.TemporaryDirectory() as tmp,
            patch.dict(
                os.environ,
                {
                    "OPENSHELL_SANDBOX_IMAGE": 'image"\n[unwanted]',
                },
                clear=True,
            ),
        ):
            work = Path(tmp)
            config = work / "gateway.toml"
            config.touch(mode=0o644)
            gateway.write_config(
                config,
                work,
                "podman",
                "dev",
                18080,
                "::1",
                {
                    "supervisor": "supervisor:dev",
                    "sandbox": "sandbox:dev",
                },
                health_port=18081,
            )
            data = tomllib.loads(config.read_text())["openshell"]
            self.assertEqual(data["gateway"]["bind_address"], "[::1]:18080")
            self.assertEqual(data["gateway"]["health_bind_address"], "[::1]:18081")
            self.assertEqual(
                data["drivers"]["podman"]["default_image"], 'image"\n[unwanted]'
            )
            self.assertEqual(config.stat().st_mode & 0o777, 0o600)

    def test_failed_gateway_does_not_replace_active_registration(self):
        process = Mock(returncode=7)
        process.poll.return_value = 7
        with (
            patch.object(gateway.subprocess, "Popen", return_value=process),
            patch.object(gateway, "register") as register,
        ):
            self.assertEqual(
                gateway.serve(["gateway"], {}, "http://localhost:1", "dev", 1), 7
            )
            register.assert_not_called()

    def test_ready_gateway_is_registered_and_remains_in_foreground(self):
        process = Mock(returncode=0)
        process.poll.side_effect = [None, 0]
        process.wait.return_value = 0
        opener = Mock()
        opener.open.return_value.__enter__ = Mock(return_value=Mock(status=200))
        opener.open.return_value.__exit__ = Mock(return_value=False)
        with (
            patch.object(gateway.subprocess, "Popen", return_value=process),
            patch.object(gateway.urllib.request, "build_opener", return_value=opener),
            patch.object(gateway, "register") as register,
        ):
            self.assertEqual(
                gateway.serve(
                    ["gateway"],
                    {},
                    "http://localhost:1",
                    "dev",
                    1,
                    health_endpoint="http://localhost:2",
                ),
                0,
            )
            opener.open.assert_called_once_with("http://localhost:2/readyz", timeout=1)
            register.assert_called_once_with("dev", "http://localhost:1", 1)
            process.wait.assert_called_once()

    def test_registration_uses_xdg_directory_and_selects_gateway(self):
        with (
            tempfile.TemporaryDirectory() as tmp,
            patch.dict(os.environ, {"XDG_CONFIG_HOME": tmp}),
        ):
            gateway.register("dev", "http://[::1]:18080", 18080)
            directory = Path(tmp) / "openshell"
            self.assertEqual((directory / "active_gateway").read_text(), "dev")
            metadata = json.loads(
                (directory / "gateways/dev/metadata.json").read_text()
            )
            self.assertFalse(metadata["is_remote"])
            self.assertEqual(metadata["auth_mode"], "plaintext")


if __name__ == "__main__":
    unittest.main()
