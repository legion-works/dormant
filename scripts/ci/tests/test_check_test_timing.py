import pathlib
import subprocess
import sys
import tempfile
import unittest

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[1]))

import check_test_timing


class CheckTestTimingTests(unittest.TestCase):
    def check_staged(self, path, before, after, *, exempt=False, stage_exemption=True, unstaged=None):
        with tempfile.TemporaryDirectory() as directory:
            root = pathlib.Path(directory)

            def git(*args):
                return subprocess.run(
                    ["git", *args], cwd=root, check=True, text=True, capture_output=True
                ).stdout.strip()

            git("init")
            git("config", "core.quotePath", "true")
            git("config", "user.name", "Timing test")
            git("config", "user.email", "timing@example.test")
            allowlist = root / "scripts/ci/test-sleep-allowlist.tsv"
            allowlist.parent.mkdir(parents=True)
            allowlist.write_text(check_test_timing.ALLOWLIST_HEADER + "\n")
            source = root / path
            source.parent.mkdir(parents=True)
            source.write_text(before)
            git("add", ".")
            git("commit", "-m", "base")

            source.write_text(after)
            git("add", "--", path)
            if unstaged is not None:
                source.write_text(unstaged)
            if exempt:
                with allowlist.open("a") as exemptions:
                    exemptions.write(f"{path}\twaits\tsleep(delay)\tci\treason\tnone\tlater\n")
                if stage_exemption:
                    git("add", "--", str(allowlist.relative_to(root)))
            return subprocess.run(
                [sys.executable, check_test_timing.__file__, "--range", f"HEAD..{git('write-tree')}"],
                cwd=root,
                text=True,
                capture_output=True,
            )

    def test_git_quoted_test_path_is_checked(self):
        path = 'tests/café "screen".rs'
        result = self.check_staged(path, "fn waits() {\n}\n", "fn waits() {\n    sleep(delay);\n}\n")
        self.assertIn(f"{path}:2 (waits): unaudited raw sleep", result.stderr, result.stdout)
        self.assertEqual(result.returncode, 1)

    def test_unstaged_exemption_cannot_allow_staged_sleep(self):
        result = self.check_staged(
            "tests/screen.rs", "fn waits() {\n}\n", "fn waits() {\n    sleep(delay);\n}\n",
            exempt=True, stage_exemption=False,
        )
        self.assertIn("tests/screen.rs:2 (waits): unaudited raw sleep", result.stderr, result.stdout)
        self.assertEqual(result.returncode, 1)

    def test_exemption_cannot_cover_added_copy_of_existing_sleep(self):
        result = self.check_staged(
            "tests/screen.rs",
            "fn waits() {\n    sleep(delay);\n}\n",
            "fn waits() {\n    sleep(delay);\n    sleep(delay);\n}\n",
            exempt=True,
        )
        self.assertIn("tests/screen.rs:3 (waits): duplicate anchor", result.stderr, result.stdout)
        self.assertEqual(result.returncode, 1)

    def test_staged_exemption_allows_one_call_in_path_with_spaces(self):
        path = "tests/big screen.rs"
        before = "fn waits() {\n}\n"
        after = "fn waits() {\n    sleep(delay);\n}\n"
        blocked = self.check_staged(path, before, after)
        self.assertIn(f"{path}:2 (waits): unaudited raw sleep", blocked.stderr, blocked.stdout)
        allowed = self.check_staged(path, before, after, exempt=True)
        self.assertEqual(allowed.returncode, 0, allowed.stderr)

    def test_unstaged_source_cannot_hide_staged_unit_test(self):
        result = self.check_staged(
            "src/lib.rs",
            "#[cfg(test)]\nfn waits() {\n}\n",
            "#[cfg(test)]\nfn waits() {\n    sleep(delay);\n}\n",
            unstaged="fn production() {}\n",
        )
        self.assertIn("src/lib.rs:3 (waits): unaudited raw sleep", result.stderr, result.stdout)
        self.assertEqual(result.returncode, 1)

    def test_added_line_parsing_tracks_new_file_line_numbers(self):
        diff = """diff --git a/crates/example/src/lib.rs b/crates/example/src/lib.rs
--- a/crates/example/src/lib.rs
+++ b/crates/example/src/lib.rs
@@ -7,0 +8,2 @@
+    tokio::time::sleep(Duration::from_secs(1)).await;
+    ok();
"""

        added = check_test_timing.parse_added_lines(diff)

        self.assertEqual(
            added,
            [
                check_test_timing.AddedLine(
                    "crates/example/src/lib.rs",
                    8,
                    "    tokio::time::sleep(Duration::from_secs(1)).await;",
                ),
                check_test_timing.AddedLine("crates/example/src/lib.rs", 9, "    ok();"),
            ],
        )

    def test_anchor_is_stable_when_a_call_moves(self):
        original = "tokio::time::sleep(Duration::from_millis(250)).await;"
        moved = "    tokio::time::sleep( Duration::from_millis(250) ).await;"

        self.assertEqual(
            check_test_timing.normalize_call_anchor(original),
            check_test_timing.normalize_call_anchor(moved),
        )

    def test_cfg_test_range_is_checked_but_production_range_is_not(self):
        source = """fn production() {
    tokio::time::sleep(Duration::from_secs(1)).await;
}

#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn waits_for_device() {
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}
"""
        findings = check_test_timing.find_sleep_calls("crates/example/src/lib.rs", source)

        self.assertEqual([(finding.line, finding.function) for finding in findings], [(9, "waits_for_device")])

    def test_duplicate_function_anchors_are_rejected(self):
        source = """#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn waits_twice() {
        tokio::time::sleep(Duration::from_secs(1)).await;
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}
"""
        path = "crates/example/src/lib.rs"
        findings = check_test_timing.find_sleep_calls(path, source)
        failures = check_test_timing.evaluate_findings(findings, [], {(path, 5), (path, 6)})

        self.assertTrue(any("duplicate anchor" in failure for failure in failures), failures)

    def test_exact_allowlist_record_matches_required_fields(self):
        source = """#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn usb_transport_wait() {
        std::thread::sleep(Duration::from_secs(1));
    }
}
"""
        path = "crates/example/src/lib.rs"
        finding, = check_test_timing.find_sleep_calls(path, source)
        record = check_test_timing.AllowlistRecord(
            finding.path,
            finding.function,
            finding.anchor,
            "ci",
            "outer timeout for a real device",
            "USB serial device",
            "replace when transport exposes a receipt",
        )

        self.assertEqual(check_test_timing.evaluate_findings([finding], [record], {(path, 5)}), [])

    def test_failure_output_names_current_line_and_exact_record_shape(self):
        source = """#[cfg(test)]
mod tests {
    #[tokio::test]
    async fn mqtt_ack() {
        sleep(Duration::from_secs(1)).await;
    }
}
"""
        path = "crates/example/src/lib.rs"
        findings = check_test_timing.find_sleep_calls(path, source)
        failure, = check_test_timing.evaluate_findings(findings, [], {(path, 5)})

        self.assertIn("crates/example/src/lib.rs:5", failure)
        self.assertIn("mqtt_ack", failure)
        self.assertIn("path\tfunction\tanchor\towner\treason\texternal_resource\treplacement_readiness", failure)


if __name__ == "__main__":
    unittest.main()
