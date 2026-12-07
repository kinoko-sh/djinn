//! Embedded single-file SPA (`ui.html`) + server-rendered `/login` screen matching Alakir's
//! warm paper-and-ink + 4x4 Bayer dither design language.

pub const UI_HTML: &str = include_str!("ui.html");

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
        Some(msg) => format!(r#"<div class="err-box">{}</div>"#, escape_html(msg)),
        None => String::new(),
    };
    format!(
        r##"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width,initial-scale=1" />
<title>Djinn — Sign in</title>
<link rel="icon" type="image/svg+xml" href="data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 21 20'%3E%3Cpath fill='%2310263A' d='M16 3h2v1h-2zM15 4h2v1h-2zM16 5h2v1h-2zM17 6h2v1h-2zM9 7h2v1h-2zM8 8h4v1h-4zM7 9h6v1h-6zM17 9h3v1h-3zM1 10h3v1h-3zM6 10h13v1h-13zM0 11h2v1h-2zM4 11h3v1h-3zM10 11h8v1h-8zM0 12h2v1h-2zM5 12h13v1h-13zM1 13h2v1h-2zM5 13h12v1h-12zM2 14h14v1h-14zM4 15h11v1h-11zM6 16h7v1h-7zM8 17h3v1h-3zM6 18h7v1h-7zM5 19h9v1h-9z'/%3E%3Cpath fill='%231B4FD8' d='M18 0h1v1h-1zM17 1h3v1h-3zM18 2h1v1h-1z'/%3E%3C/svg%3E" />
<style>
  :root {{
    --paper: #f6f4ee;
    --surface: #fdfcfa;
    --ink: #10263a;
    --ink-2: #3b4f63;
    --mut: #6c7c8c;
    --rule: #d8d4c8;
    --bad: #b42318;
    --dither-stone-xs: url("data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='4' height='4'%3E%3Crect x='0' y='0' width='1' height='1' fill='%239a9384' fill-opacity='0.34'/%3E%3Crect x='2' y='2' width='1' height='1' fill='%239a9384' fill-opacity='0.34'/%3E%3C/svg%3E");
    --dither-stone-sm: url("data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='4' height='4'%3E%3Crect x='0' y='0' width='1' height='1' fill='%238c8576' fill-opacity='0.44'/%3E%3Crect x='2' y='2' width='1' height='1' fill='%238c8576' fill-opacity='0.44'/%3E%3C/svg%3E");
    --dither-ink-dense: url("data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='4' height='4'%3E%3Crect width='4' height='4' fill='%2310263a'/%3E%3Crect x='0' y='0' width='1' height='1' fill='%23294661'/%3E%3Crect x='2' y='2' width='1' height='1' fill='%23294661'/%3E%3Crect x='2' y='0' width='1' height='1' fill='%231c364f'/%3E%3C/svg%3E");
    --dither-bad: url("data:image/svg+xml,%3Csvg xmlns='http://www.w3.org/2000/svg' width='4' height='4'%3E%3Crect x='0' y='0' width='1' height='1' fill='%23b42318' fill-opacity='0.24'/%3E%3Crect x='2' y='2' width='1' height='1' fill='%23b42318' fill-opacity='0.24'/%3E%3C/svg%3E");
    --mono: ui-monospace, SFMono-Regular, "SF Mono", Menlo, Monaco, Consolas, monospace;
    --sans: -apple-system, BlinkMacSystemFont, "Helvetica Neue", "Segoe UI", sans-serif;
  }}
  * {{ box-sizing: border-box; }}
  html, body {{
    height: 100%; margin: 0;
    background-color: var(--paper); background-image: var(--dither-stone-xs);
    color: var(--ink); font-family: var(--sans); font-size: 13.5px; line-height: 1.5;
    display: flex; align-items: center; justify-content: center; padding: 20px;
  }}
  .box {{
    width: 100%; max-width: 390px; background: var(--surface);
    border: 1px solid var(--ink); border-top: 3px solid var(--ink); border-radius: 3px; overflow: hidden;
  }}
  .head {{
    padding: 11px 16px; border-bottom: 1px solid var(--rule);
    background-color: var(--paper); background-image: var(--dither-stone-xs);
    display: flex; align-items: center; justify-content: space-between;
  }}
  .brand {{
    display: flex; align-items: center; gap: 9px;
    font-family: var(--mono); font-weight: 700; font-size: 14px; letter-spacing: 0.1em;
  }}
  .brand svg {{ width: 21px; height: 20px; display: block; image-rendering: pixelated; }}
  .badge {{
    font-family: var(--mono); font-size: 10.5px; font-weight: 600; color: var(--ink-2);
    padding: 2px 7px; border-radius: 2px; border: 1px solid var(--rule);
    background-color: var(--surface); background-image: var(--dither-stone-sm);
  }}
  .body {{ padding: 18px; }}
  .sub {{ color: var(--mut); font-size: 12.5px; margin-bottom: 14px; }}
  .err-box {{
    margin-bottom: 12px; padding: 8px 11px; border-radius: 3px;
    background-color: var(--surface); background-image: var(--dither-bad);
    border: 1px solid rgba(180,35,24,0.36); color: var(--bad);
    font-family: var(--mono); font-size: 12px;
  }}
  label {{
    display: block; font-family: var(--mono); font-size: 10.5px; font-weight: 600;
    color: var(--mut); text-transform: uppercase; letter-spacing: 0.05em; margin-bottom: 5px;
  }}
  input {{
    width: 100%; padding: 8px 10px; font-family: var(--mono); font-size: 12.5px;
    border: 1px solid var(--rule); border-radius: 3px; background: var(--surface); color: var(--ink);
  }}
  input:focus {{ outline: none; border-color: var(--ink); }}
  .foot {{
    display: flex; align-items: center; justify-content: space-between; margin-top: 14px;
  }}
  .meta {{ font-family: var(--mono); font-size: 10.5px; color: var(--mut); }}
  button {{
    padding: 7px 14px; font-size: 12.5px; font-weight: 600; border-radius: 3px; cursor: pointer;
    background-color: var(--ink); background-image: var(--dither-ink-dense);
    color: var(--paper); border: 1px solid var(--ink); font-family: var(--sans);
  }}
  button:hover {{ background-color: #18344f; }}
</style>
</head>
<body>
  <div class="box">
    <div class="head">
      <div class="brand">
        <svg viewBox="0 0 21 20" xmlns="http://www.w3.org/2000/svg" aria-hidden="true">
          <path fill="#10263A" d="M16 3h2v1h-2zM15 4h2v1h-2zM16 5h2v1h-2zM17 6h2v1h-2zM9 7h2v1h-2zM8 8h4v1h-4zM7 9h6v1h-6zM17 9h3v1h-3zM1 10h3v1h-3zM6 10h13v1h-13zM0 11h2v1h-2zM4 11h3v1h-3zM10 11h8v1h-8zM0 12h2v1h-2zM5 12h13v1h-13zM1 13h2v1h-2zM5 13h12v1h-12zM2 14h14v1h-14zM4 15h11v1h-11zM6 16h7v1h-7zM8 17h3v1h-3zM6 18h7v1h-7zM5 19h9v1h-9z"/>
          <path fill="#1B4FD8" d="M18 0h1v1h-1zM17 1h3v1h-3zM18 2h1v1h-1z"/>
        </svg>
        <span>DJINN</span>
      </div>
      <span class="badge">PRIVATE</span>
    </div>
    <form method="POST" action="/login" class="body">
      <div class="sub">Enter your cluster access token to open the Djinn control plane.</div>
      {err_html}
      <label for="token">Access Token</label>
      <input id="token" type="password" name="token" placeholder="Paste access token" required autofocus />
      <div class="foot">
        <span class="meta">HttpOnly · SameSite=Lax</span>
        <button type="submit">Sign in →</button>
      </div>
    </form>
  </div>
</body>
</html>"##
    )
}
