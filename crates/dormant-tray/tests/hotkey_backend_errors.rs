//! Linux hotkey registration errors with no D-Bus session.

#![cfg(target_os = "linux")]

use dormant_tray::hotkey::{Accelerator, HotkeyError};
use dormant_tray::hotkey_linux::create_linux_registrar;

#[tokio::test]
async fn hotkey_registration_reports_both_missing_backends() {
    const CHILD: &str = "DORMANT_TRAY_BACKEND_TEST_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let result = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "hotkey_registration_reports_both_missing_backends",
            ])
            .env(CHILD, "1")
            .env("DBUS_SESSION_BUS_ADDRESS", "invalid-address")
            .output()
            .expect("run the hotkey backends with an invalid session bus address");
        assert!(
            result.status.success(),
            "{}{}",
            String::from_utf8_lossy(&result.stdout),
            String::from_utf8_lossy(&result.stderr)
        );
        return;
    }

    let accelerator = Accelerator::parse("Meta+F12").unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let result = create_linux_registrar()
        .register_claim(&accelerator, "display", tx)
        .await;
    let is_bus_error = |err: &HotkeyError| matches!(err, HotkeyError::DbusError(detail) if detail.starts_with("session bus:"));
    assert!(
        matches!(&result, Err(HotkeyError::BothBackendsFailed { primary, fallback })
            if is_bus_error(primary) && is_bus_error(fallback)),
        "both concrete backends must report the missing session bus, got {result:?}"
    );
}
