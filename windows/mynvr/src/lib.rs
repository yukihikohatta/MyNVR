//! The Windows layer of MyNVR.
//!
//! MyNVR's core is Frigate's Python code. This crate replaces the parts that
//! the container image provides on Linux: s6-overlay, which starts and
//! supervises the services, nginx with nginx-vod-module, which serves the web
//! UI, the API and recordings as HLS, and the icon next to the clock that runs
//! MyNVR in the background.

pub mod cli;
pub mod files;
pub mod gateway;
pub mod launcher;
pub mod logs;
pub mod mp4;
pub mod paths;
pub mod settings;
pub mod tls;
pub mod tray;
pub mod vod;
pub mod win;
