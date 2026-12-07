//! `EdgeWorker` — stateless HTTP router for Slack webhooks, direct API triggers, and HTML UI.
//! Zero Raft writes on reads; casts Slack/API messages straight to `Session/<id>`.

use std::collections::BTreeMap;

use alakir_sdk::{Actor, Cmd, Ctx, EffectOutput, HttpRequest, HttpResponse, Msg, ObjectKey};
use djinn_proto::{
    INDEX_CLASS, INDEX_ID, IndexQuery, SESSION_CLASS, SessionMsg, SessionQuery, SessionSnapshot,
    SessionSummary, WORKER_NAME_DEFAULT,
};
use serde::{Deserialize, Serialize};

use crate::slack::{
    SlackEnvelope, ct_eq, header_ci, hex_encode, hmac_sha256, strip_leading_mention,
    verify_slack_request,
};
use crate::ui::{percent_encode_path, render_index, render_login, render_session};

const AUTH_COOKIE_NAME: &str = "djinn_auth";
const AUTH_COOKIE_CONTEXT: &[u8] = b"djinn-ui-cookie-v1";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
enum PendingUi {
    #[default]
    None,
    Index {
        req_id: u64,
        want_json: bool,
    },
    Session {
        req_id: u64,
        want_json: bool,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EdgeState {
    pending: PendingUi,
}

#[derive(Debug, Clone, Deserialize)]
struct ApiMessageBody {
    #[serde(default)]
    user: Option<String>,
    text: String,
    #[serde(default)]
    session_id: Option<String>,
}

pub struct EdgeWorker;

impl Actor for EdgeWorker {
    type State = EdgeState;

    fn update(mut state: Self::State, msg: Msg, ctx: &mut Ctx) -> (Self::State, Vec<Cmd>) {
        match msg {
            Msg::Http(req) => handle_http(&mut state, req, ctx),
            Msg::EffectResult { id: 1, result } => handle_ui_result(state, result),
            _ => (state, Vec::new()),
        }
    }
}

fn handle_http(state: &mut EdgeState, req: HttpRequest, ctx: &mut Ctx) -> (EdgeState, Vec<Cmd>) {
    let worker = ctx
        .env("DJINN_WORKER_NAME")
        .unwrap_or(WORKER_NAME_DEFAULT)
        .to_string();
    let want_json = header_ci(&req.headers, "accept")
        .is_some_and(|a| a.contains("application/json"))
        || req.query.get("format").is_some_and(|f| f == "json");

    match (req.method.as_str(), req.path.as_str()) {
        ("GET", "/healthz") => (
            state.clone(),
            vec![Cmd::reply_http(req.id, HttpResponse::text(200, "ok"))],
        ),
        ("POST", "/slack/events") => (state.clone(), handle_slack_events(&req, &worker, ctx)),
        ("GET", "/login") => (
            state.clone(),
            vec![Cmd::reply_http(
                req.id,
                HttpResponse::html(200, render_login(None)),
            )],
        ),
        ("POST", "/login") => (state.clone(), handle_login(&req, ctx)),
        ("POST", "/logout") => (state.clone(), handle_logout(&req)),
        _ => {
            if let Err(resp) = require_auth(&req, want_json, ctx) {
                return (state.clone(), vec![Cmd::reply_http(req.id, resp)]);
            }
            handle_authed_http(state, req, &worker, want_json, ctx)
        }
    }
}

fn handle_authed_http(
    state: &mut EdgeState,
    req: HttpRequest,
    worker: &str,
    want_json: bool,
    ctx: &mut Ctx,
) -> (EdgeState, Vec<Cmd>) {
    match (req.method.as_str(), req.path.as_str()) {
        ("POST", "/api/messages") => {
            let new_id = format!("web:{}", ctx.uuid_v4());
            (
                state.clone(),
                handle_api_message(&req, worker, Some(new_id), ctx),
            )
        }
        ("GET", "/") | ("GET", "/sessions") => {
            state.pending = PendingUi::Index {
                req_id: req.id,
                want_json,
            };
            let target = ObjectKey::new(worker, INDEX_CLASS, INDEX_ID);
            let payload = serde_json::to_vec(&IndexQuery::List).unwrap_or_default();
            (
                state.clone(),
                vec![Cmd::call_do(1, target, payload, Some(5_000))],
            )
        }
        ("GET", path) if path.starts_with("/sessions/") => {
            let raw_id = path.trim_start_matches("/sessions/");
            let session_id = percent_decode(raw_id);
            if session_id.is_empty() {
                return (
                    state.clone(),
                    vec![Cmd::reply_http(
                        req.id,
                        HttpResponse::text(400, "missing session id"),
                    )],
                );
            }
            state.pending = PendingUi::Session {
                req_id: req.id,
                want_json,
            };
            let target = ObjectKey::new(worker, SESSION_CLASS, session_id);
            let payload = serde_json::to_vec(&SessionQuery::Snapshot).unwrap_or_default();
            (
                state.clone(),
                vec![Cmd::call_do(1, target, payload, Some(5_000))],
            )
        }
        ("POST", path) if path.starts_with("/api/sessions/") && path.ends_with("/messages") => {
            let inner = path
                .trim_start_matches("/api/sessions/")
                .trim_end_matches("/messages");
            let session_id = percent_decode(inner);
            (
                state.clone(),
                handle_api_message(&req, worker, Some(session_id), ctx),
            )
        }
        _ => (
            state.clone(),
            vec![Cmd::reply_http(
                req.id,
                HttpResponse::text(404, "not found"),
            )],
        ),
    }
}

fn configured_ui_token(ctx: &Ctx) -> Option<&str> {
    ctx.env("DJINN_UI_TOKEN")
        .filter(|s| !s.is_empty())
        .or_else(|| ctx.env("ALAKIR_API_TOKEN").filter(|s| !s.is_empty()))
}

fn expected_cookie_value(token: &str) -> String {
    hex_encode(&hmac_sha256(token.as_bytes(), AUTH_COOKIE_CONTEXT))
}

fn extract_cookie<'a>(headers: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    let raw = header_ci(headers, "cookie")?;
    for part in raw.split(';') {
        if let Some((k, v)) = part.trim().split_once('=')
            && k.trim() == name
        {
            return Some(v.trim());
        }
    }
    None
}

fn require_auth(req: &HttpRequest, want_json: bool, ctx: &mut Ctx) -> Result<(), HttpResponse> {
    let Some(token) = configured_ui_token(ctx) else {
        ctx.error("no DJINN_UI_TOKEN or ALAKIR_API_TOKEN configured; failing closed");
        return Err(HttpResponse::text(500, "auth token not configured"));
    };

    if let Some(auth) = header_ci(&req.headers, "authorization")
        && let Some(bearer) = auth
            .strip_prefix("Bearer ")
            .or_else(|| auth.strip_prefix("bearer "))
        && ct_eq(bearer.trim().as_bytes(), token.as_bytes())
    {
        return Ok(());
    }

    let want_cookie = expected_cookie_value(token);
    if let Some(cookie_val) = extract_cookie(&req.headers, AUTH_COOKIE_NAME)
        && ct_eq(cookie_val.as_bytes(), want_cookie.as_bytes())
    {
        return Ok(());
    }

    if req.method == "GET" && !want_json && !req.path.starts_with("/api/") {
        let mut headers = BTreeMap::new();
        headers.insert("location".into(), "/login".into());
        return Err(HttpResponse {
            status: 302,
            headers,
            body: Vec::new(),
        });
    }
    Err(HttpResponse::text(401, "unauthorized"))
}

fn handle_login(req: &HttpRequest, ctx: &mut Ctx) -> Vec<Cmd> {
    let Some(expected) = configured_ui_token(ctx) else {
        return vec![Cmd::reply_http(
            req.id,
            HttpResponse::text(500, "auth token not configured"),
        )];
    };
    let fields = parse_form_urlencoded(&req.body);
    let provided = fields.get("token").map(String::as_str).unwrap_or("");
    if !ct_eq(provided.trim().as_bytes(), expected.as_bytes()) {
        return vec![Cmd::reply_http(
            req.id,
            HttpResponse::html(401, render_login(Some("Invalid access token."))),
        )];
    }
    let mac = expected_cookie_value(expected);
    let mut headers = BTreeMap::new();
    headers.insert(
        "set-cookie".into(),
        format!(
            "{AUTH_COOKIE_NAME}={mac}; Path=/; HttpOnly; Secure; SameSite=Lax; Max-Age=2592000"
        ),
    );
    headers.insert("location".into(), "/".into());
    vec![Cmd::reply_http(
        req.id,
        HttpResponse {
            status: 303,
            headers,
            body: Vec::new(),
        },
    )]
}

fn handle_logout(req: &HttpRequest) -> Vec<Cmd> {
    let mut headers = BTreeMap::new();
    headers.insert(
        "set-cookie".into(),
        format!("{AUTH_COOKIE_NAME}=; Path=/; HttpOnly; Secure; SameSite=Lax; Max-Age=0"),
    );
    headers.insert("location".into(), "/login".into());
    vec![Cmd::reply_http(
        req.id,
        HttpResponse {
            status: 303,
            headers,
            body: Vec::new(),
        },
    )]
}

fn handle_slack_events(req: &HttpRequest, worker: &str, ctx: &mut Ctx) -> Vec<Cmd> {
    let Some(secret) = ctx.env("SLACK_SIGNING_SECRET") else {
        ctx.error("SLACK_SIGNING_SECRET not configured");
        return vec![Cmd::reply_http(
            req.id,
            HttpResponse::text(500, "SLACK_SIGNING_SECRET not configured"),
        )];
    };
    if let Err(reason) = verify_slack_request(secret, &req.headers, &req.body, ctx.now_ms()) {
        ctx.warn(format!("rejected slack webhook: {reason}"));
        return vec![Cmd::reply_http(req.id, HttpResponse::text(401, reason))];
    }

    // Ignore Slack retries; we ack immediately and persist in the Session DO.
    if header_ci(&req.headers, "x-slack-retry-num").is_some() {
        return vec![Cmd::reply_http(req.id, HttpResponse::text(200, "ok"))];
    }

    let env: SlackEnvelope = match serde_json::from_slice(&req.body) {
        Ok(v) => v,
        Err(e) => {
            return vec![Cmd::reply_http(
                req.id,
                HttpResponse::text(400, format!("invalid slack payload: {e}")),
            )];
        }
    };

    if env.kind == "url_verification" {
        let challenge = env.challenge.unwrap_or_default();
        return vec![Cmd::reply_http(
            req.id,
            HttpResponse::json(200, &serde_json::json!({ "challenge": challenge })),
        )];
    }

    let mut cmds = Vec::new();
    if env.kind == "event_callback"
        && let Some(ev) = env.event
        && matches!(ev.kind.as_str(), "app_mention" | "message")
        && ev.bot_id.is_none()
        && ev.subtype.is_none()
        && let (Some(channel), Some(ts), Some(raw_text)) = (ev.channel, ev.ts, ev.text)
    {
        let is_dm = ev.channel_type.as_deref() == Some("im") || channel.starts_with('D');
        let is_mention = ev.kind == "app_mention";
        // In channels (non-DM), top-level messages without @mention are ignored;
        // replies inside a thread are routed with `only_if_active = true` so Djinn
        // responds automatically in threads it already joined without re-tagging.
        let should_route = is_mention || is_dm || ev.thread_ts.is_some();
        let only_if_active = !is_mention && !is_dm;

        let text = strip_leading_mention(&raw_text);
        if should_route && !text.is_empty() {
            let dedupe_id = format!("{channel}:{ts}");
            let thread_ts = ev.thread_ts.unwrap_or(ts);
            let session_id = format!("{channel}:{thread_ts}");
            let msg = SessionMsg::UserMessage {
                event_id: dedupe_id,
                channel,
                thread_ts,
                user: ev.user.unwrap_or_else(|| "slack-user".into()),
                text,
                reply_to_slack: true,
                only_if_active,
            };
            let target = ObjectKey::new(worker, SESSION_CLASS, session_id);
            let payload = serde_json::to_vec(&msg).unwrap_or_default();
            cmds.push(Cmd::cast_do(target, payload));
        }
    }

    cmds.push(Cmd::reply_http(req.id, HttpResponse::text(200, "ok")));
    cmds
}

fn handle_api_message(
    req: &HttpRequest,
    worker: &str,
    default_session_id: Option<String>,
    ctx: &mut Ctx,
) -> Vec<Cmd> {
    let is_form = header_ci(&req.headers, "content-type")
        .is_some_and(|ct| ct.contains("application/x-www-form-urlencoded"));

    let parsed = if is_form {
        let fields = parse_form_urlencoded(&req.body);
        fields.get("text").cloned().map(|text| ApiMessageBody {
            user: fields.get("user").cloned(),
            text,
            session_id: fields.get("session_id").cloned(),
        })
    } else {
        serde_json::from_slice::<ApiMessageBody>(&req.body).ok()
    };

    let Some(body) = parsed else {
        return vec![Cmd::reply_http(
            req.id,
            HttpResponse::text(400, "expected JSON { text } or form field text"),
        )];
    };
    let text = body.text.trim().to_string();
    if text.is_empty() {
        return vec![Cmd::reply_http(
            req.id,
            HttpResponse::text(400, "text must not be empty"),
        )];
    }

    let session_id = body
        .session_id
        .or(default_session_id)
        .unwrap_or_else(|| format!("web:{}", ctx.uuid_v4()));
    let msg = SessionMsg::UserMessage {
        event_id: ctx.uuid_v4(),
        channel: "web".into(),
        thread_ts: session_id.clone(),
        user: body.user.unwrap_or_else(|| "web".into()),
        text,
        reply_to_slack: false,
        only_if_active: false,
    };
    let target = ObjectKey::new(worker, SESSION_CLASS, session_id.clone());
    let payload = serde_json::to_vec(&msg).unwrap_or_default();

    let resp = if is_form {
        let mut headers = BTreeMap::new();
        headers.insert(
            "location".into(),
            format!("/sessions/{}", percent_encode_path(&session_id)),
        );
        HttpResponse {
            status: 303,
            headers,
            body: Vec::new(),
        }
    } else {
        HttpResponse::json(
            202,
            &serde_json::json!({ "ok": true, "session_id": session_id }),
        )
    };

    vec![Cmd::cast_do(target, payload), Cmd::reply_http(req.id, resp)]
}

fn handle_ui_result(state: EdgeState, result: EffectOutput) -> (EdgeState, Vec<Cmd>) {
    match (state.pending.clone(), result) {
        (PendingUi::Index { req_id, want_json }, EffectOutput::DoReply { payload }) => {
            let list: Vec<SessionSummary> = serde_json::from_slice(&payload).unwrap_or_default();
            let resp = if want_json {
                HttpResponse::json(200, &list)
            } else {
                HttpResponse::html(200, render_index(&list))
            };
            (state, vec![Cmd::reply_http(req_id, resp)])
        }
        (PendingUi::Session { req_id, want_json }, EffectOutput::DoReply { payload }) => {
            match serde_json::from_slice::<SessionSnapshot>(&payload) {
                Ok(snap) => {
                    let resp = if want_json {
                        HttpResponse::json(200, &snap)
                    } else {
                        HttpResponse::html(200, render_session(&snap))
                    };
                    (state, vec![Cmd::reply_http(req_id, resp)])
                }
                Err(e) => (
                    state,
                    vec![Cmd::reply_http(
                        req_id,
                        HttpResponse::text(500, format!("decode session snapshot: {e}")),
                    )],
                ),
            }
        }
        (
            PendingUi::Index { req_id, .. } | PendingUi::Session { req_id, .. },
            EffectOutput::DoErr(e),
        ) => (
            state,
            vec![Cmd::reply_http(
                req_id,
                HttpResponse::text(502, format!("DO call failed: {e}")),
            )],
        ),
        _ => (state, Vec::new()),
    }
}

fn parse_form_urlencoded(body: &[u8]) -> BTreeMap<String, String> {
    let s = String::from_utf8_lossy(body);
    let mut out = BTreeMap::new();
    for pair in s.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            out.insert(percent_decode_form(k), percent_decode_form(v));
        }
    }
    out
}

fn percent_decode_form(s: &str) -> String {
    percent_decode(&s.replace('+', " "))
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use alakir_sdk::TestHarness;

    use super::*;
    use crate::slack::compute_slack_signature;

    #[test]
    fn slack_challenge_and_thread_routing() {
        let mut h = TestHarness::<EdgeWorker>::new();
        h.now_ms = 1_700_000_000_000;
        h.env.insert("SLACK_SIGNING_SECRET".into(), "sec".into());

        // 1. url_verification
        let body = br#"{"type":"url_verification","challenge":"abc123"}"#;
        let ts = "1700000000";
        let mut req = HttpRequest::post(1, "/slack/events", body.to_vec());
        req.headers
            .insert("x-slack-request-timestamp".into(), ts.into());
        req.headers.insert(
            "x-slack-signature".into(),
            compute_slack_signature("sec", ts, body),
        );
        let cmds = h.send(Msg::Http(req));
        let resp = cmds
            .iter()
            .find_map(|c| match c {
                Cmd::ReplyHttp { response, .. } => Some(response),
                _ => None,
            })
            .unwrap();
        assert_eq!(resp.status, 200);
        assert!(String::from_utf8_lossy(&resp.body).contains("abc123"));

        // 2. app_mention casts directly to Session/<channel>:<thread_ts>
        let ev_body = br#"{"type":"event_callback","event_id":"Ev99","event":{"type":"app_mention","channel":"C42","user":"U7","text":"<@UBOT> run tests","ts":"1700.5","thread_ts":"1700.1"}}"#;
        let mut req = HttpRequest::post(2, "/slack/events", ev_body.to_vec());
        req.headers
            .insert("x-slack-request-timestamp".into(), ts.into());
        req.headers.insert(
            "x-slack-signature".into(),
            compute_slack_signature("sec", ts, ev_body),
        );
        let cmds = h.send(Msg::Http(req));
        let cast = cmds.iter().find_map(|c| match c {
            Cmd::CastDo { target, payload } => Some((target, payload)),
            _ => None,
        });
        let (target, payload) = cast.expect("expected CastDo to Session");
        assert_eq!(target, &ObjectKey::new("djinn", "Session", "C42:1700.1"));
        let msg: SessionMsg = serde_json::from_slice(payload).unwrap();
        match msg {
            SessionMsg::UserMessage {
                event_id,
                text,
                only_if_active,
                ..
            } => {
                assert_eq!(event_id, "C42:1700.5");
                assert_eq!(text, "run tests");
                assert!(!only_if_active);
            }
            other => panic!("unexpected msg: {other:?}"),
        }

        // 3. Top-level channel message without @mention is ignored (no CastDo).
        let ch_top = br#"{"type":"event_callback","event_id":"Ev100","event":{"type":"message","channel":"C42","channel_type":"channel","user":"U7","text":"random chatter","ts":"1700.6"}}"#;
        let mut req = HttpRequest::post(3, "/slack/events", ch_top.to_vec());
        req.headers
            .insert("x-slack-request-timestamp".into(), ts.into());
        req.headers.insert(
            "x-slack-signature".into(),
            compute_slack_signature("sec", ts, ch_top),
        );
        let cmds = h.send(Msg::Http(req));
        assert!(!cmds.iter().any(|c| matches!(c, Cmd::CastDo { .. })));

        // 4. Untagged channel thread reply routes with `only_if_active = true` and same ts dedupe key.
        let ch_reply = br#"{"type":"event_callback","event_id":"Ev101","event":{"type":"message","channel":"C42","channel_type":"channel","user":"U7","text":"follow up","ts":"1700.7","thread_ts":"1700.1"}}"#;
        let mut req = HttpRequest::post(4, "/slack/events", ch_reply.to_vec());
        req.headers
            .insert("x-slack-request-timestamp".into(), ts.into());
        req.headers.insert(
            "x-slack-signature".into(),
            compute_slack_signature("sec", ts, ch_reply),
        );
        let cmds = h.send(Msg::Http(req));
        let payload = cmds
            .iter()
            .find_map(|c| match c {
                Cmd::CastDo { payload, .. } => Some(payload),
                _ => None,
            })
            .expect("expected CastDo for thread reply");
        let msg: SessionMsg = serde_json::from_slice(payload).unwrap();
        match msg {
            SessionMsg::UserMessage {
                event_id,
                only_if_active,
                ..
            } => {
                assert_eq!(event_id, "C42:1700.7");
                assert!(only_if_active);
            }
            other => panic!("unexpected msg: {other:?}"),
        }
    }

    #[test]
    fn ui_and_api_fail_closed_without_auth() {
        let mut h = TestHarness::<EdgeWorker>::new();

        // Missing token -> 500 fail closed.
        let cmds = h.send(Msg::Http(HttpRequest::get(1, "/")));
        let resp = cmds
            .iter()
            .find_map(|c| match c {
                Cmd::ReplyHttp { response, .. } => Some(response),
                _ => None,
            })
            .unwrap();
        assert_eq!(resp.status, 500);

        h.env.insert("ALAKIR_API_TOKEN".into(), "secret-tok".into());

        // Unauthenticated browser GET -> 302 /login.
        let cmds = h.send(Msg::Http(HttpRequest::get(2, "/")));
        let resp = cmds
            .iter()
            .find_map(|c| match c {
                Cmd::ReplyHttp { response, .. } => Some(response),
                _ => None,
            })
            .unwrap();
        assert_eq!(resp.status, 302);
        assert_eq!(
            resp.headers.get("location").map(String::as_str),
            Some("/login")
        );

        // Unauthenticated POST /api/messages -> 401.
        let cmds = h.send(Msg::Http(HttpRequest::post(
            3,
            "/api/messages",
            br#"{"text":"pwn"}"#.to_vec(),
        )));
        let resp = cmds
            .iter()
            .find_map(|c| match c {
                Cmd::ReplyHttp { response, .. } => Some(response),
                _ => None,
            })
            .unwrap();
        assert_eq!(resp.status, 401);

        // Login sets HttpOnly cookie -> subsequent GET / calls Index DO.
        let cmds = h.send(Msg::Http(HttpRequest::post(
            4,
            "/login",
            b"token=secret-tok".to_vec(),
        )));
        let cookie = cmds
            .iter()
            .find_map(|c| match c {
                Cmd::ReplyHttp { response, .. } => {
                    assert_eq!(response.status, 303);
                    response.headers.get("set-cookie").cloned()
                }
                _ => None,
            })
            .expect("expected Set-Cookie");
        let cookie_pair = cookie.split(';').next().unwrap().to_string();

        let mut req = HttpRequest::get(5, "/");
        req.headers.insert("cookie".into(), cookie_pair);
        let cmds = h.send(Msg::Http(req));
        assert!(cmds.iter().any(|c| matches!(c, Cmd::CallDo { .. })));

        // Bearer token works on POST /api/messages.
        let mut api_req = HttpRequest::post(6, "/api/messages", br#"{"text":"hello"}"#.to_vec());
        api_req
            .headers
            .insert("authorization".into(), "Bearer secret-tok".into());
        let cmds = h.send(Msg::Http(api_req));
        assert!(cmds.iter().any(|c| matches!(c, Cmd::CastDo { .. })));
    }
}
