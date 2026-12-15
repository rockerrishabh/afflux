#!/usr/bin/env bash
set -euo pipefail

MODE="debug"
ABIS=("arm64-v8a" "x86_64")
SKIP_RUST=false
RUN_LINT=false
ALLOW_UNSIGNED=false

while [[ $# -gt 0 ]]; do
  case "$1" in
    --mode)
      MODE="$2"
      shift 2
      ;;
    --abi)
      IFS=',' read -r -a ABIS <<< "$2"
      shift 2
      ;;
    --skip-rust)
      SKIP_RUST=true
      shift
      ;;
    --lint)
      RUN_LINT=true
      shift
      ;;
    --allow-unsigned)
      ALLOW_UNSIGNED=true
      shift
      ;;
    *)
      echo "Unknown option: $1" >&2
      exit 1
      ;;
  esac
done

if [[ "$MODE" != "debug" && "$MODE" != "release" ]]; then
  echo "Invalid --mode '$MODE' (expected debug or release)" >&2
  exit 1
fi

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/.." && pwd)"
ANDROID_DIR="$REPO_ROOT/apps/android"
JNILIBS_DIR="$ANDROID_DIR/app/src/main/jniLibs"
KOTLIN_OUT_DIR="$ANDROID_DIR/app/src/main/java"

if [[ "$MODE" == "release" && "$ALLOW_UNSIGNED" != "true" ]]; then
  if [[ -z "${AFFLUX_KEYSTORE_PATH:-}" || -z "${AFFLUX_KEYSTORE_PASSWORD:-}" || -z "${AFFLUX_KEY_ALIAS:-}" || -z "${AFFLUX_KEY_PASSWORD:-}" ]] && [[ ! -f "$ANDROID_DIR/keystore.properties" ]]; then
    echo "Release signing is not configured (set AFFLUX_KEYSTORE_* env vars or apps/android/keystore.properties, or pass --allow-unsigned)." >&2
    exit 1
  fi
fi

if [[ -n "${ANDROID_NDK_HOME:-}" || -n "${ANDROID_NDK_ROOT:-}" || -n "${NDK_HOME:-}" ]]; then
  CHOSEN_NDK="${ANDROID_NDK_HOME:-${ANDROID_NDK_ROOT:-${NDK_HOME}}}"
  export ANDROID_NDK_HOME="$CHOSEN_NDK"
  export ANDROID_NDK_ROOT="$CHOSEN_NDK"
  export NDK_HOME="$CHOSEN_NDK"
fi

cd "$REPO_ROOT"

if [[ "$SKIP_RUST" != "true" ]]; then
  if [[ "$RUN_LINT" == "true" ]]; then
    CLIPPY_ARGS=()
    for abi in "${ABIS[@]}"; do
      CLIPPY_ARGS+=("-t" "$abi")
    done
    CLIPPY_ARGS+=(
      "clippy"
      "-p" "afflux-android-ffi"
      "-p" "afflux-core"
      "-p" "afflux-store"
      "-p" "afflux-domain"
      "-p" "afflux-media"
      "--all-targets"
      "--" "-D" "warnings"
    )
    cargo ndk "${CLIPPY_ARGS[@]}"
  fi

  rm -rf "$JNILIBS_DIR"
  mkdir -p "$JNILIBS_DIR"

  NDK_ARGS=()
  for abi in "${ABIS[@]}"; do
    NDK_ARGS+=("-t" "$abi")
  done
  NDK_ARGS+=("-o" "$JNILIBS_DIR" "build" "-p" "afflux-android-ffi")
  if [[ "$MODE" == "release" ]]; then
    NDK_ARGS+=("--release")
  fi

  cargo ndk "${NDK_ARGS[@]}"

  SO_PATH="$JNILIBS_DIR/${ABIS[0]}/libafflux_android_ffi.so"
  UNIFFI_ARGS=(generate "$SO_PATH" --language kotlin --out-dir "$KOTLIN_OUT_DIR")
  if ! command -v ktlint >/dev/null 2>&1; then
    UNIFFI_ARGS+=(--no-format)
  fi
  cargo run -p afflux-android-ffi --bin uniffi-bindgen -- "${UNIFFI_ARGS[@]}"

  GENERATED_KT="$KOTLIN_OUT_DIR/uniffi/afflux_android_ffi/afflux_android_ffi.kt"
  if [[ -f "$GENERATED_KT" ]]; then
    python3 - "$GENERATED_KT" <<'PY'
import sys
from pathlib import Path
p = Path(sys.argv[1])
p.write_text(p.read_text().replace('@file:Suppress("NAME_SHADOWING")', '@file:Suppress("ALL")'))
PY
  fi
fi

GRADLE_TASKS=()
if [[ "$MODE" == "debug" ]]; then
  if [[ "$RUN_LINT" == "true" ]]; then GRADLE_TASKS+=("lintDebug"); fi
  GRADLE_TASKS+=("assembleDebug")
else
  if [[ "$RUN_LINT" == "true" ]]; then GRADLE_TASKS+=("lintRelease"); fi
  GRADLE_TASKS+=("assembleRelease")
fi
GRADLE_TASKS+=("--no-daemon")

JAVA_BIN="${JAVA_HOME:+$JAVA_HOME/bin/}java"
JAVA_MAJOR=$("$JAVA_BIN" -version 2>&1 | sed -n 's/.*version "\([0-9]*\).*/\1/p' | head -n 1)
if [[ -n "$JAVA_MAJOR" && "$JAVA_MAJOR" -ge 22 && "${GRADLE_OPTS:-}" != *"enable-native-access"* ]]; then
  export GRADLE_OPTS="${GRADLE_OPTS:-} --enable-native-access=ALL-UNNAMED"
fi

cd "$ANDROID_DIR"
chmod +x gradlew
./gradlew "${GRADLE_TASKS[@]}"

ls -lh "$ANDROID_DIR/app/build/outputs/apk/$MODE/"*.apk
