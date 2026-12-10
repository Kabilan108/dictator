//! dictator: a voice typing daemon for Linux.
//!
//! The crate exposes the daemon building blocks so the binary (and tests) can
//! compose them:
//!
//! - [`cleanup`]: on-device transcript cleanup (Hex Cleanup Tagger v3.1)
//! - [`daemon`]: state machine and orchestration
//! - [`glossary`]: user vocabulary sent to providers that boost terms
//! - [`ipc`]: unix-socket protocol between cli and daemon
//! - [`audio`]: recording and Whisper API transcription
//! - [`typing`]: clipboard + paste simulation
//! - [`notifier`]: D-Bus desktop notifications
//! - [`preview`]: live previews of a running recording on the OSD
//! - [`provider`]: runtime choice of transcription provider
//! - [`visual`]: OSD event stream
//! - [`storage`]: sqlite transcript history
//! - [`utils`]: configuration, paths and logging

pub mod audio;
pub mod cleanup;
pub mod daemon;
pub mod glossary;
pub mod ipc;
pub mod notifier;
pub mod preview;
pub mod provider;
pub mod retry;
pub mod storage;
pub mod typing;
pub mod utils;
pub mod visual;

#[cfg(feature = "gui")]
pub mod gui;
