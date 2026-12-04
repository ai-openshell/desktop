# Run a shared supervisor on a Linux engine host

This Compose service runs one supervisor on the Linux machine that owns the sandbox runtime sockets. It requires a supervisor image with the `--runtime-channel-root` option and the `health --local-port` command. It also needs a gateway that can assign Unix runtime channels to this host and renew its pool credential. The Docker and Podman drivers still start dedicated supervisors when the CLI creates a sandbox. [Shared supervision for local drivers](https://github.com/ai-openshell/openshell/issues/6123)

Set these variables on the engine host before starting the service. Use three separate, non-overlapping directories outside workload storage. With a VM-backed engine, all three paths must be accessible inside the Linux VM.

| Variable | Value |
| --- | --- |
| `OPENSHELL_SUPERVISOR_IMAGE` | Image with the required commands and `/openshell-supervisor` as its entrypoint. |
| `OPENSHELL_GATEWAY_ENDPOINT` | HTTPS gateway endpoint reachable from the engine host. |
| `OPENSHELL_SUPERVISOR_MEMBER_ID` | Stable pool member ID for this host. |
| `OPENSHELL_SUPERVISOR_CREDENTIAL_DIR` | Absolute path containing the gateway CA in `gateway-ca.pem` and the renewable supervisor JWT in `host.token`. The supervisor mounts this directory read-only so it sees atomic token replacements. |
| `OPENSHELL_RUNTIME_CHANNEL_ROOT` | Absolute path to the channel directory, mode `0700`, owned by the host UID mapped to container UID 65534. Give each runtime a read-only mount of its own generation directory. |
| `OPENSHELL_SUPERVISOR_SESSION_DIR` | Separate absolute path for private session files, mode `0700`, with the same mapped owner as the channel directory. |

The supervisor runs as UID/GID 65534. When the gateway writes a mode-`0600` token into a mode-`0700` directory, both processes must map to the same host UID. The driver must create each generation directory with the supervisor's mapped UID as owner. Only the owner may write it. Give the matching runtime search permission before mounting that directory read-only. The Compose file sets the shared SELinux label for the channel and credential mounts and the private label for the session mount.

Start the service from the repository root.

```sh
docker compose -f deploy/docker/shared-supervisor.compose.yaml up -d
```

The health check probes the process on loopback port 5558. Verify pool attachment at the gateway and sandbox readiness after the first assignment. Use `OPENSHELL_SUPERVISOR_HEALTH_PORT` and `OPENSHELL_SUPERVISOR_RUNTIME_PORT` to override the loopback ports if 5558 or 5559 is in use.
