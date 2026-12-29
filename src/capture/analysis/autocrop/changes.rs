// Ported from Hex `crates/capture/src/autocrop/changes.rs`, revision cf8a0e942 (MIT; see `LICENSE`).
//! What changed on screen between two keyframes.

use super::Rect;
use crate::capture::analysis::candidates::{CHANGE_COLUMNS as COLS, CHANGE_SAMPLES, Screen};
use crate::capture::analysis::ink::Overlay;

/// Coarse regions that differ between two samples, as normalized `[x0, y0, x1, y1]` boxes,
/// largest first. What the overlay drew on either doesn't count.
pub fn change_regions(prev: &Screen, cur: &Screen, overlay: &Overlay) -> Vec<Rect> {
    const LINE: usize = COLS * CHANGE_SAMPLES;
    if prev.samples.is_empty() || prev.samples.len() != cur.samples.len() {
        return Vec::new();
    }
    let rows = cur.samples.len() / LINE / CHANGE_SAMPLES;
    let mask = overlay.mask(&[prev.t, cur.t], LINE, rows * CHANGE_SAMPLES);
    let mut changed = vec![false; COLS * rows];
    for row in 0..rows {
        for col in 0..COLS {
            let (mut diff, mut n) = (0_u32, 0_u32);
            for sy in 0..CHANGE_SAMPLES {
                for sx in 0..CHANGE_SAMPLES {
                    let i = (row * CHANGE_SAMPLES + sy) * LINE + col * CHANGE_SAMPLES + sx;
                    if mask.as_ref().is_none_or(|mask| !mask.covered[i]) {
                        diff += u32::from(prev.samples[i].abs_diff(cur.samples[i]));
                        n += 1;
                    }
                }
            }
            changed[row * COLS + col] = n >= 4 && diff / n >= 10;
        }
    }
    // Connected changed cells (8-neighbour) become one box; lone cells are noise.
    let mut seen = vec![false; changed.len()];
    let mut boxes = Vec::new();
    for start in 0..changed.len() {
        if !changed[start] || seen[start] {
            continue;
        }
        let mut stack = vec![start];
        seen[start] = true;
        let (mut c0, mut r0, mut c1, mut r1, mut count) = (COLS, rows, 0, 0, 0);
        while let Some(i) = stack.pop() {
            let (r, c) = (i / COLS, i % COLS);
            (c0, r0, c1, r1) = (c0.min(c), r0.min(r), c1.max(c), r1.max(r));
            count += 1;
            for dr in -1_i32..=1 {
                for dc in -1_i32..=1 {
                    let (nr, nc) = (r as i32 + dr, c as i32 + dc);
                    if nr < 0 || nc < 0 || nr >= rows as i32 || nc >= COLS as i32 {
                        continue;
                    }
                    let j = nr as usize * COLS + nc as usize;
                    if changed[j] && !seen[j] {
                        seen[j] = true;
                        stack.push(j);
                    }
                }
            }
        }
        if count >= 2 {
            boxes.push((
                (c1 - c0 + 1) * (r1 - r0 + 1),
                [
                    c0 as f32 / COLS as f32,
                    r0 as f32 / rows as f32,
                    (c1 + 1) as f32 / COLS as f32,
                    (r1 + 1) as f32 / rows as f32,
                ],
            ));
        }
    }
    boxes.sort_by_key(|b| std::cmp::Reverse(b.0));
    boxes.into_iter().take(8).map(|(_, b)| b).collect()
}
