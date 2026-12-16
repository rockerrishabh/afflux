#!/usr/bin/env python3
"""Build Android JNI libs (cargo-ndk), UniFFI Kotlin bindings, and APKs via Gradle.

Single implementation replacing the former build_android.sh/.ps1 pair.
Usage:
  python3 scripts/build_android.py [--mode debug|release]
      [--abi arm64-v8a,x86_64] [--skip-rust] [--lint] [--install]
      [--allow-unsigned] [--ndk-version X.Y.Z]
"""

import argparse
import os
import re
import shutil
import subprocess
import sys
from pathlib import Path

DEFAULT_ABIS = ["arm64-v8a", "x86_64"]
CLIPPY_PACKAGES = [
    "afflux-android-ffi",
    "afflux-core",
    "afflux-store",
    "afflux-domain",
    "afflux-media",
]


def run(cmd, cwd=None, env=None):
    print(f"+ {' '.join(str(c) for c in cmd)}", flush=True)
    subprocess.run([str(c) for c in cmd], cwd=cwd, env=env, check=True)


def signing_configured(android_dir: Path) -> bool:
    env_ok = all(
        os.environ.get(name)
        for name in (
            "AFFLUX_KEYSTORE_PATH",
            "AFFLUX_KEYSTORE_PASSWORD",
            "AFFLUX_KEYSTORE_ALIAS",
            "AFFLUX_KEY_PASSWORD",
        )
    )
    return env_ok or (android_dir / "keystore.properties").is_file()


def resolve_ndk(env, ndk_version: str) -> dict:
    env = dict(env)
    if ndk_version:
        android_home = env.get("ANDROID_HOME")
        if not android_home:
            raise SystemExit("--ndk-version requires ANDROID_HOME to be set")
        ndk = Path(android_home) / "ndk" / ndk_version
        if not ndk.is_dir():
            raise SystemExit(f"Android NDK not found at {ndk}")
        chosen = str(ndk)
    else:
        chosen = next(
            (
                env[name]
                for name in ("ANDROID_NDK_HOME", "ANDROID_NDK_ROOT", "NDK_HOME")
                if env.get(name) and Path(env[name]).is_dir()
            ),
            None,
        )
    if chosen:
        env["ANDROID_NDK_HOME"] = chosen
        env["ANDROID_NDK_ROOT"] = chosen
        env["NDK_HOME"] = chosen
    return env


def java_major(env) -> int | None:
    java_home = env.get("JAVA_HOME")
    java = Path(java_home) / ("bin/java.exe" if os.name == "nt" else "bin/java") if java_home else "java"
    try:
        out = subprocess.run([str(java), "-version"], capture_output=True, text=True, env=env)
    except OSError:
        return None
    match = re.search(r'version "(\d+)', (out.stderr or "") + (out.stdout or ""))
    return int(match.group(1)) if match else None


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--mode", choices=["debug", "release"], default="debug")
    parser.add_argument("--abi", action="append", default=None, help="Comma-separated ABIs (repeatable)")
    parser.add_argument("--skip-rust", action="store_true")
    parser.add_argument("--lint", action="store_true")
    parser.add_argument("--install", action="store_true")
    parser.add_argument("--allow-unsigned", action="store_true")
    parser.add_argument("--ndk-version", default="")
    args = parser.parse_args()

    abis = list(DEFAULT_ABIS)
    if args.abi:
        abis = [a.strip() for item in args.abi for a in item.split(",") if a.strip()]

    repo_root = Path(__file__).resolve().parent.parent
    android_dir = repo_root / "apps" / "android"
    jni_libs = android_dir / "app" / "src" / "main" / "jniLibs"
    kotlin_out = android_dir / "app" / "src" / "main" / "java"
    env = resolve_ndk(os.environ, args.ndk_version)

    if args.mode == "release" and not args.allow_unsigned and not signing_configured(android_dir):
        print(
            "Release signing is not configured.\n"
            "Provide AFFLUX_KEYSTORE_PATH, AFFLUX_KEYSTORE_PASSWORD, AFFLUX_KEYSTORE_ALIAS and\n"
            "AFFLUX_KEY_PASSWORD env vars (or apps/android/keystore.properties), or pass\n"
            "--allow-unsigned.",
            file=sys.stderr,
        )
        return 1

    if not args.skip_rust:
        cargo_ndk_base = ["cargo", "ndk"] + [x for abi in abis for x in ("-t", abi)]
        if args.lint:
            clippy = cargo_ndk_base + ["clippy"]
            for pkg in CLIPPY_PACKAGES:
                clippy += ["-p", pkg]
            clippy += ["--all-targets", "--", "-D", "warnings"]
            run(clippy, cwd=repo_root, env=env)

        if jni_libs.exists():
            shutil.rmtree(jni_libs)
        jni_libs.mkdir(parents=True, exist_ok=True)

        # --lib: the uniffi-bindgen helper binary is host-only (cli feature);
        # Android needs just the cdylib.
        ndk_args = cargo_ndk_base + ["-o", jni_libs, "build", "--lib", "-p", "afflux-android-ffi"]
        if args.mode == "release":
            ndk_args.append("--release")
        run(ndk_args, cwd=repo_root, env=env)

        so_path = jni_libs / abis[0] / "libafflux_android_ffi.so"
        if not so_path.is_file():
            print(f"Expected native library not found at {so_path}", file=sys.stderr)
            return 1

        uniffi = ["cargo", "run", "-p", "afflux-android-ffi", "--bin", "uniffi-bindgen", "--",
                  "generate", so_path, "--language", "kotlin", "--out-dir", kotlin_out]
        if not shutil.which("ktlint"):
            uniffi.append("--no-format")
        run(uniffi, cwd=repo_root, env=env)

        generated = kotlin_out / "uniffi" / "afflux_android_ffi" / "afflux_android_ffi.kt"
        if generated.is_file():
            generated.write_text(
                generated.read_text().replace('@file:Suppress("NAME_SHADOWING")', '@file:Suppress("ALL")')
            )

    gradle_tasks = []
    if args.lint:
        gradle_tasks.append("lintDebug" if args.mode == "debug" else "lintRelease")
    gradle_tasks.append("assembleDebug" if args.mode == "debug" else "assembleRelease")
    gradle_tasks.append("--no-daemon")

    major = java_major(env)
    if major is not None and major >= 22 and "enable-native-access" not in env.get("GRADLE_OPTS", ""):
        env["GRADLE_OPTS"] = (env.get("GRADLE_OPTS", "") + " --enable-native-access=ALL-UNNAMED").strip()

    gradlew = android_dir / ("gradlew.bat" if os.name == "nt" else "gradlew")
    if os.name != "nt":
        gradlew.chmod(0o755)
    run([gradlew, *gradle_tasks], cwd=android_dir, env=env)

    apk_dir = android_dir / "app" / "build" / "outputs" / "apk" / args.mode
    if args.mode == "release":
        # Release builds ship arm64 only (x86_64 is for emulators/Chromebooks
        # and doubles the published artifact size); debug keeps both ABIs.
        for stale in apk_dir.glob("*x86_64*release*.apk"):
            print(f"Dropping x86_64 release APK (arm64-only release): {stale.name}")
            stale.unlink()
    apks = sorted(apk_dir.glob("*.apk"))
    print("\nBuilt APKs:")
    for apk in apks:
        print(f"  {apk.name} ({apk.stat().st_size} bytes)")

    if args.install:
        android_home = env.get("ANDROID_HOME")
        if not android_home:
            print("ANDROID_HOME is required for --install", file=sys.stderr)
            return 1
        adb = Path(android_home) / "platform-tools" / ("adb.exe" if os.name == "nt" else "adb")
        target = next((a for a in apks if "arm64-v8a" in a.name), apks[0] if apks else None)
        if target is None:
            print(f"No APK found to install in {apk_dir}", file=sys.stderr)
            return 1
        run([adb, "install", "-r", target], env=env)

    return 0


if __name__ == "__main__":
    sys.exit(main())
