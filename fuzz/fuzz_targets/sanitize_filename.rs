#![no_main]

use afflux_core::sanitize_filename;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(s) = std::str::from_utf8(data) {
        if let Some(name) = sanitize_filename(s) {
            assert!(!name.is_empty());
            assert!(name != "." && name != "..");
            assert!(!name.contains('/'));
            assert!(!name.contains('\\'));
            assert!(name.len() <= 200);
        }
    }
});
