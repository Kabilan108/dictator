//! The Wayland clipboard and the default apps.

use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use super::clipboard::{self, Form};
use super::ports::{Clip, Desktop};
use crate::capture::input::display_path;

/// Its failure has to be known before the overlay shows the ending.
pub(super) const COPY_LIMIT: Duration = Duration::from_millis(1500);
const _: () = assert!(COPY_LIMIT.as_millis() < super::engine::COPY_PATIENCE.as_millis());

/// The compositor of the session, and `xdg-open`.
#[derive(Clone, Copy, Debug, Default)]
pub struct SessionDesktop;

impl Desktop for SessionDesktop {
    fn copy(&self, clip: Clip) -> Result<(), String> {
        let display = display_path().ok_or("there is no Wayland session")?;
        clipboard::offer(&display, forms(clip), COPY_LIMIT)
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

/// Files first: a program that takes several forms often takes the first.
fn forms(clip: Clip) -> Vec<Form> {
    let files = (!clip.files.is_empty()).then(|| ("text/uri-list", uri_list(&clip.files)));
    let text = clip.text.into_bytes();
    files
        .into_iter()
        .chain([
            ("text/plain;charset=utf-8", text.clone()),
            ("text/plain", text),
        ])
        .collect()
}

/// One `file://` URI on each line, as RFC 2483 has it.
fn uri_list(files: &[PathBuf]) -> Vec<u8> {
    let mut list = String::new();
    for file in files {
        list.push_str("file://");
        for &byte in file.as_os_str().as_bytes() {
            match byte {
                b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'/' | b'-' | b'.' | b'_' | b'~' => {
                    list.push(char::from(byte));
                }
                _ => list.push_str(&format!("%{byte:02X}")),
            }
        }
        list.push_str("\r\n");
    }
    list.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn files_are_offered_as_uris_that_any_name_survives() {
        let clip = Clip {
            text: "héllo".into(),
            files: vec!["/a b/50% é#?.png".into(), "/x/details.zip".into()],
        };
        let offered = forms(clip);
        let mimes: Vec<&str> = offered.iter().map(|(mime, _)| *mime).collect();
        assert_eq!(
            mimes,
            ["text/uri-list", "text/plain;charset=utf-8", "text/plain"]
        );
        assert_eq!(
            std::str::from_utf8(&offered[0].1).unwrap(),
            "file:///a%20b/50%25%20%C3%A9%23%3F.png\r\nfile:///x/details.zip\r\n"
        );
        assert!(
            offered[1..]
                .iter()
                .all(|(_, text)| text == "héllo".as_bytes())
        );

        let link = Clip {
            text: "https://x.test".into(),
            ..Clip::default()
        };
        assert_eq!(forms(link).len(), 2, "a link is no file");
    }

    /// Stays for `DICTATOR_CLIPBOARD_SECONDS`, for pasting into real programs.
    #[test]
    #[ignore = "sets the clipboard of the session it runs in"]
    fn a_bundle_with_a_long_summary_on_a_real_clipboard() {
        use crate::capture::bundle::fixture;
        use crate::capture::parts::Bundles;
        use crate::capture::service::ports::Pipeline;

        let (_root, library, dir) = fixture::library();
        let mut bundle = library.latest().unwrap();
        let said = "a long story ".repeat(20_000);
        bundle
            .update(|annotation| annotation.keyframes[0].said = Some(said))
            .unwrap();
        let clip = Bundles::new(library).clip(&dir).unwrap();
        println!("{} bytes of text, {:?}", clip.text.len(), clip.files);
        SessionDesktop.copy(clip).unwrap();
        let seconds = std::env::var("DICTATOR_CLIPBOARD_SECONDS");
        let seconds = seconds.map_or(0, |seconds| seconds.parse().unwrap());
        std::thread::sleep(Duration::from_secs(seconds));
    }
}
