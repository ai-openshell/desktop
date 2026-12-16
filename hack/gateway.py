# SPDX-License-Identifier: Apache-2.0
"""Build and run a local Docker or Podman gateway from desktop and core sources."""

import argparse
import fcntl
import hashlib
import ipaddress
import json
import os
from pathlib import Path
import re
import resource
import shutil
import signal
import socket
import subprocess
import sys
import time
import tomllib
import urllib.error
import urllib.request


ROOT = Path(__file__).resolve().parents[1]
CORE_REPO = "https://github.com/ai-openshell/openshell"
DEFAULT_WORKLOAD_IMAGE = "nvcr.io/nvidia/base/ubuntu:24.04"


def run(args, cwd=None, env=None):
    print("+ " + " ".join(map(str, args)), flush=True)
    return subprocess.run(list(map(str, args)), cwd=cwd, env=env, check=True)


def available(driver):
    if not shutil.which(driver):
        return False
    try:
        return (
            subprocess.run(
                [driver, "info"],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                timeout=15,
                check=False,
            ).returncode
            == 0
        )
    except subprocess.TimeoutExpired:
        return False


def select_driver(requested):
    if requested:
        if requested not in ("podman", "docker"):
            raise ValueError(
                "driver must be podman or docker; VM is not supported by this task"
            )
        if not available(requested):
            raise ValueError(
                f"{requested} is unavailable; start its service and try again"
            )
        return requested
    for driver in ("podman", "docker"):
        if available(driver):
            return driver
    raise ValueError(
        "no runtime is reachable; start Podman Machine or Docker Desktop and try again"
    )


def core_source(root, requested):
    if requested:
        source = Path(requested).expanduser().resolve()
    else:
        rev = subprocess.check_output(
            ["bash", root / "hack/openshell-rev.sh"],
            cwd=root,
            text=True,
        ).strip()
        source = root / "target/dev-gateway/core" / rev
        if not source.exists():
            source.parent.mkdir(parents=True, exist_ok=True)
            # Install the checkout only when fetching and checking out both succeeded.
            import tempfile

            with tempfile.TemporaryDirectory(dir=source.parent) as tmp:
                checkout = Path(tmp) / "core"
                run(["git", "init", "--quiet", checkout])
                run(["git", "fetch", "--depth=1", CORE_REPO, rev], cwd=checkout)
                run(
                    ["git", "checkout", "--quiet", "--detach", "FETCH_HEAD"],
                    cwd=checkout,
                )
                checkout.rename(source)
    for required in ("crates/openshell-gateway/Cargo.toml", "tasks/docker.toml"):
        if not (source / required).is_file():
            raise ValueError(f"{source} is not a core checkout (missing {required})")
    return source


def driver_workspace(root, core, work, local_sdk=False):
    """Build in a disposable workspace, optionally using core's local libraries."""
    workspace = work / "desktop"
    workspace.mkdir(parents=True, exist_ok=True)
    manifest = (root / "Cargo.toml").read_text()
    members = [
        "openshell-container-runtime",
        "openshell-driver-docker",
        "openshell-driver-podman",
    ]
    manifest = re.sub(
        r"(?m)^members\s*=.*$",
        "members = " + json.dumps([f"crates/{name}" for name in members]),
        manifest,
        count=1,
    )
    dependencies = tomllib.loads(manifest)["workspace"]["dependencies"]
    for name, dependency in dependencies.items() if local_sdk else ():
        if (
            not isinstance(dependency, dict)
            or dependency.get("git", "").removesuffix(".git") != CORE_REPO
        ):
            continue
        path = core / "crates" / name
        if not (path / "Cargo.toml").is_file():
            raise ValueError(
                f"selected core is missing desktop dependency {name}: {path}"
            )
        # Preserve features and default-features while replacing the Git source.
        local = {
            "path": str(path),
            **{
                key: value
                for key, value in dependency.items()
                if key not in ("git", "rev")
            },
        }
        replacement = (
            name
            + " = { "
            + ", ".join(f"{key} = {json.dumps(value)}" for key, value in local.items())
            + " }"
        )
        manifest = re.sub(
            rf"(?m)^{re.escape(name)}\s*=\s*\{{[^\n]*\}}[^\n]*$",
            lambda match: replacement,
            manifest,
        )
    (workspace / "Cargo.toml").write_text(manifest)
    for filename in ("Cargo.lock", "rust-toolchain.toml"):
        shutil.copy2(root / filename, workspace / filename)
    for name in members:
        destination = workspace / "crates" / name
        shutil.copytree(root / "crates" / name, destination, dirs_exist_ok=True)
        # Remove deleted source files too; stale files can remain referenced by a module.
        source_files = set(
            p.relative_to(root / "crates" / name)
            for p in (root / "crates" / name).rglob("*")
            if p.is_file()
        )
        for path in destination.rglob("*"):
            if path.is_file() and path.relative_to(destination) not in source_files:
                path.unlink()
    return workspace


def ensure_workload_image(driver, image, arch, env):
    def inspect_arch():
        result = subprocess.run(
            [driver, "image", "inspect", "--format", "{{.Architecture}}", image],
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
        return result.stdout.strip() if result.returncode == 0 else None

    if inspect_arch() == arch:
        return
    if env.get("OPENSHELL_SANDBOX_IMAGE_PULL_POLICY") == "never":
        raise ValueError(
            f"workload image {image} is missing or is not {arch}; load a native image or change its pull policy"
        )
    run([driver, "pull", "--platform", f"linux/{arch}", image], env=env)
    if inspect_arch() != arch:
        raise ValueError(
            f"workload image {image} does not support the runtime's {arch} architecture"
        )


def write_config(path, work, driver, name, port, bind, images, health_port):
    def q(value):
        return json.dumps(str(value))

    tls = work / "tls"
    driver_fields = {
        "default_image": os.environ.get(
            "OPENSHELL_SANDBOX_IMAGE", DEFAULT_WORKLOAD_IMAGE
        ),
        "supervisor_image": images["supervisor"],
        "sandbox_runtime_image": images["sandbox"],
        "image_pull_policy": os.environ.get(
            "OPENSHELL_SANDBOX_IMAGE_PULL_POLICY", "if_not_present"
        ),
        "app_armor_profile": "Unconfined",
    }
    if driver == "docker":
        driver_fields["sandbox_label"] = name
    else:
        driver_fields["network_name"] = name
    for env, field in {
        "OPENSHELL_GRPC_ENDPOINT": "grpc_endpoint",
        "OPENSHELL_SANDBOX_HTTPS_PROXY": "https_proxy",
        "OPENSHELL_SANDBOX_NO_PROXY": "no_proxy",
        "OPENSHELL_SANDBOX_PROXY_AUTH_FILE": "proxy_auth_file",
    }.items():
        if env in os.environ:
            driver_fields[field] = os.environ[env]
    content = f"""# Generated by desktop's mise gateway task. Local development only.
[openshell]
version = 2

[openshell.gateway]
name = {q(name)}
bind_address = {q(f"[{bind}]:{port}" if ":" in bind else f"{bind}:{port}")}
health_bind_address = {q(f"[{bind}]:{health_port}" if ":" in bind else f"{bind}:{health_port}")}
driver_dir = {q(work / "desktop/target/debug")}
compute_driver = {q(driver)}
disable_tls = true

[openshell.gateway.auth]
allow_unauthenticated_users = true

[openshell.gateway.gateway_jwt]
signing_key_path = {q(tls / "jwt/signing.pem")}
public_key_path = {q(tls / "jwt/public.pem")}
kid_path = {q(tls / "jwt/kid")}
gateway_id = {q(name)}

[openshell.drivers.{driver}]
"""
    content += "".join(f"{key} = {q(value)}\n" for key, value in driver_fields.items())
    if endpoint := os.environ.get("OPENSHELL_DEV_OTLP_ENDPOINT"):
        content += (
            f'\n[openshell.gateway.otlp]\nendpoint = {q(endpoint)}\nprotocol = "grpc"\n'
        )
    # Restrict permissions before writing paths to credential material.
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    os.fchmod(fd, 0o600)
    with os.fdopen(fd, "w") as output:
        output.write(content)


def register(name, endpoint, port):
    config = (
        Path(os.environ.get("XDG_CONFIG_HOME", Path.home() / ".config")) / "openshell"
    )
    directory = config / "gateways" / name
    directory.mkdir(parents=True, exist_ok=True)
    (directory / "metadata.json").write_text(
        json.dumps(
            {
                "name": name,
                "gateway_endpoint": endpoint,
                "gateway_port": port,
                "is_remote": False,
                "auth_mode": "plaintext",
            }
        )
        + "\n"
    )
    (config / "active_gateway").write_text(name)


def serve(args, env, endpoint, name, port, health_endpoint=None):
    process = subprocess.Popen(list(map(str, args)), env=env)
    previous = {}
    for sig in (signal.SIGINT, signal.SIGTERM):
        previous[sig] = signal.signal(
            sig, lambda signum, frame: process.send_signal(signum)
        )
    try:
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        deadline = time.monotonic() + 90
        while process.poll() is None:
            try:
                with opener.open(
                    (health_endpoint or endpoint) + "/readyz", timeout=1
                ) as response:
                    if response.status == 200:
                        register(name, endpoint, port)
                        print(
                            f"Gateway ready: {endpoint} (active gateway: {name})",
                            flush=True,
                        )
                        return process.wait()
            except (urllib.error.URLError, TimeoutError, OSError):
                pass
            if time.monotonic() >= deadline:
                raise ValueError("gateway did not become healthy within 90 seconds")
            time.sleep(0.25)
        return process.returncode
    finally:
        if process.poll() is None:
            process.terminate()
            try:
                process.wait(timeout=40)
            except subprocess.TimeoutExpired:
                process.kill()
                process.wait()
        for sig, handler in previous.items():
            signal.signal(sig, handler)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--driver", choices=("podman", "docker"), help="override runtime detection"
    )
    parser.add_argument(
        "--source",
        default=os.environ.get("OPENSHELL_SOURCE"),
        help="core checkout, including uncommitted changes (default: desktop's pinned revision)",
    )
    parser.add_argument(
        "--local-sdk",
        action="store_true",
        default=os.environ.get("OPENSHELL_LOCAL_SDK") == "1",
        help="also build desktop's core dependencies from --source; requires compatible Rust APIs",
    )
    args = parser.parse_args()
    driver = select_driver(args.driver or os.environ.get("OPENSHELL_COMPUTE_DRIVER"))
    arch = subprocess.check_output(
        [
            driver,
            "info",
            "--format",
            "{{.Host.Arch}}" if driver == "podman" else "{{.Architecture}}",
        ],
        text=True,
    ).strip()
    arch = {"aarch64": "arm64", "x86_64": "amd64"}.get(arch, arch)
    if arch not in ("arm64", "amd64"):
        raise ValueError(f"unsupported local runtime architecture: {arch}")
    port = int(os.environ.get("OPENSHELL_SERVER_PORT", "18080"))
    if not 1 <= port <= 65535:
        raise ValueError("OPENSHELL_SERVER_PORT must be between 1 and 65535")
    bind = os.environ.get("OPENSHELL_BIND_ADDRESS", "127.0.0.1")
    if not ipaddress.ip_address(bind).is_loopback:
        raise ValueError(
            "the unauthenticated development gateway must bind to a loopback address"
        )
    with socket.socket(socket.AF_INET6 if ":" in bind else socket.AF_INET) as probe:
        try:
            probe.bind((bind, port))
        except OSError as error:
            raise ValueError(
                f"cannot bind {bind}:{port}; free the port or set OPENSHELL_SERVER_PORT"
            ) from error
    core = core_source(ROOT, args.source)
    identity = hashlib.sha256(str(core).encode()).hexdigest()[:10]
    name = os.environ.get("OPENSHELL_GATEWAY_NAME", f"{driver}-dev-{identity}")
    if not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._-]*", name):
        raise ValueError(
            "OPENSHELL_GATEWAY_NAME must contain only letters, numbers, dots, underscores, or dashes"
        )
    work = ROOT / "target/dev-gateway" / identity / driver
    work.mkdir(parents=True, exist_ok=True)
    lock = (work / "gateway.lock").open("w")
    try:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError as error:
        raise ValueError(f"a gateway task is already using {work}") from error
    revision = subprocess.check_output(
        ["git", "rev-parse", "--short", "HEAD"], cwd=core, text=True
    ).strip()
    print(
        f"Core: {core} ({revision}; working-tree changes included)\nDesktop: {ROOT}\nRuntime: {driver}\nState: {work}",
        flush=True,
    )
    workspace = driver_workspace(ROOT, core, work, args.local_sdk)
    print(
        "Driver SDK: "
        + (str(core) if args.local_sdk else "desktop's pinned core revision"),
        flush=True,
    )
    soft, hard = resource.getrlimit(resource.RLIMIT_NOFILE)
    resource.setrlimit(
        resource.RLIMIT_NOFILE,
        (max(soft, min(8192, hard) if hard != resource.RLIM_INFINITY else 8192), hard),
    )
    # Avoid a caller's cross-compilation or target-dir setting hiding the expected host binaries.
    env = {
        key: value
        for key, value in os.environ.items()
        if key not in ("CARGO_TARGET_DIR", "CARGO_BUILD_TARGET")
    }
    run(
        [
            "cargo",
            "build",
            "--target-dir",
            workspace / "target",
            "-p",
            f"openshell-driver-{driver}",
        ],
        cwd=workspace,
        env=env,
    )
    run(
        [
            "cargo",
            "build",
            "--target-dir",
            core / "target",
            "-p",
            "openshell-gateway",
            "-p",
            "openshell-cli",
        ],
        cwd=core,
        env=env,
    )
    images = {}
    for role, variable in (
        ("supervisor", "OPENSHELL_SUPERVISOR_IMAGE"),
        ("sandbox", "OPENSHELL_SANDBOX_RUNTIME_IMAGE"),
    ):
        tag = f"dev-{identity}"
        image = os.environ.get(variable, f"openshell/{role}:{tag}")
        if variable not in os.environ:
            image_env = {
                **env,
                "CONTAINER_ENGINE": driver,
                "IMAGE_TAG": tag,
                "IMAGE_REGISTRY": "",
                "DOCKER_PLATFORM": f"linux/{arch}",
                "DOCKER_PUSH": "0",
                "DOCKER_OUTPUT": "",
            }
            # These are explicitly selected build sources, including a newly fetched pin.
            run(["mise", "trust", core / "mise.toml"], cwd=core, env=env)
            # Podman can otherwise reuse a cached base for another architecture.
            pull = "--pull=always" if driver == "podman" else "--pull"
            run(
                ["mise", "run", f"build:docker:{role}", "--", pull],
                cwd=core,
                env=image_env,
            )
        # Inspect without dumping the image configuration to the terminal.
        subprocess.run(
            [driver, "image", "inspect", image],
            env=env,
            stdout=subprocess.DEVNULL,
            check=True,
        )
        images[role] = image
    ensure_workload_image(
        driver,
        os.environ.get("OPENSHELL_SANDBOX_IMAGE", DEFAULT_WORKLOAD_IMAGE),
        arch,
        env,
    )
    gateway = core / "target/debug/openshell-gateway"
    tls = work / "tls"
    if not (tls / "jwt/signing.pem").exists():
        run(
            [
                gateway,
                "generate-certs",
                "--output-dir",
                tls,
                "--server-san",
                "localhost",
                "--server-san",
                "127.0.0.1",
                "--server-san",
                "host.openshell.internal",
            ],
            env=env,
        )
    config = work / "gateway.toml"
    with socket.socket(socket.AF_INET6 if ":" in bind else socket.AF_INET) as probe:
        probe.bind((bind, 0))
        health_port = probe.getsockname()[1]
    write_config(config, work, driver, name, port, bind, images, health_port)
    endpoint = f"http://[{bind}]:{port}" if ":" in bind else f"http://{bind}:{port}"
    health_endpoint = (
        f"http://[{bind}]:{health_port}"
        if ":" in bind
        else f"http://{bind}:{health_port}"
    )
    print(
        f"CLI: {core / 'target/debug/openshell'}\nImages: {images}\nStarting {name}; Ctrl-C stops the gateway.",
        flush=True,
    )
    # Use the generated file rather than inheriting configuration for another gateway.
    gateway_env = {
        key: value for key, value in env.items() if not key.startswith("OPENSHELL_")
    }
    gateway_env["OPENSHELL_DB_URL"] = f"sqlite:{work / 'gateway.db'}?mode=rwc"
    return serve(
        [
            gateway,
            "--config",
            config,
            "--log-level",
            os.environ.get("OPENSHELL_LOG_LEVEL", "info"),
        ],
        gateway_env,
        endpoint,
        name,
        port,
        health_endpoint=health_endpoint,
    )


if __name__ == "__main__":
    try:
        sys.exit(main())
    except (ValueError, OSError, subprocess.SubprocessError) as error:
        print(f"Error: {error}", file=sys.stderr)
        sys.exit(1)
