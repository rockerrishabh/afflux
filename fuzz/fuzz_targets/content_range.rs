#![no_main]

use afflux_core::parse_content_range;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(s) = std::str::from_utf8(data) {
        if let Some(afflux_core::ContentRange::Range { start, end, total }) = parse_content_range(s)
        {
            assert!(start <= end);
            if let Some(t) = total {
                assert!(end < t);
            }
        }
    }
});
