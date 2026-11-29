import gzip
import hashlib
import os
import pathlib
import subprocess
import tempfile
import unittest


ROOT = pathlib.Path(__file__).resolve().parents[3]
APT_INSTALL = ROOT / "scripts/ci/apt_install.sh"
RELEASE = "mirror_dists_noble_InRelease"
PACKAGES = "mirror_dists_noble_main_binary-amd64_Packages"
VARIANT_PACKAGES = "mirror_dists_noble_main_binary-amd64v3_Packages"
EXTRA_PACKAGES = "mirror_dists_noble_universe_binary-amd64_Packages"
ARCHIVE = "example_1%3a2.0_amd64.deb"
VENDOR_RELEASE = "vendor_dists_noble_InRelease"
VENDOR_PACKAGES = "vendor_dists_noble_main_binary-amd64_Packages"
VENDOR_ARCHIVE = "vendor_1_amd64.deb"
KEY_HEADER = "-----BEGIN PGP " + "PUBLIC KEY BLOCK-----"
KEY_FOOTER = "-----END PGP " + "PUBLIC KEY BLOCK-----"


def package_record(package, version, content):
    return (f"Package: {package}\nVersion: {version}\nArchitecture: amd64\n"
            f"Size: {len(content)}\nSHA256: {hashlib.sha256(content).hexdigest()}\n\n").encode()


def signed_release(indexes, signature):
    checksums = "".join(
        f" {hashlib.sha256(data).hexdigest()} {len(data)} {metakey}\n"
        for metakey, data in indexes
    )
    return ("-----BEGIN PGP SIGNED MESSAGE-----\nHash: SHA256\n\n"
            f"Suite: noble\nSHA256:\n{checksums}"
            "-----BEGIN PGP " f"SIGNATURE-----\n{signature}\n-----END PGP SIGNATURE-----\n")


def archive_uri(name, content, variant=""):
    return f"'https://mirror.example/pool/{variant}{name}' {name} {len(content)} SHA256:{hashlib.sha256(content).hexdigest()}\n"


class AptInstallTests(unittest.TestCase):
    def run_apt_install(self, mode: str, *, cache: str = "", runs: int = 1):
        step_timeout = "1" if mode in ("update_timeout", "install_timeout") else "60"
        with tempfile.TemporaryDirectory() as directory:
            temp = pathlib.Path(directory)
            fake_sudo = temp / "sudo"
            command_log = temp / "sudo-argv.log"
            state = temp / "state"
            archives = temp / "archives"
            archives.mkdir()
            lists = temp / "lists"
            lists.mkdir()
            (lists / "mirror_Packages").write_text("runner versions")
            (lists / "lock").touch()
            (lists / "partial").mkdir()
            (lists / "partial" / "incomplete_Packages").touch()
            variant_case = cache in ("variant_selected", "variant_not_selected")
            selected = b"amd64v3 deb" if variant_case else b"cached deb"
            cache_dir = temp / "cache"
            output = temp / "output"
            output.touch()
            for name, body in {
                "gpgv": (
                    'input=${!#}\n'
                    'if [[ ${input##*/} == vendor_* ]]; then\n'
                    '  while [[ $1 != --keyring ]]; do shift; done\n'
                    '  [[ $2 == "$FAKE_APT_ROOT/vendor.gpg" || $(<"$2") == binary-key ]] || exit 2\n'
                    'else\n'
                    '  [[ $* == *"--keyring /usr/share/keyrings/ubuntu-archive-keyring.gpg"* ]] || exit 2\n'
                    'fi\n'
                    '[[ $(tail -n 1 "$input") == "-----END PGP SIGNATURE-----" ]] || exit 1\n'
                    'head -n -3 "$input" | tail -n +4\n'
                    'grep -qx valid-signature "$input"\n'
                ),
                "gpg": (
                    '[[ $* == *--dearmor* ]] || exit 2\n'
                    'while [[ $1 != --output ]]; do shift; done\n'
                    'key=$(cat)\n'
                    f'[[ $key == "{KEY_HEADER}"$\'\\n\\n\'fixture$\'\\n\'"{KEY_FOOTER}" ]] || exit 2\n'
                    'printf binary-key > "$2"\n'
                ),
                "apt-get": (
                    'if [[ $1 == install ]]; then\n'
                    '  [[ $* == *--print-uris* && $* == *Acquire::ForceHash=SHA256* && $* == *--no-install-recommends* ]] || exit 2\n'
                    '  [[ $* == *"Dir::State::lists=$APT_LISTS_DIR"* && ${!#} == libexample-dev ]] || exit 2\n'
                    '  [[ -f "$APT_LISTS_DIR/' + RELEASE + '" ]] || exit 2\n'
                    '  [[ $FAKE_CACHE != print_uris_failure ]] || exit 100\n'
                    '  cat "$FAKE_APT_ROOT/uris"\n'
                    '  exit 0\n'
                    'fi\n'
                    '[[ $1 == indextargets && $2 == --no-release-info ]] || exit 2\n'
                    'for component in main universe; do\n'
                    '  printf "MetaKey: %s/binary-amd64/Packages\\nFilename: %s/mirror_dists_noble_%s_binary-amd64_Packages\\nRelease: noble\\nSourcesentry: %s/ubuntu.sources:1\\n\\n" "$component" "$APT_LISTS_DIR" "$component" "$FAKE_APT_ROOT"\n'
                    'done\n'
                    'if [[ $FAKE_CACHE == variant_* ]]; then\n'
                    '  printf "MetaKey: main/binary-amd64v3/Packages\\nFilename: %s/' + VARIANT_PACKAGES + '\\nRelease: noble\\nSourcesentry: %s/ubuntu.sources:1\\n\\n" "$APT_LISTS_DIR" "$FAKE_APT_ROOT"\n'
                    'fi\n'
                    'if [[ -n $FAKE_VENDOR_SOURCE ]]; then\n'
                    '  printf "MetaKey: main/binary-amd64/Packages\\nFilename: %s/vendor_dists_noble_main_binary-amd64_Packages\\nRelease: noble\\nSourcesentry: %s/%s:1\\n\\n" "$APT_LISTS_DIR" "$FAKE_APT_ROOT" "$FAKE_VENDOR_SOURCE"\n'
                    'fi\n'
                ),
                "apt-helper": '[[ $1 == cat-file ]] && gzip -dc -- "$2"\n',
                "apt-config": 'printf "legacy=\x27%s/vendor.gpg\x27;\\n" "$FAKE_APT_ROOT"\n',
            }.items():
                path = temp / name
                if name == "gpgv" and cache == "missing_gpgv":
                    body = "exit 127\n"
                path.write_text(f"#!/usr/bin/env bash\nset -euo pipefail\n{body}")
                path.chmod(0o755)
            (temp / "ubuntu.sources").write_text(
                "Types: deb\nSigned-By: /usr/share/keyrings/ubuntu-archive-keyring.gpg\n"
            )
            vendor_source = ""
            uris = archive_uri(ARCHIVE, selected, "amd64v3/" if variant_case else "")
            if cache == "print_uris_weak_hash":
                uris += f"'https://mirror.example/pool/extra.deb' extra.deb 12 MD5Sum:{'0' * 32}\n"
            if cache and cache != "cold":
                cache_dir.mkdir()
                (cache_dir / ARCHIVE).write_bytes(
                    b"wrong! deb" if cache == "bad_archive" else
                    b"amd64 deb!!" if cache == "variant_not_selected" else selected
                )
                cached_lists = cache_dir / "lists"
                cached_lists.mkdir()
                packages = package_record("example", "1:2.0", b"amd64 deb!!" if variant_case else b"cached deb")
                extra = package_record("extra", "1", b"extra deb")
                if cache == "warm_superseded":
                    packages += package_record("superseded", "1", b"old deb")
                    (cache_dir / "superseded_1_amd64.deb").write_bytes(b"old deb")
                    uris += archive_uri("superseded_1_amd64.deb", b"old deb")
                signature = "bad-signature" if cache == "bad_signature" else "valid-signature"
                compressed = gzip.compress(extra)
                universe = ("universe/binary-amd64/Packages", extra) if cache in (
                    "local_compression", "local_compression_sibling", "bad_index",
                ) else (
                    "universe/binary-amd64/Packages.gz", compressed,
                )
                indexes = [("main/binary-amd64/Packages", packages), universe]
                if variant_case:
                    variant = package_record("example", "1:2.0", selected)
                    indexes.append(("main/binary-amd64v3/Packages", variant))
                    (cached_lists / VARIANT_PACKAGES).write_bytes(variant)
                (cached_lists / RELEASE).write_text(signed_release(indexes, signature))
                (cached_lists / PACKAGES).write_bytes(packages)
                if cache == "bad_index":
                    compressed = gzip.compress(extra.replace(b"Package: extra", b"Package: wrong"))
                (cached_lists / f"{EXTRA_PACKAGES}.gz").write_bytes(compressed)
                if cache == "local_compression_sibling":
                    (lists / f"{EXTRA_PACKAGES}.lz4").write_bytes(compressed)
                if cache == "duplicate_cache_index":
                    (cached_lists / EXTRA_PACKAGES).write_bytes(b"unverified plain sibling")
                if cache in ("mixed_bad_signature", "removed_source", "armored_key", "inline_key", "no_signed_by"):
                    vendor_source = "vendor.list"
                    if cache == "inline_key":
                        vendor_source = "vendor.sources"
                        (temp / vendor_source).write_text(
                            f"Types: deb\nSigned-By:\n {KEY_HEADER}\n .\n fixture\n {KEY_FOOTER}\n"
                        )
                    else:
                        key = temp / ("vendor.asc" if cache == "armored_key" else "vendor.gpg")
                        (temp / vendor_source).write_text(
                            f"deb [signed-by={key}] https://vendor.example noble main\n"
                        )
                        key.write_text(f"{KEY_HEADER}\n\nfixture\n{KEY_FOOTER}\n")
                    vendor_record = package_record("vendor", "1", b"vendor deb")
                    signature = "bad-signature" if cache == "mixed_bad_signature" else "valid-signature"
                    (cached_lists / VENDOR_RELEASE).write_text(signed_release(
                        [("main/binary-amd64/Packages", vendor_record)], signature,
                    ))
                    (cached_lists / VENDOR_PACKAGES).write_bytes(vendor_record)
                    (cache_dir / VENDOR_ARCHIVE).write_bytes(b"vendor deb")
                    if cache == "removed_source":
                        vendor_source = ""
                    if cache == "no_signed_by":
                        (temp / vendor_source).write_text("deb https://vendor.example noble main\n")
                    if cache in ("armored_key", "inline_key"):
                        uris += archive_uri(VENDOR_ARCHIVE, b"vendor deb")
            (temp / "uris").write_text(uris)
            fake_sudo.write_text(
                "#!/usr/bin/env bash\n"
                "set -euo pipefail\n"
                "printf '%s\\n' \"$*\" >> \"$FAKE_SUDO_LOG\"\n"
                "if [[ $1 == '-E' ]]; then\n"
                "  shift\n"
                "fi\n"
                "case \"$1 ${2:-}\" in\n"
                "  'apt-get update')\n"
                "    [[ $FAKE_SUDO_MODE != update_must_not_run ]] || exit 1\n"
                f"    if [[ -e $APT_ARCHIVES_DIR/{ARCHIVE} ]]; then\n"
                "      printf '%s\\n' 'update saw restored archive' >> \"$FAKE_SUDO_LOG\"\n"
                "    fi\n"
                "    if [[ $FAKE_SUDO_MODE == update_timeout ]]; then\n"
                "      sleep 2\n"
                "    fi\n"
                "    printf 'updated versions' > \"$APT_LISTS_DIR/mirror_Packages\"\n"
                "    rm -f -- \"$APT_LISTS_DIR\"/mirror_dists_noble_*\n"
                "    exit 0\n"
                "    ;;\n"
                "  'apt-get install')\n"
                "    count=0\n"
                "    if [[ -f $FAKE_SUDO_STATE ]]; then\n"
                "      count=$(<\"$FAKE_SUDO_STATE\")\n"
                "    fi\n"
                "    count=$((count + 1))\n"
                "    printf '%s\\n' \"$count\" > \"$FAKE_SUDO_STATE\"\n"
                "    if [[ $FAKE_SUDO_MODE == require_cached_lists && $count -eq 1 ]]; then\n"
                f"      [[ -s $APT_LISTS_DIR/{PACKAGES} ]] || exit 1\n"
                "    fi\n"
                "    if [[ -n ${APT_DEB_CACHE_DIR:-} ]]; then\n"
                "      [[ $* == *APT::Keep-Downloaded-Packages=true* ]] || exit 2\n"
                f"      if [[ -f $APT_ARCHIVES_DIR/{ARCHIVE} ]]; then\n"
                "        echo 'Need to get 0 B/1 B of archives.'\n"
                "      else\n"
                "        echo 'Need to get 1 B of archives.'\n"
                f"        printf 'downloaded deb' > \"$APT_ARCHIVES_DIR/{ARCHIVE}\"\n"
                "      fi\n"
                "    fi\n"
                "    case $FAKE_SUDO_MODE in\n"
                "      install_first_success|update_must_not_run) exit 0 ;;\n"
                "      stale_lists) [[ $count -eq 1 ]] && exit 1 || exit 0 ;;\n"
                "      update_timeout) exit 1 ;;\n"
                "      install_timeout)\n"
                "        if [[ $count -eq 1 ]]; then\n"
                "          exit 1\n"
                "        fi\n"
                "        sleep 2\n"
                "        ;;\n"
                "    esac\n"
                "    ;;\n"
                "  'apt-get autoclean')\n"
                "    rm -f -- \"$APT_ARCHIVES_DIR\"/superseded_*.deb\n"
                "    ;;\n"
                "  'install -m') \"$@\" ;;\n"
                "  'rm -f') \"$@\" ;;\n"
                "  'sed -i') exit 0 ;;\n"
                "esac\n",
                encoding="utf-8",
            )
            fake_sudo.chmod(0o755)
            environment = {
                **os.environ,
                "APT_ARCHIVES_DIR": str(archives),
                "APT_LISTS_DIR": str(lists),
                "APT_ATTEMPTS": "1",
                "APT_DEB_CACHE_DIR": str(cache_dir) if cache else "",
                # Timeout modes sleep 2 s against a 1 s budget. Other modes
                # get a budget a loaded CI runner cannot reach, so they never
                # time out by accident.
                "APT_UPDATE_TIMEOUT": step_timeout,
                "APT_INSTALL_TIMEOUT": step_timeout,
                "FAKE_SUDO_LOG": str(command_log),
                "FAKE_APT_ROOT": str(temp),
                "FAKE_CACHE": cache,
                "FAKE_VENDOR_SOURCE": vendor_source,
                "FAKE_SUDO_MODE": mode,
                "FAKE_SUDO_STATE": str(state),
                "GITHUB_OUTPUT": str(output),
                "PATH": f"{temp}:{os.environ['PATH']}",
            }
            self.runs = []
            for run in range(runs):
                if run:
                    for path in archives.glob("*.deb"):
                        path.unlink()
                result = subprocess.run(
                    ["bash", str(APT_INSTALL), "libexample-dev"],
                    capture_output=True,
                    text=True,
                    env=environment,
                    check=False,
                )
                self.runs.append(result)
            commands = command_log.read_text(encoding="utf-8").splitlines()
            deb = cache_dir / ARCHIVE
            cached_deb = deb.read_text() if deb.exists() else None
            self.cache_files = sorted(path.name for path in cache_dir.glob("*.deb"))
            cached_lists = cache_dir / "lists"
            self.cached_lists = {
                str(path.relative_to(cached_lists)): path.read_bytes() if path.is_file() else None
                for path in cached_lists.rglob("*")
            }
            cache_output = output.read_text()

        return result, commands, cached_deb, cache_output

    def test_skips_update_when_install_uses_populated_lists(self):
        result, commands, _, _ = self.run_apt_install("install_first_success")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("apt-get update skipped", result.stdout)
        self.assertFalse(any("apt-get update" in command for command in commands))

    def test_updates_after_install_cannot_use_stale_lists(self):
        result, commands, _, _ = self.run_apt_install("stale_lists")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(any("apt-get update" in command for command in commands))

    def test_reports_update_timeout_with_its_budget(self):
        result, _, _, _ = self.run_apt_install("update_timeout")

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("apt-get update timed out after 1s", result.stderr)

    def test_reports_install_timeout_with_its_budget(self):
        result, _, _, _ = self.run_apt_install("install_timeout")

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("apt-get install timed out after 1s", result.stderr)

    def test_warm_cache_restores_deb_before_initial_install(self):
        result, commands, deb, _ = self.run_apt_install("install_first_success", cache="warm")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("apt_install: restored 1 cached .deb file(s)", result.stdout)
        self.assertIn("Need to get 0 B/1 B of archives.", result.stdout)
        self.assertFalse(any("apt-get update" in command for command in commands))
        self.assertEqual(deb, "cached deb")

    def test_same_size_wrong_hash_archive_is_dropped(self):
        result, commands, deb, _ = self.run_apt_install("install_first_success", cache="bad_archive")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("apt_install: dropped 1 unverified cached archives", result.stderr)
        self.assertIn("Need to get 1 B of archives.", result.stdout)
        self.assertFalse(any("apt-get update" in command for command in commands))
        self.assertEqual(deb, "downloaded deb")

    def assert_rejected_lists(self, cache):
        result, commands, _, _ = self.run_apt_install("install_first_success", cache=cache)

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("apt_install: restored package lists (0 files)", result.stdout)
        self.assertFalse(any(command.startswith("install -m") for command in commands))
        self.assertIn("apt-get install", commands[0])
        self.assertFalse(any("apt-get update" in command for command in commands))

    def test_bad_signature_rejects_cached_lists(self):
        self.assert_rejected_lists("bad_signature")

    def test_bad_source_does_not_discard_good_source(self):
        self.assert_vendor_dropped("mixed_bad_signature", r"bad signature.*vendor\.gpg")

    def test_removed_source_does_not_discard_good_source(self):
        self.assert_vendor_dropped("removed_source", "source is not configured")

    def test_source_without_signed_by_is_dropped(self):
        self.assert_vendor_dropped("no_signed_by", "source has no Signed-By")

    def test_apt_selected_variant_hash_controls_archive_restore(self):
        result, _, deb, _ = self.run_apt_install("install_first_success", cache="variant_selected")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("apt_install: restored package lists (4 files)", result.stdout)
        self.assertIn("apt_install: restored 1 cached .deb file(s)", result.stdout)
        self.assertEqual(deb, "amd64v3 deb")

        result, _, deb, _ = self.run_apt_install("install_first_success", cache="variant_not_selected")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("apt_install: dropped 1 unverified cached archives", result.stderr)
        self.assertEqual(deb, "downloaded deb")

    def test_incomplete_apt_uri_plan_drops_all_archives_but_keeps_lists(self):
        for cache in ("print_uris_failure", "print_uris_weak_hash"):
            with self.subTest(cache=cache):
                result, commands, deb, _ = self.run_apt_install("install_first_success", cache=cache)

                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertIn("apt_install: restored package lists (3 files)", result.stdout)
                self.assertIn("apt_install: dropped 1 unverified cached archives", result.stderr)
                self.assertEqual(deb, "downloaded deb")
                self.assertFalse(any("apt-get update" in command for command in commands))

    def test_update_removes_restored_archive_before_refresh(self):
        result, commands, deb, _ = self.run_apt_install("stale_lists", cache="warm_lists")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("update saw restored archive", commands)
        remove = next(i for i, command in enumerate(commands) if command.startswith("rm -f"))
        update = next(i for i, command in enumerate(commands) if "apt-get update" in command)
        self.assertLess(remove, update)
        self.assertIn("removed 1 restored cached archives before apt-get update", result.stdout)
        self.assertEqual(deb, "downloaded deb")

    def test_only_authenticated_decompressed_index_is_restored(self):
        result, _, _, _ = self.run_apt_install("install_first_success", cache="local_compression")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.cached_lists.get(EXTRA_PACKAGES), package_record("extra", "1", b"extra deb"))
        self.assertNotIn(f"{EXTRA_PACKAGES}.gz", self.cached_lists)

    def test_plain_index_replaces_image_sibling_across_two_restores(self):
        result, commands, _, _ = self.run_apt_install(
            "install_first_success", cache="local_compression_sibling", runs=2,
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        for run in self.runs:
            self.assertIn("apt_install: restored package lists (3 files)", run.stdout)
            self.assertIn("apt_install: restored 1 cached .deb file(s)", run.stdout)
        self.assertNotIn(f"{EXTRA_PACKAGES}.lz4", self.cached_lists)
        self.assertFalse(any("apt-get update" in command for command in commands))

    def test_restore_ignores_unverified_sibling_of_verified_index(self):
        result, commands, _, _ = self.run_apt_install("install_first_success", cache="duplicate_cache_index")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("apt_install: restored package lists (3 files)", result.stdout)
        self.assertNotIn(EXTRA_PACKAGES, self.cached_lists)
        self.assertIn(f"{EXTRA_PACKAGES}.gz", self.cached_lists)
        self.assertFalse(any("apt-get update" in command for command in commands))

    def test_missing_gpgv_keeps_install_first(self):
        result, commands, _, _ = self.run_apt_install("update_must_not_run", cache="missing_gpgv")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("apt_install: restored package lists (0 files)", result.stdout)
        self.assertIn("apt-get update skipped", result.stdout)
        self.assertFalse(any("apt-get update" in command for command in commands))

    def assert_vendor_dropped(self, cache, reason):
        result, commands, _, _ = self.run_apt_install("install_first_success", cache=cache)

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("apt_install: restored package lists (3 files)", result.stdout)
        self.assertIn("apt_install: restored 1 cached .deb file(s)", result.stdout)
        self.assertIn("apt_install: dropped 1 unverified cached archives", result.stderr)
        self.assertRegex(result.stderr, rf"rejected {VENDOR_RELEASE}[: ].*{reason}")
        self.assertIn(RELEASE, self.cached_lists)
        self.assertNotIn(VENDOR_RELEASE, self.cached_lists)
        self.assertNotIn(VENDOR_PACKAGES, self.cached_lists)
        self.assertEqual(self.cache_files, [ARCHIVE])
        self.assertFalse(any("apt-get update" in command for command in commands))

    def test_armored_signed_by_key_verifies(self):
        self.assert_vendor_restored("armored_key", "vendor.asc")

    def test_inline_deb822_key_verifies(self):
        self.assert_vendor_restored("inline_key", "vendor.sources:1")

    def assert_vendor_restored(self, cache, key_label):
        result, commands, _, _ = self.run_apt_install("install_first_success", cache=cache)

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("apt_install: restored package lists (5 files)", result.stdout)
        self.assertIn("apt_install: restored 2 cached .deb file(s)", result.stdout)
        self.assertFalse(any("apt-get update" in command for command in commands))
        self.assertIn(VENDOR_RELEASE, self.cached_lists)
        self.assertIn(VENDOR_ARCHIVE, self.cache_files)
        self.assertRegex(result.stdout, rf"verified {VENDOR_RELEASE} .*{key_label}")

    def test_index_hash_mismatch_rejects_all_cached_lists(self):
        self.assert_rejected_lists("bad_index")

    def test_cold_cache_stages_deb_after_retry_succeeds(self):
        result, commands, deb, output = self.run_apt_install("stale_lists", cache="cold")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("apt_install: restored 0 cached .deb file(s)", result.stdout)
        self.assertIn("apt_install: staged 1 .deb file(s) for cache save", result.stdout)
        self.assertTrue(any("apt-get update" in command for command in commands))
        self.assertEqual(deb, "downloaded deb")
        self.assertEqual(output, "cache-ready=true\n")

    def test_warm_cache_restores_lists_before_initial_install(self):
        result, commands, _, _ = self.run_apt_install("require_cached_lists", cache="warm_lists")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("apt-get update skipped", result.stdout)
        self.assertIn("apt_install: restored package lists (3 files)", result.stdout)
        self.assertIn("Need to get 0 B/1 B of archives.", result.stdout)
        self.assertFalse(any("apt-get update" in command for command in commands))

    def test_warm_cache_replaces_lists_after_fallback_update(self):
        result, commands, _, output = self.run_apt_install("stale_lists", cache="warm_lists")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertTrue(any("apt-get update" in command for command in commands))
        self.assertIn("apt_install: restored package lists (3 files)", result.stdout)
        self.assertEqual(self.cached_lists, {"mirror_Packages": b"updated versions"})
        self.assertEqual(output, "cache-ready=true\n")

    def test_cold_cache_stages_lists_after_success(self):
        result, _, _, output = self.run_apt_install("install_first_success", cache="cold")

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.cached_lists, {"mirror_Packages": b"runner versions"})
        self.assertEqual(output, "cache-ready=true\n")

    def test_failed_install_does_not_stage_deb(self):
        result, _, deb, output = self.run_apt_install("install_timeout", cache="cold")

        self.assertNotEqual(result.returncode, 0)
        self.assertIn("apt_install: all attempts exhausted", result.stderr)
        self.assertIn("Need to get 1 B of archives.", result.stdout)
        self.assertIsNone(deb)
        self.assertEqual(output, "")

    def test_stage_drops_superseded_archives_from_the_cache(self):
        result, commands, _, output = self.run_apt_install(
            "install_first_success", cache="warm_superseded"
        )

        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("apt_install: restored 2 cached .deb file(s)", result.stdout)
        self.assertTrue(any("apt-get autoclean" in command for command in commands))
        self.assertIn("apt_install: autoclean removed 1 superseded .deb file(s)", result.stdout)
        self.assertIn("apt_install: staged 1 .deb file(s) for cache save", result.stdout)
        self.assertEqual(self.cache_files, [ARCHIVE])
        self.assertEqual(output, "cache-ready=true\n")
