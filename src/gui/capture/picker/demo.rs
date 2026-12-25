//! The picker on its own: still scenes for `--snap`, and a live run over a
//! desktop described on the command line, which prints the choice.

use anyhow::{Context, Result, anyhow, bail};
use rune::{App, AppSpec, Cx, El, el};

use super::state::{Key, Session};
use super::{Choice, Output, PickRequest, Picker, Window, view};
use crate::capture::model::Rect;
use crate::capture::protocol::TargetKind;
use crate::gui::controls::Paint;

const STILL: (f32, f32) = (1280.0, 720.0);

/// `--pick KIND FILE` opens the picker for the outputs and windows in a JSON
/// file and prints the choice; otherwise Rune's own flags apply.
pub fn run(args: &[String]) -> Result<()> {
    match args {
        [flag, kind, file] if flag == "--pick" => live(kind, file),
        _ => App::new(spec()).try_run().map_err(|error| anyhow!(error)),
    }
}

fn spec() -> AppSpec<Still> {
    AppSpec {
        title: "Dictator picker".into(),
        size: STILL,
        min_size: None,
        init: || still(TargetKind::Region, desktop(), |_| {}),
        view: view_still,
        scenes: SCENES,
        fonts: rune_theme_opencode::FONTS,
        families: rune_theme_opencode::FAMILIES,
        setup: None,
        poll: None,
        on_key: None,
    }
}

fn load(kind: &str, file: &str) -> Result<PickRequest> {
    let kind: TargetKind = serde_json::from_value(kind.into()).context("KIND")?;
    read_request(kind, &std::fs::read_to_string(file).context("FILE")?)
}

fn live(kind: &str, file: &str) -> Result<()> {
    let request = load(kind, file)?;
    rune::set_app_id("org.dictator.Picker");
    let app = App::new(spec()).windowless();
    let handle = app.handle();
    let picker = Picker::install(&handle);
    let waiting = std::thread::spawn(move || {
        // A pick per line on stdin, so a second one can be timed warm. A line
        // `KIND FILE` picks that instead.
        for line in std::io::stdin().lines() {
            let Ok(line) = line else { break };
            if line == "cancel" {
                picker.cancel();
                continue;
            }
            let other = line.split_once(' ').map(|(kind, file)| load(kind, file));
            let request = match other {
                Some(Ok(request)) => request,
                Some(Err(error)) => {
                    println!("failed {error:#}");
                    continue;
                }
                None => request.clone(),
            };
            let picker = picker.clone();
            std::thread::spawn(move || {
                let began = std::time::Instant::now();
                match picker.pick(request, || {}).blocking_recv() {
                    Ok(Choice::Target(target)) => match serde_json::to_string(&target) {
                        Ok(json) => println!("target {json}"),
                        Err(error) => println!("failed {error}"),
                    },
                    Ok(Choice::Cancelled) => println!("cancelled"),
                    Ok(Choice::Failed(why)) => println!("failed {why}"),
                    Err(_) => println!("dropped"),
                }
                eprintln!("answered after {:?}", began.elapsed());
            });
        }
        handle.quit();
    });
    app.try_run().map_err(|error| anyhow!(error))?;
    waiting.join().map_err(|_| anyhow!("the input thread died"))
}

/// `{"focused_output":…,"outputs":[{"name","frame":[x,y,w,h],"scale"}],
/// "windows":[{"id","app","title","frame","floating","focused"}]}`
fn read_request(kind: TargetKind, json: &str) -> Result<PickRequest> {
    let value: serde_json::Value = serde_json::from_str(json)?;
    let list = |key: &str| value[key].as_array().cloned().unwrap_or_default();
    let words = |value: &serde_json::Value| value.as_str().unwrap_or_default().to_owned();
    let mut outputs = Vec::new();
    for output in list("outputs") {
        outputs.push(Output {
            name: words(&output["name"]),
            frame: read_rect(&output["frame"]).context("an output needs a frame")?,
            scale: output["scale"].as_f64().unwrap_or(1.0),
        });
    }
    if outputs.is_empty() {
        bail!("no outputs");
    }
    let windows = list("windows")
        .iter()
        .map(|window| Window {
            id: window["id"].as_u64().unwrap_or_default(),
            app: words(&window["app"]),
            title: words(&window["title"]),
            frame: read_rect(&window["frame"]),
            floating: window["floating"].as_bool().unwrap_or(false),
            focused: window["focused"].as_bool().unwrap_or(false),
        })
        .collect();
    Ok(PickRequest {
        kind,
        outputs,
        windows,
        focused_output: value["focused_output"].as_str().map(str::to_owned),
    })
}

fn read_rect(value: &serde_json::Value) -> Option<Rect> {
    let side = |index: usize| value.get(index)?.as_f64();
    Some(rect(side(0)?, side(1)?, side(2)?, side(3)?))
}

fn rect(x: f64, y: f64, width: f64, height: f64) -> Rect {
    Rect {
        x,
        y,
        width,
        height,
    }
}

/// A picker as set, over drawn windows, with its outputs where niri has them.
struct Still {
    session: Session,
    request: PickRequest,
}

fn still(kind: TargetKind, desktop: PickRequest, act: fn(&mut Session)) -> Still {
    let request = PickRequest { kind, ..desktop };
    let mut session = Session::new(
        kind,
        request.outputs.iter().map(|o| (o.clone(), None)).collect(),
        request.windows.clone(),
        request.focused_output.as_deref(),
    );
    act(&mut session);
    Still { session, request }
}

fn view_still(still: &Still, cx: &mut Cx<Still>) -> El {
    let p = Paint::new(cx.system_dark(), cx.env().scale);
    let (w, h) = cx.window_size();
    let outputs = &still.request.outputs;
    let least = |of: fn(&Rect) -> f64| outputs.iter().map(|o| of(&o.frame)).fold(0.0, f64::min);
    let most = |of: fn(&Rect) -> f64| outputs.iter().map(|o| of(&o.frame)).fold(0.0, f64::max);
    let (left, top) = (least(|r| r.x), least(|r| r.y));
    let (right, bottom) = (most(|r| r.x + r.width), most(|r| r.y + r.height));
    let fit = (w / (right - left) as f32)
        .min(h / (bottom - top) as f32)
        .min(1.0);
    let panes = outputs.iter().enumerate().map(|(screen, output)| {
        let frame = output.frame;
        let size = [frame.width as f32, frame.height as f32];
        el().key(output.name.as_str())
            .absolute((frame.x - left) as f32, (frame.y - top) as f32)
            .size(size[0], size[1])
            .clip_soft(0.0)
            .fill(p.k.c.layer_03)
            .children(
                still
                    .request
                    .windows
                    .iter()
                    .filter_map(|window| drawn_window(p, window.frame?, frame)),
            )
            .child(view::draw(
                p,
                &still.session.scene(screen),
                &still.session.screens[screen].grid,
                size,
            ))
    });
    el().size(w, h).fill(p.k.c.black).child(
        el().absolute(0.0, 0.0)
            .size((right - left) as f32, (bottom - top) as f32)
            .origin(0.0, 0.0)
            .scale(fit)
            .children(panes),
    )
}

fn drawn_window(p: Paint, window: Rect, output: Rect) -> Option<El> {
    let (w, h) = (window.width as f32, window.height as f32);
    let line = |y: f32, share: f32| {
        el().absolute(20.0, y)
            .size((w - 40.0).max(0.0) * share, 10.0)
            .radius(5.0)
            .fill(p.k.c.layer_02)
    };
    Some(
        el().absolute((window.x - output.x) as f32, (window.y - output.y) as f32)
            .size(w, h)
            .fill(p.k.c.bg_base)
            .border(p.hair, p.k.c.border_base)
            .child(line(24.0, 0.6))
            .child(line(46.0, 0.4))
            .child(line(68.0, 0.5)),
    )
}

fn window(id: u64, app: &str, title: &str, frame: Option<Rect>) -> Window {
    Window {
        id,
        app: app.into(),
        title: title.into(),
        frame,
        floating: false,
        focused: false,
    }
}

fn desktop() -> PickRequest {
    PickRequest {
        outputs: vec![Output {
            name: "DP-1".into(),
            frame: rect(0.0, 0.0, 1280.0, 720.0),
            scale: 1.0,
        }],
        windows: vec![
            Window {
                focused: true,
                ..window(
                    1,
                    "firefox",
                    "Layer shell protocol",
                    Some(rect(16.0, 16.0, 616.0, 688.0)),
                )
            },
            window(
                2,
                "ghostty",
                "cargo test",
                Some(rect(648.0, 16.0, 616.0, 688.0)),
            ),
        ],
        focused_output: Some("DP-1".into()),
        ..PickRequest::default()
    }
}

/// Above and left of the origin, at three scales.
fn desk_of_three() -> PickRequest {
    let output = |name: &str, frame, scale| Output {
        name: name.into(),
        frame,
        scale,
    };
    PickRequest {
        outputs: vec![
            output("DP-1", rect(0.0, 0.0, 1280.0, 720.0), 2.0),
            output("DP-4", rect(-160.0, -900.0, 1600.0, 900.0), 1.0),
            output("HDMI-A-1", rect(-1024.0, 0.0, 1024.0, 640.0), 1.25),
        ],
        windows: vec![
            window(1, "firefox", "", Some(rect(-100.0, -860.0, 800.0, 820.0))),
            window(
                2,
                "ghostty",
                "htop",
                Some(rect(-1000.0, 24.0, 480.0, 590.0)),
            ),
            window(3, "zed", "view.rs", Some(rect(24.0, 24.0, 900.0, 670.0))),
        ],
        focused_output: Some("DP-1".into()),
        ..PickRequest::default()
    }
}

fn drag(session: &mut Session, screen: usize, from: [f64; 2], to: [f64; 2]) {
    session.moved(screen, from);
    session.pressed(screen, from);
    session.moved(screen, to);
}

type Scene = (&'static str, fn(&mut Still));

const SCENES: &[Scene] = &[
    ("idle", |s| {
        *s = still(TargetKind::Region, desktop(), |p| {
            p.moved(0, [640.0, 300.0])
        });
    }),
    ("dragging", |s| {
        *s = still(TargetKind::Region, desktop(), |p| {
            drag(p, 0, [240.0, 140.0], [860.0, 480.0]);
        });
    }),
    ("edge", |s| {
        *s = still(TargetKind::Region, desktop(), |p| {
            drag(p, 0, [1180.0, 640.0], [1290.0, 730.0]);
        });
    }),
    ("adjusting", |s| {
        *s = still(TargetKind::Region, desktop(), |p| {
            drag(p, 0, [240.0, 140.0], [860.0, 480.0]);
            p.released(0, [860.0, 480.0], true);
        });
    }),
    ("window", |s| {
        *s = still(TargetKind::Region, desktop(), |p| {
            p.moved(0, [300.0, 460.0])
        });
    }),
    ("window-mode", |s| {
        *s = still(TargetKind::Window, desktop(), |p| {
            p.moved(0, [900.0, 460.0])
        });
    }),
    ("window-unknown", |s| {
        let mut desktop = desktop();
        desktop.windows[0].frame = None;
        *s = still(TargetKind::Region, desktop, |p| {
            p.moved(0, [300.0, 460.0]);
            p.key(Key::FocusedWindow);
        });
    }),
    ("monitors", |s| {
        *s = still(TargetKind::Monitor, desk_of_three(), |p| {
            p.moved(1, [500.0, 300.0]);
        });
    }),
    ("monitors-dragging", |s| {
        *s = still(TargetKind::Region, desk_of_three(), |p| {
            drag(p, 2, [700.0, 420.0], [300.0, 180.0]);
        });
    }),
    ("monitors-window", |s| {
        *s = still(TargetKind::Region, desk_of_three(), |p| {
            p.moved(1, [300.0, 300.0])
        });
    }),
];
