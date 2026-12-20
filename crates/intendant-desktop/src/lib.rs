//! Desktop automation, accessibility readers, audio routing, Linux display
//! environment discovery, and the daemon-scoped macOS monitor/window broker.

pub(crate) use intendant_core::autonomy;
pub(crate) use intendant_core::error;
pub(crate) use intendant_display as display;
#[cfg(target_os = "linux")]
pub(crate) use intendant_display::x11_input;
pub(crate) use intendant_platform::platform;
#[allow(unused_imports)]
pub(crate) use intendant_platform::vision;

pub mod atspi_read;
pub mod audio_routing;
#[cfg(target_os = "macos")]
pub mod ax;
pub mod computer_use;
pub mod cu_observation;
pub mod cu_readiness;
pub mod linux_display_env;
pub mod macos_monitor;
pub mod windows_uia;
