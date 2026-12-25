//! What niri's config says about input, for what niri cannot be asked.
//!
//! Read with the rules niri 87b894424 has (`niri-config/src/{lib,input}.rs`):
//! a later section replaces an earlier one of the same name whole, and
//! `include` counts where it stands. Only the input sections are kept, and
//! nothing from the file is ever logged.

use std::ffi::OsStr;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use input::{ClickMethod, ScrollMethod, TapButtonMap};
use kdl::{KdlDocument, KdlNode, KdlValue};

const INCLUDE_DEPTH: usize = 10;
const SIZE_LIMIT: u64 = 4 << 20;
const LOCALE_TIMEOUT: Duration = Duration::from_millis(500);

/// How niri repeats a held key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RepeatRate {
    pub(super) delay_ms: u32,
    pub(super) per_second: u32,
}

impl Default for RepeatRate {
    fn default() -> Self {
        Self {
            delay_ms: 600,
            per_second: 25,
        }
    }
}

/// The layout niri gives physical keyboards.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Xkb {
    pub(super) rules: String,
    pub(super) model: String,
    pub(super) layout: String,
    pub(super) variant: String,
    pub(super) options: Option<String>,
    /// A whole keymap, which goes before the names.
    pub(super) keymap: Option<String>,
}

/// One pointer section. The default is what niri does for an empty one.
#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Section {
    pub(super) off: bool,
    pub(super) tap: bool,
    pub(super) dwt: bool,
    pub(super) dwtp: bool,
    pub(super) drag: Option<bool>,
    pub(super) drag_lock: bool,
    pub(super) natural_scroll: bool,
    pub(super) left_handed: bool,
    pub(super) middle_emulation: bool,
    pub(super) disabled_on_external_mouse: bool,
    pub(super) click_method: Option<ClickMethod>,
    pub(super) scroll_method: Option<ScrollMethod>,
    pub(super) scroll_button: Option<u32>,
    pub(super) scroll_button_lock: bool,
    pub(super) tap_button_map: Option<TapButtonMap>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct InputSettings {
    pub(super) xkb: Xkb,
    pub(super) repeat: RepeatRate,
    pub(super) touchpad: Section,
    pub(super) mouse: Section,
    pub(super) trackpoint: Section,
    pub(super) trackball: Section,
}

impl InputSettings {
    /// The config niri writes on its first start, and falls back to.
    pub(super) fn of_niri() -> Self {
        Self {
            touchpad: Section {
                tap: true,
                natural_scroll: true,
                ..Section::default()
            },
            ..Self::default()
        }
    }

    /// From the first of `paths` that exists; an error when none does or it
    /// cannot be understood.
    pub(super) fn load(paths: &[PathBuf]) -> io::Result<Self> {
        let path = paths
            .iter()
            .find(|path| path.exists())
            .ok_or(io::ErrorKind::NotFound)?;
        let mut settings = Self::default();
        settings.read(path, 0)?;
        Ok(settings)
    }

    fn read(&mut self, path: &Path, depth: usize) -> io::Result<()> {
        if depth >= INCLUDE_DEPTH {
            return Err(io::ErrorKind::InvalidData.into());
        }
        let document: KdlDocument = read_text(path)?
            .parse()
            .map_err(|_| io::Error::from(io::ErrorKind::InvalidData))?;
        for node in document.nodes() {
            match node.name().value() {
                "input" => self.merge(node, path)?,
                "include" => self.include(node, path, depth)?,
                _ => {}
            }
        }
        Ok(())
    }

    /// niri goes on without a missing optional file and refuses a config
    /// whose includes are broken in any other way.
    fn include(&mut self, node: &KdlNode, from: &Path, depth: usize) -> io::Result<()> {
        let path = text(node)
            .and_then(|name| resolve(name, from))
            .ok_or(io::ErrorKind::InvalidData)?;
        let optional = node.get("optional").and_then(|v| v.value().as_bool()) == Some(true);
        if optional && !path.exists() {
            return Ok(());
        }
        self.read(&path, depth + 1)
            .map_err(|_| io::ErrorKind::InvalidData.into())
    }

    fn merge(&mut self, input: &KdlNode, from: &Path) -> io::Result<()> {
        for node in children(input) {
            let section = match node.name().value() {
                "keyboard" => {
                    for node in children(node) {
                        let number = || value(node)?.as_i64()?.try_into().ok();
                        match node.name().value() {
                            "xkb" => self.xkb = Xkb::read(node, from)?,
                            "repeat-delay" => {
                                self.repeat.delay_ms = number().unwrap_or(self.repeat.delay_ms);
                            }
                            "repeat-rate" => {
                                self.repeat.per_second = number().unwrap_or(self.repeat.per_second);
                            }
                            _ => {}
                        }
                    }
                    continue;
                }
                "touchpad" => &mut self.touchpad,
                "mouse" => &mut self.mouse,
                "trackpoint" => &mut self.trackpoint,
                "trackball" => &mut self.trackball,
                _ => continue,
            };
            *section = Section::read(node);
        }
        Ok(())
    }
}

impl Xkb {
    /// The names a keymap is made from.
    pub(super) fn fields(&self) -> impl Iterator<Item = &str> {
        [&self.rules, &self.model, &self.layout, &self.variant]
            .into_iter()
            .chain(&self.options)
            .map(String::as_str)
    }

    fn read(node: &KdlNode, from: &Path) -> io::Result<Self> {
        let mut xkb = Self::default();
        for setting in children(node) {
            let value = || text(setting).unwrap_or_default().to_owned();
            match setting.name().value() {
                "rules" => xkb.rules = value(),
                "model" => xkb.model = value(),
                "layout" => xkb.layout = value(),
                "variant" => xkb.variant = value(),
                "options" => xkb.options = Some(value()),
                "file" => {
                    let path = resolve(&value(), from).ok_or(io::ErrorKind::InvalidData)?;
                    xkb.keymap = Some(read_text(&path)?);
                }
                _ => {}
            }
        }
        Ok(xkb)
    }
}

impl Section {
    fn read(node: &KdlNode) -> Self {
        let mut section = Self::default();
        for setting in children(node) {
            match setting.name().value() {
                "off" => section.off = true,
                "tap" => section.tap = true,
                "dwt" => section.dwt = true,
                "dwtp" => section.dwtp = true,
                "drag" => section.drag = value(setting).and_then(|v| v.as_bool()),
                "drag-lock" => section.drag_lock = true,
                "natural-scroll" => section.natural_scroll = true,
                "left-handed" => section.left_handed = true,
                "middle-emulation" => section.middle_emulation = true,
                "disabled-on-external-mouse" => section.disabled_on_external_mouse = true,
                "click-method" => {
                    section.click_method = match text(setting) {
                        Some("clickfinger") => Some(ClickMethod::Clickfinger),
                        Some("button-areas") => Some(ClickMethod::ButtonAreas),
                        _ => None,
                    };
                }
                "scroll-method" => {
                    section.scroll_method = match text(setting) {
                        Some("no-scroll") => Some(ScrollMethod::NoScroll),
                        Some("two-finger") => Some(ScrollMethod::TwoFinger),
                        Some("edge") => Some(ScrollMethod::Edge),
                        Some("on-button-down") => Some(ScrollMethod::OnButtonDown),
                        _ => None,
                    };
                }
                "scroll-button" => {
                    section.scroll_button = value(setting)
                        .and_then(|v| v.as_i64())
                        .and_then(|v| v.try_into().ok());
                }
                "scroll-button-lock" => section.scroll_button_lock = true,
                "tap-button-map" => {
                    section.tap_button_map = match text(setting) {
                        Some("left-right-middle") => Some(TapButtonMap::LeftRightMiddle),
                        Some("left-middle-right") => Some(TapButtonMap::LeftMiddleRight),
                        _ => None,
                    };
                }
                _ => {}
            }
        }
        section
    }
}

impl InputSettings {
    /// The layout niri gives physical keyboards, or `None` when that depends
    /// on something that cannot be known here.
    pub(super) fn physical_layout(&self) -> Option<Xkb> {
        let xkb = if self.xkb == Xkb::default() {
            system_layout()?
        } else {
            self.xkb.clone()
        };
        // xkbcommon fills gaps from these, and niri's may differ from ours.
        let guesses = ["RULES", "MODEL", "LAYOUT", "VARIANT", "OPTIONS"]
            .iter()
            .any(|name| std::env::var_os(format!("XKB_DEFAULT_{name}")).is_some());
        (xkb.keymap.is_some() || !guesses).then_some(xkb)
    }
}

/// What `org.freedesktop.locale1` has, which niri uses when its config says
/// nothing.
fn system_layout() -> Option<Xkb> {
    // On a thread of its own: the caller may already be inside a runtime.
    let asking = std::thread::Builder::new().spawn(|| {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ok()?
            .block_on(async {
                tokio::time::timeout(LOCALE_TIMEOUT, ask_locale1())
                    .await
                    .ok()?
            })
    });
    asking.ok()?.join().ok()?
}

async fn ask_locale1() -> Option<Xkb> {
    let connection = zbus::Connection::system().await.ok()?;
    let proxy = zbus::Proxy::new(
        &connection,
        "org.freedesktop.locale1",
        "/org/freedesktop/locale1",
        "org.freedesktop.locale1",
    )
    .await
    .ok()?;
    let get = async |name: &str| proxy.get_property::<String>(name).await.ok();
    Some(Xkb {
        model: get("X11Model").await?,
        layout: get("X11Layout").await?,
        variant: get("X11Variant").await?,
        options: Some(get("X11Options").await?).filter(|options| !options.is_empty()),
        ..Xkb::default()
    })
}

fn read_text(path: &Path) -> io::Result<String> {
    let kind = std::fs::metadata(path)?;
    if !kind.is_file() || kind.len() > SIZE_LIMIT {
        return Err(io::ErrorKind::InvalidData.into());
    }
    std::fs::read_to_string(path)
}

fn children(node: &KdlNode) -> impl Iterator<Item = &KdlNode> {
    node.children().into_iter().flat_map(KdlDocument::nodes)
}

fn value(node: &KdlNode) -> Option<&KdlValue> {
    node.get(0).map(kdl::KdlEntry::value)
}

fn text(node: &KdlNode) -> Option<&str> {
    value(node)?.as_string()
}

fn resolve(name: &str, from: &Path) -> Option<PathBuf> {
    match name.strip_prefix("~/") {
        Some(rest) => Some(PathBuf::from(std::env::var_os("HOME")?).join(rest)),
        None => Some(from.parent()?.join(name)),
    }
}

/// The config of the niri with this process id: what it was started with, or
/// else the places it looks in.
pub(super) fn config_paths(niri: Option<i32>) -> Vec<PathBuf> {
    let given = niri.and_then(|pid| {
        let line = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
        let path = config_argument(&line)?;
        // Relative to where niri was started.
        Some(PathBuf::from(format!("/proc/{pid}/cwd")).join(path))
    });
    if let Some(path) = given {
        return vec![path];
    }
    let home = || Some(PathBuf::from(std::env::var_os("HOME")?).join(".config"));
    let user = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .or_else(home);
    user.into_iter()
        .chain(["/etc".into()])
        .map(|directory| directory.join("niri/config.kdl"))
        .collect()
}

fn config_argument(line: &[u8]) -> Option<PathBuf> {
    let mut arguments = line.split(|&byte| byte == 0);
    while let Some(argument) = arguments.next() {
        let path = match argument {
            b"-c" | b"--config" => arguments.next()?,
            _ => match argument.strip_prefix(b"--config=") {
                Some(path) => path,
                None => continue,
            },
        };
        return Some(PathBuf::from(OsStr::from_bytes(path)));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn load(files: &[(&str, &str)]) -> io::Result<InputSettings> {
        let directory = tempfile::tempdir().unwrap();
        for (name, text) in files {
            std::fs::write(directory.path().join(name), text).unwrap();
        }
        InputSettings::load(&[directory.path().join("config.kdl")])
    }

    #[test]
    fn the_layout_is_read_out_of_a_real_looking_config() {
        let config = r#"
            // Comments, raw strings and slashdash are all in real configs.
            spawn-at-startup "sh" "-c" r"echo \d"
            input {
                keyboard {
                    xkb {
                        layout "us,de"
                        /-variant "dvorak"
                        options "ctrl:swapcaps,grp:win_space_toggle"
                    }
                    repeat-rate 25
                }
            }
            binds { Mod+T { spawn "foot"; }; }
        "#;
        let xkb = load(&[("config.kdl", config)]).unwrap().xkb;
        assert_eq!(xkb.layout, "us,de");
        assert_eq!(xkb.variant, "");
        assert_eq!(
            xkb.options.as_deref(),
            Some("ctrl:swapcaps,grp:win_space_toggle")
        );
    }

    #[test]
    fn repeat_settings_are_read_and_kept_apart() {
        let config = "input { keyboard { repeat-delay 300; }; }";
        let repeat = load(&[("config.kdl", config)]).unwrap().repeat;
        assert_eq!((repeat.delay_ms, repeat.per_second), (300, 25));
    }

    #[test]
    fn a_config_niri_was_started_with_is_found() {
        let given = |line: &[u8]| config_argument(line);
        let expected = Some(PathBuf::from("/tmp/x.kdl"));
        assert_eq!(given(b"niri\0--session\0-c\0/tmp/x.kdl\0"), expected);
        assert_eq!(given(b"niri\0--config=/tmp/x.kdl\0"), expected);
        assert_eq!(given(b"niri\0--session\0"), None);
    }

    #[test]
    fn asking_for_the_system_layout_works_inside_a_runtime() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            // Whatever it says, it says so without a panic.
            let _ = InputSettings::default().physical_layout();
        });
    }

    #[test]
    fn every_pointer_setting_is_read_as_niri_writes_it() {
        let config = r#"
            input {
                touchpad {
                    tap
                    // dwt
                    /-dwtp
                    drag false
                    natural-scroll
                    click-method "clickfinger"
                    scroll-method "two-finger"
                    tap-button-map "left-middle-right"
                    accel-speed 0.2
                }
                mouse { left-handed; }
                trackpoint { scroll-method "on-button-down"; scroll-button 273; }
            }
            include "host.kdl"
        "#;
        let host = "input { mouse { natural-scroll; }; }";
        let settings = load(&[("config.kdl", config), ("host.kdl", host)]).unwrap();
        assert_eq!(
            settings.touchpad,
            Section {
                tap: true,
                drag: Some(false),
                natural_scroll: true,
                click_method: Some(ClickMethod::Clickfinger),
                scroll_method: Some(ScrollMethod::TwoFinger),
                tap_button_map: Some(TapButtonMap::LeftMiddleRight),
                ..Section::default()
            }
        );
        assert!(settings.mouse.natural_scroll && !settings.mouse.left_handed);
        assert_eq!(settings.trackpoint.scroll_button, Some(273));
    }

    #[test]
    fn a_later_section_replaces_an_earlier_one_whole_across_includes() {
        let host = r#"input { keyboard { xkb { layout "de"; }; }; }"#;
        let own = r#"input { keyboard { xkb { layout "us"; variant "intl"; }; }; }"#;
        let include = "include \"host.kdl\"";
        let layout = |config: String| {
            let xkb = load(&[("config.kdl", &config), ("host.kdl", host)])
                .unwrap()
                .xkb;
            (xkb.layout, xkb.variant)
        };
        let pair = |a: &str, b: &str| (a.to_owned(), b.to_owned());
        assert_eq!(layout(format!("{include}\n{own}")), pair("us", "intl"));
        assert_eq!(layout(format!("{own}\n{include}")), pair("de", ""));
    }

    #[test]
    fn a_config_niri_would_refuse_is_an_error() {
        for config in [
            "input { keyboard {",
            "include \"gone.kdl\"",
            "include \"config.kdl\"",
            "input { keyboard { xkb { file \"gone.xkb\"; }; }; }",
        ] {
            assert!(load(&[("config.kdl", config)]).is_err(), "{config}");
        }
        assert!(load(&[]).is_err());
        assert!(load(&[("config.kdl", "include optional=true \"gone.kdl\"")]).is_ok());
    }
}
