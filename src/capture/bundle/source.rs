//! What the bundle needs from the recorder and the analysis, as traits, so
//! this part neither links FFmpeg nor depends on how marks are found.

use std::path::Path;

use anyhow::Result;

use crate::capture::model::{Autocrop, Frame, Keyframe, Mark, Session, Target, Transcript};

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

/// Chooses what to show of a recording.
pub trait Analyze: Sync {
    fn sampling(&self) -> Sampling;

    fn start(&self, target: &Target) -> Box<dyn Sampler>;
}

/// The small frames an analysis looks at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Sampling {
    pub step_ms: u64,
    /// The longer side to scale them down to.
    pub max_edge: u32,
}

/// One recording being analysed. Samples are pushed as they are decoded, so
/// a long recording is never in memory at once.
pub trait Sampler {
    /// Frames come in time order.
    fn push(&mut self, frame: &Frame);

    /// The files the keyframes and marks name are only links between the
    /// two; the bundle picks the final names.
    fn finish(self: Box<Self>, session: &Session, transcript: &Transcript) -> Result<Analysis>;
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Analysis {
    pub marks: Vec<Mark>,
    /// `crop` is set on those worth cropping.
    pub keyframes: Vec<Keyframe>,
    pub autocrop: Option<Autocrop>,
}
