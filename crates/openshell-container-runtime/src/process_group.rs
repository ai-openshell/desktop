// SPDX-FileCopyrightText: Copyright (c) 2025-2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Keep long-running children out of the gateway's terminal process group.

use std::io;
use std::os::unix::process::CommandExt as _;
use std::process::Command;

use nix::sys::signal::{SigHandler, Signal, signal};

/// Run `command` as the leader of its own process group.
///
/// A terminal sends Ctrl+C to the whole foreground group. The gateway must be
/// the only process that receives it, so that its shutdown sweep can stop
/// sandboxes in order while their processes are still running.
///
/// The child becomes a background group of the terminal, where `stty tostop`
/// would stop it on its first write to an inherited stream. It ignores
/// `SIGTTOU` so that those writes succeed. Its own children inherit this.
pub fn isolate_from_terminal_signals(command: &mut Command) {
    command.process_group(0);
    // SAFETY: the hook only calls `signal`, which is async-signal-safe.
    #[allow(unsafe_code)]
    unsafe {
        command.pre_exec(|| {
            signal(Signal::SIGTTOU, SigHandler::SigIgn)
                .map(|_| ())
                .map_err(io::Error::from)
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nix::pty::openpty;
    use nix::sys::termios::{LocalFlags, SetArg, tcgetattr, tcsetattr};
    use nix::unistd::setsid;
    use std::fs::File;
    use std::io::{Read as _, Write as _};
    use std::path::Path;
    use std::process::Stdio;
    use std::time::{Duration, Instant};

    const TERMINAL_DIR: &str = "_OPENSHELL_TEST_TERMINAL_DIR";
    const WAIT: Duration = Duration::from_secs(20);

    fn wait_for(what: &str, mut ready: impl FnMut() -> bool) {
        let deadline = Instant::now() + WAIT;
        while !ready() {
            assert!(Instant::now() < deadline, "timed out waiting for {what}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// Writes to the terminal, then reports that the write returned.
    fn terminal_writer(dir: &Path, name: &str) -> Command {
        let mut command = Command::new("sh");
        command
            .args(["-c", "echo output; : >\"$1\"; exec sleep 60", "sh"])
            .arg(dir.join(name))
            .stdin(Stdio::null());
        // The helper ignores SIGINT, which a child would inherit and survive
        // Ctrl+C whatever its process group.
        // SAFETY: `signal` is async-signal-safe.
        #[allow(unsafe_code)]
        unsafe {
            command.pre_exec(|| {
                signal(Signal::SIGINT, SigHandler::SigDfl)
                    .map(|_| ())
                    .map_err(io::Error::from)
            });
        }
        command
    }

    /// Stands in for the gateway. Runs only when the test below starts it as the
    /// foreground process of a new terminal.
    #[test]
    fn foreground_process_helper() {
        let Some(dir) = std::env::var_os(TERMINAL_DIR) else {
            return;
        };
        let dir = Path::new(&dir);
        // SAFETY: ignoring a signal installs no handler.
        #[allow(unsafe_code)]
        unsafe {
            signal(Signal::SIGINT, SigHandler::SigIgn).unwrap();
        }
        let mut settings = tcgetattr(io::stdin()).unwrap();
        settings.local_flags |= LocalFlags::TOSTOP | LocalFlags::ISIG;
        tcsetattr(io::stdin(), SetArg::TCSANOW, &settings).unwrap();

        let mut isolated = terminal_writer(dir, "isolated");
        isolate_from_terminal_signals(&mut isolated);
        let mut isolated = isolated.spawn().unwrap();
        // The control shares the helper's foreground group.
        let mut control = terminal_writer(dir, "control");
        let mut control = control.spawn().unwrap();
        wait_for("both children to write to the terminal", || {
            dir.join("isolated").exists() && dir.join("control").exists()
        });
        std::fs::write(dir.join("ready"), "").unwrap();

        wait_for("Ctrl+C to end the control", || {
            control.try_wait().unwrap().is_some()
        });
        let survived = isolated.try_wait().unwrap().is_none();
        isolated.kill().unwrap();
        isolated.wait().unwrap();
        assert!(survived, "Ctrl+C reached the isolated child");
        std::fs::write(dir.join("passed"), "").unwrap();
    }

    #[test]
    fn isolated_child_survives_ctrl_c_and_writes_under_tostop() {
        let dir = tempfile::tempdir().unwrap();
        let terminal = openpty(None, None).unwrap();
        let slave = File::from(terminal.slave);
        let mut helper = Command::new(std::env::current_exe().unwrap());
        helper
            .args(["--exact", "--nocapture"])
            .arg("process_group::tests::foreground_process_helper")
            .env(TERMINAL_DIR, dir.path())
            .stdin(slave.try_clone().unwrap())
            .stdout(slave.try_clone().unwrap())
            .stderr(slave);
        // SAFETY: `setsid` and `ioctl` are async-signal-safe.
        #[allow(unsafe_code, clippy::useless_conversion)]
        unsafe {
            helper.pre_exec(|| {
                setsid()?;
                // The constant's type differs between Linux and macOS.
                if nix::libc::ioctl(0, nix::libc::TIOCSCTTY.into(), 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = helper.spawn().unwrap();
        // Close our copies of the slave so that the reader sees the end of output.
        drop(helper);
        let mut master = File::from(terminal.master);
        let mut output = master.try_clone().unwrap();
        let reader = std::thread::spawn(move || {
            let mut text = Vec::new();
            // Linux reports EIO, not EOF, once the last slave closes.
            let _ = output.read_to_end(&mut text);
            String::from_utf8_lossy(&text).into_owned()
        });

        // Longer than the helper's own waits, so that it reports what went wrong.
        let deadline = Instant::now() + 3 * WAIT;
        let mut interrupted = false;
        let status = loop {
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            if !interrupted && dir.path().join("ready").exists() {
                master.write_all(b"\x03").unwrap();
                interrupted = true;
            }
            if Instant::now() > deadline {
                child.kill().unwrap();
            }
            std::thread::sleep(Duration::from_millis(10));
        };
        let passed = dir.path().join("passed").exists();
        assert!(
            status.success() && passed,
            "{status}: {}",
            reader.join().unwrap()
        );
    }
}
