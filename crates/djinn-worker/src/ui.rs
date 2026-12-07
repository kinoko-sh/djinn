//! Minimal server-rendered HTML UI for inspecting Djinn sessions, dynamic agents, skills,
//! shared memories, and published CAS pages.

use djinn_proto::{
    AgentDef, MemoryEntry, PageEntry, SessionSnapshot, SessionStatus, SessionSummary, SkillDef,
    TurnRole,
};

const STYLE: &str = r#"
:root { color-scheme: dark; --bg: #0d1117; --card: #161b22; --border: #30363d; --fg: #e6edf3; --muted: #8b949e; --accent: #58a6ff; --ok: #3fb950; --run: #d29922; --err: #f85149; }
* { box-sizing: border-box; }
body { margin: 0; font: 14px/1.5 -apple-system, BlinkMacSystemFont, "Segoe UI", sans-serif; background: var(--bg); color: var(--fg); }
main { max-width: 900px; margin: 0 auto; padding: 20px 16px 64px; }
a { color: var(--accent); text-decoration: none; }
a:hover { text-decoration: underline; }
header { display: flex; align-items: center; justify-content: space-between; gap: 16px; margin-bottom: 20px; border-bottom: 1px solid var(--border); padding-bottom: 12px; flex-wrap: wrap; }
nav { display: flex; gap: 14px; align-items: center; }
nav a { color: var(--muted); font-weight: 500; }
nav a.active { color: var(--fg); }
h1 { margin: 0; font-size: 20px; }
h2 { margin: 20px 0 10px; font-size: 15px; color: var(--muted); text-transform: uppercase; letter-spacing: .04em; }
.muted { color: var(--muted); font-size: 12px; }
.badge { display: inline-block; padding: 2px 8px; border-radius: 999px; font-size: 11px; font-weight: 600; text-transform: uppercase; }
.badge.idle { background: rgba(63,185,80,.15); color: var(--ok); }
.badge.running { background: rgba(210,153,34,.18); color: var(--run); }
.badge.tag { background: rgba(88,166,255,.15); color: var(--accent); text-transform: none; }
.card { background: var(--card); border: 1px solid var(--border); border-radius: 8px; padding: 14px 16px; margin-bottom: 12px; }
.row { display: flex; align-items: center; justify-content: space-between; gap: 12px; }
.turn { background: var(--card); border: 1px solid var(--border); border-radius: 8px; padding: 12px 14px; margin-bottom: 10px; }
.turn.user { border-left: 3px solid var(--accent); }
.turn.assistant { border-left: 3px solid var(--ok); }
.turn.progress { border-left: 3px solid var(--run); opacity: .88; }
.turn.error { border-left: 3px solid var(--err); }
.turn pre, pre.md { margin: 8px 0 0; white-space: pre-wrap; word-break: break-word; font: inherit; }
form.inline { display: flex; gap: 8px; margin-top: 16px; }
form.stack { display: flex; flex-direction: column; gap: 8px; }
input[type=text], input[type=password], textarea { width: 100%; background: var(--bg); color: var(--fg); border: 1px solid var(--border); border-radius: 6px; padding: 8px 10px; font: inherit; }
textarea { min-height: 90px; font-family: ui-monospace, SFMono-Regular, Menlo, monospace; font-size: 12px; }
button { background: var(--accent); color: #0d1117; border: 0; border-radius: 6px; padding: 8px 14px; font-weight: 600; cursor: pointer; align-self: flex-start; }
button.danger { background: transparent; color: var(--err); border: 1px solid var(--border); padding: 4px 10px; font-size: 12px; }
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

fn format_cost(micro_usd: u64) -> String {
    let dollars = micro_usd / 1_000_000;
    let frac = (micro_usd % 1_000_000) / 100;
    format!("${dollars}.{frac:04}")
}

fn shell(title: &str, active_tab: &str, extra_head: &str, content: &str) -> String {
    let nav_item = |href: &str, label: &str, key: &str| {
        let cls = if active_tab == key {
            r#" class="active""#
        } else {
            ""
        };
        format!(r#"<a href="{href}"{cls}>{label}</a>"#)
    };
    let nav = format!(
        "{}{}{}{}{}",
        nav_item("/", "Sessions", "sessions"),
        nav_item("/agents", "Agents", "agents"),
        nav_item("/skills", "Skills", "skills"),
        nav_item("/memories", "Memories", "memories"),
        nav_item("/pages", "Pages", "pages"),
    );
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
{extra_head}
<title>Djinn — {}</title>
<style>{STYLE}</style>
</head>
<body>
<main>
  <header>
    <h1><a href="/" style="color:var(--fg);text-decoration:none">Djinn</a></h1>
    <nav>{nav}</nav>
  </header>
  {content}
</main>
</body>
</html>"#,
        escape_html(title),
    )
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
  <form method="POST" action="/login" class="card stack">
    <input type="password" name="token" placeholder="Access token" required autofocus>
    <button type="submit">Sign in</button>
  </form>
</main>
</body>
</html>"#
    )
}

pub fn render_index(sessions: &[SessionSummary]) -> String {
    let mut rows = String::new();
    if sessions.is_empty() {
        rows.push_str(
            r#"<div class="card"><span class="muted">No sessions yet. Mention Djinn in Slack or start one above.</span></div>"#,
        );
    } else {
        for s in sessions {
            let (cls, label) = match s.status {
                SessionStatus::Idle => ("idle", "idle"),
                SessionStatus::Running => ("running", "running"),
            };
            let href = format!("/sessions/{}", percent_encode_path(&s.id));
            let agent_badge = s
                .agent_name
                .as_deref()
                .map(|a| format!(r#" <span class="badge tag">@{}</span>"#, escape_html(a)))
                .unwrap_or_default();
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
    <div><a href="{href}"><strong>{}</strong></a>{agent_badge}</div>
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

    let content = format!(
        r#"<form method="POST" action="/api/messages" class="card inline" style="margin-top:0;margin-bottom:20px">
    <input type="text" name="text" placeholder="Start a new session (tip: /agent <name> <prompt>)..." required>
    <button type="submit">Send</button>
  </form>
  {rows}"#
    );
    shell("Sessions", "sessions", "", &content)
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
                TurnRole::Progress => "progress",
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

    let agent_lbl = snap.agent_name.as_deref().unwrap_or("lead (default)");
    let claude_sid = snap.claude_session_id.as_deref().unwrap_or("—");
    let cas_ref = snap.session_cas.as_deref().unwrap_or("—");
    let action = format!("/api/sessions/{}/messages", percent_encode_path(&snap.id));

    let parent_line = snap
        .parent_session_id
        .as_deref()
        .map(|p| {
            format!(
                r#"<div>parent session: <a href="/sessions/{}"><code>{}</code></a></div>"#,
                percent_encode_path(p),
                escape_html(p),
            )
        })
        .unwrap_or_default();
    let children_line = if snap.children.is_empty() {
        String::new()
    } else {
        let links: Vec<String> = snap
            .children
            .iter()
            .map(|c| {
                format!(
                    r#"<a href="/sessions/{}"><code>{}</code></a>"#,
                    percent_encode_path(c),
                    escape_html(c),
                )
            })
            .collect();
        format!("<div>sub-agents: {}</div>", links.join(" · "))
    };

    let content = format!(
        r#"<div class="row" style="margin-bottom:12px">
    <div><a href="/" class="muted">← Sessions</a> · <strong>{}</strong></div>
    <span class="badge {cls}">{label}</span>
  </div>
  <div class="card muted" style="margin-bottom:16px">
    <div>agent: <code>{}</code> · total cost: <code>{}</code></div>
    {parent_line}{children_line}
    <div>claude session: <code>{}</code></div>
    <div>session cas: <code>{}</code></div>
  </div>
  {body}
  <form method="POST" action="{action}" class="inline">
    <input type="text" name="text" placeholder="Reply in session (or /agent <name> <prompt>)..." required>
    <button type="submit">Send</button>
  </form>"#,
        escape_html(&snap.id),
        escape_html(agent_lbl),
        escape_html(&format_cost(snap.total_cost_micro_usd)),
        escape_html(claude_sid),
        escape_html(cas_ref),
    );
    shell(&snap.id, "sessions", refresh, &content)
}

pub fn render_agents(agents: &[AgentDef]) -> String {
    let mut rows = String::new();
    if agents.is_empty() {
        rows.push_str(
            r#"<div class="card muted">No dynamic agents defined yet. Create one named <code>lead</code> to set the default persona, or specialists like <code>reviewer</code> / <code>coder</code>.</div>"#,
        );
    } else {
        for a in agents {
            let del = format!("/api/agents/{}/delete", percent_encode_path(&a.name));
            let skills_lbl = if a.skills.is_empty() {
                "all skills".to_string()
            } else {
                a.skills.join(", ")
            };
            let model_lbl = if a.model.is_empty() {
                "default".into()
            } else {
                a.model.clone()
            };
            rows.push_str(&format!(
                r#"<div class="card">
  <div class="row">
    <div><strong>{}</strong> <span class="muted">{} · model: {} · skills: {}</span></div>
    <form method="POST" action="{del}" style="margin:0"><button class="danger" type="submit">Delete</button></form>
  </div>
  <pre class="md muted">{}</pre>
</div>"#,
                escape_html(&a.name),
                escape_html(&a.description),
                escape_html(&model_lbl),
                escape_html(&skills_lbl),
                escape_html(&a.soul_md),
            ));
        }
    }

    let content = format!(
        r#"<div class="card">
    <strong style="display:block;margin-bottom:10px">Create / Update Agent</strong>
    <form method="POST" action="/api/agents" class="stack">
      <input type="text" name="name" placeholder="name (e.g. lead, reviewer, coder)" required>
      <input type="text" name="description" placeholder="short description">
      <input type="text" name="model" placeholder="model override (optional, e.g. sonnet, opus)">
      <input type="text" name="skills" placeholder="comma-separated skill names (blank = all skills)">
      <textarea name="soul_md" placeholder="SOUL / system prompt markdown..."></textarea>
      <button type="submit">Save Agent</button>
    </form>
  </div>
  <h2>Agents ({})</h2>
  {rows}"#,
        agents.len(),
    );
    shell("Agents", "agents", "", &content)
}

pub fn render_skills(skills: &[SkillDef]) -> String {
    let mut rows = String::new();
    if skills.is_empty() {
        rows.push_str(
            r#"<div class="card muted">No skills yet. Skills are hydrated into <code>.claude/skills/&lt;name&gt;/SKILL.md</code> on every turn.</div>"#,
        );
    } else {
        for s in skills {
            let del = format!("/api/skills/{}/delete", percent_encode_path(&s.name));
            rows.push_str(&format!(
                r#"<div class="card">
  <div class="row">
    <div><strong>{}</strong> <span class="muted">{}</span></div>
    <form method="POST" action="{del}" style="margin:0"><button class="danger" type="submit">Delete</button></form>
  </div>
  <pre class="md muted">{}</pre>
</div>"#,
                escape_html(&s.name),
                escape_html(&s.description),
                escape_html(&s.content_md),
            ));
        }
    }

    let content = format!(
        r#"<div class="card">
    <strong style="display:block;margin-bottom:10px">Create / Update Skill</strong>
    <form method="POST" action="/api/skills" class="stack">
      <input type="text" name="name" placeholder="skill name (e.g. rust-style, deploy-checklist)" required>
      <input type="text" name="description" placeholder="when Claude should activate this skill">
      <textarea name="content_md" placeholder="SKILL.md body markdown..." required></textarea>
      <button type="submit">Save Skill</button>
    </form>
  </div>
  <h2>Skills ({})</h2>
  {rows}"#,
        skills.len(),
    );
    shell("Skills", "skills", "", &content)
}

pub fn render_memories(memories: &[MemoryEntry]) -> String {
    let mut rows = String::new();
    if memories.is_empty() {
        rows.push_str(
            r#"<div class="card muted">No shared memories yet. Global &amp; agent-scoped memories are injected into <code>CLAUDE.md</code> on every turn.</div>"#,
        );
    } else {
        for m in memories {
            rows.push_str(&format!(
                r#"<div class="card">
  <div class="row">
    <div><span class="badge tag">{}</span> <strong>{}</strong></div>
    <form method="POST" action="/api/memories/delete" style="margin:0">
      <input type="hidden" name="scope" value="{}">
      <input type="hidden" name="key" value="{}">
      <button class="danger" type="submit">Delete</button>
    </form>
  </div>
  <pre class="md muted">{}</pre>
</div>"#,
                escape_html(&m.scope),
                escape_html(&m.key),
                escape_html(&m.scope),
                escape_html(&m.key),
                escape_html(&m.content_md),
            ));
        }
    }

    let content = format!(
        r#"<div class="card">
    <strong style="display:block;margin-bottom:10px">Save Shared Memory</strong>
    <form method="POST" action="/api/memories" class="stack">
      <input type="text" name="scope" placeholder="scope (default: global, or agent:<name>)" value="global">
      <input type="text" name="key" placeholder="key (e.g. infra-notes, preferences)" required>
      <textarea name="content_md" placeholder="memory markdown..." required></textarea>
      <button type="submit">Save Memory</button>
    </form>
  </div>
  <h2>Memories ({})</h2>
  {rows}"#,
        memories.len(),
    );
    shell("Memories", "memories", "", &content)
}

pub fn render_pages(pages: &[PageEntry]) -> String {
    let mut rows = String::new();
    if pages.is_empty() {
        rows.push_str(
            r#"<div class="card muted">No published pages yet. Pages are stored immutably in S3 CAS and indexed in Mini-Neon.</div>"#,
        );
    } else {
        for p in pages {
            let href = format!("/pages/{}", percent_encode_path(&p.slug));
            let del = format!("/api/pages/{}/delete", percent_encode_path(&p.slug));
            rows.push_str(&format!(
                r#"<div class="card">
  <div class="row">
    <div><a href="{href}"><strong>{}</strong></a> <span class="muted">{} · <code>{}</code></span></div>
    <form method="POST" action="{del}" style="margin:0"><button class="danger" type="submit">Delete</button></form>
  </div>
</div>"#,
                escape_html(&p.slug),
                escape_html(&p.title),
                escape_html(&p.cas_digest),
            ));
        }
    }

    let content = format!(
        r#"<div class="card">
    <strong style="display:block;margin-bottom:10px">Publish HTML Page</strong>
    <form method="POST" action="/api/pages" class="stack">
      <input type="text" name="slug" placeholder="slug (e.g. weekly-report)" required>
      <input type="text" name="title" placeholder="title">
      <textarea name="html" placeholder="<!doctype html>..." required></textarea>
      <button type="submit">Publish Page</button>
    </form>
  </div>
  <h2>Pages ({})</h2>
  {rows}"#,
        pages.len(),
    );
    shell("Pages", "pages", "", &content)
}
