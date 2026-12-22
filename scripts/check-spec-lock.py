#!/usr/bin/env python3
"""Fails if a locked spec file differs from the version a person reviewed or contains proof bypasses.

The reviewed hashes live in docs/models/spec.lock. A check or a code change must never edit a
locked spec to get a pass: a failing check is reported as a finding. To change a spec on purpose,
get the change reviewed, then a person runs `python3 scripts/check-spec-lock.py --update`, and
the new lock is committed together with the spec change.

    python3 scripts/check-spec-lock.py            # verify hashes + scan proof-bypass tokens
    python3 scripts/check-spec-lock.py --update   # record the current files as reviewed
"""

from __future__ import annotations

import hashlib
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
LOCK = ROOT / "docs/models/spec.lock"
# The files that state what must hold. Tests that check the code are not locked: they grow.
SPECS = ["docs/models/sync_model.qnt"]

BYPASS_PATTERN = re.compile(r"\b(sorry|admit|Admitted|axiom|no_check|assume)\b")
NON_CODE_EXTENSIONS = {".md", ".txt", ".json", ".lock", ".cfg", ".toml", ".yaml", ".yml"}
BLOCK_COMMENT_PATTERNS = (
    re.compile(r"\(\*.*?\*\)", re.DOTALL),
    re.compile(r"/-.*?-/", re.DOTALL),
    re.compile(r"/\*.*?\*/", re.DOTALL),
)
LINE_COMMENT_MARKERS = ("//", "--", r"\*", "#")


def digest(path: str) -> str:
    return hashlib.sha256((ROOT / path).read_bytes()).hexdigest()


def scan_bypasses(rel_path: str) -> list[str]:
    if Path(rel_path).suffix.lower() in NON_CODE_EXTENSIONS:
        return []
    text = (ROOT / rel_path).read_text(encoding="utf-8")
    for pat in BLOCK_COMMENT_PATTERNS:
        text = pat.sub(lambda m: "\n" * m.group(0).count("\n"), text)
    findings: list[str] = []
    for lineno, raw_line in enumerate(text.splitlines(), start=1):
        earliest = len(raw_line)
        for marker in LINE_COMMENT_MARKERS:
            idx = raw_line.find(marker)
            if idx != -1 and idx < earliest:
                earliest = idx
        line = raw_line[:earliest]
        if not line.strip():
            continue
        for match in BYPASS_PATTERN.finditer(line):
            findings.append(f"{rel_path}:{lineno}: forbidden proof-bypass token '{match.group(1)}'")
    return findings


def main() -> int:
    args = sys.argv[1:]
    if args not in ([], ["--update"]):
        print(f"usage: {sys.argv[0]} [--update]", file=sys.stderr)
        return 2
    if args:
        bypass = [f for p in SPECS for f in scan_bypasses(p)]
        if bypass:
            for item in bypass:
                print(f"FAIL: {item}", file=sys.stderr)
            return 1
        LOCK.write_text("".join(f"{digest(p)}  {p}\n" for p in SPECS), encoding="utf-8")
        print(f"locked {len(SPECS)} spec file(s) in {LOCK.relative_to(ROOT)}")
        return 0
    try:
        entries = [line.split("  ", 1) for line in LOCK.read_text(encoding="utf-8").splitlines() if line]
        locked = {path: sha for sha, path in entries}
    except (OSError, ValueError) as err:
        print(f"FAIL: cannot read {LOCK.relative_to(ROOT)}: {err}", file=sys.stderr)
        return 1
    # The lock must list exactly the locked files, once each.
    if sorted(path for _, path in entries) != sorted(SPECS):
        print(f"FAIL: {LOCK.relative_to(ROOT)} does not list exactly {SPECS}", file=sys.stderr)
        return 1
    bad = [p for p in SPECS if locked[p] != digest(p)]
    for p in bad:
        print(f"FAIL: locked spec changed since it was reviewed: {p}", file=sys.stderr)
    bypass = [f for p in SPECS for f in scan_bypasses(p)]
    for item in bypass:
        print(f"FAIL: {item}", file=sys.stderr)
    if bad or bypass:
        print(
            "Report it as a finding; do not edit the spec to pass. A person reviews, then runs --update.",
            file=sys.stderr,
        )
        return 1
    print("OK: locked specs match their reviewed versions and contain no proof bypasses.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
