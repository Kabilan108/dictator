//! What the bundle needs from the recorder, as a trait, so it can be tested
//! without a real movie.

use std::path::Path;

use anyhow::Result;

use crate::capture::model::Frame;

/// Decodes a recording. Times are capture time, which is the movie's own.
pub trait Movie: Sync {
    /// The frame on screen at each time, in the order asked. A time past the
    /// end gives the last frame. `max_edge` bounds the longer side; 0 keeps
    /// the full size.
    fn frames_at(&self, movie: &Path, times_ms: &[u64], max_edge: u32) -> Result<Vec<Frame>>;

    fn probe(&self, movie: &Path) -> Result<MovieInfo>;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MovieInfo {
    pub width: u32,
    pub height: u32,
    pub duration_ms: u64,
}
