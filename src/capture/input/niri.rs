//! Windows and outputs, from niri's IPC socket.
//!
//! How niri (87b894424) reports geometry, from its `layout/{scrolling,
//! floating,tile}.rs`: `tile_pos_in_workspace_view` is relative to the whole
//! output, with bars, struts, gaps and scrolling already in it, for tiled and
//! floating windows alike. A window's own rectangle is the output's origin
//! plus the tile's position plus `window_offset_in_tile` (its border), sized
//! `window_size`. Positions are where an animation ends, not where it is.
//!
//! niri does not say which tab of a tabbed column shows, how floating windows
//! are stacked or that one is fullscreen; `Desktop::visible` works those out.

use std::collections::HashMap;
use std::io::{self, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::capture::model::Rect;

use super::socket::{self, Deadline};
use super::space::clip;

/// How long a question asked outside a recording may take.
const REPLY_TIMEOUT: Duration = Duration::from_secs(2);
/// Far more than any number of windows needs.
const LINE_LIMIT: usize = 8 << 20;

#[derive(Clone, Debug, PartialEq)]
pub struct Output {
    /// The connector name, such as `DP-1`.
    pub name: String,
    /// In global logical coordinates.
    pub frame: Rect,
    pub scale: f64,
}

/// A window that can be seen now.
#[derive(Clone, Debug, PartialEq)]
pub struct DesktopWindow {
    pub id: u64,
    pub app: String,
    pub title: String,
    pub output: String,
    /// The part of the window on its output, without its border, in global
    /// logical coordinates.
    pub frame: Rect,
    pub floating: bool,
    pub focused: bool,
}

#[derive(Deserialize)]
struct IpcWindow {
    id: u64,
    title: Option<String>,
    app_id: Option<String>,
    workspace_id: Option<u64>,
    #[serde(default)]
    is_focused: bool,
    #[serde(default)]
    is_floating: bool,
    layout: IpcLayout,
    focus_timestamp: Option<IpcTimestamp>,
}

#[derive(Deserialize)]
struct IpcLayout {
    pos_in_scrolling_layout: Option<(usize, usize)>,
    tile_size: (f64, f64),
    window_size: (f64, f64),
    tile_pos_in_workspace_view: Option<(f64, f64)>,
    window_offset_in_tile: (f64, f64),
}

#[derive(Clone, Copy, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
struct IpcTimestamp {
    secs: u64,
    nanos: u32,
}

#[derive(Deserialize)]
struct IpcWorkspace {
    id: u64,
    output: Option<String>,
    #[serde(default)]
    is_active: bool,
    #[serde(default)]
    is_focused: bool,
    active_window_id: Option<u64>,
}

#[derive(Deserialize)]
struct IpcOutput {
    name: String,
    logical: Option<IpcLogical>,
}

#[derive(Deserialize)]
struct IpcLogical {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    scale: f64,
}

/// The keyboard layouts niri counts in and which one is active.
#[derive(Clone, Default, Deserialize, PartialEq, Eq)]
pub(super) struct Layouts {
    pub(super) names: Vec<String>,
    pub(super) current_idx: u32,
}

/// What an event changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Change {
    Windows,
    Layouts,
    /// niri read its config again.
    Config,
    /// The touchpad was switched on or off.
    Touchpad(bool),
    Nothing,
}

/// niri's outputs, workspaces and windows, read once or kept up to date by
/// its event stream.
#[derive(Default)]
pub struct Desktop {
    outputs: Vec<Output>,
    workspaces: HashMap<u64, IpcWorkspace>,
    windows: HashMap<u64, IpcWindow>,
    /// Counts up with every focus change; larger was focused later.
    recency: HashMap<u64, u64>,
    focuses: u64,
    overview: bool,
    layouts: Layouts,
}

impl Desktop {
    /// Reads the current state from `$NIRI_SOCKET`.
    pub fn read() -> io::Result<Self> {
        Self::read_from(&socket_path()?)
    }

    fn read_from(socket: &Path) -> io::Result<Self> {
        let mut client = Client::connect(socket, Deadline::after(REPLY_TIMEOUT))?;
        let mut desktop = Self {
            outputs: client.outputs()?,
            ..Self::default()
        };
        desktop.set_workspaces(client.ask("Workspaces")?);
        desktop.set_windows(client.ask("Windows")?);
        let overview: Value = client.ask("OverviewState")?;
        desktop.overview = overview["is_open"].as_bool().unwrap_or(false);
        Ok(desktop)
    }

    pub fn outputs(&self) -> &[Output] {
        &self.outputs
    }

    pub fn output(&self, name: &str) -> Option<&Output> {
        self.outputs.iter().find(|output| output.name == name)
    }

    /// The output with keyboard focus.
    pub fn focused_output(&self) -> Option<&Output> {
        let focused = self.workspaces.values().find(|w| w.is_focused)?;
        self.output(focused.output.as_deref()?)
    }

    /// The focused window, if it can be seen.
    pub fn focused_window(&self) -> Option<DesktopWindow> {
        self.windows().into_iter().find(|window| window.focused)
    }

    /// The front window at a point in global logical coordinates.
    pub fn window_at(&self, x: f64, y: f64) -> Option<DesktopWindow> {
        self.windows().into_iter().find(|window| {
            let frame = window.frame;
            (frame.x..frame.x + frame.width).contains(&x)
                && (frame.y..frame.y + frame.height).contains(&y)
        })
    }

    /// Every window that can be seen, front to back within each output.
    pub fn windows(&self) -> Vec<DesktopWindow> {
        self.outputs
            .iter()
            .flat_map(|output| self.visible(output))
            .collect()
    }

    pub(super) fn windows_on(&self, output: &str) -> Vec<DesktopWindow> {
        self.output(output)
            .map(|output| self.visible(output))
            .unwrap_or_default()
    }

    fn visible(&self, output: &Output) -> Vec<DesktopWindow> {
        let workspace = self
            .workspaces
            .values()
            .find(|w| w.is_active && w.output.as_deref() == Some(output.name.as_str()));
        // The overview draws every workspace shrunk.
        let Some(workspace) = workspace.filter(|_| !self.overview) else {
            return Vec::new();
        };
        let mut windows: Vec<&IpcWindow> = self
            .windows
            .values()
            .filter(|w| {
                w.workspace_id == Some(workspace.id)
                    && w.layout.tile_pos_in_workspace_view.is_some()
            })
            .collect();
        let active = workspace.active_window_id;
        let recency = |w: &IpcWindow| {
            let focused = self.recency.get(&w.id).copied().unwrap_or(0);
            (active == Some(w.id), focused, w.id)
        };
        windows.sort_by_key(|w| (!w.is_floating, std::cmp::Reverse(recency(w))));

        // A focused fullscreen window hides the floating ones.
        let covered = windows.iter().any(|w| {
            !w.is_floating
                && active == Some(w.id)
                && w.layout.tile_pos_in_workspace_view == Some((0.0, 0.0))
                && w.layout.tile_size.0 >= output.frame.width
                && w.layout.tile_size.1 >= output.frame.height
        });
        let mut shown_tiles: Vec<(usize, f64)> = Vec::new();
        windows
            .into_iter()
            .filter(|w| {
                if w.is_floating {
                    return !covered;
                }
                // Tabs share one place in their column; the newest shows.
                let (Some((column, _)), Some((_, y))) = (
                    w.layout.pos_in_scrolling_layout,
                    w.layout.tile_pos_in_workspace_view,
                ) else {
                    return true;
                };
                let hidden = shown_tiles
                    .iter()
                    .any(|&(other, top)| other == column && (top - y).abs() < 0.5);
                shown_tiles.push((column, y));
                !hidden
            })
            .filter_map(|w| {
                let tile = w.layout.tile_pos_in_workspace_view?;
                let offset = w.layout.window_offset_in_tile;
                // A column scrolled partly out of view keeps its whole
                // position, which would reach onto the next output.
                let frame = clip(
                    Rect {
                        x: output.frame.x + tile.0 + offset.0,
                        y: output.frame.y + tile.1 + offset.1,
                        width: w.layout.window_size.0,
                        height: w.layout.window_size.1,
                    },
                    output.frame,
                )?;
                Some(DesktopWindow {
                    id: w.id,
                    app: w.app_id.clone().unwrap_or_default(),
                    title: w.title.clone().unwrap_or_default(),
                    output: output.name.clone(),
                    frame,
                    floating: w.is_floating,
                    focused: w.is_focused,
                })
            })
            .collect()
    }

    pub(super) fn layouts(&self) -> &Layouts {
        &self.layouts
    }

    fn set_workspaces(&mut self, workspaces: Vec<IpcWorkspace>) {
        self.workspaces = workspaces.into_iter().map(|w| (w.id, w)).collect();
    }

    fn set_windows(&mut self, windows: Vec<IpcWindow>) {
        let mut order: Vec<(bool, IpcTimestamp, u64)> = windows
            .iter()
            .filter_map(|w| Some((w.is_focused, w.focus_timestamp?, w.id)))
            .collect();
        order.sort_unstable();
        self.recency.clear();
        for (_, _, id) in order {
            self.touch(id);
        }
        self.windows = windows.into_iter().map(|w| (w.id, w)).collect();
    }

    fn touch(&mut self, id: u64) {
        self.focuses += 1;
        self.recency.insert(id, self.focuses);
    }

    fn focus(&mut self, id: Option<u64>) {
        for window in self.windows.values_mut() {
            window.is_focused = Some(window.id) == id;
        }
        if let Some(id) = id {
            self.touch(id);
        }
    }

    /// Applies one line of the event stream. Events this does not know, or
    /// whose fields changed, are left out.
    fn apply(&mut self, event: Value) -> Change {
        let Value::Object(fields) = event else {
            return Change::Nothing;
        };
        let Some((name, body)) = fields.into_iter().next() else {
            return Change::Nothing;
        };
        self.apply_named(&name, body).unwrap_or(Change::Nothing)
    }

    fn apply_named(&mut self, name: &str, mut body: Value) -> Option<Change> {
        match name {
            "WorkspacesChanged" => self.set_workspaces(take(&mut body, "workspaces")?),
            "WorkspaceActivated" => {
                let id: u64 = take(&mut body, "id")?;
                let focused: bool = take(&mut body, "focused")?;
                let output = self.workspaces.get(&id)?.output.clone();
                for workspace in self.workspaces.values_mut() {
                    if workspace.output == output {
                        workspace.is_active = workspace.id == id;
                    }
                    if focused {
                        workspace.is_focused = workspace.id == id;
                    }
                }
            }
            "WorkspaceActiveWindowChanged" => {
                let id: u64 = take(&mut body, "workspace_id")?;
                let active: Option<u64> = take(&mut body, "active_window_id")?;
                self.workspaces.get_mut(&id)?.active_window_id = active;
            }
            "WindowsChanged" => self.set_windows(take(&mut body, "windows")?),
            "WindowOpenedOrChanged" => {
                let window: IpcWindow = take(&mut body, "window")?;
                let (id, focused) = (window.id, window.is_focused);
                let was_focused = self.windows.get(&id).is_some_and(|w| w.is_focused);
                self.windows.insert(id, window);
                if focused && !was_focused {
                    self.focus(Some(id));
                }
            }
            "WindowClosed" => {
                let id: u64 = take(&mut body, "id")?;
                self.windows.remove(&id);
                self.recency.remove(&id);
            }
            "WindowFocusChanged" => {
                let id = take(&mut body, "id")?;
                self.focus(id);
            }
            "WindowLayoutsChanged" => {
                let changes: Vec<(u64, IpcLayout)> = take(&mut body, "changes")?;
                for (id, layout) in changes {
                    if let Some(window) = self.windows.get_mut(&id) {
                        window.layout = layout;
                    }
                }
            }
            "OverviewOpenedOrClosed" => self.overview = take(&mut body, "is_open")?,
            "KeyboardLayoutsChanged" => {
                self.layouts = take(&mut body, "keyboard_layouts")?;
                return Some(Change::Layouts);
            }
            "KeyboardLayoutSwitched" => {
                self.layouts.current_idx = take(&mut body, "idx")?;
                return Some(Change::Layouts);
            }
            "ConfigLoaded" => return Some(Change::Config),
            "TouchpadToggled" => return Some(Change::Touchpad(take(&mut body, "on")?)),
            _ => return None,
        }
        Some(Change::Windows)
    }
}

fn take<T: DeserializeOwned>(body: &mut Value, field: &str) -> Option<T> {
    serde_json::from_value(body.get_mut(field)?.take()).ok()
}

pub(super) fn socket_path() -> io::Result<PathBuf> {
    std::env::var_os("NIRI_SOCKET")
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "NIRI_SOCKET is not set"))
}

struct Client {
    stream: BufReader<UnixStream>,
    deadline: Deadline,
}

impl Client {
    fn connect(path: &Path, deadline: Deadline) -> io::Result<Self> {
        let stream = socket::connect(path, deadline)?;
        stream.set_write_timeout(Some(REPLY_TIMEOUT))?;
        Ok(Self {
            stream: BufReader::new(stream),
            deadline,
        })
    }

    fn send(&mut self, request: &str) -> io::Result<Value> {
        let line = format!("{}\n", json!(request));
        self.stream.get_mut().write_all(line.as_bytes())?;
        let reply = socket::read_line(&mut self.stream, LINE_LIMIT, Some(self.deadline))?;
        let mut reply: Value = serde_json::from_slice(&reply).map_err(|_| unexpected(request))?;
        match reply.get_mut("Ok") {
            Some(response) => Ok(response.take()),
            None => Err(unexpected(request)),
        }
    }

    fn ask<T: DeserializeOwned>(&mut self, request: &str) -> io::Result<T> {
        let mut response = self.send(request)?;
        take(&mut response, request).ok_or_else(|| unexpected(request))
    }

    fn outputs(&mut self) -> io::Result<Vec<Output>> {
        let outputs: HashMap<String, IpcOutput> = self.ask("Outputs")?;
        let mut outputs: Vec<Output> = outputs
            .into_values()
            .filter_map(|output| {
                let logical = output.logical?;
                Some(Output {
                    name: output.name,
                    frame: Rect {
                        x: logical.x,
                        y: logical.y,
                        width: logical.width,
                        height: logical.height,
                    },
                    scale: logical.scale,
                })
            })
            .collect();
        outputs.sort_by(|a, b| {
            (a.frame.x, a.frame.y)
                .partial_cmp(&(b.frame.x, b.frame.y))
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        Ok(outputs)
    }
}

/// Names the request only: replies hold window titles.
fn unexpected(request: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("niri gave no usable answer to {request}"),
    )
}

/// A `Desktop` that follows niri.
pub(super) struct Follower {
    stream: BufReader<UnixStream>,
    desktop: Desktop,
    config_is_current: bool,
}

impl Follower {
    /// Returns once the current windows are known.
    pub(super) fn connect(path: &Path, deadline: Deadline) -> io::Result<Self> {
        let outputs = Client::connect(path, deadline)?.outputs()?;
        let mut client = Client::connect(path, deadline)?;
        client.send("EventStream")?;
        let mut follower = Self {
            stream: client.stream,
            desktop: Desktop {
                outputs,
                ..Desktop::default()
            },
            config_is_current: false,
        };
        let mut wanted = vec![
            "WorkspacesChanged",
            "WindowsChanged",
            "KeyboardLayoutsChanged",
            "ConfigLoaded",
        ];
        while !wanted.is_empty() {
            let event = match follower.read(Some(deadline)) {
                Ok(event) => event,
                // A niri that does not tell about its config is not to be
                // trusted about it, and everything else is here.
                Err(_) if wanted == ["ConfigLoaded"] => break,
                Err(error) => return Err(error),
            };
            if let Some(loaded) = event.get("ConfigLoaded") {
                follower.config_is_current = loaded["failed"] == false;
            }
            wanted.retain(|name| event.get(name).is_none());
            follower.desktop.apply(event);
        }
        follower.stream.get_ref().set_read_timeout(None)?;
        Ok(follower)
    }

    /// Whether niri runs with the config file as it was at `connect`. A later
    /// change of it is a `Change::Config`.
    pub(super) fn config_is_current(&self) -> bool {
        self.config_is_current
    }

    pub(super) fn pid(&self) -> Option<i32> {
        socket::peer_pid(self.stream.get_ref())
    }

    pub(super) fn desktop(&self) -> &Desktop {
        &self.desktop
    }

    /// Shutting this down ends a `next` under way.
    pub(super) fn stopper(&self) -> io::Result<UnixStream> {
        self.stream.get_ref().try_clone()
    }

    pub(super) fn next(&mut self) -> io::Result<Change> {
        let event = self.read(None)?;
        Ok(self.desktop.apply(event))
    }

    fn read(&mut self, deadline: Option<Deadline>) -> io::Result<Value> {
        let line = socket::read_line(&mut self.stream, LINE_LIMIT, deadline)?;
        serde_json::from_slice(&line).map_err(|_| unexpected("EventStream"))
    }
}

#[cfg(test)]
#[path = "niri_tests.rs"]
pub(super) mod tests;
