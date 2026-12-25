//! Writes and reads bundles: transcript, frames, contact sheet and summary.

mod canvas;
mod layout;
mod marks;
mod pipeline;
mod render;
mod source;
mod speech;
mod store;
mod summary;
mod text;
mod transcript;
mod zoom;

#[cfg(test)]
pub(crate) mod fixture;
#[cfg(test)]
mod mock;

pub use canvas::Canvas;
pub use marks::{MarkEntry, find_mark, mark_entries};
pub use pipeline::{Built, Request, Tools, build};
pub use render::MODEL_MAX_EDGE;
pub use source::{Analysis, Analyze, Movie, MovieInfo, Sampler, Sampling};
pub use store::{Bundle, Library};
pub use summary::{agent_text, header_target, summary_markdown};
pub use text::{format_clock, parse_clock_ms};
pub use transcript::Narrator;
pub use zoom::{DEFAULT_FRAMES, Focus, FrameRange, MAX_CELLS, Zoom, ZoomOptions, frames, zoom};
