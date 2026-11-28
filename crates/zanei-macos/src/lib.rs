//! Native macOS collectors and permission diagnostics.

#[cfg(target_os = "macos")]
pub mod app_directory;
#[cfg(target_os = "macos")]
pub mod audio_input;
#[cfg(target_os = "macos")]
pub mod ax;
#[cfg(target_os = "macos")]
pub mod browser_context;
#[cfg(target_os = "macos")]
pub mod capture_policy;
#[cfg(target_os = "macos")]
pub mod chrome;
#[cfg(target_os = "macos")]
pub mod content_snapshot;
#[cfg(target_os = "macos")]
pub mod eventtap;
#[cfg(target_os = "macos")]
pub mod focus_context;
#[cfg(target_os = "macos")]
mod focused_field;
#[cfg(target_os = "macos")]
pub mod host_time;
mod input_source;
#[cfg(target_os = "macos")]
pub mod main_run_loop;
#[cfg(target_os = "macos")]
pub mod permission;
#[cfg(target_os = "macos")]
mod secure_input;
#[cfg(target_os = "macos")]
pub mod store_key;
#[cfg(target_os = "macos")]
mod text_capture;
#[cfg(target_os = "macos")]
mod trace;
#[cfg(target_os = "macos")]
pub mod workspace;

#[cfg(target_os = "macos")]
pub use capture_policy::{CaptureDecision, CapturePolicy};
#[cfg(target_os = "macos")]
pub use secure_input::{SecureInputMonitor, SecureInputMonitorError, SecureInputProbe};
#[cfg(target_os = "macos")]
pub use text_capture::{
    InputAuthorizationPublisher, InputAuthorizations, input_authorization_channel,
};

// The crate denies unsafe code everywhere except this private native boundary.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod ffi;
