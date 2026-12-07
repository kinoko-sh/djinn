//! Built-in stdio MCP (Model Context Protocol, JSON-RPC 2.0) server (`djinn-runner --mcp`).
//!
//! Bridges Claude Code tool calls directly onto Alakir's capability-enforced `ALAKIR_SOCK`:
//! - `progress`: post live updates to Slack/UI mid-turn
//! - `spawn_agent` / `check_agent`: Lead -> sub-agent fan-out via child `Session` DOs
//! - `agent_list` / `agent_upsert` / `agent_delete`: dynamic agents in Mini-Neon (`Catalog/main`)
//! - `skill_list` / `skill_upsert`: compounding skills in Mini-Neon (`Catalog/main`)
//! - `memory_list` / `memory_set`: shared memory in Mini-Neon (`Catalog/main`)
//! - `publish_page`: immutable HTML report in S3 CAS + index in `Catalog/main`
//! - `lease_acquire` / `lease_release`: Alakir Chubby leases (`djinn/*`)

use std::io::{self, BufRead, Write};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use djinn_proto::{
    AgentDef, CATALOG_CLASS, CATALOG_ID, CatalogQuery, CatalogReply, MemoryEntry, PageEntry,
    SCHEDULER_CLASS, SCHEDULER_ID, SESSION_CLASS, ScheduleDef, SchedulerQuery, SchedulerReply,
    SessionMsg, SessionQuery, SessionSnapshot, SkillDef, WORKER_NAME_DEFAULT,
};
use serde_json::{Value, json};

use crate::sock::AlakirSock;

struct McpContext {
    sock: AlakirSock,
    worker: String,
    session_id: String,
    run_id: String,
    public_base_url: String,
    spawn_seq: u64,
}

impl McpContext {
    fn from_env() -> io::Result<Self> {
        let sock = AlakirSock::from_env()?;
        let worker =
            std::env::var("DJINN_WORKER").unwrap_or_else(|_| WORKER_NAME_DEFAULT.to_string());
        let session_id = std::env::var("DJINN_SESSION_ID").unwrap_or_default();
        let run_id = std::env::var("DJINN_RUN_ID").unwrap_or_default();
        let public_base_url = std::env::var("DJINN_PUBLIC_URL")
            .unwrap_or_else(|_| "https://djinn.dziban.net".to_string());
        Ok(Self {
            sock,
            worker,
            session_id,
            run_id,
            public_base_url,
            spawn_seq: 0,
        })
    }

    fn call_catalog(&self, q: &CatalogQuery) -> Result<CatalogReply, String> {
        let payload = serde_json::to_vec(q).map_err(|e| e.to_string())?;
        let raw = self
            .sock
            .call_do(&self.worker, CATALOG_CLASS, CATALOG_ID, &payload, 10_000)
            .map_err(|e| e.to_string())?;
        serde_json::from_slice(&raw).map_err(|e| format!("decode CatalogReply: {e}"))
    }

    fn call_scheduler(&self, q: &SchedulerQuery) -> Result<SchedulerReply, String> {
        let payload = serde_json::to_vec(q).map_err(|e| e.to_string())?;
        let raw = self
            .sock
            .call_do(
                &self.worker,
                SCHEDULER_CLASS,
                SCHEDULER_ID,
                &payload,
                10_000,
            )
            .map_err(|e| e.to_string())?;
        serde_json::from_slice(&raw).map_err(|e| format!("decode SchedulerReply: {e}"))
    }
}

pub fn run_mcp_stdio() -> ExitCode {
    let mut ctx = match McpContext::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("djinn-mcp: init error: {e}");
            return ExitCode::FAILURE;
        }
    };

    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();

    for line in stdin.lock().lines() {
        let line = match line {
            Ok(l) => l,
            Err(_) => break,
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                let err = json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32700, "message": format!("parse error: {e}") }
                });
                let _ = writeln!(out, "{err}");
                let _ = out.flush();
                continue;
            }
        };

        if let Some(resp) = handle_rpc(&mut ctx, &req) {
            let _ = writeln!(out, "{resp}");
            let _ = out.flush();
        }
    }
    ExitCode::SUCCESS
}

fn handle_rpc(ctx: &mut McpContext, req: &Value) -> Option<Value> {
    let id = req.get("id").cloned();
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let params = req.get("params").cloned().unwrap_or(Value::Null);

    // JSON-RPC notifications have no `id` and expect no reply.
    if id.is_none() || method.starts_with("notifications/") {
        return None;
    }
    let id = id.unwrap();

    let result = match method {
        "initialize" => Ok(json!({
            "protocolVersion": "2024-11-05",
            "capabilities": { "tools": {} },
            "serverInfo": { "name": "djinn", "version": env!("CARGO_PKG_VERSION") }
        })),
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tool_schemas() })),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            match call_tool(ctx, name, &args) {
                Ok(text) => Ok(json!({
                    "content": [{ "type": "text", "text": text }],
                    "isError": false
                })),
                Err(err) => Ok(json!({
                    "content": [{ "type": "text", "text": format!("error: {err}") }],
                    "isError": true
                })),
            }
        }
        other => Err((-32601, format!("method not found: {other}"))),
    };

    Some(match result {
        Ok(res) => json!({ "jsonrpc": "2.0", "id": id, "result": res }),
        Err((code, msg)) => {
            json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": msg } })
        }
    })
}

fn tool_schemas() -> Value {
    json!([
        {
            "name": "progress",
            "description": "Post a live progress update to the user's Slack thread and session UI while you are still working.",
            "inputSchema": {
                "type": "object",
                "properties": { "message": { "type": "string" } },
                "required": ["message"]
            }
        },
        {
            "name": "ask_user",
            "description": "Ask the user a question with 2 to 5 clickable option buttons in Slack and the Web UI. Use this whenever you need the user to pick between concrete options or confirm before proceeding. After calling this, end your turn with an empty or minimal note so Slack does not duplicate the question.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "question": { "type": "string", "description": "Clear concise question (Markdown supported)" },
                    "options": {
                        "type": "array",
                        "items": { "type": "string" },
                        "minItems": 2,
                        "maxItems": 5,
                        "description": "2 to 5 short button labels (put recommended choice first with '(Recommended)')"
                    }
                },
                "required": ["question", "options"]
            }
        },
        {
            "name": "spawn_agent",
            "description": "Spawn an asynchronous sub-agent in its own durable Session DO. When it finishes, its result will automatically be delivered back to this session.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "prompt": { "type": "string", "description": "Task instructions for the sub-agent" },
                    "agent": { "type": "string", "description": "Optional dynamic agent profile name from agent_list" },
                    "soul_md": { "type": "string", "description": "Optional one-off inline persona / system prompt" },
                    "id": { "type": "string", "description": "Optional short label for the child session id" }
                },
                "required": ["prompt"]
            }
        },
        {
            "name": "check_agent",
            "description": "Inspect the current status and latest turns of a spawned sub-agent session.",
            "inputSchema": {
                "type": "object",
                "properties": { "session_id": { "type": "string" } },
                "required": ["session_id"]
            }
        },
        {
            "name": "agent_list",
            "description": "List all dynamically defined agent profiles in Djinn.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "agent_upsert",
            "description": "Create or update a dynamic agent profile (stored in Mini-Neon; immediately usable).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "description": { "type": "string" },
                    "soul_md": { "type": "string" },
                    "model": { "type": "string" },
                    "skills": { "type": "array", "items": { "type": "string" } }
                },
                "required": ["name", "soul_md"]
            }
        },
        {
            "name": "agent_delete",
            "description": "Delete a dynamic agent profile by name.",
            "inputSchema": {
                "type": "object",
                "properties": { "name": { "type": "string" } },
                "required": ["name"]
            }
        },
        {
            "name": "skill_list",
            "description": "List all reusable skills stored in Djinn.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "skill_upsert",
            "description": "Create or update a reusable skill (hydrated as .claude/skills/<name>/SKILL.md on future turns).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "description": { "type": "string" },
                    "content_md": { "type": "string" }
                },
                "required": ["name", "content_md"]
            }
        },
        {
            "name": "memory_list",
            "description": "List shared memories (optionally filtered by scope such as 'global' or 'agent:<name>').",
            "inputSchema": {
                "type": "object",
                "properties": { "scope": { "type": "string" } }
            }
        },
        {
            "name": "memory_set",
            "description": "Save a shared memory note so future sessions remember it automatically.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "key": { "type": "string" },
                    "content_md": { "type": "string" },
                    "scope": { "type": "string", "description": "Defaults to 'global' (or 'agent:<name>')" }
                },
                "required": ["key", "content_md"]
            }
        },
        {
            "name": "publish_page",
            "description": "Publish an HTML report/dashboard to S3 CAS and index it at /pages/<slug>.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "slug": { "type": "string" },
                    "title": { "type": "string" },
                    "html": { "type": "string" },
                    "public": { "type": "boolean", "description": "If true, allow unauthenticated external access to /pages/<slug>" }
                },
                "required": ["slug", "html"]
            }
        },
        {
            "name": "schedule_list",
            "description": "List all recurring scheduled prompts configured in Djinn.",
            "inputSchema": { "type": "object", "properties": {} }
        },
        {
            "name": "schedule_upsert",
            "description": "Create or update a recurring scheduled prompt (driven by Alakir DO alarms). Supports either a 5-field wall-clock cron expression (e.g. '0 9 * * 1-5') with timezone (e.g. 'Europe/Madrid') OR interval_secs.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": { "type": "string", "description": "Short slug id (e.g. morning-digest)" },
                    "prompt": { "type": "string", "description": "Prompt to execute on each fire" },
                    "cron": { "type": "string", "description": "Optional 5-field wall-clock cron ('min hour dom month dow', e.g. '0 9 * * *')" },
                    "timezone": { "type": "string", "description": "Timezone for cron (e.g. 'Europe/Madrid', 'UTC', 'America/New_York')" },
                    "interval_secs": { "type": "integer", "description": "Interval in seconds when cron is omitted (minimum 60)" },
                    "agent": { "type": "string", "description": "Optional agent persona name" },
                    "channel": { "type": "string", "description": "Optional Slack channel ID to post output to" },
                    "enabled": { "type": "boolean", "description": "Defaults to true" }
                },
                "required": ["id", "prompt"]
            }
        },
        {
            "name": "schedule_delete",
            "description": "Delete a recurring schedule by id.",
            "inputSchema": {
                "type": "object",
                "properties": { "id": { "type": "string" } },
                "required": ["id"]
            }
        },
        {
            "name": "lease_acquire",
            "description": "Acquire an Alakir Chubby distributed lease under 'djinn/<name>' to coordinate exclusive work across agents.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string", "description": "Lease name (auto-prefixed with 'djinn/' if missing)" },
                    "ttl_ms": { "type": "integer", "description": "Lease TTL in milliseconds (default 60000)" }
                },
                "required": ["name"]
            }
        },
        {
            "name": "lease_release",
            "description": "Release a previously acquired Alakir Chubby lease.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "name": { "type": "string" },
                    "fence_token": { "type": "integer" }
                },
                "required": ["name", "fence_token"]
            }
        }
    ])
}

fn req_str(args: &Value, key: &str) -> Result<String, String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .ok_or_else(|| format!("missing required string argument '{key}'"))
}

fn opt_str(args: &Value, key: &str) -> Option<String> {
    args.get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn normalize_lease_name(worker: &str, raw: &str) -> String {
    let prefix = format!("{worker}/");
    if raw.starts_with(&prefix) {
        raw.to_string()
    } else {
        format!("{prefix}{raw}")
    }
}

fn call_tool(ctx: &mut McpContext, name: &str, args: &Value) -> Result<String, String> {
    match name {
        "progress" => {
            let text = req_str(args, "message")?;
            if ctx.session_id.is_empty() || ctx.run_id.is_empty() {
                return Err("progress unavailable outside an active session run".into());
            }
            let payload = serde_json::to_vec(&SessionMsg::Progress {
                run_id: ctx.run_id.clone(),
                text,
            })
            .map_err(|e| e.to_string())?;
            ctx.sock
                .cast_do(&ctx.worker, SESSION_CLASS, &ctx.session_id, &payload)
                .map_err(|e| e.to_string())?;
            Ok("progress posted".into())
        }
        "ask_user" => {
            let question = req_str(args, "question")?;
            let options: Vec<String> = args
                .get("options")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .take(5)
                        .map(String::from)
                        .collect()
                })
                .unwrap_or_default();
            if options.len() < 2 {
                return Err("ask_user requires at least 2 non-empty options".into());
            }
            if ctx.session_id.is_empty() || ctx.run_id.is_empty() {
                return Err("ask_user unavailable outside an active session run".into());
            }
            let payload = serde_json::to_vec(&SessionMsg::AskOptions {
                run_id: ctx.run_id.clone(),
                question,
                options,
            })
            .map_err(|e| e.to_string())?;
            ctx.sock
                .cast_do(&ctx.worker, SESSION_CLASS, &ctx.session_id, &payload)
                .map_err(|e| e.to_string())?;
            Ok("Interactive option buttons posted to Slack and Web UI. End your turn now without repeating the question and wait for the user's selection.".into())
        }
        "spawn_agent" => {
            let prompt = req_str(args, "prompt")?;
            let agent = opt_str(args, "agent");
            let soul_md = opt_str(args, "soul_md");
            ctx.spawn_seq += 1;
            let suffix = opt_str(args, "id")
                .unwrap_or_else(|| format!("{}-{}", now_ms() % 1_000_000, ctx.spawn_seq));
            let child_id = format!("sub:{}:{}", ctx.session_id, suffix);

            let msg = SessionMsg::UserMessage {
                event_id: format!("spawn:{}:{}", ctx.run_id, ctx.spawn_seq),
                channel: "sub-agent".into(),
                thread_ts: child_id.clone(),
                user: format!("parent:{}", ctx.session_id),
                text: prompt,
                reply_to_slack: false,
                only_if_active: false,
                agent_name: agent,
                parent_session_id: (!ctx.session_id.is_empty()).then(|| ctx.session_id.clone()),
                inline_soul_md: soul_md,
                message_ts: None,
                attachments: Vec::new(),
            };
            let payload = serde_json::to_vec(&msg).map_err(|e| e.to_string())?;
            ctx.sock
                .cast_do(&ctx.worker, SESSION_CLASS, &child_id, &payload)
                .map_err(|e| e.to_string())?;

            if !ctx.session_id.is_empty() {
                let reg = serde_json::to_vec(&SessionMsg::RegisterChild {
                    child_id: child_id.clone(),
                })
                .map_err(|e| e.to_string())?;
                let _ = ctx
                    .sock
                    .cast_do(&ctx.worker, SESSION_CLASS, &ctx.session_id, &reg);
            }

            let base = ctx.public_base_url.trim_end_matches('/');
            Ok(json!({
                "child_session_id": child_id,
                "url": format!("{base}/sessions/{}", crate::sock::percent_encode(&child_id)),
            })
            .to_string())
        }
        "check_agent" => {
            let sid = req_str(args, "session_id")?;
            let payload = serde_json::to_vec(&SessionQuery::Snapshot).map_err(|e| e.to_string())?;
            let raw = ctx
                .sock
                .call_do(&ctx.worker, SESSION_CLASS, &sid, &payload, 5_000)
                .map_err(|e| e.to_string())?;
            let snap: SessionSnapshot =
                serde_json::from_slice(&raw).map_err(|e| format!("decode snapshot: {e}"))?;
            serde_json::to_string_pretty(&snap).map_err(|e| e.to_string())
        }
        "agent_list" => match ctx.call_catalog(&CatalogQuery::ListAgents)? {
            CatalogReply::Agents(a) => serde_json::to_string_pretty(&a).map_err(|e| e.to_string()),
            CatalogReply::Err(e) => Err(e),
            other => Err(format!("unexpected reply: {other:?}")),
        },
        "agent_upsert" => {
            let skills = args
                .get("skills")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            let agent = AgentDef {
                name: req_str(args, "name")?,
                description: opt_str(args, "description").unwrap_or_default(),
                soul_md: req_str(args, "soul_md")?,
                harness: opt_str(args, "harness").unwrap_or_default(),
                model: opt_str(args, "model").unwrap_or_default(),
                skills,
                updated_at_ms: 0,
            };
            match ctx.call_catalog(&CatalogQuery::UpsertAgent(agent))? {
                CatalogReply::Ok => Ok("agent saved".into()),
                CatalogReply::Err(e) => Err(e),
                other => Err(format!("unexpected reply: {other:?}")),
            }
        }
        "agent_delete" => {
            let name = req_str(args, "name")?;
            match ctx.call_catalog(&CatalogQuery::DeleteAgent { name })? {
                CatalogReply::Ok => Ok("agent deleted".into()),
                CatalogReply::Err(e) => Err(e),
                other => Err(format!("unexpected reply: {other:?}")),
            }
        }
        "skill_list" => match ctx.call_catalog(&CatalogQuery::ListSkills)? {
            CatalogReply::Skills(s) => serde_json::to_string_pretty(&s).map_err(|e| e.to_string()),
            CatalogReply::Err(e) => Err(e),
            other => Err(format!("unexpected reply: {other:?}")),
        },
        "skill_upsert" => {
            let skill = SkillDef {
                name: req_str(args, "name")?,
                description: opt_str(args, "description").unwrap_or_default(),
                content_md: req_str(args, "content_md")?,
                updated_at_ms: 0,
            };
            match ctx.call_catalog(&CatalogQuery::UpsertSkill(skill))? {
                CatalogReply::Ok => Ok("skill saved".into()),
                CatalogReply::Err(e) => Err(e),
                other => Err(format!("unexpected reply: {other:?}")),
            }
        }
        "memory_list" => {
            let scope = opt_str(args, "scope");
            match ctx.call_catalog(&CatalogQuery::ListMemories { scope })? {
                CatalogReply::Memories(m) => {
                    serde_json::to_string_pretty(&m).map_err(|e| e.to_string())
                }
                CatalogReply::Err(e) => Err(e),
                other => Err(format!("unexpected reply: {other:?}")),
            }
        }
        "memory_set" => {
            let mem = MemoryEntry {
                scope: opt_str(args, "scope").unwrap_or_else(|| "global".into()),
                key: req_str(args, "key")?,
                content_md: req_str(args, "content_md")?,
                updated_at_ms: 0,
            };
            match ctx.call_catalog(&CatalogQuery::UpsertMemory(mem))? {
                CatalogReply::Ok => Ok("memory saved".into()),
                CatalogReply::Err(e) => Err(e),
                other => Err(format!("unexpected reply: {other:?}")),
            }
        }
        "publish_page" => {
            let slug = req_str(args, "slug")?;
            let html = req_str(args, "html")?;
            let title = opt_str(args, "title").unwrap_or_else(|| slug.clone());
            let is_public = args.get("public").and_then(Value::as_bool).unwrap_or(false);
            let digest = ctx
                .sock
                .cas_put(html.as_bytes())
                .map_err(|e| format!("cas put failed: {e}"))?;
            let page = PageEntry {
                slug: slug.clone(),
                title,
                cas_digest: digest.clone(),
                session_id: ctx.session_id.clone(),
                updated_at_ms: 0,
                is_public,
            };
            match ctx.call_catalog(&CatalogQuery::UpsertPage(page))? {
                CatalogReply::Ok => {
                    let base = ctx.public_base_url.trim_end_matches('/');
                    Ok(json!({
                        "url": format!("{base}/pages/{}", crate::sock::percent_encode(&slug)),
                        "cas_digest": digest,
                        "is_public": is_public,
                    })
                    .to_string())
                }
                CatalogReply::Err(e) => Err(e),
                other => Err(format!("unexpected reply: {other:?}")),
            }
        }
        "schedule_list" => match ctx.call_scheduler(&SchedulerQuery::List)? {
            SchedulerReply::Schedules(s) => {
                serde_json::to_string_pretty(&s).map_err(|e| e.to_string())
            }
            SchedulerReply::Err(e) => Err(e),
            other => Err(format!("unexpected reply: {other:?}")),
        },
        "schedule_upsert" => {
            let cron = opt_str(args, "cron");
            let sched = ScheduleDef {
                id: req_str(args, "id")?,
                prompt: req_str(args, "prompt")?,
                interval_secs: args
                    .get("interval_secs")
                    .and_then(Value::as_u64)
                    .unwrap_or(if cron.is_some() { 0 } else { 3600 }),
                cron,
                timezone: opt_str(args, "timezone").unwrap_or_else(|| "Europe/Madrid".into()),
                agent_name: opt_str(args, "agent"),
                channel: opt_str(args, "channel").unwrap_or_default(),
                enabled: args.get("enabled").and_then(Value::as_bool).unwrap_or(true),
                ..Default::default()
            };
            match ctx.call_scheduler(&SchedulerQuery::Upsert(sched))? {
                SchedulerReply::Ok => Ok("schedule saved".into()),
                SchedulerReply::Err(e) => Err(e),
                other => Err(format!("unexpected reply: {other:?}")),
            }
        }
        "schedule_delete" => {
            let id = req_str(args, "id")?;
            match ctx.call_scheduler(&SchedulerQuery::Delete { id })? {
                SchedulerReply::Ok => Ok("schedule deleted".into()),
                SchedulerReply::Err(e) => Err(e),
                other => Err(format!("unexpected reply: {other:?}")),
            }
        }
        "lease_acquire" => {
            let lease_name = normalize_lease_name(&ctx.worker, &req_str(args, "name")?);
            let ttl_ms = args
                .get("ttl_ms")
                .and_then(Value::as_u64)
                .unwrap_or(60_000)
                .clamp(5_000, 600_000);
            let holder = format!("{}:{}", ctx.worker, ctx.run_id);
            let res = ctx
                .sock
                .lease_acquire(&lease_name, &holder, ttl_ms)
                .map_err(|e| e.to_string())?;
            serde_json::to_string_pretty(&res).map_err(|e| e.to_string())
        }
        "lease_release" => {
            let lease_name = normalize_lease_name(&ctx.worker, &req_str(args, "name")?);
            let fence_token = args
                .get("fence_token")
                .and_then(Value::as_u64)
                .ok_or_else(|| "missing integer 'fence_token'".to_string())?;
            let holder = format!("{}:{}", ctx.worker, ctx.run_id);
            let res = ctx
                .sock
                .lease_release(&lease_name, &holder, fence_token)
                .map_err(|e| e.to_string())?;
            serde_json::to_string_pretty(&res).map_err(|e| e.to_string())
        }
        other => Err(format!("unknown tool '{other}'")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mcp_initialize_and_tools_list() {
        let mut ctx = McpContext {
            sock: AlakirSock::new("/nonexistent.sock"),
            worker: "djinn".into(),
            session_id: "C1:1.0".into(),
            run_id: "r1".into(),
            public_base_url: "https://djinn.dziban.net".into(),
            spawn_seq: 0,
        };
        let init = handle_rpc(
            &mut ctx,
            &json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {}}),
        )
        .unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "djinn");

        let list = handle_rpc(
            &mut ctx,
            &json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list", "params": {}}),
        )
        .unwrap();
        let tools = list["result"]["tools"].as_array().unwrap();
        assert!(tools.len() >= 12);
        assert!(tools.iter().any(|t| t["name"] == "spawn_agent"));
        assert!(tools.iter().any(|t| t["name"] == "publish_page"));
        assert!(tools.iter().any(|t| t["name"] == "lease_acquire"));
    }
}
