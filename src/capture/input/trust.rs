//! Whether the layout keys are read with is provably the one niri uses.
//!
//! It is only when it comes from the config the running niri was started with,
//! as niri has it loaded now, with nothing around it that could make the same
//! names mean another keymap. Whoever learns that this may have changed ends
//! the trust for the rest of the recording.

use std::ffi::{CString, OsStr, OsString};
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, mpsc};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures_util::StreamExt;
use tokio::sync::Notify;

use super::settings::{InputSettings, Xkb};
use super::socket::Deadline;

/// niri looks at its config every half second; one that changed just now may
/// not be what it uses yet.
pub(super) const FRESH: Duration = Duration::from_secs(2);
const LINK_DEPTH: usize = 40;

/// How the running niri was started. Of its environment only what matters
/// here is kept.
#[derive(Default)]
pub(super) struct NiriProcess {
    arguments: Vec<OsString>,
    environment: Vec<(OsString, OsString)>,
    directory: PathBuf,
}

impl NiriProcess {
    pub(super) fn of(pid: i32) -> io::Result<Self> {
        let line = std::fs::read(format!("/proc/{pid}/cmdline"))?;
        let mut environment = std::fs::read(format!("/proc/{pid}/environ"))?;
        let directory = PathBuf::from(format!("/proc/{pid}/cwd"));
        let process = Self::parse(&line, &environment, directory);
        // The rest of it is none of our business.
        environment.fill(0);
        std::hint::black_box(&environment);
        Ok(process)
    }

    fn parse(line: &[u8], environment: &[u8], directory: PathBuf) -> Self {
        let own = |bytes: &[u8]| OsStr::from_bytes(bytes).to_owned();
        let matters = |name: &[u8]| {
            matches!(
                name,
                b"NIRI_CONFIG" | b"HOME" | b"XDG_CONFIG_HOME" | b"XDG_SEAT"
            ) || name.starts_with(b"XKB_")
        };
        Self {
            arguments: line
                .strip_suffix(b"\0")
                .unwrap_or(line)
                .split(|&byte| byte == 0)
                .map(own)
                .collect(),
            environment: environment
                .split(|&byte| byte == 0)
                .filter_map(|entry| {
                    let equals = entry.iter().position(|&byte| byte == b'=')?;
                    let (name, value) = (&entry[..equals], &entry[equals + 1..]);
                    matters(name).then(|| (own(name), own(value)))
                })
                .collect(),
            directory,
        }
    }

    fn variable(&self, name: &str) -> Option<&OsStr> {
        let mut variables = self.environment.iter();
        let (_, value) = variables.find(|(known, _)| known == name)?;
        Some(value).filter(|value| !value.is_empty()).map(|v| &**v)
    }

    /// The config file niri reads, by the rules in its `src/main.rs`.
    pub(super) fn config(&self) -> Result<PathBuf, String> {
        let mut arguments = self.arguments.iter().skip(1).map(|a| a.as_bytes());
        let mut given = None;
        while let Some(argument) = arguments.next() {
            let path = match argument {
                b"--session" => continue,
                b"-c" | b"--config" => arguments.next(),
                _ => argument
                    .strip_prefix(b"--config=")
                    .or_else(|| argument.strip_prefix(b"-c")),
            };
            // Anything else may mean something to niri that is unknown here.
            let path = path.ok_or("niri was started in an unknown way")?;
            given = Some(OsStr::from_bytes(path));
        }
        if let Some(path) = given.or_else(|| self.variable("NIRI_CONFIG")) {
            return Ok(self.directory.join(path));
        }
        let home = self
            .variable("HOME")
            .map(|home| Path::new(home).join(".config"));
        let user = self
            .variable("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .filter(|path| path.is_absolute())
            .or(home)
            .ok_or("niri's config could not be found")?
            .join("niri/config.kdl");
        Ok(if user.exists() {
            user
        } else {
            "/etc/niri/config.kdl".into()
        })
    }

    pub(super) fn seat(&self) -> String {
        let seat = self.variable("XDG_SEAT").and_then(OsStr::to_str);
        seat.unwrap_or("seat0").to_owned()
    }

    /// Whether a layout's name stands for the same files in both processes:
    /// xkbcommon looks in the home directory and where `XKB_` variables say.
    fn shares_keymap_files(&self) -> bool {
        let same = |name: &str| {
            let ours = std::env::var_os(name).filter(|value| !value.is_empty());
            self.variable(name) == ours.as_deref()
        };
        let set = |name: &OsStr| name.as_bytes().starts_with(b"XKB_");
        same("HOME")
            && same("XDG_CONFIG_HOME")
            && !self.environment.iter().any(|(name, _)| set(name))
            && !std::env::vars_os().any(|(name, _)| set(&name))
    }
}

/// The layout niri gives physical keyboards. `locale` is asked when niri's
/// config names none. The error is a reason to show.
pub(super) fn layout(
    settings: &InputSettings,
    niri: &NiriProcess,
    locale: impl FnOnce() -> Result<Xkb, String>,
) -> Result<Xkb, String> {
    if settings.xkb.keymap.is_some() {
        return Ok(settings.xkb.clone());
    }
    if !niri.shares_keymap_files() {
        return Err("niri may read its keyboard layouts from other files".into());
    }
    if settings.xkb == Xkb::default() {
        locale()
    } else {
        Ok(settings.xkb.clone())
    }
}

/// Notices the first change to any of the files niri's config is made of.
pub(super) struct ConfigWatch {
    notices: File,
    /// The directory watched, and the name in it that matters.
    names: Vec<(i32, OsString)>,
    fresh: Duration,
    /// Why this cannot vouch for the files.
    doubt: Option<&'static str>,
}

impl ConfigWatch {
    /// A file younger than `fresh` is not vouched for.
    pub(super) fn new(fresh: Duration) -> io::Result<Self> {
        // SAFETY: a plain system call; the descriptor is owned from here on.
        let notices = unsafe {
            let fd = libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC);
            if fd < 0 {
                return Err(io::Error::last_os_error());
            }
            File::from_raw_fd(fd)
        };
        Ok(Self {
            notices,
            names: Vec::new(),
            fresh,
            doubt: None,
        })
    }

    pub(super) fn raw_fd(&self) -> RawFd {
        self.notices.as_raw_fd()
    }

    /// To be called before a file is read. Editors and home-manager replace
    /// files and links rather than write to them, so what is watched is the
    /// directory of the file and of every link on the way to it.
    pub(super) fn follow(&mut self, path: &Path) {
        let mut path = path.to_owned();
        for _ in 0..LINK_DEPTH {
            let (Some(directory), Some(name)) = (path.parent(), path.file_name()) else {
                break;
            };
            // Nothing in the store ever changes, and it is a busy place.
            if directory != Path::new("/nix/store") && !self.watch(directory, name) {
                self.doubt = Some("niri's config cannot be watched for changes");
            }
            let Ok(target) = std::fs::read_link(&path) else {
                break;
            };
            path = directory.join(target);
        }
        if let Ok(file) = std::fs::metadata(&path) {
            let changed = Duration::from_secs(file.ctime().max(0) as u64);
            let now = SystemTime::now().duration_since(UNIX_EPOCH);
            if now.unwrap_or_default().saturating_sub(changed) < self.fresh {
                self.doubt = Some("niri's config changed a moment ago");
            }
        }
    }

    fn watch(&mut self, directory: &Path, name: &OsStr) -> bool {
        const CHANGES: u32 = libc::IN_CREATE
            | libc::IN_MOVED_TO
            | libc::IN_MOVED_FROM
            | libc::IN_DELETE
            | libc::IN_MODIFY
            | libc::IN_ATTRIB;
        let Ok(path) = CString::new(directory.as_os_str().as_bytes()) else {
            return false;
        };
        // SAFETY: a plain system call on a valid C string.
        let watch = unsafe { libc::inotify_add_watch(self.raw_fd(), path.as_ptr(), CHANGES) };
        if watch >= 0 {
            self.names.push((watch, name.to_owned()));
        }
        watch >= 0
    }

    pub(super) fn doubt(&self) -> Option<&'static str> {
        self.doubt
    }

    /// Whether any of the files was touched since the last call.
    pub(super) fn changed(&mut self) -> bool {
        const HEAD: usize = size_of::<libc::inotify_event>();
        let mut changed = false;
        let mut buffer = [0_u8; 4096];
        while let Ok(length @ 1..) = self.notices.read(&mut buffer) {
            let mut rest = &buffer[..length];
            while rest.len() >= HEAD {
                // SAFETY: the kernel writes whole inotify_event records.
                let event = unsafe { rest.as_ptr().cast::<libc::inotify_event>().read_unaligned() };
                let (record, tail) = rest.split_at((HEAD + event.len as usize).min(rest.len()));
                let name = record[HEAD..].split(|&byte| byte == 0).next();
                let name = OsStr::from_bytes(name.unwrap_or_default());
                // Without a name it is about the directory itself, or about
                // events that did not fit.
                changed |= name.is_empty()
                    || self
                        .names
                        .iter()
                        .any(|(watch, known)| *watch == event.wd && known == name);
                rest = tail;
            }
        }
        changed
    }
}

/// Reads the system's layout from `org.freedesktop.locale1`, which is what
/// niri uses when its config names none, and calls `changed` once that is not
/// certain any more. Runs until `stop`.
pub(super) fn follow_system_layout(
    stop: &Arc<Notify>,
    layout: &mpsc::Sender<Xkb>,
    changed: impl FnOnce(),
) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    let Ok(runtime) = runtime else { return };
    runtime.block_on(async {
        tokio::select! {
            () = stop.notified() => {}
            _ = until_it_changes(layout) => changed(),
        }
    });
}

async fn until_it_changes(layout: &mpsc::Sender<Xkb>) -> Option<()> {
    const NAME: &str = "org.freedesktop.locale1";
    let connection = zbus::Connection::system().await.ok()?;
    let properties = zbus::fdo::PropertiesProxy::builder(&connection)
        .destination(NAME)
        .ok()?
        .path("/org/freedesktop/locale1")
        .ok()?
        .build()
        .await
        .ok()?;
    // Before reading, so that no change falls in between.
    let mut changes = properties.receive_properties_changed().await.ok()?;
    let mut all = properties.get_all(NAME.try_into().ok()?).await.ok()?;
    let mut get = |name: &str| String::try_from(all.remove(name)?).ok();
    let xkb = Xkb {
        model: get("X11Model")?,
        layout: get("X11Layout")?,
        variant: get("X11Variant")?,
        options: Some(get("X11Options")?).filter(|options| !options.is_empty()),
        ..Xkb::default()
    };
    layout.send(xkb).ok()?;
    while let Some(change) = changes.next().await {
        let change = change.args().ok()?;
        let about_keys = |name: &str| name.starts_with("X11");
        if change
            .changed_properties()
            .keys()
            .any(|name| about_keys(name))
            || change
                .invalidated_properties()
                .iter()
                .any(|n| about_keys(n))
        {
            break;
        }
    }
    Some(())
}

/// Waits for an answer until `deadline`.
pub(super) fn receive<T>(receiver: &mpsc::Receiver<T>, deadline: Deadline) -> Option<T> {
    receiver.recv_timeout(deadline.left()).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn niri(line: &[u8], environment: &[u8]) -> NiriProcess {
        NiriProcess::parse(line, environment, "/proc/7/cwd".into())
    }

    #[test]
    fn the_config_is_the_one_the_running_niri_was_given() {
        let config = |line: &[u8], environment: &[u8]| niri(line, environment).config();
        let home = b"HOME=/home/me\0NIRI_CONFIG=/env.kdl\0";
        let given: &[&[u8]] = &[
            b"niri\0--session\0-c\0/given.kdl\0",
            b"niri\0--config=/given.kdl\0--session\0",
            b"niri\0-c/given.kdl\0",
        ];
        for line in given {
            assert_eq!(config(line, home), Ok("/given.kdl".into()));
        }
        assert_eq!(
            config(b"niri\0-c\0here.kdl\0", home),
            Ok("/proc/7/cwd/here.kdl".into())
        );
        assert_eq!(config(b"niri\0--session\0", home), Ok("/env.kdl".into()));
        let unknown: &[&[u8]] = &[b"niri\0-c\0", b"niri\0--new-flag\0", b"niri\0--\0foot\0"];
        for line in unknown {
            assert!(config(line, home).is_err());
        }
    }

    #[test]
    fn without_one_it_is_where_that_niri_looks() {
        let directory = tempfile::tempdir().unwrap();
        let at = directory.path().join("niri/config.kdl");
        let variable = format!(
            "XDG_CONFIG_HOME={}\0HOME=/none\0",
            directory.path().display()
        );
        let process = niri(b"niri\0", variable.as_bytes());
        assert_eq!(process.config(), Ok("/etc/niri/config.kdl".into()));
        std::fs::create_dir(at.parent().unwrap()).unwrap();
        std::fs::write(&at, "").unwrap();
        assert_eq!(process.config(), Ok(at));
        assert!(niri(b"niri\0", b"").config().is_err());
    }

    #[test]
    fn only_what_matters_of_the_environment_is_kept() {
        let process = niri(
            b"niri\0",
            b"API_KEY=secret\0XDG_SEAT=seat1\0XKB_DEFAULT_LAYOUT=de\0",
        );
        assert_eq!(process.environment.len(), 2);
        assert_eq!(process.seat(), "seat1");
        assert_eq!(niri(b"niri\0", b"").seat(), "seat0");
        assert!(!process.shares_keymap_files());
    }

    #[test]
    fn a_layout_that_other_files_could_change_is_refused() {
        let ours = ["HOME", "XDG_CONFIG_HOME"]
            .into_iter()
            .filter_map(|name| Some(format!("{name}={}\0", std::env::var(name).ok()?)))
            .collect::<String>();
        let named = InputSettings {
            xkb: Xkb {
                layout: "us".into(),
                ..Xkb::default()
            },
            ..InputSettings::default()
        };
        let never = || -> Result<Xkb, String> { panic!("the config names a layout") };
        let niri_like_us = niri(b"niri\0", ours.as_bytes());
        assert_eq!(layout(&named, &niri_like_us, never), Ok(named.xkb.clone()));
        let elsewhere = niri(b"niri\0", b"HOME=/somewhere/else\0");
        assert!(layout(&named, &elsewhere, never).is_err());
        let silent = InputSettings::default();
        let refused = layout(&silent, &niri_like_us, || Err("no answer".into()));
        assert_eq!(refused, Err("no answer".into()));
    }

    #[test]
    fn every_way_a_config_changes_is_noticed_and_nothing_else() {
        let directory = tempfile::tempdir().unwrap();
        let at = |name: &str| directory.path().join(name);
        std::fs::create_dir(at("real")).unwrap();
        std::fs::write(at("real/config.kdl"), "a").unwrap();
        std::os::unix::fs::symlink("real/config.kdl", at("config.kdl")).unwrap();
        let watch = || {
            let mut watch = ConfigWatch::new(FRESH).unwrap();
            watch.follow(&at("config.kdl"));
            watch.follow(&at("missing.kdl"));
            watch
        };
        let changes: [&dyn Fn(); 4] = [
            &|| std::fs::write(at("real/config.kdl"), "b").unwrap(),
            &|| {
                std::fs::write(at("real/new"), "c").unwrap();
                std::fs::rename(at("real/new"), at("real/config.kdl")).unwrap();
            },
            &|| {
                std::os::unix::fs::symlink("elsewhere", at("link")).unwrap();
                std::fs::rename(at("link"), at("config.kdl")).unwrap();
            },
            &|| std::fs::write(at("missing.kdl"), "d").unwrap(),
        ];
        for (index, change) in changes.iter().enumerate() {
            let mut watch = watch();
            std::fs::write(at("unrelated"), "x").unwrap();
            assert!(!watch.changed(), "{index}");
            change();
            assert!(watch.changed(), "{index}");
            assert!(!watch.changed(), "{index}");
        }
        assert_eq!(watch().doubt(), Some("niri's config changed a moment ago"));
    }
}
