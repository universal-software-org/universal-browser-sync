#!/usr/bin/env python3
"""Fails if a locked spec file differs from the version a person reviewed.

The reviewed hashes live in docs/models/spec.lock. A check or a code change must never edit a
locked spec to get a pass: a failing check is reported as a finding. To change a spec on purpose,
get the change reviewed, then a person runs `python3 scripts/check-spec-lock.py --update`, and
the new lock is committed together with the spec change.

    python3 scripts/check-spec-lock.py            # verify
    python3 scripts/check-spec-lock.py --update   # record the current files as reviewed
"""

import hashlib
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
LOCK = ROOT / "docs/models/spec.lock"
# The files that state what must hold. Tests that check the code are not locked: they grow.
SPECS = ["docs/models/sync_model.qnt"]


def digest(path: str) -> str:
    return hashlib.sha256((ROOT / path).read_bytes()).hexdigest()


def main() -> int:
    args = sys.argv[1:]
    if args not in ([], ["--update"]):
        print(f"usage: {sys.argv[0]} [--update]", file=sys.stderr)
        return 2
    if args:
        LOCK.write_text("".join(f"{digest(p)}  {p}\n" for p in SPECS))
        print(f"locked {len(SPECS)} spec file(s) in {LOCK.relative_to(ROOT)}")
        return 0
    try:
        entries = [line.split("  ", 1) for line in LOCK.read_text().splitlines() if line]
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
    if bad:
        print("Report it as a finding; do not edit the spec to pass. A person reviews, then runs --update.", file=sys.stderr)
        return 1
    print("OK: locked specs match their reviewed versions.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
