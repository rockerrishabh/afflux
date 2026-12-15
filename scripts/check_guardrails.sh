#!/usr/bin/env bash
set -euo pipefail

MAX_LINES=1000
violations=0

while IFS= read -r -d '' file; do
  lines=$(wc -l < "$file")
  if [ "$lines" -gt "$MAX_LINES" ]; then
    echo "Line-count ratchet violation: $file ($lines > $MAX_LINES)" >&2
    violations=1
  fi
done < <(find crates -type f -name '*.rs' -not -path '*/target/*' -not -path '*/tests/*' -not -name '*_test.rs' -print0 2>/dev/null || true)

if [ "$violations" -ne 0 ]; then
  exit 1
fi

if [ -f "Cargo.toml" ]; then
  python3 - <<'PY'
import json, subprocess, sys
meta = json.loads(subprocess.check_output(["cargo", "metadata", "--no-deps", "--format-version", "1"]))
forbidden = {
    "afflux-domain": {"tokio", "rusqlite", "tauri", "uniffi", "reqwest"},
    "afflux-service": {"tauri", "uniffi", "jni"},
}
for pkg in meta["packages"]:
    bad = forbidden.get(pkg["name"], set())
    for dep in pkg["dependencies"]:
        if dep["name"] in bad:
            print(f"Boundary violation: {pkg['name']} must not depend on {dep['name']}", file=sys.stderr)
            sys.exit(1)
PY
fi

echo "Guardrails passed."
