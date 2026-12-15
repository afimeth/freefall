//! Freefall client for Android devices over adb: one process on msi joins the
//! fleet once per Android device.
//!
//! This crate owns the shared contract (`device.rs`, `adb.rs`, `testing.rs`),
//! the config parser, the per-device supervisor and the command line entry.
//! The capture, input and UI-tree backends live in their own modules and are
//! wired into [`device_setup`] once they land.

pub mod adb;
pub mod config;
pub mod device;
pub mod testing;

pub const CLIENT_NAME: &str = "freefall-android/0.1";
