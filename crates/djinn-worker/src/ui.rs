//! Minimal server-rendered HTML UI for inspecting Djinn sessions and sending messages.

use djinn_proto::{SessionSnapshot, SessionStatus, SessionSummary, TurnRole};

const STYLE: &str = r#"
:root { color-scheme: dark; --bg: #0d1117; --card: #161b22; --border: #30363d; --fg: #e6edf3; --muted: #8b949e; --accent: #58a6ff; --ok: #3fb950; --run: #d29922; --err: #f85149; }
* { box-sizing: border-box; }
body { margin: 0; font: 14px/1.5 -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif; background: var(--bg); color: var(--fg); }
main { max-width: 860px; margin: 0 auto; padding: 24px 16px 64px; }
a { color: var(--accent); text-decoration: none; }
a:hover { text-decoration: underline; }
header { display: flex; align-items: baseline; justify-content: space-between; margin-bottom: 20px; border-bottom: 1px solid var(--border); padding-bottom: 12px; }
h1 { margin: 0; font-size: 20px; }
.muted { color: var(--muted); font-size: 12px; }
.badge { display: inline-block; padding: 2px 8px; border-radius: 999px; font-size: 11px; font-weight: 600; text-transform: uppercase; }
.badge.idle { background: rgba(63,185,80,.15); color: var(--ok); }
.badge.running { background: rgba(210,153,34,.18); color: var(--run); }
.card { background: var(--card); border: 1px solid var(--border); border-radius: 8px; padding: 14px 16px; margin-bottom: 12px; }
.row { display: flex; align-items: center; justify-content: space-between; gap: 12px; }
.turn { background: var(--card); border: 1px solid var(--border); border-radius: 8px; padding: 12px 14px; margin-bottom: 10px; }
.turn.user { border-left: 3px solid var(--accent); }
.turn.assistant { border-left: 3px solid var(--ok); }
.turn.error { border-left: 3px solid var(--err); }
.turn pre { margin: 8px 0 0; white-space: pre-wrap; word-break: break-word; font: inherit; }
form { display: flex; gap: 8px; margin-top: 16px; }
input[type=text], textarea { flex: 1; background: var(--bg); color: var(--fg); border: 1px solid var(--border); border-radius: 6px; padding: 8px 10px; font: inherit; }
button { background: var(--accent); color: #0d1117; border: 0; border-radius: 6px; padding: 8px 14px; font-weight: 600; cursor: pointer; }
code { font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-size: 12px; color: var(--muted); }
"#;

pub fn escape_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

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

pub fn render_login(error: Option<&str>) -> String {
    let err_html = match error {
        Some(msg) => format!(
            r#"<div class="card" style="border-color:var(--err);color:var(--err)">{}</div>"#,
            escape_html(msg)
        ),
        None => String::new(),
    };
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>Djinn — Sign in</title>
<style>{STYLE}</style>
</head>
<body>
<main style="max-width:420px;margin-top:64px">
  <header>
    <h1>Djinn</h1>
    <span class="muted">Private</span>
  </header>
  {err_html}
  <form method="POST" action="/login" class="card" style="flex-direction:column">
    <input type="password" name="token" placeholder="Access token" required autofocus style="background:var(--bg);color:var(--fg);border:1px solid var(--border);border-radius:6px;padding:8px 10px;font:inherit">
    <button type="submit">Sign in</button>
  </form>
</main>
</body>
</html>"#
    )
}

fn format_cost(micro_usd: u64) -> String {
    let dollars = micro_usd / 1_000_000;
    let frac = (micro_usd % 1_000_000) / 100; // 4 decimal places
    format!("${dollars}.{frac:04}")
}

pub fn render_index(sessions: &[SessionSummary]) -> String {
    let mut rows = String::new();
    if sessions.is_empty() {
        rows.push_str(
            r#"<div class="card"><span class="muted">No sessions yet. Mention Djinn in Slack or send a message below.</span></div>"#,
        );
    } else {
        for s in sessions {
            let (cls, label) = match s.status {
                SessionStatus::Idle => ("idle", "idle"),
                SessionStatus::Running => ("running", "running"),
            };
            let href = format!("/sessions/{}", percent_encode_path(&s.id));
            let queued = if s.queued_count > 0 {
                format!(" · {} queued", s.queued_count)
            } else {
                String::new()
            };
            let cost = if s.total_cost_micro_usd > 0 {
                format!(" · {}", format_cost(s.total_cost_micro_usd))
            } else {
                String::new()
            };
            rows.push_str(&format!(
                r#"<div class="card">
  <div class="row">
    <a href="{href}"><strong>{}</strong></a>
    <span class="badge {cls}">{label}</span>
  </div>
  <div class="muted" style="margin-top:4px">{} turns{queued}{cost}</div>
  <div style="margin-top:6px">{}</div>
</div>"#,
                escape_html(&s.id),
                s.turn_count,
                escape_html(&s.last_preview),
            ));
        }
    }

    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>Djinn — Sessions</title>
<style>{STYLE}</style>
</head>
<body>
<main>
  <header>
    <h1>Djinn</h1>
    <span class="muted">Alakir-native agent sessions</span>
  </header>
  <form method="POST" action="/api/messages" class="card" style="margin-bottom:20px">
    <input type="text" name="text" placeholder="Start a new web session..." required>
    <button type="submit">Send</button>
  </form>
  {rows}
</main>
</body>
</html>"#
    )
}

pub fn render_session(snap: &SessionSnapshot) -> String {
    let (cls, label) = match snap.status {
        SessionStatus::Idle => ("idle", "idle"),
        SessionStatus::Running => ("running", "running"),
    };
    let refresh = if snap.status == SessionStatus::Running {
        r#"<meta http-equiv="refresh" content="3">"#
    } else {
        ""
    };

    let mut body = String::new();
    if snap.turns.is_empty() {
        body.push_str(r#"<div class="card muted">No messages yet.</div>"#);
    } else {
        for t in &snap.turns {
            let role_cls = match t.role {
                TurnRole::User => "user",
                TurnRole::Assistant => "assistant",
                TurnRole::Error => "error",
            };
            let mut meta = vec![role_cls.to_string()];
            if let Some(c) = t.cost_micro_usd
                && c > 0
            {
                meta.push(format_cost(c));
            }
            if let Some(n) = t.num_turns {
                meta.push(format!("{n} steps"));
            }
            if let Some(ms) = t.duration_ms {
                meta.push(format!("{:.1}s", ms as f64 / 1000.0));
            }
            body.push_str(&format!(
                r#"<div class="turn {role_cls}">
  <div class="row"><strong>{}</strong><span class="muted">{}</span></div>
  <pre>{}</pre>
</div>"#,
                escape_html(&t.author),
                escape_html(&meta.join(" · ")),
                escape_html(&t.text),
            ));
        }
    }

    if !snap.queued.is_empty() {
        body.push_str(r#"<div class="card"><strong>Queued</strong>"#);
        for q in &snap.queued {
            body.push_str(&format!(
                r#"<div class="muted" style="margin-top:6px">{}: {}</div>"#,
                escape_html(&q.user),
                escape_html(&q.text),
            ));
        }
        body.push_str("</div>");
    }

    let claude_sid = snap.claude_session_id.as_deref().unwrap_or("—");
    let cas_ref = snap.session_cas.as_deref().unwrap_or("—");
    let action = format!("/api/sessions/{}/messages", percent_encode_path(&snap.id));

    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
{refresh}
<title>Djinn — {}</title>
<style>{STYLE}</style>
</head>
<body>
<main>
  <header>
    <div>
      <a href="/" class="muted">← Sessions</a>
      <h1 style="margin-top:4px">{}</h1>
    </div>
    <span class="badge {cls}">{label}</span>
  </header>
  <div class="card muted" style="margin-bottom:16px">
    <div>claude session: <code>{}</code></div>
    <div>session cas: <code>{}</code></div>
    <div>total cost: <code>{}</code></div>
  </div>
  {body}
  <form method="POST" action="{action}">
    <input type="text" name="text" placeholder="Reply in session..." required>
    <button type="submit">Send</button>
  </form>
</main>
</body>
</html>"#,
        escape_html(&snap.id),
        escape_html(&snap.id),
        escape_html(claude_sid),
        escape_html(cas_ref),
        escape_html(&format_cost(snap.total_cost_micro_usd)),
    )
}
