//! `EdgeWorker` — stateless HTTP router for Slack webhooks, direct API triggers, and HTML UI.
//! Zero Raft writes on reads; casts Slack/API messages straight to `Session/<id>`, and routes
//! dynamic agent/skill/memory/page CRUD through `Catalog/main` (backed by Mini-Neon Postgres).

use std::collections::BTreeMap;

use alakir_sdk::{Actor, Cmd, Ctx, EffectOutput, HttpRequest, HttpResponse, Msg, ObjectKey};
use djinn_proto::{
    AgentDef, CATALOG_CLASS, CATALOG_ID, CatalogQuery, CatalogReply, INDEX_CLASS, INDEX_ID,
    IndexMsg, IndexQuery, MemoryEntry, PageEntry, SCHEDULER_CLASS, SCHEDULER_ID, SESSION_CLASS,
    ScheduleDef, SchedulerQuery, SchedulerReply, SessionMsg, SessionQuery, SessionSnapshot,
    SessionSummary, SkillDef, SlackAttachmentRef, WORKER_NAME_DEFAULT,
};
use serde::{Deserialize, Serialize};

use crate::slack::{
    ButtonActionValue, SlackEnvelope, SlackInteraction, UpdateMessageBody, build_answered_blocks,
    ct_eq, header_ci, hex_encode, hmac_sha256, strip_leading_mention, verify_slack_request,
};
use crate::ui::{UI_HTML, percent_encode_path, render_login};

const AUTH_COOKIE_NAME: &str = "djinn_auth";
const AUTH_COOKIE_CONTEXT: &[u8] = b"djinn-ui-cookie-v1";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
enum PendingUi {
    #[default]
    None,
    Index {
        req_id: u64,
    },
    Session {
        req_id: u64,
    },
    CatalogList {
        req_id: u64,
    },
    CatalogWrite {
        req_id: u64,
        redirect_to: Option<String>,
    },
    PageLookup {
        req_id: u64,
        is_authed: bool,
    },
    PageHtml {
        req_id: u64,
    },
    PageStoreCas {
        req_id: u64,
        worker: String,
        slug: String,
        title: String,
        session_id: String,
        is_public: bool,
        redirect_to: Option<String>,
    },
    Scheduler {
        req_id: u64,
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
    #[serde(default)]
    agent_name: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct ApiPageBody {
    slug: String,
    #[serde(default)]
    title: String,
    html: String,
    #[serde(default)]
    session_id: String,
    #[serde(default)]
    is_public: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct PageVisibilityBody {
    is_public: bool,
}

#[derive(Debug, Clone, Deserialize)]
struct ApiEventBody {
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    event: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    prompt: Option<String>,
    #[serde(default)]
    agent_name: Option<String>,
    #[serde(default)]
    channel: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct DeleteMemoryBody {
    scope: String,
    key: String,
}

pub struct EdgeWorker;

impl Actor for EdgeWorker {
    type State = EdgeState;

    fn update(mut state: Self::State, msg: Msg, ctx: &mut Ctx) -> (Self::State, Vec<Cmd>) {
        match msg {
            Msg::Http(req) => handle_http(&mut state, req, ctx),
            Msg::EffectResult { id: 1 | 2, result } => handle_ui_result(state, result),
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
        ("POST", "/slack/interactions") => {
            (state.clone(), handle_slack_interactions(&req, &worker, ctx))
        }
        ("POST", "/hooks/github") => (state.clone(), handle_github_webhook(&req, &worker, ctx)),
        ("GET", path) if path.starts_with("/pages/") => {
            let slug = percent_decode(path.trim_start_matches("/pages/"));
            let is_authed = require_auth(&req, false, ctx).is_ok();
            state.pending = PendingUi::PageLookup {
                req_id: req.id,
                is_authed,
            };
            (
                state.clone(),
                vec![call_catalog(&worker, &CatalogQuery::GetPage { slug })],
            )
        }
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

fn call_catalog(worker: &str, query: &CatalogQuery) -> Cmd {
    let target = ObjectKey::new(worker, CATALOG_CLASS, CATALOG_ID);
    let payload = serde_json::to_vec(query).unwrap_or_default();
    Cmd::call_do(1, target, payload, Some(5_000))
}

fn call_scheduler(worker: &str, query: &SchedulerQuery) -> Cmd {
    let target = ObjectKey::new(worker, SCHEDULER_CLASS, SCHEDULER_ID);
    let payload = serde_json::to_vec(query).unwrap_or_default();
    Cmd::call_do(1, target, payload, Some(5_000))
}

fn is_form_request(req: &HttpRequest) -> bool {
    header_ci(&req.headers, "content-type")
        .is_some_and(|ct| ct.contains("application/x-www-form-urlencoded"))
}

fn handle_authed_http(
    state: &mut EdgeState,
    req: HttpRequest,
    worker: &str,
    want_json: bool,
    ctx: &mut Ctx,
) -> (EdgeState, Vec<Cmd>) {
    match (req.method.as_str(), req.path.as_str()) {
        // ── Sessions ──
        ("POST", "/api/messages") => {
            let new_id = format!("web:{}", ctx.uuid_v4());
            (
                state.clone(),
                handle_api_message(&req, worker, Some(new_id), ctx),
            )
        }
        ("GET", "/api/sessions") => {
            state.pending = PendingUi::Index { req_id: req.id };
            let target = ObjectKey::new(worker, INDEX_CLASS, INDEX_ID);
            let payload = serde_json::to_vec(&IndexQuery::List).unwrap_or_default();
            (
                state.clone(),
                vec![Cmd::call_do(1, target, payload, Some(5_000))],
            )
        }
        ("GET", "/") | ("GET", "/sessions") => {
            if want_json {
                state.pending = PendingUi::Index { req_id: req.id };
                let target = ObjectKey::new(worker, INDEX_CLASS, INDEX_ID);
                let payload = serde_json::to_vec(&IndexQuery::List).unwrap_or_default();
                (
                    state.clone(),
                    vec![Cmd::call_do(1, target, payload, Some(5_000))],
                )
            } else {
                (
                    state.clone(),
                    vec![Cmd::reply_http(req.id, HttpResponse::html(200, UI_HTML))],
                )
            }
        }
        ("GET", path) if path.starts_with("/api/sessions/") => {
            let session_id = percent_decode(path.trim_start_matches("/api/sessions/"));
            if session_id.is_empty() {
                return (
                    state.clone(),
                    vec![Cmd::reply_http(
                        req.id,
                        HttpResponse::text(400, "missing session id"),
                    )],
                );
            }
            state.pending = PendingUi::Session { req_id: req.id };
            let target = ObjectKey::new(worker, SESSION_CLASS, session_id);
            let payload = serde_json::to_vec(&SessionQuery::Snapshot).unwrap_or_default();
            (
                state.clone(),
                vec![Cmd::call_do(1, target, payload, Some(5_000))],
            )
        }
        ("GET", path) if path.starts_with("/sessions/") => {
            let session_id = percent_decode(path.trim_start_matches("/sessions/"));
            if session_id.is_empty() {
                return (
                    state.clone(),
                    vec![Cmd::reply_http(
                        req.id,
                        HttpResponse::text(400, "missing session id"),
                    )],
                );
            }
            if want_json {
                state.pending = PendingUi::Session { req_id: req.id };
                let target = ObjectKey::new(worker, SESSION_CLASS, session_id);
                let payload = serde_json::to_vec(&SessionQuery::Snapshot).unwrap_or_default();
                (
                    state.clone(),
                    vec![Cmd::call_do(1, target, payload, Some(5_000))],
                )
            } else {
                (
                    state.clone(),
                    vec![Cmd::reply_http(req.id, HttpResponse::html(200, UI_HTML))],
                )
            }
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
        ("POST", path) if path.starts_with("/api/sessions/") && path.ends_with("/cancel") => {
            let inner = path
                .trim_start_matches("/api/sessions/")
                .trim_end_matches("/cancel");
            let session_id = percent_decode(inner);
            let target = ObjectKey::new(worker, SESSION_CLASS, session_id);
            let payload = serde_json::to_vec(&SessionMsg::Cancel {
                reason: Some("Cancelled from UI".into()),
            })
            .unwrap_or_default();
            (
                state.clone(),
                vec![
                    Cmd::cast_do(target, payload),
                    Cmd::reply_http(
                        req.id,
                        HttpResponse::json(202, &serde_json::json!({ "ok": true })),
                    ),
                ],
            )
        }
        ("POST", path) if path.starts_with("/api/sessions/") && path.ends_with("/delete") => {
            let inner = path
                .trim_start_matches("/api/sessions/")
                .trim_end_matches("/delete");
            let session_id = percent_decode(inner);
            let target = ObjectKey::new(worker, INDEX_CLASS, INDEX_ID);
            let payload =
                serde_json::to_vec(&IndexMsg::Delete { id: session_id }).unwrap_or_default();
            (
                state.clone(),
                vec![
                    Cmd::cast_do(target, payload),
                    Cmd::reply_http(
                        req.id,
                        HttpResponse::json(200, &serde_json::json!({ "ok": true })),
                    ),
                ],
            )
        }

        // ── Generic Event Trigger (CI / alerts / webhooks) ──
        ("POST", "/api/events") => (state.clone(), handle_api_event(&req, worker, ctx)),

        // ── Schedules (DO Alarms) ──
        ("GET", "/schedules") | ("GET", "/api/schedules") => {
            if want_json || req.path == "/api/schedules" {
                state.pending = PendingUi::Scheduler { req_id: req.id };
                (
                    state.clone(),
                    vec![call_scheduler(worker, &SchedulerQuery::List)],
                )
            } else {
                (
                    state.clone(),
                    vec![Cmd::reply_http(req.id, HttpResponse::html(200, UI_HTML))],
                )
            }
        }
        ("POST", "/api/schedules") => {
            let Ok(sched) = serde_json::from_slice::<ScheduleDef>(&req.body) else {
                return (
                    state.clone(),
                    vec![Cmd::reply_http(
                        req.id,
                        HttpResponse::text(400, "invalid schedule JSON"),
                    )],
                );
            };
            state.pending = PendingUi::Scheduler { req_id: req.id };
            (
                state.clone(),
                vec![call_scheduler(worker, &SchedulerQuery::Upsert(sched))],
            )
        }
        ("POST", path) if path.starts_with("/api/schedules/") && path.ends_with("/delete") => {
            let id = percent_decode(
                path.trim_start_matches("/api/schedules/")
                    .trim_end_matches("/delete"),
            );
            state.pending = PendingUi::Scheduler { req_id: req.id };
            (
                state.clone(),
                vec![call_scheduler(worker, &SchedulerQuery::Delete { id })],
            )
        }
        ("POST", path) if path.starts_with("/api/schedules/") && path.ends_with("/run") => {
            let id = percent_decode(
                path.trim_start_matches("/api/schedules/")
                    .trim_end_matches("/run"),
            );
            state.pending = PendingUi::Scheduler { req_id: req.id };
            (
                state.clone(),
                vec![call_scheduler(worker, &SchedulerQuery::TriggerNow { id })],
            )
        }

        // ── Dynamic Agents ──
        ("GET", "/agents") | ("GET", "/api/agents") => {
            if want_json || req.path == "/api/agents" {
                state.pending = PendingUi::CatalogList { req_id: req.id };
                (
                    state.clone(),
                    vec![call_catalog(worker, &CatalogQuery::ListAgents)],
                )
            } else {
                (
                    state.clone(),
                    vec![Cmd::reply_http(req.id, HttpResponse::html(200, UI_HTML))],
                )
            }
        }
        ("POST", "/api/agents") => {
            let form = is_form_request(&req);
            let parsed = if form {
                let f = parse_form_urlencoded(&req.body);
                f.get("name").cloned().map(|name| AgentDef {
                    name,
                    description: f.get("description").cloned().unwrap_or_default(),
                    soul_md: f.get("soul_md").cloned().unwrap_or_default(),
                    harness: f.get("harness").cloned().unwrap_or_default(),
                    model: f.get("model").cloned().unwrap_or_default(),
                    skills: f
                        .get("skills")
                        .map(|s| {
                            s.split(',')
                                .map(|x| x.trim().to_string())
                                .filter(|x| !x.is_empty())
                                .collect()
                        })
                        .unwrap_or_default(),
                    updated_at_ms: 0,
                })
            } else {
                serde_json::from_slice::<AgentDef>(&req.body).ok()
            };
            let Some(agent) = parsed else {
                return (
                    state.clone(),
                    vec![Cmd::reply_http(
                        req.id,
                        HttpResponse::text(400, "invalid agent"),
                    )],
                );
            };
            state.pending = PendingUi::CatalogWrite {
                req_id: req.id,
                redirect_to: form.then(|| "/agents".into()),
            };
            (
                state.clone(),
                vec![call_catalog(worker, &CatalogQuery::UpsertAgent(agent))],
            )
        }
        ("POST", path) if path.starts_with("/api/agents/") && path.ends_with("/delete") => {
            let name = percent_decode(
                path.trim_start_matches("/api/agents/")
                    .trim_end_matches("/delete"),
            );
            state.pending = PendingUi::CatalogWrite {
                req_id: req.id,
                redirect_to: is_form_request(&req).then(|| "/agents".into()),
            };
            (
                state.clone(),
                vec![call_catalog(worker, &CatalogQuery::DeleteAgent { name })],
            )
        }

        // ── Dynamic Skills ──
        ("GET", "/skills") | ("GET", "/api/skills") => {
            if want_json || req.path == "/api/skills" {
                state.pending = PendingUi::CatalogList { req_id: req.id };
                (
                    state.clone(),
                    vec![call_catalog(worker, &CatalogQuery::ListSkills)],
                )
            } else {
                (
                    state.clone(),
                    vec![Cmd::reply_http(req.id, HttpResponse::html(200, UI_HTML))],
                )
            }
        }
        ("POST", "/api/skills") => {
            let form = is_form_request(&req);
            let parsed = if form {
                let f = parse_form_urlencoded(&req.body);
                f.get("name").cloned().map(|name| SkillDef {
                    name,
                    description: f.get("description").cloned().unwrap_or_default(),
                    content_md: f.get("content_md").cloned().unwrap_or_default(),
                    updated_at_ms: 0,
                })
            } else {
                serde_json::from_slice::<SkillDef>(&req.body).ok()
            };
            let Some(skill) = parsed else {
                return (
                    state.clone(),
                    vec![Cmd::reply_http(
                        req.id,
                        HttpResponse::text(400, "invalid skill"),
                    )],
                );
            };
            state.pending = PendingUi::CatalogWrite {
                req_id: req.id,
                redirect_to: form.then(|| "/skills".into()),
            };
            (
                state.clone(),
                vec![call_catalog(worker, &CatalogQuery::UpsertSkill(skill))],
            )
        }
        ("POST", path) if path.starts_with("/api/skills/") && path.ends_with("/delete") => {
            let name = percent_decode(
                path.trim_start_matches("/api/skills/")
                    .trim_end_matches("/delete"),
            );
            state.pending = PendingUi::CatalogWrite {
                req_id: req.id,
                redirect_to: is_form_request(&req).then(|| "/skills".into()),
            };
            (
                state.clone(),
                vec![call_catalog(worker, &CatalogQuery::DeleteSkill { name })],
            )
        }

        // ── Shared Memories ──
        ("GET", "/memories") | ("GET", "/api/memories") => {
            if want_json || req.path == "/api/memories" {
                let scope = req.query.get("scope").cloned();
                state.pending = PendingUi::CatalogList { req_id: req.id };
                (
                    state.clone(),
                    vec![call_catalog(worker, &CatalogQuery::ListMemories { scope })],
                )
            } else {
                (
                    state.clone(),
                    vec![Cmd::reply_http(req.id, HttpResponse::html(200, UI_HTML))],
                )
            }
        }
        ("POST", "/api/memories") => {
            let form = is_form_request(&req);
            let parsed = if form {
                let f = parse_form_urlencoded(&req.body);
                f.get("key").cloned().map(|key| MemoryEntry {
                    scope: f.get("scope").cloned().unwrap_or_else(|| "global".into()),
                    key,
                    content_md: f.get("content_md").cloned().unwrap_or_default(),
                    updated_at_ms: 0,
                })
            } else {
                serde_json::from_slice::<MemoryEntry>(&req.body).ok()
            };
            let Some(memory) = parsed else {
                return (
                    state.clone(),
                    vec![Cmd::reply_http(
                        req.id,
                        HttpResponse::text(400, "invalid memory"),
                    )],
                );
            };
            state.pending = PendingUi::CatalogWrite {
                req_id: req.id,
                redirect_to: form.then(|| "/memories".into()),
            };
            (
                state.clone(),
                vec![call_catalog(worker, &CatalogQuery::UpsertMemory(memory))],
            )
        }
        ("POST", "/api/memories/delete") => {
            let form = is_form_request(&req);
            let parsed = if form {
                let f = parse_form_urlencoded(&req.body);
                match (f.get("scope"), f.get("key")) {
                    (Some(scope), Some(key)) => Some(DeleteMemoryBody {
                        scope: scope.clone(),
                        key: key.clone(),
                    }),
                    _ => None,
                }
            } else {
                serde_json::from_slice::<DeleteMemoryBody>(&req.body).ok()
            };
            let Some(del) = parsed else {
                return (
                    state.clone(),
                    vec![Cmd::reply_http(
                        req.id,
                        HttpResponse::text(400, "missing scope/key"),
                    )],
                );
            };
            state.pending = PendingUi::CatalogWrite {
                req_id: req.id,
                redirect_to: form.then(|| "/memories".into()),
            };
            (
                state.clone(),
                vec![call_catalog(
                    worker,
                    &CatalogQuery::DeleteMemory {
                        scope: del.scope,
                        key: del.key,
                    },
                )],
            )
        }

        // ── Published CAS Pages ──
        ("GET", "/pages") | ("GET", "/api/pages") => {
            if want_json || req.path == "/api/pages" {
                state.pending = PendingUi::CatalogList { req_id: req.id };
                (
                    state.clone(),
                    vec![call_catalog(worker, &CatalogQuery::ListPages)],
                )
            } else {
                (
                    state.clone(),
                    vec![Cmd::reply_http(req.id, HttpResponse::html(200, UI_HTML))],
                )
            }
        }
        ("POST", "/api/pages") => {
            let form = is_form_request(&req);
            let parsed = if form {
                let f = parse_form_urlencoded(&req.body);
                match (f.get("slug"), f.get("html")) {
                    (Some(slug), Some(html)) => Some(ApiPageBody {
                        slug: slug.clone(),
                        title: f.get("title").cloned().unwrap_or_default(),
                        html: html.clone(),
                        session_id: f.get("session_id").cloned().unwrap_or_default(),
                        is_public: f
                            .get("is_public")
                            .is_some_and(|v| matches!(v.as_str(), "true" | "1" | "on")),
                    }),
                    _ => None,
                }
            } else {
                serde_json::from_slice::<ApiPageBody>(&req.body).ok()
            };
            let Some(page) = parsed else {
                return (
                    state.clone(),
                    vec![Cmd::reply_http(
                        req.id,
                        HttpResponse::text(400, "expected slug + html"),
                    )],
                );
            };
            state.pending = PendingUi::PageStoreCas {
                req_id: req.id,
                worker: worker.to_string(),
                slug: page.slug,
                title: page.title,
                session_id: page.session_id,
                is_public: page.is_public,
                redirect_to: form.then(|| "/pages".into()),
            };
            (state.clone(), vec![Cmd::cas_put(1, page.html.into_bytes())])
        }
        ("POST", path) if path.starts_with("/api/pages/") && path.ends_with("/visibility") => {
            let slug = percent_decode(
                path.trim_start_matches("/api/pages/")
                    .trim_end_matches("/visibility"),
            );
            let Ok(vis) = serde_json::from_slice::<PageVisibilityBody>(&req.body) else {
                return (
                    state.clone(),
                    vec![Cmd::reply_http(
                        req.id,
                        HttpResponse::text(400, "expected JSON { is_public: bool }"),
                    )],
                );
            };
            state.pending = PendingUi::CatalogWrite {
                req_id: req.id,
                redirect_to: None,
            };
            (
                state.clone(),
                vec![call_catalog(
                    worker,
                    &CatalogQuery::SetPageVisibility {
                        slug,
                        is_public: vis.is_public,
                    },
                )],
            )
        }
        ("POST", path) if path.starts_with("/api/pages/") && path.ends_with("/delete") => {
            let slug = percent_decode(
                path.trim_start_matches("/api/pages/")
                    .trim_end_matches("/delete"),
            );
            state.pending = PendingUi::CatalogWrite {
                req_id: req.id,
                redirect_to: is_form_request(&req).then(|| "/pages".into()),
            };
            (
                state.clone(),
                vec![call_catalog(worker, &CatalogQuery::DeletePage { slug })],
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
        && (ev.subtype.is_none() || ev.subtype.as_deref() == Some("file_share"))
        && let (Some(channel), Some(ts)) = (ev.channel, ev.ts)
    {
        const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
        let attachments: Vec<SlackAttachmentRef> = ev
            .files
            .into_iter()
            .filter(|f| f.size <= MAX_FILE_BYTES)
            .filter_map(|f| {
                let url = f
                    .url_private_download
                    .or(f.url_private)
                    .filter(|u| u.starts_with("https://files.slack.com/"))?;
                Some(SlackAttachmentRef {
                    name: if f.name.is_empty() {
                        "attachment".into()
                    } else {
                        f.name
                    },
                    mimetype: f.mimetype,
                    url,
                })
            })
            .take(4)
            .collect();

        let is_dm = ev.channel_type.as_deref() == Some("im") || channel.starts_with('D');
        let is_mention = ev.kind == "app_mention";
        let should_route = is_mention || is_dm || ev.thread_ts.is_some();
        let only_if_active = !is_mention && !is_dm;

        let mut text = strip_leading_mention(ev.text.as_deref().unwrap_or(""));
        if text.is_empty() && !attachments.is_empty() {
            text = "Please inspect the attached file(s).".to_string();
        }
        if should_route && !text.is_empty() {
            let dedupe_id = format!("{channel}:{ts}");
            let msg_ts = ts.clone();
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
                agent_name: None,
                parent_session_id: None,
                inline_soul_md: None,
                message_ts: Some(msg_ts),
                attachments,
            };
            let target = ObjectKey::new(worker, SESSION_CLASS, session_id);
            let payload = serde_json::to_vec(&msg).unwrap_or_default();
            cmds.push(Cmd::cast_do(target, payload));
        }
    }

    cmds.push(Cmd::reply_http(req.id, HttpResponse::text(200, "ok")));
    cmds
}

fn handle_slack_interactions(req: &HttpRequest, worker: &str, ctx: &mut Ctx) -> Vec<Cmd> {
    let Some(secret) = ctx.env("SLACK_SIGNING_SECRET") else {
        ctx.error("SLACK_SIGNING_SECRET not configured");
        return vec![Cmd::reply_http(
            req.id,
            HttpResponse::text(500, "SLACK_SIGNING_SECRET not configured"),
        )];
    };
    if let Err(reason) = verify_slack_request(secret, &req.headers, &req.body, ctx.now_ms()) {
        ctx.warn(format!("rejected slack interaction: {reason}"));
        return vec![Cmd::reply_http(req.id, HttpResponse::text(401, reason))];
    }

    let fields = parse_form_urlencoded(&req.body);
    let Some(raw_payload) = fields.get("payload") else {
        return vec![Cmd::reply_http(
            req.id,
            HttpResponse::text(400, "missing payload"),
        )];
    };
    let interaction: SlackInteraction = match serde_json::from_str(raw_payload) {
        Ok(v) => v,
        Err(e) => {
            return vec![Cmd::reply_http(
                req.id,
                HttpResponse::text(400, format!("invalid interaction payload: {e}")),
            )];
        }
    };

    let mut cmds = Vec::new();
    if interaction.kind == "block_actions"
        && let Some(action) = interaction.actions.first()
        && let Some(val_str) = action.value.as_deref()
        && let Ok(val) = serde_json::from_str::<ButtonActionValue>(val_str)
        && !val.session_id.is_empty()
        && !val.option.is_empty()
    {
        let user_id = interaction
            .user
            .as_ref()
            .map(|u| {
                if !u.username.is_empty() {
                    u.username.clone()
                } else if !u.name.is_empty() {
                    u.name.clone()
                } else {
                    u.id.clone()
                }
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "slack-user".into());
        let user_mention = interaction
            .user
            .as_ref()
            .filter(|u| !u.id.is_empty())
            .map(|u| format!("<@{}>", u.id))
            .unwrap_or_else(|| user_id.clone());

        let channel_id = interaction
            .channel
            .as_ref()
            .map(|c| c.id.clone())
            .unwrap_or_default();
        let msg_ts = interaction
            .message
            .as_ref()
            .map(|m| m.ts.clone())
            .unwrap_or_default();
        let thread_ts = interaction
            .message
            .as_ref()
            .and_then(|m| m.thread_ts.clone())
            .unwrap_or_else(|| msg_ts.clone());

        let msg = SessionMsg::UserMessage {
            event_id: format!("action:{}:{}:{}", val.session_id, msg_ts, ctx.now_ms()),
            channel: channel_id.clone(),
            thread_ts,
            user: user_id,
            text: val.option.clone(),
            reply_to_slack: true,
            only_if_active: false,
            agent_name: None,
            parent_session_id: None,
            inline_soul_md: None,
            message_ts: None,
            attachments: Vec::new(),
        };
        let target = ObjectKey::new(worker, SESSION_CLASS, val.session_id);
        let payload = serde_json::to_vec(&msg).unwrap_or_default();
        cmds.push(Cmd::cast_do(target, payload));

        // Update the interactive Slack message in place to lock in the selection.
        if !channel_id.is_empty()
            && !msg_ts.is_empty()
            && let Some(token) = ctx.env("SLACK_BOT_TOKEN")
            && !token.is_empty()
        {
            let blocks = build_answered_blocks(&val.question, &val.option, &user_mention);
            let fallback = format!("Selected: {}", val.option);
            let body = serde_json::to_vec(&UpdateMessageBody {
                channel: &channel_id,
                ts: &msg_ts,
                text: &fallback,
                blocks,
            })
            .unwrap_or_default();
            let mut headers = BTreeMap::new();
            headers.insert(
                "content-type".to_string(),
                "application/json; charset=utf-8".to_string(),
            );
            headers.insert("authorization".to_string(), format!("Bearer {token}"));
            cmds.push(Cmd::HttpFetch {
                id: 0,
                method: "POST".into(),
                url: "https://slack.com/api/chat.update".into(),
                headers,
                body,
                timeout_ms: Some(5_000),
                detached: true,
            });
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
    let is_form = is_form_request(req);

    let parsed = if is_form {
        let fields = parse_form_urlencoded(&req.body);
        fields.get("text").cloned().map(|text| ApiMessageBody {
            user: fields.get("user").cloned(),
            text,
            session_id: fields.get("session_id").cloned(),
            agent_name: fields.get("agent_name").cloned(),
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
        agent_name: body.agent_name,
        parent_session_id: None,
        inline_soul_md: None,
        message_ts: None,
        attachments: Vec::new(),
    };
    let target = ObjectKey::new(worker, SESSION_CLASS, session_id.clone());
    let payload = serde_json::to_vec(&msg).unwrap_or_default();

    let resp = if is_form {
        redirect_303(&format!("/sessions/{}", percent_encode_path(&session_id)))
    } else {
        HttpResponse::json(
            202,
            &serde_json::json!({ "ok": true, "session_id": session_id }),
        )
    };

    vec![Cmd::cast_do(target, payload), Cmd::reply_http(req.id, resp)]
}

fn redirect_303(loc: &str) -> HttpResponse {
    let mut headers = BTreeMap::new();
    headers.insert("location".into(), loc.to_string());
    HttpResponse {
        status: 303,
        headers,
        body: Vec::new(),
    }
}

fn handle_api_event(req: &HttpRequest, worker: &str, ctx: &mut Ctx) -> Vec<Cmd> {
    let Ok(ev) = serde_json::from_slice::<ApiEventBody>(&req.body) else {
        return vec![Cmd::reply_http(
            req.id,
            HttpResponse::text(400, "expected JSON event payload"),
        )];
    };
    let source = ev
        .source
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "event".into());
    let event_name = ev
        .event
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "trigger".into());
    let body_text = ev
        .text
        .or(ev.prompt)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let Some(text) = body_text else {
        return vec![Cmd::reply_http(
            req.id,
            HttpResponse::text(400, "event requires non-empty 'text' or 'prompt'"),
        )];
    };
    let channel = ev
        .channel
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let reply_to_slack = channel.is_some();
    let session_id = ev
        .session_id
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| format!("event:{source}:{}", ctx.uuid_v4()));

    let msg = SessionMsg::UserMessage {
        event_id: ctx.uuid_v4(),
        channel: channel.unwrap_or_else(|| format!("event:{source}")),
        thread_ts: String::new(),
        user: format!("{source}:{event_name}"),
        text,
        reply_to_slack,
        only_if_active: false,
        agent_name: ev.agent_name,
        parent_session_id: None,
        inline_soul_md: None,
        message_ts: None,
        attachments: Vec::new(),
    };
    let target = ObjectKey::new(worker, SESSION_CLASS, session_id.clone());
    let payload = serde_json::to_vec(&msg).unwrap_or_default();
    vec![
        Cmd::cast_do(target, payload),
        Cmd::reply_http(
            req.id,
            HttpResponse::json(
                202,
                &serde_json::json!({ "ok": true, "session_id": session_id }),
            ),
        ),
    ]
}

fn handle_github_webhook(req: &HttpRequest, worker: &str, ctx: &mut Ctx) -> Vec<Cmd> {
    let Some(secret) = ctx.env("GITHUB_WEBHOOK_SECRET").filter(|s| !s.is_empty()) else {
        return vec![Cmd::reply_http(
            req.id,
            HttpResponse::text(503, "GITHUB_WEBHOOK_SECRET not configured"),
        )];
    };
    let Some(sig) = header_ci(&req.headers, "x-hub-signature-256") else {
        return vec![Cmd::reply_http(
            req.id,
            HttpResponse::text(401, "missing x-hub-signature-256"),
        )];
    };
    let expected = format!(
        "sha256={}",
        hex_encode(&hmac_sha256(secret.as_bytes(), &req.body))
    );
    if !ct_eq(expected.as_bytes(), sig.as_bytes()) {
        return vec![Cmd::reply_http(
            req.id,
            HttpResponse::text(401, "invalid github signature"),
        )];
    }

    let event = header_ci(&req.headers, "x-github-event").unwrap_or("");
    if event == "ping" {
        return vec![Cmd::reply_http(req.id, HttpResponse::text(200, "pong"))];
    }

    let Ok(val) = serde_json::from_slice::<serde_json::Value>(&req.body) else {
        return vec![Cmd::reply_http(
            req.id,
            HttpResponse::text(400, "invalid github json"),
        )];
    };
    let repo = val["repository"]["full_name"].as_str().unwrap_or("unknown");
    let sender = val["sender"]["login"].as_str().unwrap_or("github");
    let delivery = header_ci(&req.headers, "x-github-delivery")
        .map(String::from)
        .unwrap_or_else(|| ctx.uuid_v4());

    let (number, title, body, url) = match event {
        "issue_comment" => (
            val["issue"]["number"].as_u64(),
            val["issue"]["title"].as_str().unwrap_or(""),
            val["comment"]["body"].as_str().unwrap_or(""),
            val["comment"]["html_url"].as_str().unwrap_or(""),
        ),
        "pull_request_review_comment" => (
            val["pull_request"]["number"].as_u64(),
            val["pull_request"]["title"].as_str().unwrap_or(""),
            val["comment"]["body"].as_str().unwrap_or(""),
            val["comment"]["html_url"].as_str().unwrap_or(""),
        ),
        "issues" if val["action"].as_str() == Some("opened") => (
            val["issue"]["number"].as_u64(),
            val["issue"]["title"].as_str().unwrap_or(""),
            val["issue"]["body"].as_str().unwrap_or(""),
            val["issue"]["html_url"].as_str().unwrap_or(""),
        ),
        "pull_request" if matches!(val["action"].as_str(), Some("opened" | "ready_for_review")) => {
            (
                val["pull_request"]["number"].as_u64(),
                val["pull_request"]["title"].as_str().unwrap_or(""),
                val["pull_request"]["body"].as_str().unwrap_or(""),
                val["pull_request"]["html_url"].as_str().unwrap_or(""),
            )
        }
        _ => return vec![Cmd::reply_http(req.id, HttpResponse::text(200, "ignored"))],
    };

    if !body.to_ascii_lowercase().contains("@djinn") {
        return vec![Cmd::reply_http(req.id, HttpResponse::text(200, "ignored"))];
    }

    let num = number.unwrap_or(0);
    let session_id = format!("gh:{repo}#{num}");
    let prompt = format!(
        "[GitHub {event} on {repo}#{num}: {title}]\nAuthor: {sender}\nURL: {url}\n\n{body}"
    );
    let msg = SessionMsg::UserMessage {
        event_id: format!("gh:{delivery}"),
        channel: format!("gh:{repo}"),
        thread_ts: format!("#{num}"),
        user: format!("gh:{sender}"),
        text: prompt,
        reply_to_slack: false,
        only_if_active: false,
        agent_name: None,
        parent_session_id: None,
        inline_soul_md: None,
        message_ts: None,
        attachments: Vec::new(),
    };
    let target = ObjectKey::new(worker, SESSION_CLASS, session_id.clone());
    let payload = serde_json::to_vec(&msg).unwrap_or_default();
    vec![
        Cmd::cast_do(target, payload),
        Cmd::reply_http(
            req.id,
            HttpResponse::json(
                202,
                &serde_json::json!({ "ok": true, "session_id": session_id }),
            ),
        ),
    ]
}

fn handle_ui_result(mut state: EdgeState, result: EffectOutput) -> (EdgeState, Vec<Cmd>) {
    match (state.pending.clone(), result) {
        (PendingUi::Index { req_id }, EffectOutput::DoReply { payload }) => {
            let list: Vec<SessionSummary> = serde_json::from_slice(&payload).unwrap_or_default();
            (
                state,
                vec![Cmd::reply_http(req_id, HttpResponse::json(200, &list))],
            )
        }
        (PendingUi::Session { req_id }, EffectOutput::DoReply { payload }) => {
            match serde_json::from_slice::<SessionSnapshot>(&payload) {
                Ok(snap) => (
                    state,
                    vec![Cmd::reply_http(req_id, HttpResponse::json(200, &snap))],
                ),
                Err(e) => (
                    state,
                    vec![Cmd::reply_http(
                        req_id,
                        HttpResponse::text(500, format!("decode session snapshot: {e}")),
                    )],
                ),
            }
        }
        (PendingUi::CatalogList { req_id }, EffectOutput::DoReply { payload }) => {
            let resp = match serde_json::from_slice::<CatalogReply>(&payload) {
                Ok(CatalogReply::Agents(list)) => HttpResponse::json(200, &list),
                Ok(CatalogReply::Skills(list)) => HttpResponse::json(200, &list),
                Ok(CatalogReply::Memories(list)) => HttpResponse::json(200, &list),
                Ok(CatalogReply::Pages(list)) => HttpResponse::json(200, &list),
                Ok(CatalogReply::Err(e)) => HttpResponse::text(500, format!("catalog error: {e}")),
                Ok(_) => HttpResponse::text(500, "unexpected catalog reply"),
                Err(e) => HttpResponse::text(500, format!("decode catalog reply: {e}")),
            };
            (state, vec![Cmd::reply_http(req_id, resp)])
        }
        (
            PendingUi::CatalogWrite {
                req_id,
                redirect_to,
            },
            EffectOutput::DoReply { payload },
        ) => {
            let resp = match serde_json::from_slice::<CatalogReply>(&payload) {
                Ok(CatalogReply::Ok) => match redirect_to {
                    Some(loc) => redirect_303(&loc),
                    None => HttpResponse::json(200, &serde_json::json!({ "ok": true })),
                },
                Ok(CatalogReply::Err(e)) => HttpResponse::text(400, e),
                _ => HttpResponse::text(500, "unexpected catalog write reply"),
            };
            (state, vec![Cmd::reply_http(req_id, resp)])
        }
        (PendingUi::PageLookup { req_id, is_authed }, EffectOutput::DoReply { payload }) => {
            match serde_json::from_slice::<CatalogReply>(&payload) {
                Ok(CatalogReply::Page(Some(page))) => {
                    if !page.is_public && !is_authed {
                        let mut headers = BTreeMap::new();
                        headers.insert("location".into(), "/login".into());
                        return (
                            state,
                            vec![Cmd::reply_http(
                                req_id,
                                HttpResponse {
                                    status: 302,
                                    headers,
                                    body: Vec::new(),
                                },
                            )],
                        );
                    }
                    state.pending = PendingUi::PageHtml { req_id };
                    (state, vec![Cmd::cas_get(2, page.cas_digest)])
                }
                Ok(CatalogReply::Page(None)) => (
                    state,
                    vec![Cmd::reply_http(
                        req_id,
                        if is_authed {
                            HttpResponse::text(404, "page not found")
                        } else {
                            let mut headers = BTreeMap::new();
                            headers.insert("location".into(), "/login".into());
                            HttpResponse {
                                status: 302,
                                headers,
                                body: Vec::new(),
                            }
                        },
                    )],
                ),
                Ok(CatalogReply::Err(e)) => (
                    state,
                    vec![Cmd::reply_http(req_id, HttpResponse::text(500, e))],
                ),
                _ => (
                    state,
                    vec![Cmd::reply_http(
                        req_id,
                        HttpResponse::text(500, "unexpected page lookup reply"),
                    )],
                ),
            }
        }
        (PendingUi::PageHtml { req_id }, EffectOutput::CasBytes { data, .. }) => (
            state,
            vec![Cmd::reply_http(
                req_id,
                HttpResponse::html(200, String::from_utf8_lossy(&data)),
            )],
        ),
        (PendingUi::PageHtml { req_id }, EffectOutput::CasNotFound) => (
            state,
            vec![Cmd::reply_http(
                req_id,
                HttpResponse::text(404, "page blob not found in CAS"),
            )],
        ),
        (
            PendingUi::PageStoreCas {
                req_id,
                worker,
                slug,
                title,
                session_id,
                is_public,
                redirect_to,
            },
            EffectOutput::CasPutOk { digest },
        ) => {
            state.pending = PendingUi::CatalogWrite {
                req_id,
                redirect_to,
            };
            let target = ObjectKey::new(worker, CATALOG_CLASS, CATALOG_ID);
            let payload = serde_json::to_vec(&CatalogQuery::UpsertPage(PageEntry {
                slug,
                title,
                cas_digest: digest,
                session_id,
                updated_at_ms: 0,
                is_public,
            }))
            .unwrap_or_default();
            (state, vec![Cmd::call_do(2, target, payload, Some(5_000))])
        }
        (PendingUi::Scheduler { req_id }, EffectOutput::DoReply { payload }) => {
            let resp = match serde_json::from_slice::<SchedulerReply>(&payload) {
                Ok(SchedulerReply::Ok) => {
                    HttpResponse::json(200, &serde_json::json!({ "ok": true }))
                }
                Ok(SchedulerReply::Schedules(list)) => HttpResponse::json(200, &list),
                Ok(SchedulerReply::Triggered { session_id }) => HttpResponse::json(
                    202,
                    &serde_json::json!({ "ok": true, "session_id": session_id }),
                ),
                Ok(SchedulerReply::Err(e)) => HttpResponse::text(400, e),
                Err(e) => HttpResponse::text(500, format!("decode scheduler reply: {e}")),
            };
            (state, vec![Cmd::reply_http(req_id, resp)])
        }
        (
            PendingUi::Index { req_id, .. }
            | PendingUi::Session { req_id, .. }
            | PendingUi::CatalogList { req_id, .. }
            | PendingUi::CatalogWrite { req_id, .. }
            | PendingUi::PageLookup { req_id, .. }
            | PendingUi::PageHtml { req_id }
            | PendingUi::PageStoreCas { req_id, .. }
            | PendingUi::Scheduler { req_id },
            EffectOutput::DoErr(e) | EffectOutput::CasErr(e),
        ) => (
            state,
            vec![Cmd::reply_http(
                req_id,
                HttpResponse::text(502, format!("backend failed: {e}")),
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

        // 4. Untagged channel thread reply routes with `only_if_active = true`.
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
        req.headers.insert("cookie".into(), cookie_pair.clone());
        let cmds = h.send(Msg::Http(req));
        let spa_resp = cmds
            .iter()
            .find_map(|c| match c {
                Cmd::ReplyHttp { response, .. } => Some(response),
                _ => None,
            })
            .expect("expected SPA HTML response");
        assert_eq!(spa_resp.status, 200);
        assert!(String::from_utf8_lossy(&spa_resp.body).contains("DJINN"));

        // JSON API endpoint calls Index DO.
        let mut list_req = HttpRequest::get(6, "/api/sessions");
        list_req.headers.insert("cookie".into(), cookie_pair);
        let cmds = h.send(Msg::Http(list_req));
        assert!(cmds.iter().any(|c| matches!(c, Cmd::CallDo { .. })));

        // Bearer token works on POST /api/messages.
        let mut api_req = HttpRequest::post(7, "/api/messages", br#"{"text":"hello"}"#.to_vec());
        api_req
            .headers
            .insert("authorization".into(), "Bearer secret-tok".into());
        let cmds = h.send(Msg::Http(api_req));
        assert!(cmds.iter().any(|c| matches!(c, Cmd::CastDo { .. })));
    }

    #[test]
    fn slack_button_interaction_routes_choice_and_updates_message() {
        let mut h = TestHarness::<EdgeWorker>::new();
        h.now_ms = 1_700_000_000_000;
        h.env.insert("SLACK_SIGNING_SECRET".into(), "sec".into());
        h.env.insert("SLACK_BOT_TOKEN".into(), "xoxb-test".into());

        let action_val = serde_json::to_string(&ButtonActionValue {
            session_id: "C42:1700.1".into(),
            option: "Yes (Recommended)".into(),
            question: "Deploy now?".into(),
        })
        .unwrap();
        let payload_json = serde_json::json!({
            "type": "block_actions",
            "user": { "id": "U7", "username": "marce" },
            "channel": { "id": "C42" },
            "message": { "ts": "1700.9", "thread_ts": "1700.1" },
            "actions": [{ "action_id": "djinn_opt:0", "value": action_val }]
        })
        .to_string();
        let body = format!("payload={}", percent_encode_path(&payload_json)).into_bytes();
        let ts = "1700000000";
        let mut req = HttpRequest::post(1, "/slack/interactions", body.clone());
        req.headers
            .insert("x-slack-request-timestamp".into(), ts.into());
        req.headers.insert(
            "x-slack-signature".into(),
            compute_slack_signature("sec", ts, &body),
        );

        let cmds = h.send(Msg::Http(req));
        let (target, payload) = cmds
            .iter()
            .find_map(|c| match c {
                Cmd::CastDo { target, payload } => Some((target, payload)),
                _ => None,
            })
            .expect("expected CastDo to Session");
        assert_eq!(target, &ObjectKey::new("djinn", "Session", "C42:1700.1"));
        let msg: SessionMsg = serde_json::from_slice(payload).unwrap();
        assert!(matches!(
            msg,
            SessionMsg::UserMessage { text, .. } if text == "Yes (Recommended)"
        ));
        assert!(cmds.iter().any(|c| matches!(
            c,
            Cmd::HttpFetch { url, detached: true, .. } if url == "https://slack.com/api/chat.update"
        )));
    }

    #[test]
    fn public_vs_private_page_visibility_and_github_webhook() {
        let mut h = TestHarness::<EdgeWorker>::new();
        h.env.insert("ALAKIR_API_TOKEN".into(), "tok".into());
        h.env.insert("GITHUB_WEBHOOK_SECRET".into(), "ghsec".into());

        // 1. Unauthenticated GET /pages/demo looks up page; private -> 302 /login.
        let cmds = h.send(Msg::Http(HttpRequest::get(1, "/pages/demo")));
        assert!(cmds.iter().any(|c| matches!(c, Cmd::CallDo { .. })));
        let private_page = PageEntry {
            slug: "demo".into(),
            title: "Demo".into(),
            cas_digest: "sha256:abc".into(),
            session_id: String::new(),
            updated_at_ms: 0,
            is_public: false,
        };
        let cmds = h.send(Msg::EffectResult {
            id: 1,
            result: EffectOutput::DoReply {
                payload: serde_json::to_vec(&CatalogReply::Page(Some(private_page))).unwrap(),
            },
        });
        let resp = cmds
            .iter()
            .find_map(|c| match c {
                Cmd::ReplyHttp { response, .. } => Some(response),
                _ => None,
            })
            .unwrap();
        assert_eq!(resp.status, 302);

        // 2. Public page proceeds to CAS fetch without auth.
        h.send(Msg::Http(HttpRequest::get(2, "/pages/pub")));
        let public_page = PageEntry {
            slug: "pub".into(),
            title: "Public".into(),
            cas_digest: "sha256:def".into(),
            session_id: String::new(),
            updated_at_ms: 0,
            is_public: true,
        };
        let cmds = h.send(Msg::EffectResult {
            id: 1,
            result: EffectOutput::DoReply {
                payload: serde_json::to_vec(&CatalogReply::Page(Some(public_page))).unwrap(),
            },
        });
        assert!(cmds.iter().any(|c| matches!(
            c,
            Cmd::CasGet { digest, .. } if digest == "sha256:def"
        )));

        // 3. Signed GitHub issue_comment mentioning @djinn routes to Session/gh:<repo>#<num>.
        let gh_body = br#"{"repository":{"full_name":"kinoko-sh/alakir"},"sender":{"login":"marce"},"issue":{"number":42,"title":"Bug"},"comment":{"body":"@djinn please investigate","html_url":"https://github.com/kinoko-sh/alakir/issues/42"}}"#;
        let sig = format!("sha256={}", hex_encode(&hmac_sha256(b"ghsec", gh_body)));
        let mut req = HttpRequest::post(3, "/hooks/github", gh_body.to_vec());
        req.headers.insert("x-hub-signature-256".into(), sig);
        req.headers
            .insert("x-github-event".into(), "issue_comment".into());
        req.headers.insert("x-github-delivery".into(), "d-1".into());
        let cmds = h.send(Msg::Http(req));
        assert!(cmds.iter().any(|c| matches!(
            c,
            Cmd::CastDo { target, .. } if target == &ObjectKey::new("djinn", "Session", "gh:kinoko-sh/alakir#42")
        )));
    }
}
