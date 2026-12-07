//! Pure-Rust SHA-256, HMAC-SHA256, Slack Events API verification, and Slack Web API helpers.
//! Zero external crypto crates so the Wasm bundle stays tiny and builds offline on wasm32.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

const MAX_TIMESTAMP_SKEW_SECS: u64 = 300;

/// Minimal pure-Rust SHA-256 (FIPS 180-4).
pub fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut padded = Vec::with_capacity(data.len() + 72);
    padded.extend_from_slice(data);
    padded.push(0x80);
    while (padded.len() % 64) != 56 {
        padded.push(0);
    }
    padded.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in padded.as_chunks::<64>().0 {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[i * 4],
                chunk[i * 4 + 1],
                chunk[i * 4 + 2],
                chunk[i * 4 + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);

            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }

        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// HMAC-SHA256 (RFC 2104).
pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut k_block = [0u8; 64];
    if key.len() > 64 {
        let hashed = sha256(key);
        k_block[..32].copy_from_slice(&hashed);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }

    let mut inner = Vec::with_capacity(64 + msg.len());
    for b in k_block {
        inner.push(b ^ 0x36);
    }
    inner.extend_from_slice(msg);
    let inner_hash = sha256(&inner);

    let mut outer = [0u8; 96];
    for (i, b) in k_block.iter().enumerate() {
        outer[i] = b ^ 0x5c;
    }
    outer[64..].copy_from_slice(&inner_hash);
    sha256(&outer)
}

pub fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn header_ci<'a>(headers: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    if let Some(v) = headers.get(name) {
        return Some(v.as_str());
    }
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// Compute Slack's `v0=<hex>` request signature.
pub fn compute_slack_signature(signing_secret: &str, timestamp: &str, body: &[u8]) -> String {
    let mut base = Vec::with_capacity(3 + timestamp.len() + 1 + body.len());
    base.extend_from_slice(b"v0:");
    base.extend_from_slice(timestamp.as_bytes());
    base.push(b':');
    base.extend_from_slice(body);
    format!(
        "v0={}",
        hex_encode(&hmac_sha256(signing_secret.as_bytes(), &base))
    )
}

/// Verify Slack `X-Slack-Request-Timestamp` + `X-Slack-Signature` headers.
pub fn verify_slack_request(
    signing_secret: &str,
    headers: &BTreeMap<String, String>,
    body: &[u8],
    now_ms: u64,
) -> Result<(), &'static str> {
    let ts_str = header_ci(headers, "x-slack-request-timestamp")
        .ok_or("missing x-slack-request-timestamp")?;
    let sig = header_ci(headers, "x-slack-signature").ok_or("missing x-slack-signature")?;
    let ts_secs: u64 = ts_str
        .parse()
        .map_err(|_| "invalid x-slack-request-timestamp")?;
    let now_secs = now_ms / 1000;
    if now_secs.abs_diff(ts_secs) > MAX_TIMESTAMP_SKEW_SECS {
        return Err("stale slack timestamp");
    }
    let expected = compute_slack_signature(signing_secret, ts_str, body);
    if !ct_eq(expected.as_bytes(), sig.as_bytes()) {
        return Err("invalid slack signature");
    }
    Ok(())
}

#[derive(Debug, Clone, Deserialize)]
pub struct SlackEnvelope {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub challenge: Option<String>,
    #[serde(default)]
    pub event_id: Option<String>,
    #[serde(default)]
    pub event: Option<SlackEvent>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SlackFile {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub mimetype: String,
    #[serde(default)]
    pub url_private_download: Option<String>,
    #[serde(default)]
    pub url_private: Option<String>,
    #[serde(default)]
    pub size: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SlackEvent {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub channel: Option<String>,
    #[serde(default)]
    pub channel_type: Option<String>,
    #[serde(default)]
    pub user: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub ts: Option<String>,
    #[serde(default)]
    pub thread_ts: Option<String>,
    #[serde(default)]
    pub bot_id: Option<String>,
    #[serde(default)]
    pub subtype: Option<String>,
    #[serde(default)]
    pub files: Vec<SlackFile>,
}

/// Strip leading `<@U12345>` mention prefix when someone @mentions the bot.
pub fn strip_leading_mention(text: &str) -> String {
    let trimmed = text.trim();
    if let Some(rest) = trimmed.strip_prefix("<@")
        && let Some((_, after)) = rest.split_once('>')
    {
        return after.trim().to_string();
    }
    trimmed.to_string()
}

#[derive(Debug, Clone, Serialize)]
pub struct PostMessageBody<'a> {
    pub channel: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    pub thread_ts: &'a str,
    pub text: &'a str,
}

#[derive(Debug, Clone, Serialize)]
pub struct PostBlocksBody<'a> {
    pub channel: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    pub thread_ts: &'a str,
    pub text: &'a str,
    pub blocks: serde_json::Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct UpdateMessageBody<'a> {
    pub channel: &'a str,
    pub ts: &'a str,
    pub text: &'a str,
    pub blocks: serde_json::Value,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReactionBody<'a> {
    pub channel: &'a str,
    pub timestamp: &'a str,
    pub name: &'a str,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ButtonActionValue {
    pub session_id: String,
    pub option: String,
    #[serde(default)]
    pub question: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SlackInteraction {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub user: Option<SlackInteractionUser>,
    #[serde(default)]
    pub channel: Option<SlackInteractionChannel>,
    #[serde(default)]
    pub message: Option<SlackInteractionMessage>,
    #[serde(default)]
    pub actions: Vec<SlackInteractionAction>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SlackInteractionUser {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub username: String,
    #[serde(default)]
    pub name: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SlackInteractionChannel {
    #[serde(default)]
    pub id: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SlackInteractionMessage {
    #[serde(default)]
    pub ts: String,
    #[serde(default)]
    pub thread_ts: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SlackInteractionAction {
    #[serde(default)]
    pub action_id: String,
    #[serde(default)]
    pub value: Option<String>,
}

pub const SLACK_CHUNK_MAX_CHARS: usize = 3_800;

/// Convert standard GitHub/Claude Markdown into clean Slack `mrkdwn`.
///
/// - Strips fenced code block language tags (Slack prints them literally) and preserves code verbatim.
/// - Wraps contiguous Markdown pipe tables in fenced code blocks so columns stay readable.
/// - Converts headings (`# Title`), `**bold**`/`__bold__`, `~~strike~~`, `[text](url)`, and `- ` bullets.
pub fn markdown_to_slack_mrkdwn(input: &str) -> String {
    let lines: Vec<&str> = input.lines().collect();
    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut in_code = false;
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();

        if trimmed.starts_with("```") {
            in_code = !in_code;
            out.push("```".to_string());
            i += 1;
            continue;
        }
        if in_code {
            out.push(line.to_string());
            i += 1;
            continue;
        }

        // Detect contiguous Markdown pipe table (at least 2 rows, second row is `|---|`).
        if is_table_row(trimmed) && i + 1 < lines.len() && is_table_separator(lines[i + 1].trim()) {
            out.push("```".to_string());
            while i < lines.len() && is_table_row(lines[i].trim()) {
                out.push(lines[i].trim().to_string());
                i += 1;
            }
            out.push("```".to_string());
            continue;
        }

        if is_horizontal_rule(trimmed) {
            out.push("───".to_string());
            i += 1;
            continue;
        }

        if let Some(heading) = strip_heading(trimmed) {
            out.push(format!("*{}*", format_inline_mrkdwn(heading.trim())));
            i += 1;
            continue;
        }

        if let Some(rest) = trimmed.strip_prefix("> ") {
            out.push(format!("> {}", format_inline_mrkdwn(rest)));
            i += 1;
            continue;
        }

        // Unordered list bullets (`- ` or `* `), preserving leading indentation.
        let indent_len = line.len() - line.trim_start().len();
        let after_indent = &line[indent_len..];
        if let Some(item) = after_indent
            .strip_prefix("- ")
            .or_else(|| after_indent.strip_prefix("* "))
        {
            let indent = &line[..indent_len];
            out.push(format!("{indent}• {}", format_inline_mrkdwn(item)));
            i += 1;
            continue;
        }

        out.push(format_inline_mrkdwn(line));
        i += 1;
    }

    if in_code {
        out.push("```".to_string());
    }
    out.join("\n")
}

fn is_table_row(trimmed: &str) -> bool {
    trimmed.starts_with('|') && trimmed.ends_with('|') && trimmed.len() >= 3
}

fn is_table_separator(trimmed: &str) -> bool {
    is_table_row(trimmed)
        && trimmed
            .chars()
            .all(|c| matches!(c, '|' | '-' | ':' | ' ' | '\t'))
        && trimmed.contains('-')
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    trimmed.len() >= 3
        && (trimmed.chars().all(|c| c == '-')
            || trimmed.chars().all(|c| c == '*')
            || trimmed.chars().all(|c| c == '_'))
}

fn strip_heading(trimmed: &str) -> Option<&str> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) {
        trimmed[hashes..].strip_prefix(' ')
    } else {
        None
    }
}

fn format_inline_mrkdwn(line: &str) -> String {
    // Preserve inline `code` spans verbatim.
    let mut out = String::with_capacity(line.len());
    let mut rest = line;
    while let Some(start) = rest.find('`') {
        out.push_str(&format_inline_plain(&rest[..start]));
        let after_open = &rest[start + 1..];
        if let Some(end) = after_open.find('`') {
            out.push('`');
            out.push_str(&after_open[..end]);
            out.push('`');
            rest = &after_open[end + 1..];
        } else {
            out.push('`');
            out.push_str(&format_inline_plain(after_open));
            return out;
        }
    }
    out.push_str(&format_inline_plain(rest));
    out
}

fn format_inline_plain(s: &str) -> String {
    let links = convert_md_links(s);
    let bold1 = replace_delimited_pair(&links, "**", "*");
    let bold2 = replace_delimited_pair(&bold1, "__", "*");
    replace_delimited_pair(&bold2, "~~", "~")
}

fn convert_md_links(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(open_b) = rest.find('[') {
        out.push_str(&rest[..open_b]);
        let after_open = &rest[open_b + 1..];
        if let Some(close_b) = after_open.find("](") {
            let label = &after_open[..close_b];
            let after_mid = &after_open[close_b + 2..];
            if let Some(close_p) = after_mid.find(')') {
                let url = &after_mid[..close_p];
                if !label.contains('\n')
                    && (url.starts_with("http://")
                        || url.starts_with("https://")
                        || url.starts_with("mailto:"))
                {
                    out.push('<');
                    out.push_str(url);
                    out.push('|');
                    out.push_str(label);
                    out.push('>');
                    rest = &after_mid[close_p + 1..];
                    continue;
                }
            }
        }
        out.push('[');
        rest = after_open;
    }
    out.push_str(rest);
    out
}

fn replace_delimited_pair(s: &str, from: &str, to: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(start) = rest.find(from) {
        let after_open = &rest[start + from.len()..];
        if let Some(end) = after_open.find(from)
            && end > 0
        {
            out.push_str(&rest[..start]);
            out.push_str(to);
            out.push_str(&after_open[..end]);
            out.push_str(to);
            rest = &after_open[end + from.len()..];
            continue;
        }
        out.push_str(&rest[..start + from.len()]);
        rest = after_open;
    }
    out.push_str(rest);
    out
}

/// Split long Slack `mrkdwn` text into chunks <= `max_chars`, keeping fenced code blocks balanced.
pub fn chunk_slack_text(text: &str, max_chars: usize) -> Vec<String> {
    let limit = max_chars.max(200);
    if text.chars().count() <= limit {
        return vec![text.to_string()];
    }

    let mut chunks = Vec::new();
    let mut cur = String::new();
    let mut cur_chars = 0usize;
    let mut in_code = false;

    for line in text.lines() {
        let is_fence = line.trim() == "```";
        let line_chars = line.chars().count();
        // Reserve 5 chars so we can close a code fence cleanly if needed.
        let need = if cur.is_empty() {
            line_chars
        } else {
            line_chars + 1
        };

        if !cur.is_empty() && cur_chars + need + 5 > limit {
            if in_code {
                cur.push_str("\n```");
            }
            chunks.push(cur);
            cur = String::new();
            cur_chars = 0;
            if in_code {
                cur.push_str("```\n");
                cur_chars = 4;
            }
        }

        if line_chars + 5 > limit {
            // Very long single line: split on char boundaries.
            let mut piece = String::new();
            let mut count = 0usize;
            for ch in line.chars() {
                piece.push(ch);
                count += 1;
                if count >= limit - 10 {
                    if !cur.is_empty() {
                        if in_code {
                            cur.push_str("\n```");
                        }
                        chunks.push(cur);
                        cur = if in_code {
                            "```\n".to_string()
                        } else {
                            String::new()
                        };
                    }
                    cur.push_str(&piece);
                    if in_code {
                        cur.push_str("\n```");
                    }
                    chunks.push(cur);
                    cur = if in_code {
                        "```\n".to_string()
                    } else {
                        String::new()
                    };
                    cur_chars = cur.chars().count();
                    piece.clear();
                    count = 0;
                }
            }
            if !piece.is_empty() {
                if !cur.is_empty() && !cur.ends_with('\n') {
                    cur.push('\n');
                    cur_chars += 1;
                }
                cur.push_str(&piece);
                cur_chars += piece.chars().count();
            }
        } else {
            if !cur.is_empty() && !cur.ends_with('\n') {
                cur.push('\n');
                cur_chars += 1;
            }
            cur.push_str(line);
            cur_chars += line_chars;
        }

        if is_fence {
            in_code = !in_code;
        }
    }

    if !cur.is_empty() {
        if in_code {
            cur.push_str("\n```");
        }
        chunks.push(cur);
    }

    if chunks.is_empty() {
        chunks.push(String::new());
    }
    chunks
}

fn truncate_chars(s: &str, max: usize) -> String {
    let mut out: String = s.chars().take(max).collect();
    if s.chars().count() > max && max > 1 {
        out.pop();
        out.push('…');
    }
    out
}

/// Build Slack Block Kit blocks for an interactive question with clickable option buttons.
pub fn build_options_blocks(
    session_id: &str,
    question: &str,
    options: &[String],
) -> serde_json::Value {
    let q_mrkdwn = truncate_chars(&markdown_to_slack_mrkdwn(question), 2_900);
    let buttons: Vec<serde_json::Value> = options
        .iter()
        .take(5)
        .enumerate()
        .map(|(idx, opt)| {
            let val = serde_json::to_string(&ButtonActionValue {
                session_id: session_id.to_string(),
                option: opt.clone(),
                question: truncate_chars(question, 400),
            })
            .unwrap_or_default();
            let mut btn = serde_json::json!({
                "type": "button",
                "action_id": format!("djinn_opt:{idx}"),
                "text": {
                    "type": "plain_text",
                    "text": truncate_chars(opt, 75),
                    "emoji": true
                },
                "value": val
            });
            if idx == 0 && opt.to_ascii_lowercase().contains("recommended") {
                btn["style"] = serde_json::json!("primary");
            }
            btn
        })
        .collect();

    serde_json::json!([
        {
            "type": "section",
            "text": {
                "type": "mrkdwn",
                "text": q_mrkdwn
            }
        },
        {
            "type": "actions",
            "elements": buttons
        }
    ])
}

/// Build replacement Slack Block Kit blocks once a user clicks an option button.
pub fn build_answered_blocks(
    question: &str,
    chosen: &str,
    user_display: &str,
) -> serde_json::Value {
    let q_mrkdwn = truncate_chars(&markdown_to_slack_mrkdwn(question), 2_800);
    serde_json::json!([
        {
            "type": "section",
            "text": {
                "type": "mrkdwn",
                "text": q_mrkdwn
            }
        },
        {
            "type": "context",
            "elements": [
                {
                    "type": "mrkdwn",
                    "text": format!("✓ Selected *{}* by {}", chosen, user_display)
                }
            ]
        }
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc4231_hmac_sha256_case_2() {
        // Key = "Jefe", Data = "what do ya want for nothing?"
        let mac = hmac_sha256(b"Jefe", b"what do ya want for nothing?");
        assert_eq!(
            hex_encode(&mac),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn slack_official_signature_vector() {
        // From https://api.slack.com/authentication/verifying-requests-from-slack
        let secret = "8f742231b10e8888abcd99yyyzzz85a5";
        let ts = "1531420618";
        let body = b"token=xyzz0WbapA4vBCDEFasx0q6G&team_id=T1DC2JH3J&team_domain=testteamnow&channel_id=G8PSS9T3V&channel_name=foobar&user_id=U2CERLKJA&user_name=roadrunner&command=%2Fwebhook-collect&text=&response_url=https%3A%2F%2Fhooks.slack.com%2Fcommands%2FT1DC2JH3J%2F397700885554%2F96rGlfmibIGlgcZRskXaIFfN&trigger_id=398738663015.47445629121.803a0bc887a14d10d2c447fce8b6703c";
        let sig = compute_slack_signature(secret, ts, body);
        assert_eq!(
            sig,
            "v0=a2114d57b48eac39b9ad189dd8316235a7b4a8d21a10bd27519666489c69b503"
        );

        let mut headers = BTreeMap::new();
        headers.insert("X-Slack-Request-Timestamp".into(), ts.into());
        headers.insert("X-Slack-Signature".into(), sig);
        assert!(verify_slack_request(secret, &headers, body, 1_531_420_620_000).is_ok());
        assert!(verify_slack_request(secret, &headers, body, 1_531_421_620_000).is_err());
    }

    #[test]
    fn strips_bot_mention() {
        assert_eq!(
            strip_leading_mention("<@U01ABC> fix the bug"),
            "fix the bug"
        );
        assert_eq!(strip_leading_mention("plain message"), "plain message");
    }

    #[test]
    fn converts_markdown_to_slack_mrkdwn() {
        let md = "## Summary\n- **Fast** [report](https://djinn.dziban.net/pages/x) with `**raw**` code\n~~old~~\n```rust\nlet x = **not_bold**;\n```\n| A | B |\n|---|---|\n| 1 | 2 |";
        let got = markdown_to_slack_mrkdwn(md);
        assert!(got.contains("*Summary*"));
        assert!(
            got.contains("• *Fast* <https://djinn.dziban.net/pages/x|report> with `**raw**` code")
        );
        assert!(got.contains("~old~"));
        assert!(got.contains("```\nlet x = **not_bold**;\n```"));
        assert!(got.contains("```\n| A | B |\n|---|---|\n| 1 | 2 |\n```"));
    }

    #[test]
    fn chunks_long_text_preserving_code_fences() {
        let mut big = String::from("```\n");
        for i in 0..30 {
            big.push_str(&format!("line {i:02} aaaaaaaaaaaaaaaa\n"));
        }
        big.push_str("```");
        let chunks = chunk_slack_text(&big, 220);
        assert!(chunks.len() >= 2);
        for c in &chunks {
            assert!(c.chars().count() <= 220, "chunk too long: {}", c.len());
            assert_eq!(
                c.matches("```").count() % 2,
                0,
                "unbalanced code fence in chunk: {c}"
            );
        }
    }

    #[test]
    fn builds_block_kit_option_buttons() {
        let blocks = build_options_blocks(
            "C1:1700.1",
            "Which **approach**?",
            &["Option A (Recommended)".into(), "Option B".into()],
        );
        let arr = blocks.as_array().unwrap();
        assert_eq!(arr.len(), 2);
        assert_eq!(arr[0]["text"]["text"], "Which *approach*?");
        let elems = arr[1]["elements"].as_array().unwrap();
        assert_eq!(elems.len(), 2);
        assert_eq!(elems[0]["style"], "primary");
        assert!(elems[1].get("style").is_none());
    }
}
