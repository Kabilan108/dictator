// Ported from Hex `crates/capture/src/autocrop.rs`, revision cf8a0e942 (MIT; see `LICENSE`).
//! Auto-crop: work out from the windows, the ink, clicks and the cursor where each keyframe's
//! moment happened, and crop the keyframe to it.
//!
//! The algorithm in brief, per keyframe (the slice of the timeline halfway to its neighbours):
//!
//! 1. Collect the activity: ink, clicks, drags, scrolls, cursor dwell, and the regions that
//!    changed since the previous keyframe, each with a weight. Cursor samples far from every
//!    deliberate input are outliers.
//! 2. Attribute the weight to the frontmost window under each point (a floating window over a
//!    tiled one of its app, such as a dialog, counts for the tiled one).
//! 3. If one to `max_windows` windows hold `snap_threshold` of it, crop to them (plus any input
//!    outside, and the dialog). A window bigger than `big_window` of the area is not a useful
//!    crop, so the crop focuses on the activity inside it (input, where the cursor rested, what a
//!    click or scroll changed), with `context` of the window as margin. With no windows known,
//!    the activity box gets the same margin against the whole area. A panel-sized change of the
//!    keyframe's own far from the input and the resting cursor (`own_change`, below
//!    `big_window`: a panel that opened away from the pointer) joins the crop too.
//! 4. Grow to the minimum size, cap the zoom, keep it on screen.
//! 5. Neighbouring crops that overlap by `merge_iou` become one. Keyframes with no activity reuse
//!    the previous crop or take the focused window.
//! 6. Crops around activity move their edges into white space found in the frame (`Content`),
//!    reach across blank space to the nearest content, and trim wide blank margins.

use std::collections::HashMap;

use super::candidates::{CONTENT_CELL, Candidates, Screen};
use super::ink::Overlay;
use super::sketch::settled_events;
use crate::capture::model::{
    CursorSample, Event, Frame, Mark, Session, Stroke, Target, TargetMode, Tool, WindowSnapshot,
};

mod changes;
mod rect;

pub(super) use changes::change_regions;
pub use rect::{FULL, Rect};
use rect::{area, clip01, contains, fits, intersect, iou, union, union_opt};

/// Hex's tuned defaults, without the switches its playground needs. Lengths are logical units.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Settings {
    /// Share of the weighted activity the top one to `max_windows` windows must hold.
    snap_threshold: f32,
    max_windows: usize,
    /// Each extra window in a union must hold at least this share.
    min_share: f32,
    /// Windows covering more of the area than this aren't a crop; focus inside them instead.
    big_window: f32,
    /// Margin around the activity when focusing, as a fraction of the window (or area).
    context: f32,
    min_w: f32,
    min_h: f32,
    /// The crop covers at least `1 / max_zoom` of the area along its longer side.
    max_zoom: f32,
    w_stroke: f32,
    w_click: f32,
    w_scroll: f32,
    /// Per second of dwell.
    w_cursor: f32,
    w_change: f32,
    /// When there is deliberate input, the cursor and changes together weigh at most this much
    /// of it, so resting the cursor after drawing doesn't outvote the drawing.
    passive_cap: f32,
    /// Cursor samples count toward the crop's box only where the cursor rested this long (s).
    min_dwell: f32,
    /// Points this close outside a window count for it: underlines under a window's last
    /// line, circles around something at its edge.
    hit_slop: f32,
    /// Cursor samples farther than this (fraction of the area's diagonal) from every deliberate
    /// input are outliers.
    outlier: f32,
    merge_iou: f32,
    /// Crops covering more of the area than this aren't worth it: keep the full frame.
    full_above: f32,
    /// Move crop edges (around activity, not windows) into nearby empty space so they don't cut
    /// through text or UI: at most this far outward...
    snap_out: f32,
    /// ...or this fraction of the crop's size, if more: enough to finish a column of text.
    snap_out_frac: f32,
    /// ...or this far inward, dropping a sliver of context.
    snap_in: f32,
    /// Then blank margins wider than this are trimmed, down to the minimum size.
    trim: f32,
    /// Regions that changed on screen within this distance of a click, drag or scroll are
    /// part of the activity: the page it scrolled, the popover it opened.
    cause_reach: f32,
    /// A region that changed since the previous keyframe, covers at least this much of the
    /// area (but less than `big_window`) and lies more than `cause_reach` from the input and
    /// the resting cursor is part of that keyframe's activity: a panel that opened away from the
    /// pointer.
    own_change: f32,
    /// When more than half of a crop around activity is blank rows on one side of it (a prompt
    /// at the bottom of an empty terminal), grow that way to the nearest content within this
    /// distance, plus `content_extra` of it.
    content_reach: f32,
    content_extra: f32,
    /// Ink is in the pixels, so its width and arrowheads need room inside the crop.
    ink_margin: f32,
    /// A pin's disc sits beside its point, on whichever side has room.
    pin_margin: f32,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            snap_threshold: 0.8,
            max_windows: 2,
            min_share: 0.1,
            big_window: 0.6,
            context: 0.15,
            min_w: 480.0,
            min_h: 320.0,
            max_zoom: 4.0,
            w_stroke: 1.0,
            w_click: 0.6,
            w_scroll: 0.3,
            w_cursor: 0.15,
            w_change: 0.1,
            passive_cap: 0.5,
            min_dwell: 0.15,
            hit_slop: 24.0,
            outlier: 0.12,
            merge_iou: 0.6,
            full_above: 0.85,
            snap_out: 120.0,
            snap_out_frac: 0.6,
            snap_in: 60.0,
            trim: 24.0,
            cause_reach: 40.0,
            own_change: 0.1,
            content_reach: 360.0,
            content_extra: 160.0,
            ink_margin: 24.0,
            pin_margin: 44.0,
        }
    }
}

impl Settings {
    /// A window or a small region was already chosen as what matters. A region bigger than
    /// that is cropped, but far less tightly than a whole monitor.
    pub fn for_target(target: &Target) -> Option<Self> {
        match target.mode {
            TargetMode::Window => None,
            TargetMode::Region if target.frame.width * target.frame.height <= 1_280.0 * 800.0 => {
                None
            }
            TargetMode::Region => Some(Self {
                min_w: 960.0,
                min_h: 600.0,
                max_zoom: 2.0,
                full_above: 0.7,
                ..Self::default()
            }),
            TargetMode::Display => Some(Self::default()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind {
    Stroke,
    Click,
    Drag,
    Scroll,
    Cursor,
    Change,
}

impl Kind {
    /// Input someone made on purpose, as opposed to where the cursor rested or what changed.
    fn deliberate(self) -> bool {
        !matches!(self, Kind::Cursor | Kind::Change)
    }
}

/// `(x, y, t)`.
type PointAt = (f32, f32, u64);

#[derive(Clone, Debug)]
struct Item {
    kind: Kind,
    t0: u64,
    t1: u64,
    /// Where the item's weight goes.
    pts: Vec<PointAt>,
    /// What a crop showing the item has to hold.
    bounds: Rect,
    /// Seconds the cursor rested here.
    dwell: f32,
    /// Changed regions and ink belong to one keyframe.
    keyframe: Option<usize>,
}

#[derive(Clone, Debug)]
struct Win {
    id: u64,
    app: String,
    rect: Rect,
    floating: bool,
    focused: bool,
}

/// Everything the algorithm looks at, normalized to the captured area.
#[derive(Clone, Debug, Default)]
pub(super) struct Input {
    /// The area's size in logical units.
    screen: [f32; 2],
    duration: u64,
    keyframes: Vec<u64>,
    items: Vec<Item>,
    snapshots: Vec<(u64, Vec<Win>)>,
}

/// Which `CONTENT_CELL` cells of a frame have edges in them (text, borders, icons), as an
/// integral image.
#[derive(Clone, Debug, Default)]
struct Content {
    cols: usize,
    rows: usize,
    sum: Vec<u32>,
}

impl Content {
    /// Ink, ripples and key labels are not content.
    fn new(candidates: &Candidates, screen: &Screen, overlay: &Overlay) -> Self {
        let (cols, rows) = candidates.content;
        let mask = overlay.mask(&[screen.t], cols, rows);
        let mut sum = vec![0_u32; (cols + 1) * (rows + 1)];
        for r in 0..rows {
            let mut row_acc = 0_u32;
            for c in 0..cols {
                let cell = r * cols + c;
                let busy =
                    screen.is_busy(cell) && mask.as_ref().is_none_or(|mask| !mask.covered[cell]);
                row_acc += u32::from(busy);
                sum[(r + 1) * (cols + 1) + c + 1] = sum[r * (cols + 1) + c + 1] + row_acc;
            }
        }
        Self { cols, rows, sum }
    }

    /// Busy cells in columns `c0..c1` and rows `r0..r1`.
    fn count(&self, c0: usize, r0: usize, c1: usize, r1: usize) -> u32 {
        let (c1, r1) = (c1.min(self.cols), r1.min(self.rows));
        if c0 >= c1 || r0 >= r1 {
            return 0;
        }
        let at = |c: usize, r: usize| self.sum[r * (self.cols + 1) + c];
        at(c1, r1) + at(c0, r0) - at(c0, r1) - at(c1, r0)
    }
}

fn subsample<T: Clone>(v: &[T], max: usize) -> Vec<T> {
    if v.len() <= max || max < 2 {
        return v.to_vec();
    }
    (0..max)
        .map(|i| v[(i * (v.len() - 1) + (max - 1) / 2) / (max - 1)].clone())
        .collect()
}

/// The points a stroke's weight is spread over. An arrow is about what it points at, and a
/// rectangle about what is inside it, not whatever its corners touch.
fn weight_points(stroke: &Stroke) -> Vec<PointAt> {
    let pts: Vec<_> = stroke.points.iter().map(|p| (p.x, p.y, p.t)).collect();
    let (Some(&a), Some(&z)) = (pts.first(), pts.last()) else {
        return pts;
    };
    match stroke.tool {
        Tool::Pen | Tool::Pin => subsample(&pts, 48),
        Tool::Arrow => vec![a, z, z, z, z],
        Tool::Rectangle => [0.2, 0.5, 0.8]
            .iter()
            .flat_map(|v| {
                [0.2, 0.5, 0.8].map(|u| (a.0 + (z.0 - a.0) * u, a.1 + (z.1 - a.1) * v, z.2))
            })
            .collect(),
    }
}

fn corners(b: Rect, t: u64) -> Vec<PointAt> {
    vec![
        (b[0], b[1], t),
        (b[2], b[1], t),
        (b[0], b[3], t),
        (b[2], b[3], t),
        ((b[0] + b[2]) / 2.0, (b[1] + b[3]) / 2.0, t),
    ]
}

/// What an event weighs on a crop: its kind, when it ended and where it was.
fn activity(event: &Event) -> Option<(Kind, u64, Vec<PointAt>)> {
    match *event {
        Event::Click { t, x, y, .. } => Some((Kind::Click, t, vec![(x, y, t)])),
        Event::Drag {
            t,
            t1,
            x0,
            y0,
            x1,
            y1,
            ..
        } => Some((Kind::Drag, t1, vec![(x0, y0, t), (x1, y1, t1)])),
        Event::Scroll { t, x, y, .. } => Some((Kind::Scroll, t, vec![(x, y, t)])),
        Event::Keys { .. } | Event::AppChange { .. } => None,
    }
}

impl Input {
    /// `events` are the ones that count as activity.
    fn new(session: &Session, events: &[Event], keyframes: &[u64], settings: &Settings) -> Self {
        let screen = super::area_size(&session.target);
        let mut input = Self {
            screen,
            duration: session.duration_ms,
            keyframes: keyframes.to_vec(),
            snapshots: session.windows.iter().map(snapshot).collect(),
            ..Self::default()
        };
        // One item per stroke, first and in order: `pin_ink` relies on it.
        for stroke in &session.strokes {
            let b = bbox(stroke.points.iter().map(|p| (p.x, p.y))).unwrap_or_default();
            let margin = match stroke.tool {
                Tool::Pin => settings.pin_margin,
                Tool::Pen | Tool::Arrow | Tool::Rectangle => settings.ink_margin,
            };
            let (mx, my) = (margin / screen[0], margin / screen[1]);
            input.items.push(Item {
                kind: Kind::Stroke,
                t0: stroke.t0,
                t1: stroke.t1,
                pts: weight_points(stroke),
                bounds: clip01([b[0] - mx, b[1] - my, b[2] + mx, b[3] + my]),
                dwell: 0.0,
                keyframe: None,
            });
        }
        for event in events {
            if let Some((kind, t1, pts)) = activity(event) {
                input.push(kind, event.time(), t1, pts, 0.0, None);
            }
        }
        input.push_cursor(&session.cursor);
        input
    }

    fn push(
        &mut self,
        kind: Kind,
        t0: u64,
        t1: u64,
        pts: Vec<PointAt>,
        dwell: f32,
        keyframe: Option<usize>,
    ) {
        self.items.push(Item {
            kind,
            t0,
            t1,
            bounds: bbox(pts.iter().map(|p| (p.0, p.1))).unwrap_or_default(),
            pts,
            dwell,
            keyframe,
        });
    }

    fn push_cursor(&mut self, cursor: &[CursorSample]) {
        for (i, c) in cursor.iter().enumerate() {
            let next = cursor.get(i + 1).map_or(self.duration.max(c.t), |n| n.t);
            let dwell = next.saturating_sub(c.t).min(4_000) as f32 / 1_000.0;
            self.push(Kind::Cursor, c.t, next, vec![(c.x, c.y, c.t)], dwell, None);
        }
    }

    /// `changes[k]` are the regions keyframe `k` changed since the one before.
    fn push_changes(&mut self, changes: &[Vec<Rect>]) {
        for (k, regions) in changes.iter().enumerate() {
            let t = self.keyframes[k];
            for &b in regions {
                self.push(Kind::Change, t, t, corners(b, t), area(b).sqrt(), Some(k));
            }
        }
    }

    /// Gives the ink of every mark on a keyframe to that keyframe's crop alone, however long
    /// before it was drawn. `on[k]` are the marks keyframe `k` shows.
    fn pin_ink(&mut self, marks: &[Mark], on: &[Vec<usize>]) {
        for (k, shown) in on.iter().enumerate() {
            for &stroke in shown.iter().flat_map(|&m| &marks[m].strokes) {
                self.items[stroke].keyframe = Some(k);
            }
        }
    }

    /// Gives the click or drag that called for keyframe `k` to its crop alone: the keyframe comes
    /// a moment after it, so by time it may be nearer to the one before.
    fn pin_action(&mut self, k: usize, action: &Event) {
        let Some((kind, _, pts)) = activity(action) else {
            return;
        };
        for item in &mut self.items {
            if item.kind == kind && item.pts == pts {
                item.keyframe = Some(k);
            }
        }
    }

    /// The windows of the latest snapshot at or before `t`. None before the first snapshot: a
    /// later layout may not match the frame.
    fn windows_at(&self, t: u64) -> &[Win] {
        let taken = self.snapshots.partition_point(|(st, _)| *st <= t);
        taken
            .checked_sub(1)
            .map_or(&[], |i| &self.snapshots[i].1[..])
    }
}

/// The windows with any part inside the captured area.
fn snapshot(snapshot: &WindowSnapshot) -> (u64, Vec<Win>) {
    let windows = snapshot
        .windows
        .iter()
        .map(|w| {
            let f = w.frame;
            Win {
                id: w.id,
                app: w.app.clone(),
                rect: [f.x, f.y, f.x + f.width, f.y + f.height].map(|v| v as f32),
                floating: w.floating,
                focused: w.focused,
            }
        })
        .filter(|w| area(clip01(w.rect)) > 0.0)
        .collect();
    (snapshot.t, windows)
}

/// How a keyframe was cropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CropKind {
    /// One window (plus any ink outside it).
    Window,
    /// Two or more windows.
    Windows,
    /// Around the activity inside a window too big to crop to.
    Focus,
    /// Around the activity, with no window to snap to.
    Activity,
    /// No activity: the previous crop or the focused window.
    Fallback,
    /// Not worth cropping.
    Full,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Crop {
    /// `[x0, y0, x1, y1]`, fractions of the captured area.
    pub rect: Rect,
    pub kind: CropKind,
    /// Why, for people (no window titles).
    pub reason: String,
    /// The apps the crop is about.
    pub apps: Vec<String>,
    /// The activity itself: deliberate input, where the cursor rested, what a click changed, and
    /// the dialog it was in.
    need: Option<Rect>,
    /// The window a Focus crop sits in: its edges may grow up to here to finish lines of text.
    within: Option<Rect>,
}

fn weight(item: &Item, s: &Settings) -> f32 {
    match item.kind {
        Kind::Stroke => s.w_stroke,
        Kind::Click | Kind::Drag => s.w_click,
        Kind::Scroll => s.w_scroll,
        Kind::Cursor => s.w_cursor * item.dwell,
        Kind::Change => s.w_change * (item.dwell * 3.0).clamp(0.2, 1.0),
    }
}

#[derive(Clone, Copy)]
struct Pt {
    x: f32,
    y: f32,
    t: u64,
    w: f32,
    kind: Kind,
    item: usize,
    outlier: bool,
}

fn bbox(pts: impl Iterator<Item = (f32, f32)>) -> Option<Rect> {
    pts.fold(None, |r: Option<Rect>, (x, y)| {
        Some(union_opt(r, [x, y, x, y]))
    })
}

fn wmedian(pts: &[&Pt], key: impl Fn(&Pt) -> f32) -> f32 {
    let mut v: Vec<(f32, f32)> = pts.iter().map(|p| (key(p), p.w)).collect();
    v.sort_by(|a, b| a.0.total_cmp(&b.0));
    let half = v.iter().map(|p| p.1).sum::<f32>() / 2.0;
    let mut acc = 0.0;
    for (value, w) in &v {
        acc += w;
        if acc >= half {
            return *value;
        }
    }
    v.last().map_or(0.5, |p| p.0)
}

struct Ctx<'a> {
    input: &'a Input,
    s: &'a Settings,
    sw: f32,
    sh: f32,
}

impl<'a> Ctx<'a> {
    fn new(input: &'a Input, s: &'a Settings) -> Self {
        let [sw, sh] = input.screen;
        Self { input, s, sw, sh }
    }

    fn slice(&self, k: usize) -> [u64; 2] {
        let kfs = &self.input.keyframes;
        let t = kfs[k];
        let a = if k == 0 { 0 } else { (kfs[k - 1] + t) / 2 };
        let b = if k + 1 == kfs.len() {
            self.input.duration.max(t)
        } else {
            (t + kfs[k + 1]) / 2
        };
        [a, b]
    }

    fn pad(&self, r: Rect, pt: f32) -> Rect {
        let (px, py) = (pt / self.sw, pt / self.sh);
        [r[0] - px, r[1] - py, r[2] + px, r[3] + py]
    }

    /// `core` grown by `context` of `within`'s size (the geometric mean of its sides, in points).
    fn margin(&self, core: Rect, within: Rect) -> Rect {
        let pt = self.s.context
            * (((within[2] - within[0]) * self.sw) * ((within[3] - within[1]) * self.sh)).sqrt();
        self.pad(core, pt)
    }

    /// Minimum size and maximum zoom (only ever growing), then kept on screen and, when it fits,
    /// inside `within`.
    fn shape_in(&self, r: Rect, within: Rect) -> Rect {
        let s = self.s;
        let (cx, cy) = ((r[0] + r[2]) / 2.0, (r[1] + r[3]) / 2.0);
        let mut w = (r[2] - r[0]).max(1e-4) * self.sw;
        let mut h = (r[3] - r[1]).max(1e-4) * self.sh;
        w = w.max(s.min_w.min(self.sw));
        h = h.max(s.min_h.min(self.sh));
        let need = 1.0 / s.max_zoom.max(1.0);
        let cover = (w / self.sw).max(h / self.sh);
        if cover < need {
            w *= need / cover;
            h *= need / cover;
        }
        let (w, h) = ((w / self.sw).min(1.0), (h / self.sh).min(1.0));
        let keep = |c: f32, half: f32, lo: f32, hi: f32| {
            let (lo, hi) = if hi - lo >= 2.0 * half {
                (lo, hi)
            } else {
                (0.0, 1.0)
            };
            // Not `clamp`: rounding can leave the bounds a hair out of order.
            c.max(lo + half).min(hi - half)
        };
        let cx = keep(cx, w / 2.0, within[0].max(0.0), within[2].min(1.0));
        let cy = keep(cy, h / 2.0, within[1].max(0.0), within[3].min(1.0));
        [cx - w / 2.0, cy - h / 2.0, cx + w / 2.0, cy + h / 2.0]
    }

    fn finish_in(&self, r: Rect, within: Rect) -> Rect {
        self.full_or(self.shape_in(r, within))
    }

    fn full_or(&self, r: Rect) -> Rect {
        if area(r) >= self.s.full_above {
            FULL
        } else {
            r
        }
    }

    fn reach_content(&self, r: Rect, content: &Content, keep: Rect) -> Option<Rect> {
        let (cols, rows) = (content.cols as f32, content.rows as f32);
        let c0 = (r[0] * cols).floor().max(0.0) as usize;
        let c1 = (r[2] * cols).ceil() as usize;
        let r0 = (r[1] * rows).floor().max(0.0) as usize;
        let r1 = ((r[3] * rows).ceil() as usize).min(content.rows);
        let tol = ((c1.saturating_sub(c0)) / 60) as u32;
        let empty = |row: usize| content.count(c0, row, c1, row + 1) <= tol;
        let (mut best, mut run) = ((0, 0), 0);
        for row in r0..r1 {
            run = if empty(row) { run + 1 } else { 0 };
            if run > best.1 - best.0 {
                best = (row + 1 - run, row + 1);
            }
        }
        if (best.1 - best.0) * 2 < r1.saturating_sub(r0) {
            return None;
        }
        let reach = (self.s.content_reach / CONTENT_CELL) as usize;
        let extra = self.s.content_extra / CONTENT_CELL;
        let (k0, k1) = ((keep[1] * rows) as usize, (keep[3] * rows).ceil() as usize);
        if best.1 <= k0 + 1 {
            // Blank above the activity: reach up.
            let found = (r0.saturating_sub(reach)..r0)
                .rev()
                .find(|&row| !empty(row))?;
            let top = (found as f32 - extra).max(0.0) / rows;
            Some([r[0], top, r[2], r[3]])
        } else if best.0 + 1 >= k1 {
            let found = (r1..(r1 + reach).min(content.rows)).find(|&row| !empty(row))?;
            let bottom = (found as f32 + 1.0 + extra).min(rows) / rows;
            Some([r[0], r[1], r[2], bottom])
        } else {
            None
        }
    }

    /// Widens `r` so its left and right edges don't cut through lines of text: each line that
    /// crosses an edge is followed to its end (a 12 unit gap), and the edge moves past the
    /// furthest end, at most as far as `snap` reaches and never out of `within`. Runs longer
    /// than that are rules, borders or wrapped-off text, not lines to finish.
    fn finish_lines(&self, r: Rect, content: &Content, within: Rect) -> Rect {
        let cell = CONTENT_CELL;
        let (cols, rows) = (content.cols as i64, content.rows as i64);
        let reach = (self
            .s
            .snap_out
            .max(self.s.snap_out_frac * (r[2] - r[0]) * self.sw)
            / cell)
            .round() as i64;
        let gap = (12.0 / cell).round() as i64;
        let busy = |c: i64, row: i64| {
            (0..cols).contains(&c)
                && content.count(c as usize, row as usize, c as usize + 1, row as usize + 1) > 0
        };
        let mut c0 = (r[0] * content.cols as f32).floor() as i64;
        let mut c1 = (r[2] * content.cols as f32).ceil() as i64;
        let r0 = ((r[1] * content.rows as f32).floor() as i64).max(0);
        let r1 = ((r[3] * content.rows as f32).ceil() as i64).min(rows);
        let w0 = ((within[0].max(0.0) * content.cols as f32).floor() as i64).max(0);
        let w1 = ((within[2].min(1.0) * content.cols as f32).ceil() as i64).min(cols);
        // Where the line on `row` that crosses boundary `edge` ends going `dir`, if it does
        // within `limit`. `None` when nothing crosses there.
        let line_end = |row: i64, edge: i64, dir: i64, limit: i64| -> Option<Option<i64>> {
            // Cells just inside and just outside the boundary.
            let outside = if dir > 0 { edge } else { edge - 1 };
            let inside = outside - dir;
            let near = |from: i64, step: i64| (0..gap).any(|k| busy(from + step * k, row));
            if !near(inside, -dir) || !near(outside, dir) {
                return None;
            }
            let (mut c, mut last, mut blank) = (outside, inside, 0);
            while blank < gap {
                if (c - limit) * dir > 0 || !(0..cols).contains(&c) {
                    return Some(None);
                }
                if busy(c, row) {
                    last = c;
                    blank = 0;
                } else {
                    blank += 1;
                }
                c += dir;
            }
            // Ending right at the window's edge is a border, not the end of a line.
            Some(((limit - last) * dir >= 2 * gap).then_some(last))
        };
        let mut right = c1;
        let mut left = c0;
        for row in r0..r1 {
            if let Some(Some(end)) = line_end(row, c1, 1, (c1 + reach).min(w1) - 1) {
                right = right.max(end + 1 + gap);
            }
            if let Some(Some(start)) = line_end(row, c0, -1, (c0 - reach).max(w0)) {
                left = left.min(start - gap);
            }
        }
        c1 = right.min(w1);
        c0 = left.max(w0);
        clip01([
            c0 as f32 / content.cols as f32,
            r[1],
            c1 as f32 / content.cols as f32,
            r[3],
        ])
    }

    /// Moves each edge of `r` to the nearest stretch of empty screen (a column gap of 12 unit, or
    /// any empty row) within `snap_out` outward or `snap_in` inward, never into `keep`.
    fn snap(&self, r: Rect, content: &Content, keep: Rect) -> Rect {
        let (cols, rows) = (content.cols as f32, content.rows as f32);
        let cell = CONTENT_CELL;
        let reach =
            |size: f32| (self.s.snap_out.max(self.s.snap_out_frac * size) / cell).round() as i64;
        let (out_x, out_y) = (
            reach((r[2] - r[0]) * self.sw),
            reach((r[3] - r[1]) * self.sh),
        );
        let inn = (self.s.snap_in / cell).round() as i64;
        // One edge: `pos` is the edge's cell boundary, `empty(i)` whether line `i` (the cells
        // between boundaries i and i + 1) is empty, `dir` -1 for a low edge, +1 for a high one.
        let snap_edge = |pos: i64,
                         limit: i64,
                         n: i64,
                         gap: i64,
                         dir: i64,
                         out: i64,
                         empty: &dyn Fn(i64) -> bool|
         -> i64 {
            let clean = |b: i64| {
                // The `gap` lines just inside boundary b are empty, so nothing straddles it and
                // the crop keeps a little white space at that edge.
                (0..gap).all(|k| {
                    let line = if dir < 0 { b + k } else { b - 1 - k };
                    line < 0 || line >= n || empty(line)
                })
            };
            if clean(pos) {
                return pos;
            }
            for d in 1..=out.max(inn) {
                let o = pos + dir * d;
                if d <= out && (0..=n).contains(&o) && clean(o) {
                    return o;
                }
                let i = pos - dir * d;
                let inside_keep = if dir < 0 { i > limit } else { i < limit };
                if d <= inn && !inside_keep && (0..=n).contains(&i) && clean(i) {
                    return i;
                }
            }
            pos
        };
        let mut c0 = (r[0] * cols).floor() as i64;
        let mut c1 = (r[2] * cols).ceil() as i64;
        let mut r0 = (r[1] * rows).floor() as i64;
        let mut r1 = (r[3] * rows).ceil() as i64;
        let k = [
            (keep[0] * cols).floor() as i64,
            (keep[1] * rows).floor() as i64,
            (keep[2] * cols).ceil() as i64,
            (keep[3] * rows).ceil() as i64,
        ];
        // A line is empty when at most a tenth of it is busy: rules and borders that cross the
        // whole crop don't make a gutter look full.
        let tol = |span: i64| ((span / 10).max(0)) as u32;
        let (rr0, rr1) = (r0.max(0) as usize, r1.max(0) as usize);
        let col_empty =
            |c: i64| content.count(c as usize, rr0, c as usize + 1, rr1) <= tol(r1 - r0);
        let n = content.cols as i64;
        let gap_cols = (12.0 / cell).round() as i64;
        c0 = snap_edge(c0, k[0], n, gap_cols, -1, out_x, &col_empty);
        c1 = snap_edge(c1, k[2], n, gap_cols, 1, out_x, &col_empty);
        let (cc0, cc1) = (c0.max(0) as usize, c1.max(0) as usize);
        let row_empty =
            |r: i64| content.count(cc0, r as usize, cc1, r as usize + 1) <= tol(c1 - c0);
        let n = content.rows as i64;
        r0 = snap_edge(r0, k[1], n, 1, -1, out_y, &row_empty);
        r1 = snap_edge(r1, k[3], n, 1, 1, out_y, &row_empty);
        // Trim blank margins, a line at a time from the wider side, keeping `trim` of white.
        let margin = (self.s.trim / cell).round() as i64;
        if self.s.trim > 0.0 {
            let min_c =
                (self.s.min_w.max(self.sw / self.s.max_zoom.max(1.0)) / cell).round() as i64;
            let min_r = (self.s.min_h / cell).round() as i64;
            let (rr0, rr1) = (r0.max(0) as usize, r1.max(0) as usize);
            let few = |span: i64| ((span / 30).max(0)) as u32;
            let col_empty = |c: i64| {
                content.count(c.max(0) as usize, rr0, c.max(0) as usize + 1, rr1) <= few(r1 - r0)
            };
            let blank = |from: i64, step: i64, limit: i64, empty: &dyn Fn(i64) -> bool| {
                let mut n = 0;
                while (from + step * n - limit) * step < 0 && empty(from + step * n) {
                    n += 1;
                }
                n
            };
            let left = blank(c0, 1, k[0], &col_empty);
            let right = blank(c1 - 1, -1, k[2] - 1, &col_empty);
            let spare = (c1 - c0 - min_c).max(0);
            let cut_l = (left - margin).clamp(0, spare);
            let cut_r = (right - margin).clamp(0, spare - cut_l);
            c0 += cut_l;
            c1 -= cut_r;
            let (cc0, cc1) = (c0.max(0) as usize, c1.max(0) as usize);
            let row_empty = |r: i64| {
                content.count(cc0, r.max(0) as usize, cc1, r.max(0) as usize + 1) <= few(c1 - c0)
            };
            let top = blank(r0, 1, k[1], &row_empty);
            let bottom = blank(r1 - 1, -1, k[3] - 1, &row_empty);
            let spare = (r1 - r0 - min_r).max(0);
            let cut_t = (top - margin).clamp(0, spare);
            let cut_b = (bottom - margin).clamp(0, spare - cut_t);
            r0 += cut_t;
            r1 -= cut_b;
        }
        clip01([
            c0 as f32 / cols,
            r0 as f32 / rows,
            c1 as f32 / cols,
            r1 as f32 / rows,
        ])
    }

    /// The crop for keyframe `k`, before grouping. `None` when its slice has no activity.
    fn crop(&self, k: usize) -> Option<Crop> {
        let s = self.s;
        let slice = self.slice(k);
        let mut pts: Vec<Pt> = Vec::new();
        for (i, item) in self.input.items.iter().enumerate() {
            let belongs = match item.keyframe {
                Some(own) => own == k,
                None => item.t1 >= slice[0] && item.t0 <= slice[1],
            };
            let w = weight(item, s);
            if !belongs || w <= 0.0 {
                continue;
            }
            let each = w / item.pts.len().max(1) as f32;
            pts.extend(item.pts.iter().map(|&(x, y, t)| Pt {
                x,
                y,
                t,
                w: each,
                kind: item.kind,
                item: i,
                outlier: false,
            }));
        }
        self.drop_outliers(&mut pts);
        self.cap_passive(&mut pts);

        let at_kf = self.input.windows_at(self.input.keyframes[k]);
        let mut shares: HashMap<u64, (f32, &Win)> = HashMap::new();
        let mut dialogs: Option<Rect> = None;
        let mut total = 0.0;
        for p in &pts {
            total += p.w;
            let wins = self.input.windows_at(p.t);
            let Some(hit) = self.window_under(wins, p.x, p.y) else {
                continue;
            };
            // A dialog belongs to its app's window: it counts for that window, and the crop
            // grows to show it.
            let owner = hit.floating.then(|| {
                wins.iter().find(|o| {
                    !o.floating && o.app == hit.app && area(intersect(o.rect, hit.rect)) > 0.0
                })
            });
            let win = match owner.flatten() {
                Some(owner) => {
                    if p.kind.deliberate() || self.input.items[p.item].dwell >= s.min_dwell {
                        dialogs = Some(union_opt(dialogs, clip01(hit.rect)));
                    }
                    owner
                }
                None => hit,
            };
            let now = at_kf.iter().find(|w| w.id == win.id).unwrap_or(win);
            shares.entry(win.id).or_insert((0.0, now)).0 += p.w;
        }
        if total <= 0.0 {
            return None;
        }
        let mut ranked: Vec<(f32, &Win)> = shares.into_values().collect();
        ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.id.cmp(&b.1.id)));

        let bounds_of = |wanted: &dyn Fn(&Item) -> bool| {
            pts.iter()
                .map(|p| &self.input.items[p.item])
                .filter(|item| wanted(item))
                .fold(None, |r, item| Some(union_opt(r, item.bounds)))
        };
        let input = bounds_of(&|item| item.kind.deliberate());
        let (rested, own) = self.rested_and_own(k, &pts, input);
        let activity = rested.or_else(|| bounds_of(&|_| true)).map(clip01);

        let mut snapped: &[(f32, &Win)] = &[];
        let mut cum = 0.0;
        for (n, (w, _)) in ranked.iter().enumerate().take(s.max_windows) {
            if n > 0 && w / total < s.min_share {
                break;
            }
            cum += w / total;
            if cum >= s.snap_threshold {
                snapped = &ranked[..=n];
                break;
            }
        }
        let apps = |wins: &[(f32, &Win)]| {
            let mut names: Vec<String> = Vec::new();
            for (_, win) in wins {
                if !names.contains(&win.app) {
                    names.push(win.app.clone());
                }
            }
            names
        };
        let pct = (cum * 100.0).round();
        let mut within = FULL;
        let windows = snapped
            .iter()
            .fold(None, |r, (_, w)| Some(union_opt(r, clip01(w.rect))));
        let (mut rect, mut kind, mut reason, crop_apps) = match windows {
            Some(u) if area(u) <= s.big_window => {
                let names = apps(snapped);
                let (kind, reason) = if snapped.len() == 1 {
                    let reason = format!("{} ({pct}% of the activity)", names.join(""));
                    (CropKind::Window, reason)
                } else {
                    let reason = format!(
                        "{} windows: {} ({pct}% of the activity)",
                        snapped.len(),
                        names.join(" + ")
                    );
                    (CropKind::Windows, reason)
                };
                (u, kind, reason, names)
            }
            Some(u) => {
                // The window is most of the screen: look at the activity inside it.
                let core = activity.unwrap_or(u);
                // A margin that fits keeps its size: `shape_in` slides it inside the window.
                let r = self.margin(core, u);
                let r = if contains(u, core) && fits(r, u) {
                    r
                } else {
                    intersect(r, u)
                };
                within = u;
                let names = apps(snapped);
                let reason = format!("around the activity in {}", names.join(" + "));
                (r, CropKind::Focus, reason, names)
            }
            None => (
                self.margin(activity.unwrap_or(FULL), FULL),
                CropKind::Activity,
                "around the activity".to_owned(),
                apps(&ranked[..ranked.len().min(2)]),
            ),
        };
        for (part, why) in [
            (input, " + input outside it"),
            (dialogs, " + its dialog"),
            (own, " + what changed on screen"),
        ] {
            if let Some(part) = part.map(clip01)
                && !contains(rect, part)
            {
                rect = union(rect, part);
                reason.push_str(why);
            }
        }
        // A Focus crop may not shrink back into its window past any of these.
        for part in [input, dialogs, own].into_iter().flatten() {
            within = union(within, clip01(part));
        }
        rect = self.finish_in(rect, within);
        if rect == FULL {
            kind = CropKind::Full;
        }
        Some(Crop {
            rect,
            kind,
            reason,
            apps: crop_apps,
            need: match (activity, dialogs) {
                (Some(a), Some(b)) => Some(union(a, b)),
                (a, b) => a.or(b),
            },
            within: (kind == CropKind::Focus).then_some(within),
        })
    }

    /// Drops cursor samples far from every deliberate input, or from where the cursor mostly was
    /// when there is none.
    fn drop_outliers(&self, pts: &mut Vec<Pt>) {
        let deliberate: Vec<Pt> = pts
            .iter()
            .filter(|p| p.kind.deliberate())
            .copied()
            .collect();
        let mut anchors: Vec<(f32, f32)> = subsample(&deliberate, 300)
            .iter()
            .map(|p| (p.x, p.y))
            .collect();
        if anchors.is_empty() {
            let cursor: Vec<&Pt> = pts.iter().filter(|p| p.kind == Kind::Cursor).collect();
            if !cursor.is_empty() {
                anchors.push((wmedian(&cursor, |p| p.x), wmedian(&cursor, |p| p.y)));
            }
        }
        let reach = self.s.outlier * self.sw.hypot(self.sh);
        for p in pts.iter_mut().filter(|p| p.kind == Kind::Cursor) {
            p.outlier = !anchors
                .iter()
                .any(|&(x, y)| ((x - p.x) * self.sw).hypot((y - p.y) * self.sh) <= reach);
        }
        pts.retain(|p| !p.outlier);
    }

    fn cap_passive(&self, pts: &mut [Pt]) {
        let weigh = |deliberate: bool| -> f32 {
            pts.iter()
                .filter(|p| p.kind.deliberate() == deliberate)
                .map(|p| p.w)
                .sum()
        };
        let (deliberate, passive) = (weigh(true), weigh(false));
        if deliberate > 0.0 && passive > self.s.passive_cap * deliberate {
            let f = self.s.passive_cap * deliberate / passive;
            for p in pts.iter_mut().filter(|p| !p.kind.deliberate()) {
                p.w *= f;
            }
        }
    }

    /// The frontmost window at a point, else one it only just misses.
    fn window_under<'w>(&self, wins: &'w [Win], x: f32, y: f32) -> Option<&'w Win> {
        let inside = |w: &Win, mx: f32, my: f32| {
            x >= w.rect[0] - mx && x <= w.rect[2] + mx && y >= w.rect[1] - my && y <= w.rect[3] + my
        };
        let slop = self.s.hit_slop;
        wins.iter().find(|w| inside(w, 0.0, 0.0)).or_else(|| {
            wins.iter()
                .find(|w| inside(w, slop / self.sw, slop / self.sh))
        })
    }

    /// The box around deliberate `input`, where the cursor rested and what changed near either;
    /// and, on its own, a panel-sized change far from all that.
    fn rested_and_own(
        &self,
        k: usize,
        pts: &[Pt],
        input: Option<Rect>,
    ) -> (Option<Rect>, Option<Rect>) {
        let s = self.s;
        let resting = pts
            .iter()
            .filter(|p| p.kind == Kind::Cursor && self.input.items[p.item].dwell >= s.min_dwell)
            .fold(input, |r, p| Some(union_opt(r, [p.x, p.y, p.x, p.y])));
        // Changes near a click, drag or scroll are what it did: the scrolled page, a popover.
        let pokes: Vec<(f32, f32)> = pts
            .iter()
            .filter(|p| matches!(p.kind, Kind::Click | Kind::Drag | Kind::Scroll))
            .map(|p| (p.x, p.y))
            .collect();
        let changes: Vec<Rect> = self
            .input
            .items
            .iter()
            .filter(|item| item.kind == Kind::Change && item.keyframe == Some(k))
            .map(|item| item.bounds)
            .collect();
        let reach = |b: Rect| self.pad(b, s.cause_reach);
        let rested = changes
            .iter()
            .filter(|b| {
                let [x0, y0, x1, y1] = reach(**b);
                pokes
                    .iter()
                    .any(|&(x, y)| x >= x0 && x <= x1 && y >= y0 && y <= y1)
            })
            .fold(resting, |r, b| Some(union_opt(r, *b)));
        // A panel-sized change of this keyframe well away from the input and the resting cursor
        // (a launcher opened by a shortcut) is what the keyframe shows. Window-sized repaints and
        // small changes stay out; with no input or resting cursor the changes are the activity
        // already.
        let own = rested.and_then(|r| {
            changes
                .iter()
                .filter(|b| {
                    area(**b) >= s.own_change
                        && area(**b) < s.big_window
                        && area(intersect(**b, reach(r))) <= 0.0
                })
                .fold(None, |o: Option<Rect>, b| Some(union_opt(o, *b)))
        });
        (rested.map(|r| own.map_or(r, |own| union(r, own))), own)
    }

    /// For a keyframe with no activity: the nearest crop that has some, else the focused window.
    fn fallback(&self, t: u64, nearest: Option<&Crop>) -> Crop {
        let bare = |rect, kind, reason: String, apps| Crop {
            rect,
            kind,
            reason,
            apps,
            need: None,
            within: None,
        };
        if let Some(near) = nearest {
            let reason = "talk only: the nearest crop".into();
            return bare(near.rect, CropKind::Fallback, reason, near.apps.clone());
        }
        self.input
            .windows_at(t)
            .iter()
            .find(|w| w.focused)
            .filter(|w| area(clip01(w.rect)) <= self.s.big_window)
            .map(|w| {
                let rect = self.finish_in(clip01(w.rect), FULL);
                let reason = format!("talk only: the focused window ({})", w.app);
                bare(rect, CropKind::Fallback, reason, vec![w.app.clone()])
            })
            .unwrap_or_else(|| {
                let reason = "talk only: the whole screen".into();
                bare(FULL, CropKind::Full, reason, Vec::new())
            })
    }

    /// Moves a crop's edges off the text and controls they cut through.
    fn refine(&self, crop: &mut Crop, content: &Content) {
        let r = crop.rect;
        let mid = [(r[0] + r[2]) / 2.0, (r[1] + r[3]) / 2.0];
        let keep = crop
            .need
            .map_or([mid[0], mid[1], mid[0], mid[1]], |need| intersect(need, r));
        let mut refined = self.snap(r, content, keep);
        if let Some(grown) = self.reach_content(refined, content, keep) {
            refined = self.snap(grown, content, keep);
        }
        crop.rect = self.full_or(self.finish_lines(refined, content, crop.within.unwrap_or(FULL)));
        if crop.rect == FULL {
            crop.kind = CropKind::Full;
        }
    }
}

/// The crop for every keyframe of `ctx.input`, before its edges are refined.
fn compute(ctx: &Ctx) -> Vec<Crop> {
    let (input, settings) = (ctx.input, ctx.s);
    let n = input.keyframes.len();
    let raw: Vec<Option<Crop>> = (0..n).map(|k| ctx.crop(k)).collect();
    let mut out: Vec<Crop> = (0..n)
        .map(|k| {
            raw[k].clone().unwrap_or_else(|| {
                let nearest = raw[..k]
                    .iter()
                    .rev()
                    .flatten()
                    .next()
                    .or_else(|| raw[k + 1..].iter().flatten().next());
                ctx.fallback(input.keyframes[k], nearest)
            })
        })
        .collect();
    let mut start = 0;
    while start < n {
        let mut joined = out[start].rect;
        let mut end = start + 1;
        while end < n && iou(joined, out[end].rect) >= settings.merge_iou {
            joined = union(joined, out[end].rect);
            end += 1;
        }
        if end - start > 1 {
            let rect = ctx.finish_in(joined, FULL);
            for crop in &mut out[start..end] {
                crop.rect = rect;
            }
        }
        start = end;
    }
    for crop in &mut out {
        if crop.rect == FULL {
            crop.kind = CropKind::Full;
        }
    }
    out
}

/// The summary's name for what the capture was cropped to (no window titles), or `None` when
/// nothing was cropped.
fn label(crops: &[Crop]) -> Option<String> {
    let cropped: Vec<&Crop> = crops.iter().filter(|c| c.kind != CropKind::Full).collect();
    if cropped.is_empty() {
        return None;
    }
    let mut apps: Vec<&str> = Vec::new();
    for app in cropped.iter().flat_map(|c| &c.apps) {
        if !apps.contains(&app.as_str()) {
            apps.push(app);
        }
    }
    let focus = cropped
        .iter()
        .all(|c| matches!(c.kind, CropKind::Focus | CropKind::Activity));
    Some(match (apps.is_empty(), focus) {
        (true, _) => "the activity".to_owned(),
        (false, true) => format!("the activity in {}", apps.join(" + ")),
        (false, false) => apps.join(" + "),
    })
}

/// One keyframe to crop: when it is, the sample nearest to it, the marks it shows, and the
/// click or drag that called for it.
pub(super) struct View {
    pub t: u64,
    pub screen: usize,
    pub marks: Vec<usize>,
    pub action: Option<Event>,
}

/// A crop per keyframe and the summary's label for them, or `None` when no keyframe is worth
/// cropping. `events` are the ones that count as activity.
pub(super) fn crops_for(
    session: &Session,
    events: &[Event],
    marks: &[Mark],
    views: &[View],
    candidates: &Candidates,
    overlay: &Overlay,
) -> Option<(Vec<Crop>, String)> {
    let settings = Settings::for_target(&session.target)?;
    let times: Vec<u64> = views.iter().map(|view| view.t).collect();
    // The clicks keyframes were chosen by, a double-click being one, but every step of a scroll.
    let is_scroll = |event: &Event| matches!(event, Event::Scroll { .. });
    let mut activity = settled_events(events);
    activity.retain(|event| !is_scroll(event));
    activity.extend(events.iter().filter(|event| is_scroll(event)).cloned());
    let mut input = Input::new(session, &activity, &times, &settings);
    let changes: Vec<Vec<Rect>> = views
        .iter()
        .enumerate()
        .map(|(k, view)| {
            let previous = k.checked_sub(1).map_or(0, |k| views[k].screen);
            let screens = &candidates.screens;
            change_regions(&screens[previous], &screens[view.screen], overlay)
        })
        .collect();
    input.push_changes(&changes);
    let on: Vec<Vec<usize>> = views.iter().map(|view| view.marks.clone()).collect();
    input.pin_ink(marks, &on);
    for (k, view) in views.iter().enumerate() {
        if let Some(action) = &view.action {
            input.pin_action(k, action);
        }
    }
    let ctx = Ctx::new(&input, &settings);
    let mut crops = compute(&ctx);
    for (crop, view) in crops.iter_mut().zip(views) {
        if matches!(crop.kind, CropKind::Focus | CropKind::Activity) {
            // Megabytes each on a big monitor, so only one exists at a time.
            let content = Content::new(candidates, &candidates.screens[view.screen], overlay);
            ctx.refine(crop, &content);
        }
    }
    let label = label(&crops)?;
    Some((crops, label))
}

/// The pixel rect `[x, y, w, h]` of `r` in a `width`×`height` frame.
pub fn pixel_rect(r: Rect, width: u32, height: u32) -> [u32; 4] {
    if width == 0 || height == 0 {
        return [0; 4];
    }
    let (w, h) = (width as f32, height as f32);
    // A hair of tolerance so 0.6 × 100 = 60.000004 doesn't take an extra column.
    const E: f32 = 1e-3;
    let x0 = (r[0] * w + E).floor().clamp(0.0, w - 1.0) as u32;
    let y0 = (r[1] * h + E).floor().clamp(0.0, h - 1.0) as u32;
    let x1 = (r[2] * w - E).ceil().clamp(x0 as f32 + 1.0, w) as u32;
    let y1 = (r[3] * h - E).ceil().clamp(y0 as f32 + 1.0, h) as u32;
    [x0, y0, x1 - x0, y1 - y0]
}

/// The part of `frame` inside `r`.
pub fn crop_frame(frame: &Frame, r: Rect) -> Frame {
    let [x, y, w, h] = pixel_rect(r, frame.width, frame.height);
    let mut rgba = Vec::with_capacity(w as usize * h as usize * 4);
    let len = w as usize * 4;
    for row in y..y + h {
        let start = (row as usize * frame.width as usize + x as usize) * 4;
        // Rows a short buffer doesn't hold come out transparent.
        match frame.rgba.get(start..start + len) {
            Some(px) => rgba.extend_from_slice(px),
            None => rgba.resize(rgba.len() + len, 0),
        }
    }
    Frame {
        t: frame.t,
        width: w,
        height: h,
        rgba: std::sync::Arc::new(rgba),
    }
}

#[cfg(test)]
mod tests {
    use super::super::testing::{click, fill, solid, stroke, target};
    use super::super::{OverlayLook, marks_of};
    use super::*;
    use crate::capture::model::{Rect as Area, WindowEntry};

    const SCREEN: [f32; 2] = [1728.0, 1117.0];

    fn session(events: &[Event], windows: &[WindowSnapshot]) -> Session {
        Session {
            duration_ms: 10_000,
            target: target(TargetMode::Display, 1728.0, 1117.0),
            events: events.to_vec(),
            windows: windows.to_vec(),
            ..Session::default()
        }
    }

    /// `bounds` is `[x, y, width, height]` in logical units.
    fn window(id: u64, app: &str, bounds: [f64; 4], focused: bool) -> WindowEntry {
        let [w, h] = SCREEN.map(f64::from);
        WindowEntry {
            id,
            app: app.into(),
            title: "Secret title".into(),
            frame: Area {
                x: bounds[0] / w,
                y: bounds[1] / h,
                width: bounds[2] / w,
                height: bounds[3] / h,
            },
            floating: false,
            focused,
        }
    }

    fn at(t: u64, windows: Vec<WindowEntry>) -> Vec<WindowSnapshot> {
        vec![WindowSnapshot { t, windows }]
    }

    fn input(session: &Session, keyframes: &[u64]) -> Input {
        Input::new(session, &session.events, keyframes, &Settings::default())
    }

    fn crops(session: &Session, keyframes: &[u64], changes: &[Vec<Rect>]) -> Vec<Crop> {
        let mut input = input(session, keyframes);
        input.push_changes(changes);
        let marks = marks_of(&session.strokes, SCREEN);
        // Each mark on the keyframe nearest to it.
        let mut on = vec![Vec::new(); keyframes.len()];
        for (m, mark) in marks.iter().enumerate() {
            let nearest = (0..keyframes.len()).min_by_key(|&k| keyframes[k].abs_diff(mark.t1));
            on[nearest.unwrap()].push(m);
        }
        input.pin_ink(&marks, &on);
        compute(&Ctx::new(&input, &Settings::default()))
    }

    /// In logical units, rounded.
    fn units(r: Rect) -> [i32; 4] {
        [r[0] * 1728.0, r[1] * 1117.0, r[2] * 1728.0, r[3] * 1117.0].map(|v| v.round() as i32)
    }

    #[test]
    fn a_click_crops_to_its_window() {
        let windows = at(
            0,
            vec![
                window(1, "Files", [100.0, 100.0, 600.0, 400.0], true),
                window(2, "Browser", [900.0, 100.0, 700.0, 900.0], false),
            ],
        );
        let session = session(
            &[click(1_000, 0.25, 0.3), click(1_300, 0.3, 0.35)],
            &windows,
        );
        let crops = crops(&session, &[1_000], &[]);
        assert_eq!(crops[0].kind, CropKind::Window);
        assert_eq!(units(crops[0].rect), [100, 100, 700, 500]);
        assert_eq!(label(&crops).as_deref(), Some("Files"));
        assert!(!crops[0].reason.contains("Secret"));
    }

    #[test]
    fn a_frame_before_the_first_window_snapshot_sees_no_windows() {
        let windows = at(
            1_000,
            vec![window(1, "Later", [100.0, 100.0, 600.0, 400.0], true)],
        );
        let mut session = session(&[], &windows);
        session.duration_ms = 2_000;
        let crop = |t| crops(&session, &[t], &[]).remove(0);
        assert_eq!(crop(1_000).apps, ["Later"]);
        assert_eq!(crop(1_500).apps, ["Later"]);
        let early = crop(500);
        assert_eq!((early.rect, early.apps.len()), (FULL, 0), "{early:?}");
    }

    #[test]
    fn grouped_ink_belongs_to_its_keyframe_alone() {
        let mut session = session(&[], &[]);
        session.strokes = vec![
            stroke(Tool::Rectangle, 4_000, 4_400, &[[0.05, 0.1], [0.15, 0.2]]),
            stroke(Tool::Rectangle, 5_400, 5_800, &[[0.8, 0.8], [0.9, 0.9]]),
        ];
        // By time alone the halfway slices would give each keyframe both.
        let crops = crops(&session, &[4_500, 5_900], &[]);
        assert!(contains(crops[0].rect, [0.05, 0.1, 0.15, 0.2]));
        assert!(crops[0].rect[2] < 0.5, "{:?}", crops[0]);
        assert!(contains(crops[1].rect, [0.8, 0.8, 0.9, 0.9]));
        assert!(crops[1].rect[0] > 0.5, "{:?}", crops[1]);
    }

    #[test]
    fn ink_is_never_cut_at_the_edge_of_its_crop() {
        let windows = at(
            0,
            vec![
                window(1, "Left", [0.0, 0.0, 860.0, 1117.0], true),
                window(2, "Right", [868.0, 0.0, 860.0, 1117.0], false),
            ],
        );
        let mut session = session(&[], &windows);
        // An arrow from the left tile to something in the right one.
        session.strokes = vec![stroke(Tool::Arrow, 900, 1_000, &[[0.4, 0.5], [0.7, 0.5]])];
        let crop = crops(&session, &[1_100], &[]).remove(0);
        assert_eq!(crop.apps, ["Right"]);
        assert_eq!(
            crop.reason,
            "Right (80% of the activity) + input outside it"
        );
        let left = crop.rect[0] * 1728.0;
        assert!((left - (0.4 * 1728.0 - 24.0)).abs() < 1.0, "{left}");
        assert!(crop.rect[2] > 0.99);
    }

    #[test]
    fn a_pins_whole_disc_is_inside_the_crop() {
        let windows = at(
            0,
            vec![
                window(1, "Left", [0.0, 0.0, 864.0, 1117.0], false),
                window(2, "Right", [864.0, 0.0, 864.0, 1117.0], true),
            ],
        );
        let mut session = session(&[], &windows);
        let point = [870.0 / 1728.0, 0.5];
        session.strokes = vec![stroke(Tool::Pin, 900, 1_000, &[point])];
        let crop = crops(&session, &[1_100], &[]).remove(0);
        let [left, top, ..] = units(crop.rect);
        assert!(left <= 870 - 35, "{crop:?}");
        assert!(top <= 1117 / 2 - 35, "{crop:?}");
    }

    #[test]
    fn a_box_drawn_just_outside_a_window_is_about_that_window() {
        let windows = at(
            0,
            vec![
                window(1, "Boxed", [600.0, 300.0, 500.0, 400.0], false),
                window(2, "Beside", [1_108.0, 0.0, 600.0, 1117.0], true),
            ],
        );
        let mut session = session(&[], &windows);
        let corner = |x: f32, y: f32| [x / 1728.0, y / 1117.0];
        session.strokes = vec![stroke(
            Tool::Rectangle,
            900,
            1_000,
            &[corner(560.0, 260.0), corner(1_140.0, 740.0)],
        )];
        let crop = crops(&session, &[1_100], &[]).remove(0);
        assert_eq!(crop.apps, ["Boxed"], "{crop:?}");
        assert_eq!(units(crop.rect), [536, 236, 1_164, 764]);
    }

    #[test]
    fn a_dialog_counts_for_its_apps_tiled_window_and_is_shown() {
        let dialog = WindowEntry {
            floating: true,
            ..window(2, "Editor", [500.0, 300.0, 400.0, 300.0], true)
        };
        let windows = at(
            0,
            vec![
                dialog,
                window(1, "Editor", [0.0, 0.0, 800.0, 1117.0], false),
            ],
        );
        let session = session(&[click(1_000, 0.35, 0.4)], &windows);
        let crop = crops(&session, &[1_000], &[]).remove(0);
        assert_eq!(crop.apps, ["Editor"]);
        assert_eq!(units(crop.rect), [0, 0, 900, 1_117]);
    }

    /// The only keyframe's crop, before and after its edges are refined against a blank screen.
    fn blank_crops(session: &Session) -> [Crop; 2] {
        let mut input = input(session, &[1_100]);
        input.pin_ink(
            &marks_of(&session.strokes, SCREEN),
            &[(0..session.strokes.len()).collect()],
        );
        let settings = Settings::default();
        let ctx = Ctx::new(&input, &settings);
        let raw = compute(&ctx).remove(0);
        let mut refined = raw.clone();
        ctx.refine(&mut refined, &content(&solid(0, 1728, 1117, 30)));
        [raw, refined]
    }

    #[test]
    fn a_crop_inside_a_big_window_keeps_ink_that_starts_outside_it() {
        let editor = window(1, "Editor", [432.0, 0.0, 1296.0, 1117.0], true);
        let mut session = session(&[], &at(0, vec![editor]));
        session.strokes = vec![stroke(Tool::Arrow, 900, 1_000, &[[0.15, 0.5], [0.5, 0.5]])];
        for crop in blank_crops(&session) {
            assert_eq!(crop.kind, CropKind::Focus);
            assert!(contains(crop.rect, [0.15, 0.5, 0.5, 0.5]), "{crop:?}");
        }
    }

    #[test]
    fn a_crop_inside_a_big_window_keeps_a_dialog_that_hangs_off_it() {
        let dialog = WindowEntry {
            floating: true,
            ..window(2, "Editor", [1_000.0, 300.0, 600.0, 400.0], true)
        };
        let editor = window(1, "Editor", [0.0, 0.0, 1_200.0, 1117.0], false);
        let session = session(&[click(1_000, 0.6, 0.35)], &at(0, vec![dialog, editor]));
        for crop in blank_crops(&session) {
            assert_eq!(crop.kind, CropKind::Focus);
            let [x0, y0, x1, y1] = units(crop.rect);
            assert!(
                x0 <= 1_000 && y0 <= 300 && x1 >= 1_600 && y1 >= 700,
                "{crop:?}"
            );
        }
    }

    /// Crops for a click and resting cursor at (0.1, 0.8) in keyframe 0 and keyframe 1's
    /// `change`, with one window at `bounds`.
    fn crops_with_change(bounds: [f64; 4], change: Rect) -> Vec<Crop> {
        let mut session = session(
            &[click(1_000, 0.1, 0.8)],
            &at(0, vec![window(1, "Explorer", bounds, true)]),
        );
        session.cursor = vec![CursorSample {
            t: 1_000,
            x: 0.1,
            y: 0.8,
        }];
        let clock = [0.95, 0.95, 0.99, 0.99];
        let crops = crops(&session, &[1_000, 6_000], &[vec![clock], vec![change]]);
        let r = crops[0].rect;
        assert!(
            contains(r, [0.1, 0.8, 0.1, 0.8]) && !contains(r, clock),
            "{r:?}"
        );
        crops
    }

    const EXPLORER: [f64; 4] = [0.0, 670.0, 540.0, 370.0];

    #[test]
    fn a_panel_that_opens_away_from_the_pointer_joins_its_keyframe() {
        let panel = [0.70, 0.39, 0.98, 0.97];
        let c = &crops_with_change(EXPLORER, panel)[1];
        assert!(
            contains(c.rect, [0.1, 0.8, 0.1, 0.8]) && contains(c.rect, panel),
            "{c:?}"
        );
        assert_ne!(c.kind, CropKind::Full);

        // Focused inside a big window that the panel is outside of, the panel still survives.
        let c = &crops_with_change([0.0, 0.0, 1200.0, 1117.0], panel)[1];
        assert_eq!(c.kind, CropKind::Focus, "{c:?}");
        assert!(
            contains(c.rect, [0.1, 0.8, 0.1, 0.8]) && contains(c.rect, panel),
            "{c:?}"
        );
    }

    #[test]
    fn repaints_and_small_changes_away_from_the_pointer_stay_out_of_the_crop() {
        let window = [0.0, 0.59, 0.32, 0.94];
        for change in [
            FULL,
            [0.35, 0.0, 1.0, 1.0],
            [0.8, 0.1, 0.9, 0.2],
            [0.0, 0.1, 0.5, 0.78],
        ] {
            let c = &crops_with_change(EXPLORER, change)[1];
            assert_eq!(c.kind, CropKind::Window, "{change:?}: {c:?}");
            assert!(contains(window, c.rect), "{change:?}: {c:?}");
        }
    }

    #[test]
    fn a_click_by_the_edge_of_a_big_window_keeps_its_margin() {
        let windows = at(
            0,
            vec![window(1, "Editor", [0.0, 40.0, 1728.0, 1077.0], true)],
        );
        let crop = |y: f32| {
            let mut session = session(&[click(1_000, 0.5, y)], &windows);
            session.duration_ms = 2_000;
            let c = crops(&session, &[1_000], &[]).remove(0);
            assert_eq!(c.kind, CropKind::Focus, "{c:?}");
            assert!(contains(c.rect, [0.5, y, 0.5, y]), "{c:?}");
            assert!(contains(c.within.unwrap(), c.rect), "{c:?}");
            c.rect
        };
        let (edge, middle) = (crop(0.05), crop(0.5));
        let height = |r: Rect| r[3] - r[1];
        assert!(
            (height(edge) - height(middle)).abs() * 1117.0 < 0.5,
            "edge {edge:?}, middle {middle:?}"
        );
    }

    #[test]
    fn windows_and_small_regions_are_left_alone_and_big_regions_barely_cropped() {
        let settings = |mode, w, h| Settings::for_target(&target(mode, w, h));
        assert_eq!(settings(TargetMode::Window, 2560.0, 1440.0), None);
        assert_eq!(settings(TargetMode::Region, 1200.0, 800.0), None);
        let region = settings(TargetMode::Region, 2400.0, 1300.0).unwrap();
        let mut session = session(&[click(1_000, 0.5, 0.5)], &[]);
        session.target = target(TargetMode::Region, 2400.0, 1300.0);
        let crop = compute(&Ctx::new(&input(&session, &[1_000]), &region)).remove(0);
        let r = crop.rect;
        let (w, h) = ((r[2] - r[0]) * 2400.0, (r[3] - r[1]) * 1300.0);
        assert!(w >= 959.0 && h >= 599.0, "{w} × {h}");
        assert!(w.max(h * 2400.0 / 1300.0) >= 1_199.0, "{w} × {h}");
    }

    fn content(frame: &Frame) -> Content {
        let mut candidates = Candidates::new(&target(TargetMode::Display, 1728.0, 1117.0));
        candidates.push(frame);
        let look = OverlayLook::default();
        let overlay = Overlay::new(&[], &[], &[], &[], &look, SCREEN);
        Content::new(&candidates, &candidates.screens[0], &overlay)
    }

    /// Words 44 px wide with 4 px between them, from `x0` to `x1`.
    fn write_line(frame: &mut Frame, x0: usize, x1: usize, y: usize, h: usize) {
        for x in (x0..x1).step_by(48) {
            let word = [
                x as f32 / 1728.0,
                y as f32 / 1117.0,
                (x + 44).min(x1) as f32 / 1728.0,
                (y + h) as f32 / 1117.0,
            ];
            fill(frame, word, [220; 3], 1.0);
        }
    }

    fn with_ctx<T>(run: impl FnOnce(&Ctx) -> T) -> T {
        let (input, s) = (Input::default(), Settings::default());
        run(&Ctx {
            input: &input,
            s: &s,
            sw: SCREEN[0],
            sh: SCREEN[1],
        })
    }

    #[test]
    fn content_snapping_moves_an_edge_out_of_a_line_of_text() {
        // A text block from x 0.30 to 0.70 of the screen; a crop whose right edge cuts through
        // it moves out to the white space after it.
        let mut frame = solid(0, 1728, 1117, 30);
        for y in (300..600).step_by(12) {
            for x in (518..1210).step_by(7) {
                write_line(&mut frame, x, x + 4, y, 4);
            }
        }
        let content = content(&frame);
        let r = with_ctx(|ctx| ctx.snap([0.28, 0.25, 0.6, 0.55], &content, [0.4, 0.3, 0.5, 0.4]));
        assert!(r[2] >= 0.70 && r[2] < 0.76, "right edge {r:?}");
        assert!(r[0] <= 0.30 && r[0] > 0.26, "left edge {r:?}");
    }

    /// A real capture: a tall Focus crop whose right edge ran through a ragged paragraph,
    /// cutting "…instead of 5 GB, a" mid-line, because each column there is only a few
    /// percent text.
    #[test]
    fn crop_edges_finish_the_lines_they_cross() {
        let mut frame = solid(0, 1728, 1117, 30);
        for (i, end) in [1300, 1250, 1290, 1180, 1300, 1270, 1240, 1300]
            .into_iter()
            .enumerate()
        {
            write_line(&mut frame, 646, end, 120 + i * 26, 12);
        }
        // A rule across the whole window.
        write_line(&mut frame, 310, 1700, 400, 2);
        let content = content(&frame);
        let normal = |x0: f32, y0: f32, x1: f32, y1: f32| {
            [x0 / 1728.0, y0 / 1117.0, x1 / 1728.0, y1 / 1117.0]
        };
        let crop = normal(621.0, 27.0, 1248.0, 832.0);
        let finish = |within| with_ctx(|ctx| ctx.finish_lines(crop, &content, within));
        let r = finish(normal(310.0, 38.0, 1990.0, 1117.0));
        let right = r[2] * 1728.0;
        assert!((1300.0..1330.0).contains(&right), "right edge {right}");
        assert_eq!(r[0], crop[0], "nothing crosses the left edge");
        assert_eq!((r[1], r[3]), (crop[1], crop[3]));
        // Never past the window; lines that run to (or nearly to) its edge are left alone,
        // like the rule.
        let right = finish(normal(310.0, 0.0, 1270.0, 1117.0))[2] * 1728.0;
        assert!((1245.0..=1270.0).contains(&right), "{right}");
    }

    #[test]
    fn crop_frame_takes_the_pixels_inside_the_rect() {
        let mut frame = solid(7, 100, 50, 0);
        fill(&mut frame, [0.4, 0.2, 0.6, 0.4], [255, 0, 0], 1.0);
        let out = crop_frame(&frame, [0.4, 0.2, 0.6, 0.4]);
        assert_eq!((out.t, out.width, out.height), (7, 20, 10));
        assert!(out.rgba.chunks(4).all(|p| p[0] == 255));
        // Rows a short buffer lacks come out transparent rather than panicking.
        let short = Frame {
            rgba: std::sync::Arc::new(vec![9; 100 * 25 * 4]),
            ..frame
        };
        let out = crop_frame(&short, FULL);
        assert_eq!(out.rgba.len(), 100 * 50 * 4);
        assert_eq!(out.rgba[100 * 40 * 4], 0);
    }

    #[test]
    fn a_frame_without_pixels_crops_to_nothing() {
        for (width, height) in [(0, 0), (0, 50), (100, 0)] {
            assert_eq!(pixel_rect([0.1, 0.1, 0.9, 0.9], width, height), [0; 4]);
            let out = crop_frame(&solid(0, width, height, 0), FULL);
            assert_eq!((out.width, out.height, out.rgba.len()), (0, 0, 0));
        }
    }
}
