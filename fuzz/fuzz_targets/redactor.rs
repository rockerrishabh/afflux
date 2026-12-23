#![no_main]

use afflux_core::{redact_url_for_log, redact_urls_in_text, sanitize_url_for_storage};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(s) = std::str::from_utf8(data) {
        let _ = sanitize_url_for_storage(s);
        let _ = redact_url_for_log(s);
        let _ = redact_urls_in_text(s);
    }
});
