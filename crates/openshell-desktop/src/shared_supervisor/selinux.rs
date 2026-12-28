// SPDX-License-Identifier: Apache-2.0

//! Creation labels for control sockets shared with Docker and Podman.

use std::path::Path;
use std::thread;

use openshell_container_runtime::shared_supervisor::SharedSupervisorError;

pub(super) fn bind_container_socket<T: Send>(
    bind: impl FnOnce() -> Result<T, SharedSupervisorError> + Send,
) -> Result<T, SharedSupervisorError> {
    // The control file exists in both enforcing and permissive modes.
    let enabled = Path::new("/sys/fs/selinux/enforce")
        .try_exists()
        .map_err(|error| {
            SharedSupervisorError::Unavailable(format!(
                "detect SELinux for control socket: {error}"
            ))
        })?;
    if enabled {
        bind_with_labels(Path::new("/proc/thread-self/attr"), bind)
    } else {
        bind()
    }
}

fn bind_with_labels<T: Send>(
    attributes: &Path,
    bind: impl FnOnce() -> Result<T, SharedSupervisorError> + Send,
) -> Result<T, SharedSupervisorError> {
    // Creation labels are thread-local. A short-lived thread keeps both off
    // Tokio workers, even if the second write or the bind fails.
    let runtime = tokio::runtime::Handle::current();
    thread::scope(|scope| {
        thread::Builder::new()
            .spawn_scoped(scope, || {
                let _guard = runtime.enter();
                // SELinux checks the listener and the socket file separately.
                // Binding with only one label can leave the workload unable to connect.
                for (attribute, label) in [
                    ("sockcreate", "system_u:system_r:container_t:s0"),
                    ("fscreate", "system_u:object_r:container_file_t:s0"),
                ] {
                    std::fs::write(attributes.join(attribute), label).map_err(|error| {
                        SharedSupervisorError::Unavailable(format!(
                            "set SELinux {attribute} for control socket: {error}"
                        ))
                    })?;
                }
                bind()
            })
            .map_err(|error| {
                SharedSupervisorError::Unavailable(format!("start control socket thread: {error}"))
            })?
            .join()
            .map_err(|_| SharedSupervisorError::Internal("control socket thread panicked".into()))?
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[tokio::test]
    async fn sets_both_labels_before_binding_on_a_separate_thread() {
        // Stand in for procfs so the test also exercises both writes on non-SELinux hosts.
        let attributes = tempfile::tempdir().unwrap();
        let caller = thread::current().id();
        let path = attributes.path().join("control.sock");
        let listener = bind_with_labels(attributes.path(), || {
            assert_ne!(thread::current().id(), caller);
            assert_eq!(
                fs::read_to_string(attributes.path().join("sockcreate")).unwrap(),
                "system_u:system_r:container_t:s0"
            );
            assert_eq!(
                fs::read_to_string(attributes.path().join("fscreate")).unwrap(),
                "system_u:object_r:container_file_t:s0"
            );
            Ok(tokio::net::UnixListener::bind(&path).unwrap())
        })
        .unwrap();

        let _client = tokio::net::UnixStream::connect(&path).await.unwrap();
        listener.accept().await.unwrap();
    }

    #[tokio::test]
    async fn either_label_failure_prevents_binding() {
        for attribute in ["sockcreate", "fscreate"] {
            let attributes = tempfile::tempdir().unwrap();
            // A directory makes the write fail even when the test runs as root.
            fs::create_dir(attributes.path().join(attribute)).unwrap();
            let error = bind_with_labels::<()>(attributes.path(), || panic!("unexpected bind"))
                .unwrap_err();
            assert!(
                matches!(error, SharedSupervisorError::Unavailable(ref message)
                if message.contains(attribute))
            );
        }
    }
}
