# OpenShell desktop composition

`openshelld` bundles the gateway, desktop compute drivers, and supervisor runtime.

## Supervisor history

Bundled supervisors use core's bounded local log capture and storage. Dedicated VM
supervisors store history under `supervisor-logs/history/<sandbox-id>` beside the
driver-owned auth bundle. Shared supervisors store it under
`<instance-root>/history/<sandbox-id>`. These paths remain outside the workload.

The dedicated supervisor passes the capture sink to its sandbox bindings so the
gateway can retrieve history through the supervisor relay. Shared supervisors
route capture to the sink bound to the emitting sandbox's runtime thread. Each
supervisor process starts core's inactive-history collector.

History is retained only while its backing driver state survives. If storage
cannot be opened, supervision continues with a diagnostic and without structured
history. Console and configured OTLP output remain available.
