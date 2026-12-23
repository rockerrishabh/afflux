#![no_main]

use afflux_core::parse_content_disposition;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(s) = std::str::from_utf8(data) {
        if let Some(name) = parse_content_disposition(s) {
            assert!(!name.contains('/'));
            assert!(!name.contains('\\'));
            assert!(name.len() <= 200);
        }
    }
});
