//! Probe modules — one file per probe category.
//!
//! Each module mirrors the convention: config, mqtt, ha, usb, ddcci, samsung.

pub mod config;
pub mod ddcci;
pub mod ha;
pub mod input_filter;
#[cfg(target_os = "macos")]
pub mod macos_display_catalog;
pub mod macos_display_sleep;
pub mod macos_idle;
pub mod macos_power;
pub mod macos_power_off;
pub mod mqtt;
pub mod samsung;
pub mod usb;
pub mod wear_sampling;
pub mod windows_idle;

fn before_deadline(now: tokio::time::Instant, deadline: tokio::time::Instant) -> bool {
    now < deadline
}

#[cfg(test)]
mod tests {
    use super::before_deadline;
    use std::time::Duration;
    use tokio::time::Instant;

    #[test]
    fn sensor_probe_does_not_poll_at_its_deadline() {
        let now = Instant::now();
        let later = now + Duration::from_secs(1);
        assert!(before_deadline(now, later));
        assert!(!before_deadline(later, now));
        assert!(
            !before_deadline(now, now),
            "a zero-budget poll is not allowed"
        );
    }
}
