#!/usr/bin/env python3
"""Reject newly added raw sleeps in test code unless their contract is audited."""

from __future__ import annotations

import argparse
import ast
import dataclasses
import os
import re
import subprocess
import sys


ALLOWLIST_HEADER = (
    "path\tfunction\tanchor\towner\treason\texternal_resource\treplacement_readiness"
)
SLEEP_CALL = re.compile(
    r"(?P<call>tokio::time::sleep\s*\([^;]*\)|std::thread::sleep\s*\([^;]*\)|(?<![:\w])sleep\s*\([^;]*\))"
)
HUNK = re.compile(r"^@@ -\d+(?:,\d+)? \+(?P<line>\d+)(?:,\d+)? @@")
FUNCTION = re.compile(r"\b(?:async\s+)?fn\s+(?P<name>[A-Za-z_][A-Za-z0-9_]*)\b")
CFG_TEST = re.compile(r"#\s*\[\s*cfg\s*\(\s*test\s*\)\s*\]")


@dataclasses.dataclass(frozen=True)
class AddedLine:
    path: str
    line: int
    text: str


@dataclasses.dataclass(frozen=True)
class AllowlistRecord:
    path: str
    function: str
    anchor: str
    owner: str
    reason: str
    external_resource: str
    replacement_readiness: str


@dataclasses.dataclass(frozen=True)
class SleepFinding:
    path: str
    line: int
    function: str
    anchor: str


def parse_added_lines(diff: str) -> list[AddedLine]:
    path: str | None = None
    new_line: int | None = None
    added: list[AddedLine] = []
    for line in diff.split("\n"):
        if line.startswith("diff --git "):
            path = None
            new_line = None
        elif new_line is None and line.startswith("+++ "):
            target = line[4:].partition("\t")[0]
            if target.startswith('"'):
                target = os.fsdecode(ast.literal_eval("b" + target))
            if target.startswith("b/"):
                path = target[2:]
        elif match := HUNK.match(line):
            new_line = int(match.group("line"))
        elif new_line is not None and line.startswith("+"):
            if path is not None:
                added.append(AddedLine(path, new_line, line[1:]))
            new_line += 1
        elif new_line is not None and line.startswith("-"):
            continue
        elif new_line is not None and not line.startswith("\\"):
            new_line += 1
    return added


def normalize_call_anchor(text: str) -> str:
    match = SLEEP_CALL.search(text)
    if match is None:
        raise ValueError(f"not a raw sleep call: {text}")
    return re.sub(r"\s+", "", match.group("call"))


def _spans(source: list[str]) -> tuple[list[tuple[int, int]], list[tuple[str, int, int]]]:
    cfg_ranges: list[tuple[int, int]] = []
    cfg_stack: list[tuple[int, int]] = []
    function_ranges: list[tuple[str, int, int]] = []
    function_stack: list[tuple[str, int, int]] = []
    cfg_pending = False
    function_pending: tuple[str, int] | None = None
    depth = 0

    for line_number, text in enumerate(source, start=1):
        if CFG_TEST.search(text):
            cfg_pending = True
        if function_pending is None:
            if match := FUNCTION.search(text):
                function_pending = (match.group("name"), line_number)

        opens = text.count("{")
        closes = text.count("}")
        if opens and cfg_pending:
            cfg_stack.append((depth, line_number))
            cfg_pending = False
        if opens and function_pending is not None:
            name, start = function_pending
            function_stack.append((name, depth, start))
            function_pending = None
        depth += opens - closes

        while cfg_stack and depth <= cfg_stack[-1][0]:
            base_depth, start = cfg_stack.pop()
            cfg_ranges.append((start, line_number))
        while function_stack and depth <= function_stack[-1][1]:
            name, base_depth, start = function_stack.pop()
            function_ranges.append((name, start, line_number))

    return cfg_ranges, function_ranges


def _is_integration_test_path(path: str) -> bool:
    return path.startswith("tests/") or "/tests/" in path


def find_sleep_calls(path: str, source: str) -> list[SleepFinding]:
    lines = source.split("\n")
    cfg_ranges, function_ranges = _spans(lines)
    findings: list[SleepFinding] = []
    for line, text in enumerate(lines, start=1):
        calls = list(SLEEP_CALL.finditer(text))
        if not calls:
            continue
        in_cfg_test = any(start <= line <= end for start, end in cfg_ranges)
        if not (_is_integration_test_path(path) or in_cfg_test):
            continue
        containing = [
            (name, end - start) for name, start, end in function_ranges if start <= line <= end
        ]
        function = min(containing, key=lambda item: item[1])[0] if containing else "<module>"
        for call in calls:
            findings.append(
                SleepFinding(path, line, function, normalize_call_anchor(call.group("call")))
            )
    return findings


def load_allowlist(path: str, text: str) -> list[AllowlistRecord]:
    records: list[AllowlistRecord] = []
    for line_number, raw in enumerate(text.splitlines(), start=1):
        if not raw or raw.startswith("#") or raw == ALLOWLIST_HEADER:
            continue
        fields = raw.split("\t")
        if len(fields) != 7 or any(not field for field in fields):
            raise ValueError(
                f"{path}:{line_number}: expected seven non-empty tab-separated fields: {ALLOWLIST_HEADER}"
            )
        records.append(
            AllowlistRecord(fields[0], fields[1], re.sub(r"\s+", "", fields[2]), *fields[3:])
        )
    return records


def evaluate_findings(
    findings: list[SleepFinding], records: list[AllowlistRecord], added: set[tuple[str, int]]
) -> list[str]:
    failures: list[str] = []
    duplicate_keys: set[tuple[str, str, str]] = set()
    seen_keys: set[tuple[str, str, str]] = set()
    for finding in findings:
        key = (finding.path, finding.function, finding.anchor)
        if key in seen_keys:
            duplicate_keys.add(key)
        seen_keys.add(key)

    allowed = {(record.path, record.function, record.anchor) for record in records}
    for finding in findings:
        if (finding.path, finding.line) not in added:
            continue
        key = (finding.path, finding.function, finding.anchor)
        location = f"{finding.path}:{finding.line} ({finding.function})"
        if key in duplicate_keys:
            failures.append(f"{location}: duplicate anchor {finding.anchor}; split or remove raw sleeps")
        elif key not in allowed:
            failures.append(
                f"{location}: unaudited raw sleep {finding.anchor}; add one exact TSV record with header "
                f"{ALLOWLIST_HEADER}"
            )
    return failures


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--range", required=True, dest="revision_range", help="Git revision range, e.g. BASE..HEAD"
    )
    args = parser.parse_args()
    _, separator, target = args.revision_range.rpartition("..")
    if not separator:
        parser.error("--range must be a two-dot or three-dot Git revision range")
    root = subprocess.check_output(["git", "rev-parse", "--show-toplevel"], text=True).strip()
    tree = subprocess.check_output(
        ["git", "rev-parse", "--verify", "--end-of-options", f"{target or 'HEAD'}^{{tree}}"],
        cwd=root,
        text=True,
    ).strip()

    def read_target(path: str) -> str:
        return subprocess.check_output(
            ["git", "cat-file", "blob", f"{tree}:{path}"], cwd=root, text=True
        )

    diff = subprocess.run(
        [
            "git", "-c", "core.quotePath=true", "diff", "-U0", "--src-prefix=a/", "--dst-prefix=b/",
            args.revision_range, "--",
        ],
        cwd=root,
        check=True,
        text=True,
        capture_output=True,
    ).stdout
    allowlist_path = "scripts/ci/test-sleep-allowlist.tsv"
    allowlist = load_allowlist(allowlist_path, read_target(allowlist_path))
    added = {
        (line.path, line.line)
        for line in parse_added_lines(diff)
        if line.path.endswith(".rs") and SLEEP_CALL.search(line.text)
    }
    findings = [
        finding
        for path in sorted({path for path, _ in added})
        for finding in find_sleep_calls(path, read_target(path))
    ]
    failures = evaluate_findings(findings, allowlist, added)
    if failures:
        print("raw test sleep policy failed:", file=sys.stderr)
        print(*failures, sep="\n", file=sys.stderr)
        return 1
    print("raw test sleep policy: clean")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
