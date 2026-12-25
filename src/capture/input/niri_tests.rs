use std::io::BufRead;
use std::os::unix::net::UnixListener;

use super::*;

/// A window as niri sends it. `place` is its column and row, or `None` when
/// it floats.
pub(crate) fn window(
    id: u64,
    workspace: u64,
    place: Option<(usize, usize)>,
    tile: Option<(f64, f64)>,
    size: (i32, i32),
    border: f64,
) -> Value {
    json!({
        "id": id, "title": format!("title {id}"), "app_id": format!("app{id}"), "pid": 1,
        "workspace_id": workspace, "is_focused": false, "is_floating": place.is_none(),
        "is_urgent": false, "focus_timestamp": null,
        "layout": {
            "pos_in_scrolling_layout": place,
            "tile_size": [f64::from(size.0) + 2.0 * border, f64::from(size.1) + 2.0 * border],
            "window_size": size,
            "tile_pos_in_workspace_view": tile,
            "window_offset_in_tile": [border, border],
        },
    })
}

fn workspace(id: u64, output: &str, active: bool, focused: bool) -> Value {
    json!({
        "id": id, "idx": 1, "name": null, "output": output, "is_urgent": false,
        "is_active": active, "is_focused": focused, "active_window_id": null,
    })
}

fn desktop(windows: Vec<Value>) -> Desktop {
    let output = |name: &str, x: f64, y: f64, scale| Output {
        name: name.into(),
        frame: Rect {
            x,
            y,
            width: 1920.0,
            height: 1080.0,
        },
        scale,
    };
    let mut desktop = Desktop {
        outputs: vec![
            output("DP-1", 0.0, 0.0, 1.0),
            output("DP-2", 1920.0, 200.0, 1.5),
        ],
        ..Desktop::default()
    };
    let workspaces = [
        workspace(1, "DP-1", true, true),
        workspace(2, "DP-1", false, false),
        workspace(3, "DP-2", true, false),
    ];
    desktop.apply(json!({"WorkspacesChanged": {"workspaces": workspaces}}));
    desktop.apply(json!({"WindowsChanged": {"windows": windows}}));
    desktop
}

impl Desktop {
    /// `DP-1` with workspace 1 and, to its right, `DP-2` with workspace 2,
    /// each 1000 by 1000.
    pub(crate) fn load_two_outputs(&mut self, windows: Vec<Value>) {
        self.outputs = [("DP-1", 0.0), ("DP-2", 1000.0)]
            .map(|(name, x)| Output {
                name: name.into(),
                frame: Rect {
                    x,
                    y: 0.0,
                    width: 1000.0,
                    height: 1000.0,
                },
                scale: 1.0,
            })
            .into();
        let workspaces = [
            workspace(1, "DP-1", true, true),
            workspace(2, "DP-2", true, false),
        ];
        self.apply(json!({"WorkspacesChanged": {"workspaces": workspaces}}));
        self.apply(json!({"WindowsChanged": {"windows": windows}}));
    }
}

fn focus(desktop: &mut Desktop, id: u64, workspace: u64) {
    desktop.apply(json!({"WindowFocusChanged": {"id": id}}));
    desktop.apply(json!({"WorkspaceActiveWindowChanged":
        {"workspace_id": workspace, "active_window_id": id}}));
}

fn ids(windows: &[DesktopWindow]) -> Vec<u64> {
    windows.iter().map(|window| window.id).collect()
}

/// niri's own arithmetic for a 40 px bar, struts of 10 and gaps of 16: the
/// first tile starts at (26, 66), and the IPC position holds all of it.
#[test]
fn tiles_land_at_their_output_plus_position_plus_border() {
    let (bar, strut, gap, border) = (40.0, 10.0, 16.0, 4.0);
    let tile = (strut + gap, bar + strut + gap);
    let desktop = desktop(vec![
        window(1, 1, Some((1, 1)), Some(tile), (800, 600), border),
        window(2, 3, Some((1, 1)), Some(tile), (800, 600), border),
    ]);
    let frames: Vec<_> = desktop.windows().iter().map(|w| w.frame).collect();
    let on = |x, y| Rect {
        x,
        y,
        width: 800.0,
        height: 600.0,
    };
    assert_eq!(frames, [on(30.0, 70.0), on(1950.0, 270.0)]);
}

#[test]
fn scrolled_out_windows_and_hidden_workspaces_are_left_out() {
    let mut desktop = desktop(vec![
        window(1, 1, Some((1, 1)), Some((-700.0, 0.0)), (800, 600), 0.0),
        window(2, 1, Some((9, 1)), None, (800, 600), 0.0),
        window(3, 2, Some((1, 1)), Some((0.0, 0.0)), (800, 600), 0.0),
    ]);
    assert_eq!(ids(&desktop.windows()), [1]);
    desktop.apply(json!({"WorkspaceActivated": {"id": 2, "focused": true}}));
    assert_eq!(ids(&desktop.windows()), [3]);
    desktop.apply(json!({"OverviewOpenedOrClosed": {"is_open": true}}));
    assert!(desktop.windows().is_empty());
}

#[test]
fn floating_windows_stack_by_focus_above_tiles() {
    let mut desktop = desktop(vec![
        window(1, 1, Some((1, 1)), Some((0.0, 0.0)), (900, 900), 0.0),
        window(2, 1, None, Some((100.0, 100.0)), (400, 400), 0.0),
        window(3, 1, None, Some((200.0, 200.0)), (400, 400), 0.0),
    ]);
    focus(&mut desktop, 3, 1);
    focus(&mut desktop, 2, 1);
    focus(&mut desktop, 1, 1);
    assert_eq!(ids(&desktop.windows()), [2, 3, 1]);
    assert_eq!(desktop.window_at(250.0, 250.0).map(|w| w.id), Some(2));
    assert_eq!(desktop.window_at(550.0, 550.0).map(|w| w.id), Some(3));
    assert_eq!(desktop.window_at(50.0, 50.0).map(|w| w.id), Some(1));
    assert_eq!(desktop.window_at(1500.0, 50.0), None);
    assert_eq!(desktop.focused_window().map(|w| w.id), Some(1));
}

/// The outputs share an edge at x = 1920 and overlap from y = 200 to 1080.
#[test]
fn columns_past_an_edge_never_reach_the_neighbouring_output() {
    let column = |id, workspace, index, x| {
        let place = Some((index, 1));
        window(id, workspace, place, Some((x, 300.0)), (900, 500), 0.0)
    };
    let mut desktop = desktop(vec![
        column(1, 1, 1, 1500.0),
        column(2, 3, 1, -600.0),
        // Only its border is still in view.
        window(3, 1, Some((2, 1)), Some((1916.0, 0.0)), (900, 500), 4.0),
        column(4, 2, 1, 0.0),
    ]);
    let frames: Vec<_> = desktop.windows().iter().map(|w| (w.id, w.frame)).collect();
    let part = |x, y, width| Rect {
        x,
        y,
        width,
        height: 500.0,
    };
    assert_eq!(
        frames,
        [
            (1, part(1500.0, 300.0, 420.0)),
            (2, part(1920.0, 500.0, 300.0))
        ]
    );
    let at = |x| desktop.window_at(x, 600.0).map(|w| w.id);
    assert_eq!(
        [at(1919.0), at(1920.0), at(2219.0), at(2220.0)],
        [Some(1), Some(2), Some(2), None]
    );
    focus(&mut desktop, 1, 1);
    let focused = desktop.focused_window().map(|w| w.frame);
    assert_eq!(focused, Some(part(1500.0, 300.0, 420.0)));
    focus(&mut desktop, 3, 1);
    assert_eq!(desktop.focused_window(), None);
}

#[test]
fn only_the_front_tab_of_a_column_shows() {
    let tab = |id, row| window(id, 1, Some((1, row)), Some((0.0, 30.0)), (900, 900), 0.0);
    let below = window(4, 1, Some((2, 1)), Some((900.0, 30.0)), (900, 400), 0.0);
    let stacked = window(5, 1, Some((2, 2)), Some((900.0, 446.0)), (900, 400), 0.0);
    let mut desktop = desktop(vec![tab(1, 1), tab(2, 2), tab(3, 3), below, stacked]);
    focus(&mut desktop, 2, 1);
    focus(&mut desktop, 5, 1);
    let mut shown = ids(&desktop.windows());
    shown.sort_unstable();
    assert_eq!(shown, [2, 4, 5]);
}

#[test]
fn a_focused_fullscreen_window_hides_floating_ones() {
    let mut desktop = desktop(vec![
        window(1, 1, Some((1, 1)), Some((0.0, 0.0)), (1920, 1080), 0.0),
        window(2, 1, None, Some((100.0, 100.0)), (400, 400), 0.0),
    ]);
    focus(&mut desktop, 1, 1);
    assert_eq!(ids(&desktop.windows()), [1]);
    focus(&mut desktop, 2, 1);
    assert_eq!(ids(&desktop.windows()), [2, 1]);
}

#[test]
fn unknown_and_malformed_events_change_nothing() {
    let mut desktop = desktop(vec![window(
        1,
        1,
        Some((1, 1)),
        Some((0.0, 0.0)),
        (900, 900),
        0.0,
    )]);
    for event in [
        json!({"SomethingNew": {"id": 1}}),
        json!({"WindowsChanged": {"windows": "none"}}),
        json!({"WindowOpenedOrChanged": {}}),
        json!("Text"),
    ] {
        assert_eq!(desktop.apply(event), Change::Nothing);
    }
    assert_eq!(ids(&desktop.windows()), [1]);
}

pub(crate) const OUTPUTS: &str = r#"{"Ok":{"Outputs":{"DP-1":{"name":"DP-1","make":"m","model":"m","serial":null,"physical_size":null,"modes":[],"current_mode":0,"vrr_supported":false,"vrr_enabled":false,"logical":{"x":0,"y":0,"width":1000,"height":1000,"scale":1.0,"transform":"Normal"}},"DP-9":{"name":"DP-9","logical":null}}}}"#;

/// Answers `Outputs`, then streams `events`, on a socket of its own.
pub(crate) fn fake_niri(events: Vec<Value>) -> (tempfile::TempDir, PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("niri.sock");
    let listener = UnixListener::bind(&path).unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let mut stream = BufReader::new(stream);
            let mut request = String::new();
            stream.read_line(&mut request).unwrap();
            let mut answer = |line: String| {
                let _ = stream.get_mut().write_all(format!("{line}\n").as_bytes());
            };
            if request.trim() != "\"EventStream\"" {
                answer(OUTPUTS.into());
                continue;
            }
            answer(r#"{"Ok":"Handled"}"#.into());
            answer(
                json!({"WorkspacesChanged": {"workspaces": [workspace(1, "DP-1", true, true)]}})
                    .to_string(),
            );
            for event in &events {
                if event == "hang up" {
                    return;
                }
                if event == "wait" {
                    std::thread::sleep(Duration::from_millis(500));
                    continue;
                }
                answer(event.to_string());
            }
            // Holds the stream open until the follower hangs up.
            let _ = stream.read_line(&mut String::new());
        }
    });
    (directory, path)
}

#[test]
fn a_follower_starts_with_the_whole_state() {
    let layouts = json!({"KeyboardLayoutsChanged":
        {"keyboard_layouts": {"names": ["English (US)"], "current_idx": 0}}});
    let first = window(1, 1, Some((1, 1)), Some((0.0, 0.0)), (500, 500), 0.0);
    let second = window(2, 1, None, Some((10.0, 10.0)), (100, 100), 0.0);
    let (_directory, socket) = fake_niri(vec![
        json!({"WindowsChanged": {"windows": [first]}}),
        layouts,
        json!({"ConfigLoaded": {"failed": false}}),
        json!({"WindowOpenedOrChanged": {"window": second}}),
        json!({"ConfigLoaded": {"failed": true}}),
    ]);
    let mut follower = Follower::connect(&socket, Deadline::after(REPLY_TIMEOUT)).unwrap();
    assert_eq!(follower.desktop().outputs().len(), 1);
    assert_eq!(ids(&follower.desktop().windows()), [1]);
    assert_eq!(follower.desktop().layouts().names, ["English (US)"]);
    assert!(follower.config_is_current());
    assert_eq!(follower.next().unwrap(), Change::Windows);
    assert_eq!(ids(&follower.desktop().windows()), [2, 1]);
    assert_eq!(follower.next().unwrap(), Change::Config);
}
