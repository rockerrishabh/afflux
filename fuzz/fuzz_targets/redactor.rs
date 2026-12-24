#![no_main]

use afflux_core::{
    redact_url_for_log, redact_urls_in_text, sanitize_url_for_storage, secret_absence_probe,
};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(s) = std::str::from_utf8(data) {
        let _ = sanitize_url_for_storage(s);
        let _ = redact_url_for_log(s);
        let _ = redact_urls_in_text(s);

        // Secret-absence assertions with the fuzzer input embedded in the
        // probe text, so the checks exercise input-dependent shapes rather
        // than one fixed fixture. The probe (password, query token, JWT path
        // segment) is shared with the redact.rs unit test via
        // `secret_absence_probe` so the two cannot drift.
        let (url_probe, secrets) = secret_absence_probe();
        // Embed the fuzzer input around the probe, but strip the probe
        // secrets from the input first: the assertions constrain the redacted
        // URL content, and unrelated surrounding text (which redactors
        // legitimately leave untouched) must not false-fail the target.
        let clean_s = secrets
            .iter()
            .fold(s.to_string(), |acc, secret| acc.replace(secret.as_str(), "x"));
        let text_probe = format!("{clean_s} {url_probe} {clean_s}");
        for out in [
            sanitize_url_for_storage(&url_probe),
            redact_url_for_log(&url_probe),
            redact_urls_in_text(&text_probe),
        ] {
            for secret in &secrets {
                assert!(
                    !out.contains(secret.as_str()),
                    "a probe secret survived redaction"
                );
            }
        }
    }
});
