//! The Wayland clipboard and the default apps.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use super::ports::Desktop;

/// Its failure has to be known before the overlay shows the ending.
const COPY_LIMIT: Duration = Duration::from_millis(1500);
const _: () = assert!(COPY_LIMIT.as_millis() < super::engine::COPY_PATIENCE.as_millis());

/// `wl-copy` and `xdg-open`.
#[derive(Clone, Copy, Debug, Default)]
pub struct SessionDesktop;

impl Desktop for SessionDesktop {
    fn copy(&self, text: &str) -> Result<(), String> {
        copy_with("wl-copy", text, COPY_LIMIT)
    }

    fn open(&self, path: &Path) -> Result<(), String> {
        // Its own scope, so the player is not stopped along with the service.
        let in_service = std::env::var_os("INVOCATION_ID").is_some();
        let mut command = if in_service {
            let mut command = Command::new("systemd-run");
            command.args(["--user", "--scope", "--collect", "--quiet", "--"]);
            command.arg("xdg-open");
            command
        } else {
            Command::new("xdg-open")
        };
        let mut child = command
            .arg(path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| format!("{} could not be opened: {error}", path.display()))?;
        std::thread::spawn(move || child.wait());
        Ok(())
    }
}

/// `wl-copy` leaves a child behind that serves the clipboard. It inherits the
/// output pipes and the process group, so neither may be waited on or killed.
fn copy_with(program: &str, text: &str, limit: Duration) -> Result<(), String> {
    let mut child = Command::new(program)
        .args(["--type", "text/plain;charset=utf-8"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("{program} could not be run: {error}"))?;
    let stdin = child.stdin.take();
    let text = text.to_string();
    // Written from a thread because a program that never reads would block it.
    std::thread::spawn(move || stdin.map(|mut stdin| stdin.write_all(text.as_bytes())));
    let deadline = Instant::now() + limit;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => return Ok(()),
            Ok(Some(status)) => return Err(format!("{program} failed ({status})")),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("{program} did not answer"));
            }
            Err(error) => return Err(format!("{program} failed: {error}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn script(dir: &Path, body: &str) -> String {
        let path = dir.join("copy");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.display().to_string()
    }

    /// A process that another test is forking can still have the script open.
    fn copy(program: &str, text: &str, limit: Duration) -> Result<(), String> {
        loop {
            match copy_with(program, text, limit) {
                Err(error) if error.contains("Text file busy") => {}
                copied => return copied,
            }
        }
    }

    #[test]
    fn copying_waits_for_neither_the_server_it_leaves_nor_a_stuck_program() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        let program = script(
            dir.path(),
            &format!("cat > '{}'\nsleep 3 &\nexit 0", out.display()),
        );
        let started = Instant::now();
        copy(&program, "héllo", Duration::from_secs(2)).unwrap();
        assert_eq!(std::fs::read_to_string(out).unwrap(), "héllo");
        assert!(started.elapsed() < Duration::from_secs(2));

        let large = "x".repeat(1 << 20);
        let program = script(dir.path(), "exec sleep 3");
        let error = copy(&program, &large, Duration::from_millis(100)).unwrap_err();
        assert!(error.contains("did not answer"), "{error}");
        assert!(copy_with("/nonexistent/wl-copy", "", COPY_LIMIT).is_err());
    }
}
