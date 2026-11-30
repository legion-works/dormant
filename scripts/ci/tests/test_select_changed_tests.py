import contextlib
import io
import json
import pathlib
import subprocess
import sys
import tempfile
import unittest
import unittest.mock

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parents[1]))

import select_changed_tests


def metadata_fixture() -> str:
    return json.dumps(
        {
            "packages": [
                {
                    "name": "example",
                    "manifest_path": "/repo/crates/example/Cargo.toml",
                    "targets": [
                        {
                            "name": "example",
                            "kind": ["lib"],
                            "src_path": "/repo/crates/example/src/lib.rs",
                        },
                        {
                            "name": "alpha",
                            "kind": ["test"],
                            "src_path": "/repo/crates/example/tests/alpha.rs",
                        },
                        {
                            "name": "beta",
                            "kind": ["test"],
                            "src_path": "/repo/crates/example/tests/beta.rs",
                        },
                        {
                            "name": "renamed",
                            "kind": ["test"],
                            "src_path": "/repo/crates/example/tests/renamed.rs",
                        },
                    ],
                },
                {
                    "name": "tool",
                    "manifest_path": "/repo/crates/tool/Cargo.toml",
                    "targets": [
                        {
                            "name": "tool",
                            "kind": ["bin"],
                            "src_path": "/repo/crates/tool/src/main.rs",
                        }
                    ],
                },
                {
                    "name": "hybrid",
                    "manifest_path": "/repo/crates/hybrid/Cargo.toml",
                    "targets": [
                        {
                            "name": "hybrid",
                            "kind": ["lib"],
                            "src_path": "/repo/crates/hybrid/src/lib.rs",
                        },
                        {
                            "name": "hybrid",
                            "kind": ["bin"],
                            "src_path": "/repo/crates/hybrid/src/main.rs",
                        },
                    ],
                },
            ]
        }
    )


def diff(
    path: str,
    old_hunk: str,
    new_hunk: str,
    lines: str = "",
    header: str = "fn checks_value()",
) -> str:
    return f"""diff --git a/{path} b/{path}
--- a/{path}
+++ b/{path}
@@ -{old_hunk} +{new_hunk} @@ {header}
{lines}
"""


class SelectChangedTestsTests(unittest.TestCase):
    def setUp(self):
        self.metadata = select_changed_tests.parse_metadata(metadata_fixture(), pathlib.Path("/repo"))

    def assert_targets(self, change: str, expected: list[tuple[str, str, str]]):
        selected = select_changed_tests.select_targets(change, self.metadata, "linux")
        self.assertEqual(
            [(target.package, target.kind, target.name) for target in selected], expected
        )

    def test_top_level_integration_test_maps_to_its_target(self):
        change = diff(
            "crates/example/tests/alpha.rs",
            "8,0",
            "8,1",
            "+assert!(ready());",
        )

        self.assert_targets(change, [("example", "test", "alpha")])

    def test_cfg_test_range_maps_to_library_target(self):
        change = diff(
            "crates/example/src/lib.rs",
            "12,1",
            "12,1",
            "-    assert_eq!(old(), 1);\n+    assert_eq!(new(), 1);",
            "mod tests",
        )

        self.assert_targets(change, [("example", "lib", "example")])

    def test_existing_test_body_hunk_maps_to_library_target(self):
        change = diff(
            "crates/example/src/lib.rs",
            "18,1",
            "18,1",
            "-    assert_eq!(old(), 1);\n+    assert_eq!(new(), 1);",
            "fn test_existing_behavior()",
        )

        self.assert_targets(change, [("example", "lib", "example")])

    def test_ordinary_named_unit_test_body_uses_enclosing_source(self):
        change = diff(
            "crates/example/src/lib.rs",
            "18,1",
            "18,1",
            "-    assert_eq!(old(), 1);\n+    assert_eq!(new(), 1);",
            "fn resolve_socket_path_from_config()",
        )
        source = """#[cfg(test)]
mod tests {
    #[test]
    fn resolve_socket_path_from_config() {
        assert_eq!(new(), 1);
    }
}
"""

        selected = select_changed_tests.select_targets(
            change,
            self.metadata,
            "linux",
            {"crates/example/src/lib.rs": (source, source)},
        )

        self.assertEqual([(target.package, target.kind, target.name) for target in selected], [("example", "lib", "example")])

    def test_bin_owned_nested_module_selects_binary_target(self):
        change = diff(
            "crates/hybrid/src/cmd_doctor.rs",
            "18,1",
            "18,1",
            "-    assert_eq!(old(), 1);\n+    assert_eq!(new(), 1);",
            "fn checks_status()",
        )
        sources = {
            "crates/hybrid/src/main.rs": ("mod cmd_doctor;", "mod cmd_doctor;"),
            "crates/hybrid/src/lib.rs": ("pub fn library() {}", "pub fn library() {}"),
            "crates/hybrid/src/cmd_doctor.rs": ("#[cfg(test)] mod tests {}", "#[cfg(test)] mod tests {}"),
        }

        selected = select_changed_tests.select_targets(change, self.metadata, "linux", sources)

        self.assertEqual([(target.package, target.kind, target.name) for target in selected], [("hybrid", "bin", "hybrid")])

    def test_cfg_test_range_maps_to_binary_target_when_no_library_exists(self):
        change = diff(
            "crates/tool/src/main.rs",
            "4,0",
            "4,1",
            "+#[test]",
            "fn cli_works()",
        )

        self.assert_targets(change, [("tool", "bin", "tool")])

    def test_nested_support_module_maps_every_integration_target(self):
        change = diff(
            "crates/example/tests/support/helpers.rs",
            "1,0",
            "1,1",
            "+pub fn helper() {}",
        )

        self.assert_targets(
            change,
            [
                ("example", "test", "alpha"),
                ("example", "test", "beta"),
                ("example", "test", "renamed"),
            ],
        )

    def test_deleted_integration_test_line_maps_its_containing_target(self):
        change = """diff --git a/crates/example/tests/alpha.rs b/crates/example/tests/alpha.rs
--- a/crates/example/tests/alpha.rs
+++ b/crates/example/tests/alpha.rs
@@ -1,1 +0,0 @@ fn removed_case()
-#[test]
"""

        self.assert_targets(change, [("example", "test", "alpha")])

    def test_deleted_integration_test_file_selects_nothing(self):
        change = """diff --git a/crates/example/tests/alpha.rs b/crates/example/tests/alpha.rs
deleted file mode 100644
--- a/crates/example/tests/alpha.rs
+++ /dev/null
@@ -1,3 +0,0 @@ fn checks_value()
-#[test]
-fn checks_value() {
-}
"""
        source_files = {"crates/example/tests/alpha.rs": ("#[test]\nfn checks_value() {\n}\n", None)}

        selected = select_changed_tests.select_targets(change, self.metadata, "linux", source_files)

        self.assertEqual(selected, [])

    def test_renamed_integration_test_with_sources_still_resolves_to_new_target(self):
        change = """diff --git a/crates/example/tests/alpha.rs b/crates/example/tests/renamed.rs
similarity index 90%
rename from crates/example/tests/alpha.rs
rename to crates/example/tests/renamed.rs
--- a/crates/example/tests/alpha.rs
+++ b/crates/example/tests/renamed.rs
@@ -3,1 +3,1 @@ fn checks_value()
-assert!(old());
+assert!(new());
"""
        source_files = {
            "crates/example/tests/alpha.rs": ("fn checks_value() { assert!(old()); }", None),
            "crates/example/tests/renamed.rs": ("fn checks_value() { assert!(old()); }", "fn checks_value() { assert!(new()); }"),
        }

        selected = select_changed_tests.select_targets(change, self.metadata, "linux", source_files)

        self.assertEqual([(t.package, t.kind, t.name) for t in selected], [("example", "test", "renamed")])

    def test_missing_target_for_existing_integration_test_still_raises(self):
        change = """diff --git a/crates/example/tests/gamma.rs b/crates/example/tests/gamma.rs
--- a/crates/example/tests/gamma.rs
+++ b/crates/example/tests/gamma.rs
@@ -1,0 +1,3 @@ fn new_test()
+#[test]
+fn new_test() {
+}
"""
        source_files = {"crates/example/tests/gamma.rs": ("", "#[test]\nfn new_test() {\n}\n")}

        with self.assertRaisesRegex(select_changed_tests.SelectionError, "gamma.rs.*absent from cargo metadata"):
            select_changed_tests.select_targets(change, self.metadata, "linux", source_files)

    def test_renamed_integration_test_uses_old_path(self):
        change = """diff --git a/crates/example/tests/alpha.rs b/crates/example/tests/renamed.rs
similarity index 90%
rename from crates/example/tests/alpha.rs
rename to crates/example/tests/renamed.rs
--- a/crates/example/tests/alpha.rs
+++ b/crates/example/tests/renamed.rs
@@ -3,1 +3,1 @@ fn checks_value()
-assert!(old());
+assert!(new());
"""

        self.assert_targets(change, [("example", "test", "renamed")])

    def test_macos_vendor_test_change_selects_standalone_manifest(self):
        change = diff(
            "vendor/ddc-macos/src/arm.rs",
            "490,1",
            "490,1",
            "-#[test]\n+#[test]",
            "fn raw_packet()",
        )

        selected = select_changed_tests.select_targets(change, self.metadata, "macos")

        self.assertEqual([(target.package, target.kind, target.name) for target in selected], [("ddc-macos", "lib", "ddc-macos")])
        self.assertEqual(selected[0].manifest_path, "vendor/ddc-macos/Cargo.toml")

    def test_linux_skips_macos_only_vendor_target(self):
        change = diff(
            "vendor/ddc-macos/src/arm.rs",
            "490,1",
            "490,1",
            "+#[test]",
            "fn raw_packet()",
        )

        self.assertEqual(select_changed_tests.select_targets(change, self.metadata, "linux"), [])

    def test_linux_only_integration_target_is_skipped_on_macos(self):
        change = diff(
            "crates/example/tests/alpha.rs",
            "8,1",
            "8,1",
            "-assert!(old());\n+assert!(new());",
            "fn checks_value()",
        )
        source = "#![cfg(target_os = \"linux\")]\n#[test]\nfn checks_value() {}\n"

        selected = select_changed_tests.select_targets(
            change,
            self.metadata,
            "macos",
            {"crates/example/tests/alpha.rs": (source, source)},
        )

        self.assertEqual(selected, [])

    def test_support_module_skips_integration_targets_gated_off_the_platform(self):
        # A support change selects every integration target; a target that is
        # compiled only on Linux has zero tests on macOS and is not selected there.
        change = diff(
            "crates/example/tests/support/helpers.rs",
            "1,0",
            "1,1",
            "+pub fn helper() {}",
        )
        linux_only = "#![cfg(target_os = \"linux\")]\n#[test]\nfn checks_value() {}\n"
        portable = "#[test]\nfn checks_value() {}\n"
        sources = {
            "crates/example/tests/alpha.rs": (None, linux_only),
            "crates/example/tests/beta.rs": (None, portable),
            "crates/example/tests/renamed.rs": (None, portable),
        }

        on_macos = select_changed_tests.select_targets(change, self.metadata, "macos", sources)
        on_linux = select_changed_tests.select_targets(change, self.metadata, "linux", sources)

        self.assertEqual([target.name for target in on_macos], ["beta", "renamed"])
        self.assertEqual([target.name for target in on_linux], ["alpha", "beta", "renamed"])

    def test_no_change_selects_nothing(self):
        self.assertEqual(select_changed_tests.select_targets("", self.metadata, "linux"), [])

    def test_unmappable_test_path_fails_loudly(self):
        change = diff("examples/tests/forgotten.rs", "1,0", "1,1", "+#[test]")

        with self.assertRaisesRegex(select_changed_tests.SelectionError, "examples/tests/forgotten.rs.*unmappable"):
            select_changed_tests.select_targets(change, self.metadata, "linux")

    def test_lib_owned_nested_module_selects_library_target(self):
        # A changed module reached only from the library root (`pub mod menu`)
        # maps to --lib, not --bin, when both roots are available to the
        # ownership walk. This is the dormant-tray shape: menu.rs is `pub mod
        # menu` in lib.rs and unreached by main.rs (which `use`s the crate).
        change = diff(
            "crates/hybrid/src/menu.rs",
            "18,1",
            "18,1",
            "-    assert_eq!(old(), 1);\n+    assert_eq!(new(), 1);",
            "fn checks_menu()",
        )
        sources = {
            "crates/hybrid/src/main.rs": ("fn main() {}", "fn main() {}"),
            "crates/hybrid/src/lib.rs": ("pub mod menu;", "pub mod menu;"),
            "crates/hybrid/src/menu.rs": ("#[cfg(test)] mod tests {}", "#[cfg(test)] mod tests {}"),
        }

        selected = select_changed_tests.select_targets(change, self.metadata, "linux", sources)

        self.assertEqual([(target.package, target.kind, target.name) for target in selected], [("hybrid", "lib", "hybrid")])

    def test_nextest_commands_for_manifest_path_target_uses_repo_config(self):
        target = select_changed_tests.Target("ddc-macos", "lib", "ddc-macos", "vendor/ddc-macos/Cargo.toml")

        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            (root / ".config").mkdir()
            (root / ".config" / "nextest.toml").write_text("[profile.ci]\n")
            list_cmd, run_cmd, env = select_changed_tests.nextest_commands(target, 3, root)

        self.assertIn("--config-file", list_cmd)
        # CARGO_TARGET_DIR is deliberately NOT set: nextest resolves the JUnit
        # report relative to the manifest workspace root, so redirecting build
        # artifacts to the repo target/ would split the report away from where
        # _copy_junit looks.
        self.assertEqual(env, {})
        self.assertIn("--config-file", run_cmd)
        self.assertIn("--stress-count", run_cmd)

    def test_copy_junit_source_follows_manifest_workspace_root(self):
        # Regression: for a --manifest-path target in a separate workspace (the
        # vendored ddc-macos fork), nextest writes JUnit to that workspace's own
        # target/, not the repo target/ and not CARGO_TARGET_DIR. _copy_junit must
        # look at the manifest workspace root, or it reports "nextest did not
        # produce ..." and the job exits nonzero even though every test passed.
        root = pathlib.Path("/repo")
        manifest_target = select_changed_tests.Target("ddc-macos", "lib", "ddc-macos", "vendor/ddc-macos/Cargo.toml")
        workspace_target = select_changed_tests.Target("dormant-core", "lib", "dormant-core")

        self.assertEqual(
            select_changed_tests._manifest_workspace_root(root, manifest_target),
            pathlib.Path("/repo/vendor/ddc-macos"),
        )
        self.assertEqual(select_changed_tests._manifest_workspace_root(root, workspace_target), root)

    def test_nextest_commands_for_workspace_target_has_no_extra_config(self):
        target = select_changed_tests.Target("dormant-core", "lib", "dormant-core")

        list_cmd, run_cmd, env = select_changed_tests.nextest_commands(target, 5, pathlib.Path("/repo"))

        self.assertNotIn("--config-file", list_cmd)
        self.assertEqual(env, {})

    def test_load_source_files_loads_crate_roots_for_ownership(self):
        # Regression: a changed non-root file whose crate roots (lib.rs/main.rs)
        # are NOT in the diff must still resolve to its owning target. Before the
        # fix, load_source_files only loaded changed files, so the ownership walk
        # had no roots and fell back to every candidate (selecting a zero-test
        # --bin alongside the --lib that owns the tests).
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            subprocess.run(["git", "init", "-q"], cwd=root, check=True)
            subprocess.run(["git", "config", "user.email", "t@t"], cwd=root, check=True)
            subprocess.run(["git", "config", "user.name", "t"], cwd=root, check=True)
            src = root / "crates/hybrid/src"
            src.mkdir(parents=True)
            (src / "lib.rs").write_text("pub mod menu;\n")
            (src / "main.rs").write_text("fn main() {}\n")
            (src / "menu.rs").write_text("pub fn m() {}\n")
            subprocess.run(["git", "add", "-A"], cwd=root, check=True)
            subprocess.run(["git", "commit", "-q", "-m", "base"], cwd=root, check=True)
            base = subprocess.run(["git", "rev-parse", "HEAD"], cwd=root, text=True, capture_output=True, check=True).stdout.strip()
            (src / "menu.rs").write_text("pub fn m() {}\n#[cfg(test)] mod tests { #[test] fn t() {} }\n")
            subprocess.run(["git", "add", "-A"], cwd=root, check=True)
            subprocess.run(["git", "commit", "-q", "-m", "head"], cwd=root, check=True)
            head = subprocess.run(["git", "rev-parse", "HEAD"], cwd=root, text=True, capture_output=True, check=True).stdout.strip()
            diff = subprocess.run(["git", "diff", "--unified=0", f"{base}..{head}"], cwd=root, text=True, capture_output=True, check=True).stdout
            metadata_json = json.dumps({"packages": [{
                "name": "hybrid",
                "manifest_path": str(root / "crates/hybrid/Cargo.toml"),
                "targets": [
                    {"name": "hybrid", "kind": ["lib"], "src_path": str(src / "lib.rs")},
                    {"name": "hybrid", "kind": ["bin"], "src_path": str(src / "main.rs")},
                ],
            }]})
            metadata = select_changed_tests.parse_metadata(metadata_json, root)

            sources = select_changed_tests.load_source_files(root, base, head, diff, metadata)

            self.assertIn("crates/hybrid/src/lib.rs", sources)
            self.assertIn("crates/hybrid/src/main.rs", sources)
            self.assertIn("crates/hybrid/src/menu.rs", sources)
            selected = select_changed_tests.select_targets(diff, metadata, "linux", sources)
            self.assertEqual([(t.package, t.kind, t.name) for t in selected], [("hybrid", "lib", "hybrid")])

    def test_junit_destination_includes_target_kind(self):
        root = pathlib.Path("/repo")

        library = select_changed_tests.junit_destination(root, select_changed_tests.Target("dormantctl", "lib", "dormantctl"))
        binary = select_changed_tests.junit_destination(root, select_changed_tests.Target("dormantctl", "bin", "dormantctl"))

        self.assertEqual(library, root / "target/nextest/changed/dormantctl-lib-dormantctl.xml")
        self.assertEqual(binary, root / "target/nextest/changed/dormantctl-bin-dormantctl.xml")

    def test_run_targets_skips_ignored_only_target(self):
        """A target with only #[ignore] tests skips gracefully, exit 0."""
        target = select_changed_tests.Target("example", "test", "ignored-only")

        # First list (no --run-ignored) returns empty.
        # Second list (--run-ignored all) returns non-empty.
        def fake_run(cmd, **kwargs):
            if "--run-ignored" in cmd and "all" in cmd:
                return subprocess.CompletedProcess(cmd, 0, stdout="ignored-target::ignored_test", stderr="")
            if "list" in cmd:
                return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")
            # Should not reach run command for skipped target
            return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            with unittest.mock.patch.object(subprocess, "run", side_effect=fake_run):
                result = select_changed_tests.run_targets(root, [target], 1)
            self.assertEqual(result, 0)

    def test_run_targets_fails_genuinely_empty_integration_target(self):
        """An empty INTEGRATION target still fails: it exists only to hold tests."""
        target = select_changed_tests.Target("example", "test", "buggy-filter")

        # Both list calls return empty — the selection is wrong for this kind.
        def fake_run(cmd, **kwargs):
            return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            with unittest.mock.patch.object(subprocess, "run", side_effect=fake_run):
                result = select_changed_tests.run_targets(root, [target], 1)
            self.assertEqual(result, 1)

    def test_run_targets_skips_test_free_bin_target(self):
        """A bin target with no test code is legitimate, not a selection failure.

        crates/dormant-tray/src/main.rs carries no #[cfg(test)] code, so
        `-p dormant-tray --bin dormant-tray` lists zero tests. That previously
        returned 1 and failed changed-test-stress on every dormant-tray change,
        even with all 120 lib tests passing three stress iterations.
        """
        target = select_changed_tests.Target("dormant-tray", "bin", "dormant-tray")

        def fake_run(cmd, **kwargs):
            return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            with unittest.mock.patch.object(subprocess, "run", side_effect=fake_run):
                result = select_changed_tests.run_targets(root, [target], 1)
            self.assertEqual(result, 0)

    def test_run_targets_skips_test_free_lib_target(self):
        """Same for a lib target — a crate may hold only integration tests."""
        target = select_changed_tests.Target("example", "lib", "example")

        def fake_run(cmd, **kwargs):
            return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            with unittest.mock.patch.object(subprocess, "run", side_effect=fake_run):
                result = select_changed_tests.run_targets(root, [target], 1)
            self.assertEqual(result, 0)

    def _run_with_failed_ignored_listing(self, target):
        """First listing succeeds and is empty; the --run-ignored listing fails."""

        def fake_run(cmd, **kwargs):
            if "--run-ignored" in cmd:
                return subprocess.CompletedProcess(cmd, 101, stdout="", stderr="error: interrupted")
            return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

        stderr = io.StringIO()
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            with unittest.mock.patch.object(subprocess, "run", side_effect=fake_run), contextlib.redirect_stderr(stderr):
                result = select_changed_tests.run_targets(root, [target], 1)
        return result, stderr.getvalue()

    def test_run_targets_fails_bin_target_when_ignored_listing_fails(self):
        """A failed --run-ignored listing is not proof that a bin target has no tests."""
        result, stderr = self._run_with_failed_ignored_listing(
            select_changed_tests.Target("dormant-tray", "bin", "dormant-tray")
        )
        self.assertEqual(result, 101)
        self.assertNotIn("has no tests; skipping", stderr)

    def test_run_targets_fails_lib_target_when_ignored_listing_fails(self):
        """Same for a lib target."""
        result, stderr = self._run_with_failed_ignored_listing(
            select_changed_tests.Target("example", "lib", "example")
        )
        self.assertEqual(result, 101)
        self.assertNotIn("has no tests; skipping", stderr)

    def test_run_targets_prints_target_summary(self):
        """The summary line counts every target, so a skipped one stays visible."""
        targets = [
            select_changed_tests.Target("example", "test", "alpha"),
            select_changed_tests.Target("dormant-tray", "bin", "dormant-tray"),
        ]

        def fake_run(cmd, **kwargs):
            if "list" in cmd and "alpha" in cmd:
                return subprocess.CompletedProcess(cmd, 0, stdout="alpha::test_one", stderr="")
            return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

        stderr = io.StringIO()
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            with unittest.mock.patch.object(subprocess, "run", side_effect=fake_run), unittest.mock.patch.object(
                select_changed_tests, "_copy_junit", side_effect=lambda root, target: root / "report.xml"
            ), contextlib.redirect_stderr(stderr):
                result = select_changed_tests.run_targets(root, targets, 1)
        self.assertEqual(result, 0)
        self.assertIn("TARGETS reached 2/2; stressed 1; skipped 1; failed 0", stderr.getvalue())

    def test_run_targets_normal_target_unaffected(self):
        """A normal target with runnable tests is not affected by the ignored check."""
        target = select_changed_tests.Target("example", "test", "alpha")

        def fake_run(cmd, **kwargs):
            if "list" in cmd:
                return subprocess.CompletedProcess(cmd, 0, stdout="alpha::test_one\nalpha::test_two", stderr="")
            if "run" in cmd:
                return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")
            return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

        dummy_path = pathlib.Path("/dev/null")
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            with unittest.mock.patch.object(subprocess, "run", side_effect=fake_run), \
                 unittest.mock.patch.object(select_changed_tests, "_copy_junit", return_value=dummy_path):
                result = select_changed_tests.run_targets(root, [target], 1)
            self.assertEqual(result, 0)


if __name__ == "__main__":
    unittest.main()
