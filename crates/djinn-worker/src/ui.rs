//! Embedded single-file SPA (`ui.html`) matching Alakir's warm paper-and-ink + 4x4 Bayer dither
//! design language. Authentication is handled by Alakir Zero-Trust Edge Auth (`/__alakir_auth/*`).

pub const UI_HTML: &str = include_str!("ui.html");

pub fn percent_encode_path(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}
