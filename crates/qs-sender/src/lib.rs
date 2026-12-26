#![forbid(unsafe_code)]

pub mod config;
pub mod logging;
pub mod server;

#[cfg(target_os = "linux")]
pub mod audio_pw;
#[cfg(target_os = "linux")]
pub mod encoder;
#[cfg(target_os = "linux")]
pub mod pipeline;
#[cfg(target_os = "linux")]
pub mod portal;
#[cfg(target_os = "linux")]
pub mod tui;
