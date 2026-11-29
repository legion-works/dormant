//! Linux tray startup checks with no desktop session.

#![cfg(target_os = "linux")]

use std::process::Command;

#[test]
fn startup_does_not_report_success_without_a_session_bus() {
    let result = Command::new(env!("CARGO_BIN_EXE_dormant-tray"))
        .env("DBUS_SESSION_BUS_ADDRESS", "invalid-address")
        .output()
        .expect("run dormant-tray with an invalid session bus address");

    assert!(
        !result.status.success(),
        "the Linux tray must exit with an error if it cannot start its status item"
    );
}
