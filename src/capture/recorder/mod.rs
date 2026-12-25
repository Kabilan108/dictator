//! Records an output region and audio to a movie, and reads movies back.

mod decode;
mod export;
mod ffi;
mod movie;
mod video;

#[cfg(test)]
mod tests;

pub use decode::{AudioInfo, MovieInfo, frames_at, frames_every, probe};
pub use export::export;
pub use video::Encoder;
