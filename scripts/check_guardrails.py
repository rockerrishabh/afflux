#!/usr/bin/env python3
"""Workspace guardrails: 1,000-line production-file ratchet + dependency boundaries.

Single implementation replacing the former check_guardrails.sh/.ps1 pair.
Run from anywhere: python3 scripts/check_guardrails.py
"""

import json
import subprocess
import sys
from pathlib import Path

MAX_LINES = 1000
FORBIDDEN = {
    "afflux-domain": {"tokio", "rusqlite", "tauri", "uniffi", "reqwest"},
    "afflux-service": {"tauri", "uniffi", "jni"},
}


def check_line_counts(root: Path) -> int:
    violations = 0
    for path in sorted((root / "crates").rglob("*.rs")):
        parts = path.parts
        if "target" in parts or "tests" in parts or path.name.endswith("_test.rs"):
            continue
        lines = sum(1 for _ in path.open(encoding="utf-8", errors="replace"))
        if lines > MAX_LINES:
            print(f"Line-count ratchet violation: {path.relative_to(root)} ({lines} > {MAX_LINES})", file=sys.stderr)
            violations = 1
    return violations


def check_boundaries(root: Path) -> int:
    meta = json.loads(
        subprocess.check_output(
            ["cargo", "metadata", "--no-deps", "--format-version", "1"],
            cwd=root,
            text=True,
        )
    )
    for pkg in meta["packages"]:
        bad = FORBIDDEN.get(pkg["name"], set())
        for dep in pkg["dependencies"]:
            if dep["name"] in bad:
                print(f"Boundary violation: {pkg['name']} must not depend on {dep['name']}", file=sys.stderr)
                return 1
    return 0


def main() -> int:
    root = Path(__file__).resolve().parent.parent
    violations = check_line_counts(root)
    if (root / "Cargo.toml").is_file():
        violations |= check_boundaries(root)
    if violations:
        return 1
    print("Guardrails passed.")
    return 0


if __name__ == "__main__":
    sys.exit(main())
