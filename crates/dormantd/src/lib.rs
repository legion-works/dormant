//! dormant daemon library.
//!
//! Wires configuration → sensors → zones → rules → displays, with post-probe
//! display validation, hot config reload, and a user-activity inhibitor. The
//! `dormantd` binary is a thin wrapper over [`app::App`].

pub mod active_sampler;
pub mod activity_follow;
pub mod app;
mod audio_policy;
pub mod audio_source;
pub mod boot;
pub mod boot_guard;
pub mod screencast_consent;

mod coordination_poll;
pub mod direct_switch;
#[cfg(target_os = "linux")]
pub mod evdev_idle;
pub mod filtered_activity;
pub mod gamma_recovery;
pub mod hooks;
pub mod idle_observation;
pub mod idle_source;
pub mod inhibit_activity;
pub mod inhibit_audio;
#[cfg(all(test, target_os = "linux"))]
mod inhibitor_test_trace;
mod input_lock;
pub mod ipc;
#[cfg(windows)]
mod ipc_pipe_security;
pub mod logging;
#[cfg(target_os = "macos")]
pub mod macos_input_filter;

pub mod macos_idle;
pub mod notifier;
pub mod reload;
#[cfg(feature = "render")]
mod retry_render_sink;
pub mod sd_notify;
pub mod single_instance;
pub mod state_publisher;
mod wake_hooks;
mod watchdog_schedule;
pub mod wear_tracker;
pub mod windows_idle;
