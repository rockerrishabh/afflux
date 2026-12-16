// Host-only helper: generates Kotlin bindings from the built cdylib.
// The `cli` feature of uniffi is excluded from Android targets (size), so
// on Android this binary is an empty stub that only exists so that
// `--all-targets` builds (e.g. cargo-ndk clippy) still compile.
#[cfg(not(target_os = "android"))]
fn main() {
    uniffi::uniffi_bindgen_main();
}

#[cfg(target_os = "android")]
fn main() {}
