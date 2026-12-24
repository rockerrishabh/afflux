#![no_main]

use afflux_core::media::hls::parse_m3u8;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(text) = std::str::from_utf8(data) {
        let _ = parse_m3u8(text, "https://cdn.example.com/stream/master.m3u8");
    }
});
