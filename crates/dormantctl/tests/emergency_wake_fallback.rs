#![cfg(target_os = "linux")]

use std::time::Duration;

use assert_cmd::cargo::cargo_bin_cmd;

#[test]
fn emergency_wake_reports_success_and_build_failure_in_direct_fallback() {
    for (settings, summary, row, warning) in [
        (
            "controllers = [\"command\"]\nmodes = [\"power_off\"]\nblank_command = \"true\"\nwake_command = \"true\"\n",
            "1/1 displays woke",
            "✓ desk ok",
            false,
        ),
        (
            "controllers = []\n",
            "0/1 displays woke",
            "✗ desk failed: no controllers configured (empty chain)",
            true,
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        std::fs::write(
            &config,
            format!("config_version = 1\n[displays.desk]\nblank_mode = \"power_off\"\n{settings}"),
        )
        .unwrap();
        let output = cargo_bin_cmd!("dormantctl")
            .arg("--socket")
            .arg(dir.path().join("absent.sock"))
            .arg("emergency-wake")
            .arg("--config")
            .arg(config)
            .arg("--credentials")
            .arg(dir.path().join("absent.toml"))
            .timeout(Duration::from_secs(5))
            .output()
            .unwrap();

        let stdout = String::from_utf8(output.stdout).unwrap();
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(
            output.status.success(),
            "direct wake must report its result, even with no display woken: {stderr}"
        );
        assert!(
            stdout.contains(&format!(
                "emergency-wake (direct hardware (fallback)): {summary}"
            )),
            "direct wake must print the fallback summary: {stdout}"
        );
        assert!(stdout.contains(row), "fallback must print {row}: {stdout}");
        assert_eq!(
            stderr.contains("warning: 1 display(s) did not wake"),
            warning,
            "the fallback must warn with the exact number of failed displays: {stderr}"
        );
        assert!(
            warning || !stderr.contains("display(s) did not wake"),
            "all-success fallback must not warn: {stderr}"
        );
    }
}
