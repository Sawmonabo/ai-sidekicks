//! The built `sidekicks` program, run as a person's shell runs it.
//!
//! The daemon start and data mode fixtures use an explicit isolated home. The macOS install
//! fixtures exercise service registration and the login keychain.

#[cfg(target_os = "macos")]
mod daemon_install;
mod daemon_start;
mod data_modes;
mod helpers;
