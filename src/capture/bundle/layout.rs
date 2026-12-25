//! Splits a contact sheet into rows.
//!
//! Ported from Hex cf8a0e942 `crates/capture/src/render/sheet_layout.rs`
//! (MIT; see `LICENSE`).

use std::ops::Range;

/// The most frames one search lays out; a longer sheet is laid out in batches.
const MAX_FRAMES: usize = 12;

const MAX_COLUMNS: usize = 6;

/// Partitions `aspects`, in time order, into rows of 1 to 6 frames so that
/// wide and tall crops get about the same area and the whole sheet is near the
/// shape vision models see best.
pub fn plan_rows(aspects: &[f32]) -> Vec<Range<usize>> {
    match aspects {
        [] => return Vec::new(),
        [_] => return std::iter::once(0..1).collect(),
        [a, b] if a + b > 3.6 => return vec![0..1, 1..2],
        [_, _] => return std::iter::once(0..2).collect(),
        _ => {}
    }
    if aspects.len() > MAX_FRAMES {
        return aspects
            .chunks(MAX_FRAMES)
            .enumerate()
            .flat_map(|(batch, chunk)| {
                let skip = batch * MAX_FRAMES;
                plan_rows(chunk)
                    .into_iter()
                    .map(move |row| row.start + skip..row.end + skip)
            })
            .collect();
    }
    let mut search = Search::new(aspects);
    search.extend(0);
    search.best
}

struct Search<'a> {
    aspects: &'a [f32],
    mean_aspect: f32,
    sheet_aspect: f32,
    row_aspect: f32,
    rows: Vec<Range<usize>>,
    best: Vec<Range<usize>>,
    best_cost: f32,
}

impl<'a> Search<'a> {
    fn new(aspects: &'a [f32]) -> Self {
        let total: f32 = aspects.iter().sum();
        let mean_aspect = total / aspects.len() as f32;
        let sheet_aspect = if mean_aspect < 0.7 { 1.05 } else { 1.25 };
        Self {
            aspects,
            mean_aspect,
            sheet_aspect,
            row_aspect: (total * sheet_aspect).sqrt().max(mean_aspect),
            rows: Vec::new(),
            best: Vec::new(),
            best_cost: f32::INFINITY,
        }
    }

    fn extend(&mut self, from: usize) {
        if from == self.aspects.len() {
            let cost = self.cost();
            if cost < self.best_cost {
                self.best_cost = cost;
                self.best.clone_from(&self.rows);
            }
            return;
        }
        for count in 1..=MAX_COLUMNS.min(self.aspects.len() - from) {
            // A lone frame fills the sheet's width, so only a wide one may be.
            if count == 1 && self.aspects[from] < 1.85 {
                continue;
            }
            self.rows.push(from..from + count);
            self.extend(from + count);
            self.rows.pop();
        }
    }

    fn cost(&self) -> f32 {
        let count = self.aspects.len() as f32;
        let row_count = self.rows.len() as f32;
        let row_aspects: Vec<f32> = self
            .rows
            .iter()
            .map(|row| self.aspects[row.clone()].iter().sum())
            .collect();
        let sheet_aspect = 1.0 / row_aspects.iter().map(|a| 1.0 / a).sum::<f32>();

        let areas: Vec<f32> = self
            .rows
            .iter()
            .zip(&row_aspects)
            .flat_map(|(row, a)| self.aspects[row.clone()].iter().map(move |x| x / (a * a)))
            .collect();
        let mean_log = areas.iter().map(|a| a.ln()).sum::<f32>() / count;
        let area_variance = areas
            .iter()
            .map(|a| (a.ln() - mean_log).powi(2))
            .sum::<f32>()
            / count;
        let mut sorted = areas.clone();
        sorted.sort_by(f32::total_cmp);
        let median = (sorted[(sorted.len() - 1) / 2] + sorted[sorted.len() / 2]).max(1e-6) * 0.5;
        let uneven: f32 = areas
            .iter()
            .map(|area| match area / median {
                ratio if ratio < 0.58 => ((0.58 - ratio) / 0.58).powi(2) * 18.0,
                ratio if ratio > 2.3 => ((ratio - 2.3) / 2.3).powi(2) * 4.0,
                _ => 0.0,
            })
            .sum();

        let mean_row_log = row_aspects.iter().map(|a| a.ln()).sum::<f32>() / row_count;
        let mut row_variance = 0.0;
        let mut row_target = 0.0;
        let mut cramped = (self.rows.len().saturating_sub(4)) as f32 * 2.5;
        let mut tie = 0.0;
        for (index, (row, aspect)) in self.rows.iter().zip(&row_aspects).enumerate() {
            row_variance += (aspect.ln() - mean_row_log).powi(2);
            row_target += (aspect / self.row_aspect).ln().powi(2);
            for frame in &self.aspects[row.clone()] {
                let share = frame / aspect * sheet_aspect.min(1.0);
                if share < 0.16 {
                    cramped += ((0.16 - share) / 0.16).powi(2) * 8.0;
                }
            }
            let columns = row.len();
            if self.mean_aspect > 0.75 {
                cramped += columns.saturating_sub(4) as f32 * 2.0;
            }
            if self.mean_aspect > 1.15 {
                cramped += columns.saturating_sub(3) as f32 * 2.0;
            }
            tie += index as f32 * 1e-4 * columns as f32;
        }
        (sheet_aspect / self.sheet_aspect).ln().powi(2) * 1.8
            + area_variance * 8.0
            + uneven
            + row_variance / row_count * 0.6
            + row_target / row_count * 0.4
            + cramped
            + tie
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_frame_is_placed_once_in_order() {
        for count in 0..=26 {
            for aspect in [0.5, 1.0, 1.78, 3.5] {
                let rows = plan_rows(&vec![aspect; count]);
                let placed: Vec<usize> = rows.into_iter().flatten().collect();
                assert_eq!(
                    placed,
                    (0..count).collect::<Vec<_>>(),
                    "{count} of {aspect}"
                );
            }
        }
    }

    #[test]
    fn widescreen_frames_go_two_to_four_to_a_row() {
        for count in 4..=12 {
            let rows = plan_rows(&vec![1.78; count]);
            assert!(
                rows.iter().all(|row| (2..=4).contains(&row.len())),
                "{count}: {rows:?}"
            );
        }
    }
}
