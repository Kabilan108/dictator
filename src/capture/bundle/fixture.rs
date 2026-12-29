//! A synthetic capture: someone reviews a settings page, with ink, clicks,
//! keys and a window change drawn into the "movie" as the overlay would.

use std::collections::BTreeMap;
use std::fs::DirBuilder;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, PoisonError};

use anyhow::{Result, ensure};
use tokio_util::sync::CancellationToken;

use super::canvas::{Canvas, Color};
use super::mock::{Provider, Reply};
use super::pipeline::save;
use super::source::{Movie, MovieInfo};
use super::store::{Bundle, Library, write_private};
use super::{Built, Request, Tools, build};
use crate::capture::model::{
    Annotation, Autocrop, Button, Event, Frame, InkColor, Keyframe, KeyframeReason, Mark, Rect,
    Session, Shape, Stroke, StrokePoint, Target, TargetMode, TimedText, Tool, Transcript,
    WindowEntry, WindowSnapshot,
};

/// Everything is laid out on this grid and drawn at the size asked for.
const GRID: (u32, u32) = (1_600, 900);
/// Frames are small so tests are quick; set this to see them as recorded.
const FULL_SIZE: &str = "DICTATOR_CAPTURE_FIXTURE";

pub fn size() -> (u32, u32) {
    if std::env::var_os(FULL_SIZE).is_some() {
        GRID
    } else {
        (GRID.0 / 2, GRID.1 / 2)
    }
}

const DURATION_MS: u64 = 12_000;
const CREATED_AT_MS: u64 = 1_792_933_491_953;

const WORDS: [(u64, u64, &str); 27] = [
    (400, 700, "Okay,"),
    (750, 1_000, "settings"),
    (1_050, 1_400, "page."),
    (2_200, 2_400, "The"),
    (2_500, 2_700, "save"),
    (2_750, 3_000, "button"),
    (3_020, 3_100, "is"),
    (3_110, 3_250, "tiny,"),
    (3_300, 3_450, "move"),
    (3_460, 3_600, "it"),
    (3_610, 3_800, "up"),
    (3_810, 4_100, "here."),
    (5_600, 5_800, "Then"),
    (5_810, 6_100, "billing"),
    (6_120, 6_500, "opens."),
    (7_300, 7_500, "Search"),
    (7_520, 7_700, "for"),
    (7_710, 8_100, "refund."),
    (8_800, 9_000, "This"),
    (9_010, 9_200, "row"),
    (9_210, 9_350, "has"),
    (9_360, 9_500, "the"),
    (9_510, 9_700, "wrong"),
    (9_710, 10_000, "total."),
    (10_600, 10_900, "Dana"),
    (10_910, 11_200, "said"),
    (11_210, 11_600, "so."),
];

const INK: Color = [24, 26, 31, 255];
const MUTED: Color = [120, 126, 138, 255];
const PANEL: Color = [255, 255, 255, 255];
const LINE: Color = [226, 229, 235, 255];
const ACCENT: Color = [38, 98, 217, 255];

fn stroke(tool: Tool, color: InkColor, t0: u64, t1: u64, points: &[[f32; 2]]) -> Stroke {
    let steps = (points.len() - 1).max(1) as u64;
    Stroke {
        t0,
        t1,
        tool,
        color,
        pin: (tool == Tool::Pin).then_some(1),
        points: points
            .iter()
            .enumerate()
            .map(|(i, &[x, y])| StrokePoint {
                t: t0 + (t1 - t0) * i as u64 / steps,
                x,
                y,
            })
            .collect(),
    }
}

pub fn session() -> Session {
    let circle: Vec<[f32; 2]> = (0..=40)
        .map(|i| {
            let angle = i as f32 / 40.0 * std::f32::consts::TAU;
            [0.86 + 0.055 * angle.cos(), 0.875 + 0.05 * angle.sin()]
        })
        .collect();
    let window = |id, app: &str, title: &str, x, width, focused| WindowEntry {
        id,
        app: app.into(),
        title: title.into(),
        frame: Rect {
            x,
            y: 0.0,
            width,
            height: 1.0,
        },
        floating: false,
        focused,
    };
    Session {
        created_at_ms: CREATED_AT_MS,
        duration_ms: DURATION_MS,
        title: "Settings review".into(),
        target: Target {
            mode: TargetMode::Display,
            output: "DP-1".into(),
            frame: Rect {
                x: 0.0,
                y: 0.0,
                width: 1_600.0,
                height: 900.0,
            },
            scale: 1.0,
            ..Target::default()
        },
        strokes: vec![
            stroke(Tool::Pen, InkColor::Red, 2_700, 3_100, &circle),
            stroke(
                Tool::Arrow,
                InkColor::Blue,
                3_300,
                3_700,
                &[[0.80, 0.80], [0.84, 0.17]],
            ),
            stroke(Tool::Pin, InkColor::Green, 9_100, 9_100, &[[0.89, 0.47]]),
        ],
        events: vec![
            Event::Click {
                t: 6_000,
                x: 0.08,
                y: 0.41,
                button: Button::Left,
            },
            Event::Keys {
                t: 7_400,
                t1: 7_400,
                text: "Ctrl+K".into(),
            },
            Event::Keys {
                t: 7_700,
                t1: 8_100,
                text: "refund".into(),
            },
            Event::AppChange {
                t: 10_500,
                app: "Slack".into(),
                title: Some("Dana (DM)".into()),
            },
        ],
        cursor: Vec::new(),
        windows: vec![
            WindowSnapshot {
                t: 0,
                windows: vec![window(1, "Firefox", "Settings", 0.0, 1.0, true)],
            },
            WindowSnapshot {
                t: 10_500,
                windows: vec![
                    window(2, "Slack", "Dana (DM)", 0.6, 0.4, true),
                    window(1, "Firefox", "Settings", 0.0, 1.0, false),
                ],
            },
        ],
        pauses: Vec::new(),
    }
}

/// The same recording analysed by hand, so that tests of what is written
/// about it don't move when the analysis is tuned.
fn analysed() -> Annotation {
    let session = session();
    let words: Vec<TimedText> = WORDS
        .iter()
        .map(|&(t0, t1, text)| TimedText {
            t0,
            t1,
            text: text.into(),
        })
        .collect();
    let mark = |stroke: usize, frame: usize, shape, box_norm, text: &str| Mark {
        id: format!("m{}", stroke + 1),
        strokes: vec![stroke],
        t0: session.strokes[stroke].t0,
        t1: session.strokes[stroke].t1,
        box_norm,
        tool: session.strokes[stroke].tool,
        shape,
        color: session.strokes[stroke].color,
        from: None,
        to: None,
        pin: session.strokes[stroke].pin,
        description: text.into(),
        frame: Some(format!("frames/frame-{frame:02}.png")),
    };
    let circle = "circled region x 0.81–0.92, y 0.83–0.93 in red";
    let arrow = "drew an arrow from x 0.80, y 0.80 pointing to x 0.84, y 0.17 in blue";
    let pin = "pin 1 at x 0.89, y 0.47 in green";
    let mut marks = vec![
        mark(0, 1, Shape::Circle, [0.81, 0.83, 0.92, 0.93], circle),
        mark(1, 1, Shape::Arrow, [0.80, 0.17, 0.84, 0.80], arrow),
        mark(2, 4, Shape::Pin, [0.89, 0.47, 0.89, 0.47], pin),
    ];
    marks[1].from = Some([0.80, 0.80]);
    marks[1].to = Some([0.84, 0.17]);

    let starts = [0, 5_200, 7_000, 8_600, 10_200, u64::MAX];
    let keyframe = |n: usize, t, reason, event: &str| Keyframe {
        index: n,
        t,
        reason,
        file: format!("frames/frame-{n:02}.png"),
        event: event.into(),
        action_t: None,
        said: Some(super::text::join_words(
            words
                .iter()
                .filter(|word| (starts[n - 1]..starts[n]).contains(&word.t0)),
        )),
        mark_id: None,
        crop: None,
    };
    let mut keyframes = vec![
        keyframe(1, 3_700, KeyframeReason::Mark, "marked"),
        keyframe(2, 6_300, KeyframeReason::Click, "clicked"),
        keyframe(3, 8_200, KeyframeReason::SceneChange, "scene changed"),
        keyframe(4, 9_300, KeyframeReason::Mark, "marked"),
        keyframe(5, 11_000, KeyframeReason::SceneChange, "scene changed"),
    ];
    keyframes[0].mark_id = Some("m1".into());
    keyframes[3].mark_id = Some("m3".into());
    keyframes[3].crop = Some([0.2, 0.2, 0.98, 0.8]);
    Annotation {
        id: String::new(),
        created_at_ms: session.created_at_ms,
        duration_ms: session.duration_ms,
        title: session.title,
        target: session.target,
        transcript: Transcript {
            source: "mock".into(),
            text: super::text::join_words(&words),
            segments: super::transcript::segments_from_words(&words),
            words,
            ..Transcript::default()
        },
        strokes: session.strokes,
        marks,
        events: session.events,
        keyframes,
        contact_sheet: String::new(),
        video: Some("recording.mp4".into()),
        audio: None,
        windows: session.windows,
        cursor: session.cursor,
        autocrop: Some(Autocrop {
            label: "the activity in Firefox".into(),
        }),
    }
}

/// The movie. Every frame is drawn from its time alone.
pub struct Screen;

impl Movie for Screen {
    fn frames_at(&self, movie: &Path, times_ms: &[u64], max_edge: u32) -> Result<Vec<Frame>> {
        ensure!(movie.is_file(), "no movie at {}", movie.display());
        let (width, _) = size();
        let width = match max_edge {
            0 => width,
            edge => width.min(edge),
        };
        Ok(times_ms.iter().map(|&t| draw(t, width)).collect())
    }

    fn probe(&self, _: &Path) -> Result<MovieInfo> {
        Ok(MovieInfo {
            width: size().0,
            height: size().1,
            duration_ms: DURATION_MS,
        })
    }
}

/// A canvas drawn on in grid units.
#[derive(Clone)]
struct Ui {
    canvas: Canvas,
    k: f32,
}

impl Ui {
    fn rounded(&mut self, rect: [f32; 4], radius: f32, color: Color) {
        self.canvas
            .rounded(rect.map(|v| v * self.k), radius * self.k, color);
    }

    fn circle(&mut self, at: [f32; 2], radius: f32, color: Color) {
        self.canvas
            .circle(at.map(|v| v * self.k), radius * self.k, color);
    }

    fn text(&mut self, text: &str, at: [f32; 2], size: f32, color: Color) {
        self.canvas
            .text(text, at.map(|v| v * self.k), size * self.k, color);
    }

    fn label(&mut self, text: &str, x: f32, y: f32, size: f32, color: Color) {
        let width = super::canvas::text_width(text, size);
        self.text(text, [x + width / 2.0, y], size, color);
    }
}

/// The two pages at each width asked for: drawing one is most of a frame.
static PAGES: Mutex<BTreeMap<(u32, bool), Ui>> = Mutex::new(BTreeMap::new());

fn page_at(width: u32, billing: bool) -> Ui {
    let mut pages = PAGES.lock().unwrap_or_else(PoisonError::into_inner);
    pages
        .entry((width, billing))
        .or_insert_with(|| {
            if billing {
                page(width, "Billing", 4, true)
            } else {
                page(width, "Settings", 1, false)
            }
        })
        .clone()
}

fn page(width: u32, title: &str, active: usize, table: bool) -> Ui {
    let mut c = Ui {
        canvas: Canvas::solid(width, width * GRID.1 / GRID.0, [244, 245, 248, 255]),
        k: width as f32 / GRID.0 as f32,
    };
    c.rounded([0.0, 0.0, 260.0, 900.0], 0.0, [30, 33, 41, 255]);
    c.label("Acme Console", 28.0, 48.0, 24.0, PANEL);
    for (i, name) in ["Overview", "Settings", "Members", "API keys", "Billing"]
        .iter()
        .enumerate()
    {
        let y = 130.0 + i as f32 * 60.0;
        if i == active {
            c.rounded([14.0, y - 22.0, 232.0, 44.0], 8.0, [58, 64, 80, 255]);
        }
        c.label(name, 32.0, y, 18.0, [220, 223, 230, 255]);
    }
    c.label(title, 310.0, 70.0, 36.0, INK);
    c.rounded([310.0, 130.0, 1_240.0, 620.0], 12.0, LINE);
    c.rounded([311.5, 131.5, 1_237.0, 617.0], 11.0, PANEL);
    if table {
        for (i, row) in [
            ["Invoice", "Customer", "Status", "Total"],
            ["INV-2041", "Northwind", "Paid", "$1,240.00"],
            ["INV-2042", "Contoso", "Paid", "$310.00"],
            ["INV-2043", "Fabrikam", "Refunded", "$88.50"],
            ["INV-2044", "Initech", "Refunded", "-$640.00"],
            ["INV-2045", "Umbrella", "Open", "$2,075.25"],
        ]
        .iter()
        .enumerate()
        {
            let y = 180.0 + i as f32 * 62.0;
            for (j, cell) in row.iter().enumerate() {
                let color = if i == 0 { MUTED } else { INK };
                c.label(cell, 350.0 + j as f32 * 300.0, y, 18.0, color);
            }
            c.rounded([340.0, y + 30.0, 1_180.0, 1.5], 0.0, LINE);
        }
        return c;
    }
    for (i, (name, value)) in [
        ("Workspace name", "Acme Production"),
        ("Default region", "us-east-1"),
        ("Session timeout", "30 minutes"),
        ("Allowed origins", "https://app.acme.dev"),
        ("Webhook URL", "https://hooks.acme.dev/settings"),
    ]
    .iter()
    .enumerate()
    {
        let y = 190.0 + i as f32 * 108.0;
        c.label(name, 350.0, y, 17.0, MUTED);
        c.rounded([350.0, y + 20.0, 760.0, 46.0], 7.0, LINE);
        c.rounded([351.5, y + 21.5, 757.0, 43.0], 6.0, PANEL);
        c.label(value, 368.0, y + 43.0, 18.0, INK);
    }
    c.rounded([1_346.0, 776.0, 60.0, 26.0], 5.0, ACCENT);
    c.text("Save", [1_376.0, 789.0], 13.0, PANEL);
    c
}

fn draw(t: u64, width: u32) -> Frame {
    let mut c = page_at(width, t >= 6_100);
    if (7_400..8_600).contains(&t) {
        c.rounded([480.0, 210.0, 700.0, 240.0], 14.0, [22, 24, 30, 255]);
        let typed = "refund".len() as u64 * t.saturating_sub(7_700).min(400) / 400;
        c.label(
            &format!("> {}", &"refund"[..typed as usize]),
            512.0,
            250.0,
            26.0,
            PANEL,
        );
        for (i, hit) in ["INV-2043 Fabrikam", "INV-2044 Initech"].iter().enumerate() {
            c.label(hit, 512.0, 320.0 + i as f32 * 48.0, 20.0, LINE);
        }
    }
    if t >= 10_500 {
        c.rounded([960.0, 0.0, 640.0, 900.0], 0.0, [63, 14, 64, 255]);
        c.label("Slack | Dana", 1_000.0, 50.0, 26.0, PANEL);
        c.label("INV-2044 should be -$460", 1_000.0, 140.0, 22.0, PANEL);
    }
    if (6_000..6_400).contains(&t) {
        let grown = (t - 6_000) as f32 / 400.0;
        c.circle([128.0, 369.0], 14.0 + 22.0 * grown, [0, 136, 255, 110]);
    }
    for stroke in &session().strokes {
        ink(&mut c, stroke, t);
    }
    c.canvas.into_frame(t)
}

/// Ink as the overlay draws it: held 650 ms, then faded over 650 ms.
fn ink(c: &mut Ui, stroke: &Stroke, t: u64) {
    if t < stroke.t0 || t >= stroke.t1 + 1_300 {
        return;
    }
    let fade = 1.0 - (t.saturating_sub(stroke.t1 + 650)) as f32 / 650.0;
    let [r, g, b] = match stroke.color {
        InkColor::Red => [255, 59, 48],
        InkColor::Yellow => [255, 204, 0],
        InkColor::Green => [40, 180, 90],
        InkColor::Blue => [0, 122, 255],
        InkColor::White => [255, 255, 255],
    };
    let color = [r, g, b, (255.0 * fade.min(1.0)) as u8];
    let pixel = |p: &StrokePoint| [p.x * GRID.0 as f32, p.y * GRID.1 as f32];
    if stroke.tool == Tool::Pin {
        let at = pixel(&stroke.points[0]);
        c.circle(at, 17.0, color);
        c.text("1", at, 20.0, [255, 255, 255, color[3]]);
        return;
    }
    let mut line = |a: [f32; 2], b: [f32; 2]| {
        let steps = ((b[0] - a[0]).hypot(b[1] - a[1]) / 2.0).ceil().max(1.0);
        for i in 0..=steps as u32 {
            let k = i as f32 / steps;
            let at = [a[0] + (b[0] - a[0]) * k, a[1] + (b[1] - a[1]) * k];
            c.circle(at, 3.0, color);
        }
    };
    let drawn: Vec<[f32; 2]> = stroke
        .points
        .iter()
        .filter(|p| p.t <= t)
        .map(pixel)
        .collect();
    for pair in drawn.windows(2) {
        line(pair[0], pair[1]);
    }
    if let (Tool::Arrow, [a, b]) = (stroke.tool, drawn.as_slice()) {
        let angle = (b[1] - a[1]).atan2(b[0] - a[0]);
        for side in [2.6_f32, -2.6] {
            let (sin, cos) = (angle + side).sin_cos();
            line(*b, [b[0] + 26.0 * cos, b[1] + 26.0 * sin]);
        }
    }
}

fn verbose_reply() -> Reply {
    let words: Vec<serde_json::Value> = WORDS
        .iter()
        .map(|&(t0, t1, text)| {
            serde_json::json!({
                "word": text, "start": t0 as f64 / 1_000.0, "end": t1 as f64 / 1_000.0,
            })
        })
        .collect();
    let text: Vec<&str> = WORDS.iter().map(|word| word.2).collect();
    Reply::ok(&serde_json::json!({"text": text.join(" "), "words": words}).to_string())
}

/// Runs the whole pipeline over the synthetic recording.
pub fn build_in(library: &Library) -> Built {
    let sources = tempfile::tempdir().unwrap();
    let movie = sources.path().join("movie.mp4");
    let wav = sources.path().join("voice.wav");
    std::fs::write(&movie, b"synthetic").unwrap();
    std::fs::write(
        &wav,
        super::speech::tests::wav(DURATION_MS, &[(400, 11_600)]),
    )
    .unwrap();
    let provider = Provider::start(vec![verbose_reply()]);
    build(
        &Request {
            session: &session(),
            movie: &movie,
            narration: Some(&wav),
            dir: &library.create(CREATED_AT_MS).unwrap(),
        },
        &Tools {
            movie: &Screen,
            narrator: Ok(&provider.narrator()),
        },
        &CancellationToken::new(),
        &|_| {},
    )
    .unwrap()
}

/// A finished bundle, kept in memory so that nothing is left on disk.
struct Template {
    built: Built,
    files: Vec<(PathBuf, Vec<u8>)>,
}

static TEMPLATE: LazyLock<Template> = LazyLock::new(|| {
    let root = tempfile::tempdir().unwrap();
    let dir = Library::new(root.path().join("captures"))
        .create(CREATED_AT_MS)
        .unwrap();
    write_private(&dir.join("recording.mp4"), b"synthetic").unwrap();
    let mut annotation = analysed();
    annotation.id = dir.file_stem().unwrap().to_str().unwrap().to_owned();
    let cancel = CancellationToken::new();
    let built = save(annotation, dir, &Screen, &cancel, &|_, _| {}, Vec::new()).unwrap();
    let mut files = Vec::new();
    let mut folders = vec![built.dir.clone()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(folder).unwrap().flatten() {
            let path = entry.path();
            if path.is_dir() {
                folders.push(path);
            } else {
                let name = path.strip_prefix(&built.dir).unwrap().to_owned();
                files.push((name, std::fs::read(&path).unwrap()));
            }
        }
    }
    if let Some(kept) = std::env::var_os(FULL_SIZE) {
        write_files(&files, &Path::new(&kept).join("by-hand"));
    }
    Template { built, files }
});

pub fn annotation() -> Annotation {
    TEMPLATE.built.annotation.clone()
}

pub fn clipboard() -> &'static str {
    &TEMPLATE.built.clipboard
}

fn write_files(files: &[(PathBuf, Vec<u8>)], dir: &Path) {
    for (name, bytes) in files {
        let path = dir.join(name);
        DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path.parent().unwrap())
            .unwrap();
        write_private(&path, bytes).unwrap();
    }
}

/// A library holding a private copy of the synthetic capture.
pub fn library() -> (tempfile::TempDir, Library, PathBuf) {
    let root = tempfile::tempdir().unwrap();
    let captures = root.path().join("captures");
    let dir = captures.join(TEMPLATE.built.dir.file_name().unwrap());
    write_files(&TEMPLATE.files, &dir);
    (root, Library::new(captures), dir)
}

pub fn on_disk() -> (tempfile::TempDir, Bundle) {
    let (root, _, dir) = library();
    (root, Bundle::open(&dir).unwrap())
}
