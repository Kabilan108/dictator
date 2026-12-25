//! What niri's config says about input, for what niri cannot be asked.
//!
//! Read with the rules niri 87b894424 has (`niri-config/src/{lib,input}.rs`):
//! a later section replaces an earlier one of the same name whole, and
//! `include` counts where it stands. Only the input sections are kept, and
//! nothing from the file is ever logged.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use kdl::{KdlDocument, KdlNode, KdlValue};

const INCLUDE_DEPTH: usize = 10;
const SIZE_LIMIT: u64 = 4 << 20;
const LOCALE_TIMEOUT: Duration = Duration::from_millis(500);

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

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct InputSettings {
    pub(super) xkb: Xkb,
}

impl InputSettings {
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
            if node.name().value() == "keyboard" {
                for node in children(node).filter(|node| node.name().value() == "xkb") {
                    self.xkb = Xkb::read(node, from)?;
                }
            }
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

/// The session's physical layout: niri's config, or the system's own where
/// that says nothing, as niri does it. `None` when it cannot be known.
pub(super) fn physical_layout(paths: &[PathBuf]) -> Option<Xkb> {
    let xkb = InputSettings::load(paths).ok()?.xkb;
    Some(if xkb == Xkb::default() {
        system_layout().unwrap_or_default()
    } else {
        xkb
    })
}

/// What `org.freedesktop.locale1` has, which niri reads as well.
fn system_layout() -> Option<Xkb> {
    let ask = async {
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
            options: get("X11Options")
                .await
                .filter(|options| !options.is_empty()),
            ..Xkb::default()
        })
    };
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .ok()?
        .block_on(async { tokio::time::timeout(LOCALE_TIMEOUT, ask).await.ok()? })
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

fn text(node: &KdlNode) -> Option<&str> {
    node.get(0)
        .map(kdl::KdlEntry::value)
        .and_then(KdlValue::as_string)
}

fn resolve(name: &str, from: &Path) -> Option<PathBuf> {
    match name.strip_prefix("~/") {
        Some(rest) => Some(PathBuf::from(std::env::var_os("HOME")?).join(rest)),
        None => Some(from.parent()?.join(name)),
    }
}

/// Where niri looks when it is started without `--config`.
pub(super) fn config_paths() -> Vec<PathBuf> {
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
