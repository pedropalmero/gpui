#![cfg(target_os = "macos")]
//! Runs a GPUI application inside a terminal, instead of in a window of its own.
//!
//! Frames are rendered offscreen with Metal and shown with the Kitty graphics protocol. Keys and
//! the mouse arrive through the Kitty keyboard protocol and SGR-Pixels mouse reports. Everything
//! that isn't about windows is left to [`gpui_platform_macos::MacPlatform`].

mod input;
mod platform;
mod presenter;
mod terminal;
mod window;

pub use platform::TerminalPlatform;
pub use presenter::{FrameStats, frame_stats};
