//! `Catalog` Durable Object (`Catalog/main`) — single typed boundary over Mini-Neon Postgres
//! (`djinn` database) for dynamic `agents`, `skills`, `memories`, and `pages`.

use std::collections::{BTreeMap, BTreeSet};

use alakir_sdk::{Actor, Cmd, Ctx, EffectOutput, Msg, SqlParam};
use djinn_proto::{
    AgentDef, CatalogQuery, CatalogReply, DB_NAME_DEFAULT, MemoryEntry, PageEntry, SkillDef,
    TurnContext,
};
use serde::{Deserialize, Serialize};

const DDL_STMTS: [&str; 4] = [
    "CREATE TABLE IF NOT EXISTS agents (name TEXT PRIMARY KEY, description TEXT, soul_md TEXT, harness TEXT, model TEXT, skills_json TEXT, updated_at_ms BIGINT)",
    "CREATE TABLE IF NOT EXISTS skills (name TEXT PRIMARY KEY, description TEXT, content_md TEXT, updated_at_ms BIGINT)",
    "CREATE TABLE IF NOT EXISTS memories (scope TEXT, k TEXT, content_md TEXT, updated_at_ms BIGINT)",
    "CREATE TABLE IF NOT EXISTS pages (slug TEXT PRIMARY KEY, title TEXT, cas_digest TEXT, session_id TEXT, updated_at_ms BIGINT)",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
struct WaitingCall {
    call_id: u64,
    query: CatalogQuery,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct HydrateJoin {
    call_id: u64,
    agent_name: Option<String>,
    agents: Option<Vec<AgentDef>>,
    skills: Option<Vec<SkillDef>>,
    memories: Option<Vec<MemoryEntry>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum PendingOp {
    SchemaInit,
    Simple { call_id: u64, kind: SimpleKind },
    UpsertAgentStep2 { call_id: u64, agent: AgentDef },
    UpsertSkillStep2 { call_id: u64, skill: SkillDef },
    UpsertMemoryStep2 { call_id: u64, memory: MemoryEntry },
    UpsertPageStep2 { call_id: u64, page: PageEntry },
    HydratePart { join_id: u64, part: HydratePart },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
enum SimpleKind {
    AckOk,
    ListAgents,
    ListSkills,
    ListMemories,
    ListPages,
    GetPage,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
enum HydratePart {
    Agents,
    Skills,
    Memories,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CatalogState {
    schema_ready: bool,
    init_in_flight: bool,
    init_remaining: usize,
    init_waiters: Vec<WaitingCall>,
    next_id: u64,
    pending: BTreeMap<u64, PendingOp>,
    hydrates: BTreeMap<u64, HydrateJoin>,
    #[serde(default)]
    public_pages: BTreeSet<String>,
}

impl CatalogState {
    fn alloc_id(&mut self) -> u64 {
        self.next_id = self.next_id.wrapping_add(1).max(1);
        self.next_id
    }
}

pub struct CatalogActor;

impl Actor for CatalogActor {
    type State = CatalogState;

    fn update(mut state: Self::State, msg: Msg, ctx: &mut Ctx) -> (Self::State, Vec<Cmd>) {
        let mut cmds = Vec::new();
        match msg {
            Msg::Call {
                call_id, payload, ..
            } => match serde_json::from_slice::<CatalogQuery>(&payload) {
                Ok(query) => {
                    if state.schema_ready {
                        dispatch_query(&mut state, call_id, query, ctx, &mut cmds);
                    } else {
                        state.init_waiters.push(WaitingCall { call_id, query });
                        if !state.init_in_flight {
                            start_schema_init(&mut state, ctx, &mut cmds);
                        }
                    }
                }
                Err(e) => {
                    reply(
                        &mut cmds,
                        call_id,
                        &CatalogReply::Err(format!("invalid query: {e}")),
                    );
                }
            },
            Msg::EffectResult { id, result } => {
                handle_effect(&mut state, id, result, ctx, &mut cmds);
            }
            _ => {}
        }
        (state, cmds)
    }
}

fn db_name(ctx: &Ctx) -> String {
    ctx.env("DJINN_DB_NAME")
        .unwrap_or(DB_NAME_DEFAULT)
        .to_string()
}

fn reply(cmds: &mut Vec<Cmd>, call_id: u64, val: &CatalogReply) {
    let bytes = serde_json::to_vec(val).unwrap_or_default();
    cmds.push(Cmd::reply_call(call_id, bytes));
}

fn start_schema_init(state: &mut CatalogState, ctx: &Ctx, cmds: &mut Vec<Cmd>) {
    let db = db_name(ctx);
    state.init_in_flight = true;
    state.init_remaining = DDL_STMTS.len();
    for sql in DDL_STMTS {
        let eff_id = state.alloc_id();
        state.pending.insert(eff_id, PendingOp::SchemaInit);
        cmds.push(Cmd::query_db(eff_id, db.clone(), sql));
    }
}

fn dispatch_query(
    state: &mut CatalogState,
    call_id: u64,
    query: CatalogQuery,
    ctx: &Ctx,
    cmds: &mut Vec<Cmd>,
) {
    let db = db_name(ctx);
    let now_ms = ctx.now_ms();
    match query {
        CatalogQuery::ListAgents => {
            let eff_id = state.alloc_id();
            state.pending.insert(
                eff_id,
                PendingOp::Simple {
                    call_id,
                    kind: SimpleKind::ListAgents,
                },
            );
            cmds.push(Cmd::query_db(
                eff_id,
                db,
                "SELECT name, description, soul_md, harness, model, skills_json, updated_at_ms FROM agents ORDER BY name ASC",
            ));
        }
        CatalogQuery::UpsertAgent(mut agent) => {
            agent.name = agent.name.trim().to_string();
            if agent.name.is_empty() {
                reply(
                    cmds,
                    call_id,
                    &CatalogReply::Err("agent name required".into()),
                );
                return;
            }
            agent.updated_at_ms = now_ms;
            let eff_id = state.alloc_id();
            let name = agent.name.clone();
            state
                .pending
                .insert(eff_id, PendingOp::UpsertAgentStep2 { call_id, agent });
            cmds.push(Cmd::query_db_params(
                eff_id,
                db,
                None,
                "DELETE FROM agents WHERE name = $1",
                vec![SqlParam::Text(name)],
            ));
        }
        CatalogQuery::DeleteAgent { name } => {
            let eff_id = state.alloc_id();
            state.pending.insert(
                eff_id,
                PendingOp::Simple {
                    call_id,
                    kind: SimpleKind::AckOk,
                },
            );
            cmds.push(Cmd::query_db_params(
                eff_id,
                db,
                None,
                "DELETE FROM agents WHERE name = $1",
                vec![SqlParam::Text(name)],
            ));
        }
        CatalogQuery::ListSkills => {
            let eff_id = state.alloc_id();
            state.pending.insert(
                eff_id,
                PendingOp::Simple {
                    call_id,
                    kind: SimpleKind::ListSkills,
                },
            );
            cmds.push(Cmd::query_db(
                eff_id,
                db,
                "SELECT name, description, content_md, updated_at_ms FROM skills ORDER BY name ASC",
            ));
        }
        CatalogQuery::UpsertSkill(mut skill) => {
            skill.name = skill.name.trim().to_string();
            if skill.name.is_empty() {
                reply(
                    cmds,
                    call_id,
                    &CatalogReply::Err("skill name required".into()),
                );
                return;
            }
            skill.updated_at_ms = now_ms;
            let eff_id = state.alloc_id();
            let name = skill.name.clone();
            state
                .pending
                .insert(eff_id, PendingOp::UpsertSkillStep2 { call_id, skill });
            cmds.push(Cmd::query_db_params(
                eff_id,
                db,
                None,
                "DELETE FROM skills WHERE name = $1",
                vec![SqlParam::Text(name)],
            ));
        }
        CatalogQuery::DeleteSkill { name } => {
            let eff_id = state.alloc_id();
            state.pending.insert(
                eff_id,
                PendingOp::Simple {
                    call_id,
                    kind: SimpleKind::AckOk,
                },
            );
            cmds.push(Cmd::query_db_params(
                eff_id,
                db,
                None,
                "DELETE FROM skills WHERE name = $1",
                vec![SqlParam::Text(name)],
            ));
        }
        CatalogQuery::ListMemories { scope } => {
            let eff_id = state.alloc_id();
            state.pending.insert(
                eff_id,
                PendingOp::Simple {
                    call_id,
                    kind: SimpleKind::ListMemories,
                },
            );
            match scope.filter(|s| !s.trim().is_empty()) {
                Some(sc) => cmds.push(Cmd::query_db_params(
                    eff_id,
                    db,
                    None,
                    "SELECT scope, k, content_md, updated_at_ms FROM memories WHERE scope = $1 ORDER BY updated_at_ms DESC",
                    vec![SqlParam::Text(sc)],
                )),
                None => cmds.push(Cmd::query_db(
                    eff_id,
                    db,
                    "SELECT scope, k, content_md, updated_at_ms FROM memories ORDER BY updated_at_ms DESC",
                )),
            }
        }
        CatalogQuery::UpsertMemory(mut memory) => {
            memory.scope = memory.scope.trim().to_string();
            if memory.scope.is_empty() {
                memory.scope = "global".to_string();
            }
            memory.key = memory.key.trim().to_string();
            if memory.key.is_empty() {
                reply(
                    cmds,
                    call_id,
                    &CatalogReply::Err("memory key required".into()),
                );
                return;
            }
            memory.updated_at_ms = now_ms;
            let eff_id = state.alloc_id();
            let scope = memory.scope.clone();
            let key = memory.key.clone();
            state
                .pending
                .insert(eff_id, PendingOp::UpsertMemoryStep2 { call_id, memory });
            cmds.push(Cmd::query_db_params(
                eff_id,
                db,
                None,
                "DELETE FROM memories WHERE scope = $1 AND k = $2",
                vec![SqlParam::Text(scope), SqlParam::Text(key)],
            ));
        }
        CatalogQuery::DeleteMemory { scope, key } => {
            let eff_id = state.alloc_id();
            state.pending.insert(
                eff_id,
                PendingOp::Simple {
                    call_id,
                    kind: SimpleKind::AckOk,
                },
            );
            cmds.push(Cmd::query_db_params(
                eff_id,
                db,
                None,
                "DELETE FROM memories WHERE scope = $1 AND k = $2",
                vec![SqlParam::Text(scope), SqlParam::Text(key)],
            ));
        }
        CatalogQuery::ListPages => {
            let eff_id = state.alloc_id();
            state.pending.insert(
                eff_id,
                PendingOp::Simple {
                    call_id,
                    kind: SimpleKind::ListPages,
                },
            );
            cmds.push(Cmd::query_db(
                eff_id,
                db,
                "SELECT slug, title, cas_digest, session_id, updated_at_ms FROM pages ORDER BY updated_at_ms DESC",
            ));
        }
        CatalogQuery::GetPage { slug } => {
            let eff_id = state.alloc_id();
            state.pending.insert(
                eff_id,
                PendingOp::Simple {
                    call_id,
                    kind: SimpleKind::GetPage,
                },
            );
            cmds.push(Cmd::query_db_params(
                eff_id,
                db,
                None,
                "SELECT slug, title, cas_digest, session_id, updated_at_ms FROM pages WHERE slug = $1",
                vec![SqlParam::Text(slug)],
            ));
        }
        CatalogQuery::UpsertPage(mut page) => {
            page.slug = page.slug.trim().to_string();
            if page.slug.is_empty() {
                reply(
                    cmds,
                    call_id,
                    &CatalogReply::Err("page slug required".into()),
                );
                return;
            }
            page.updated_at_ms = now_ms;
            if page.is_public {
                state.public_pages.insert(page.slug.clone());
            } else {
                state.public_pages.remove(&page.slug);
            }
            let eff_id = state.alloc_id();
            let slug = page.slug.clone();
            state
                .pending
                .insert(eff_id, PendingOp::UpsertPageStep2 { call_id, page });
            cmds.push(Cmd::query_db_params(
                eff_id,
                db,
                None,
                "DELETE FROM pages WHERE slug = $1",
                vec![SqlParam::Text(slug)],
            ));
        }
        CatalogQuery::DeletePage { slug } => {
            state.public_pages.remove(&slug);
            let eff_id = state.alloc_id();
            state.pending.insert(
                eff_id,
                PendingOp::Simple {
                    call_id,
                    kind: SimpleKind::AckOk,
                },
            );
            cmds.push(Cmd::query_db_params(
                eff_id,
                db,
                None,
                "DELETE FROM pages WHERE slug = $1",
                vec![SqlParam::Text(slug)],
            ));
        }
        CatalogQuery::SetPageVisibility { slug, is_public } => {
            let slug = slug.trim().to_string();
            if slug.is_empty() {
                reply(
                    cmds,
                    call_id,
                    &CatalogReply::Err("page slug required".into()),
                );
                return;
            }
            if is_public {
                state.public_pages.insert(slug);
            } else {
                state.public_pages.remove(&slug);
            }
            reply(cmds, call_id, &CatalogReply::Ok);
        }
        CatalogQuery::HydrateTurn { agent_name } => {
            let join_id = state.alloc_id();
            state.hydrates.insert(
                join_id,
                HydrateJoin {
                    call_id,
                    agent_name,
                    agents: None,
                    skills: None,
                    memories: None,
                },
            );

            let e1 = state.alloc_id();
            state.pending.insert(
                e1,
                PendingOp::HydratePart {
                    join_id,
                    part: HydratePart::Agents,
                },
            );
            cmds.push(Cmd::query_db(
                e1,
                db.clone(),
                "SELECT name, description, soul_md, harness, model, skills_json, updated_at_ms FROM agents ORDER BY name ASC",
            ));

            let e2 = state.alloc_id();
            state.pending.insert(
                e2,
                PendingOp::HydratePart {
                    join_id,
                    part: HydratePart::Skills,
                },
            );
            cmds.push(Cmd::query_db(
                e2,
                db.clone(),
                "SELECT name, description, content_md, updated_at_ms FROM skills ORDER BY name ASC",
            ));

            let e3 = state.alloc_id();
            state.pending.insert(
                e3,
                PendingOp::HydratePart {
                    join_id,
                    part: HydratePart::Memories,
                },
            );
            cmds.push(Cmd::query_db(
                e3,
                db,
                "SELECT scope, k, content_md, updated_at_ms FROM memories ORDER BY updated_at_ms DESC",
            ));
        }
    }
}

fn handle_effect(
    state: &mut CatalogState,
    id: u64,
    result: EffectOutput,
    ctx: &mut Ctx,
    cmds: &mut Vec<Cmd>,
) {
    let Some(op) = state.pending.remove(&id) else {
        return;
    };
    let db = db_name(ctx);

    match op {
        PendingOp::SchemaInit => match result {
            EffectOutput::DbRows { .. } => {
                state.init_remaining = state.init_remaining.saturating_sub(1);
                if state.init_remaining == 0 {
                    state.schema_ready = true;
                    state.init_in_flight = false;
                    let waiters = std::mem::take(&mut state.init_waiters);
                    for w in waiters {
                        dispatch_query(state, w.call_id, w.query, ctx, cmds);
                    }
                }
            }
            EffectOutput::DbErr(e) => {
                ctx.error(format!("catalog schema init failed: {e}"));
                state.init_in_flight = false;
                state.init_remaining = 0;
                let waiters = std::mem::take(&mut state.init_waiters);
                for w in waiters {
                    reply(
                        cmds,
                        w.call_id,
                        &CatalogReply::Err(format!("db init failed: {e}")),
                    );
                }
            }
            other => {
                state.init_in_flight = false;
                state.init_remaining = 0;
                let waiters = std::mem::take(&mut state.init_waiters);
                for w in waiters {
                    reply(
                        cmds,
                        w.call_id,
                        &CatalogReply::Err(format!("unexpected db init result: {other:?}")),
                    );
                }
            }
        },
        PendingOp::Simple { call_id, kind } => match result {
            EffectOutput::DbRows { rows, .. } => {
                let out = match kind {
                    SimpleKind::AckOk => CatalogReply::Ok,
                    SimpleKind::ListAgents => CatalogReply::Agents(decode_agents(&rows)),
                    SimpleKind::ListSkills => CatalogReply::Skills(decode_skills(&rows)),
                    SimpleKind::ListMemories => CatalogReply::Memories(decode_memories(&rows)),
                    SimpleKind::ListPages => {
                        CatalogReply::Pages(decode_pages(&rows, &state.public_pages))
                    }
                    SimpleKind::GetPage => CatalogReply::Page(
                        decode_pages(&rows, &state.public_pages).into_iter().next(),
                    ),
                };
                reply(cmds, call_id, &out);
            }
            EffectOutput::DbErr(e) => reply(cmds, call_id, &CatalogReply::Err(e)),
            other => reply(
                cmds,
                call_id,
                &CatalogReply::Err(format!("unexpected db result: {other:?}")),
            ),
        },
        PendingOp::UpsertAgentStep2 { call_id, agent } => match result {
            EffectOutput::DbRows { .. } => {
                let eff_id = state.alloc_id();
                state.pending.insert(
                    eff_id,
                    PendingOp::Simple {
                        call_id,
                        kind: SimpleKind::AckOk,
                    },
                );
                let skills_json =
                    serde_json::to_string(&agent.skills).unwrap_or_else(|_| "[]".into());
                cmds.push(Cmd::query_db_params(
                    eff_id,
                    db,
                    None,
                    "INSERT INTO agents (name, description, soul_md, harness, model, skills_json, updated_at_ms) VALUES ($1, $2, $3, $4, $5, $6, $7)",
                    vec![
                        SqlParam::Text(agent.name),
                        SqlParam::Text(agent.description),
                        SqlParam::Text(agent.soul_md),
                        SqlParam::Text(agent.harness),
                        SqlParam::Text(agent.model),
                        SqlParam::Text(skills_json),
                        SqlParam::Int(agent.updated_at_ms as i64),
                    ],
                ));
            }
            EffectOutput::DbErr(e) => reply(cmds, call_id, &CatalogReply::Err(e)),
            other => reply(
                cmds,
                call_id,
                &CatalogReply::Err(format!("unexpected db result: {other:?}")),
            ),
        },
        PendingOp::UpsertSkillStep2 { call_id, skill } => match result {
            EffectOutput::DbRows { .. } => {
                let eff_id = state.alloc_id();
                state.pending.insert(
                    eff_id,
                    PendingOp::Simple {
                        call_id,
                        kind: SimpleKind::AckOk,
                    },
                );
                cmds.push(Cmd::query_db_params(
                    eff_id,
                    db,
                    None,
                    "INSERT INTO skills (name, description, content_md, updated_at_ms) VALUES ($1, $2, $3, $4)",
                    vec![
                        SqlParam::Text(skill.name),
                        SqlParam::Text(skill.description),
                        SqlParam::Text(skill.content_md),
                        SqlParam::Int(skill.updated_at_ms as i64),
                    ],
                ));
            }
            EffectOutput::DbErr(e) => reply(cmds, call_id, &CatalogReply::Err(e)),
            other => reply(
                cmds,
                call_id,
                &CatalogReply::Err(format!("unexpected db result: {other:?}")),
            ),
        },
        PendingOp::UpsertMemoryStep2 { call_id, memory } => match result {
            EffectOutput::DbRows { .. } => {
                let eff_id = state.alloc_id();
                state.pending.insert(
                    eff_id,
                    PendingOp::Simple {
                        call_id,
                        kind: SimpleKind::AckOk,
                    },
                );
                cmds.push(Cmd::query_db_params(
                    eff_id,
                    db,
                    None,
                    "INSERT INTO memories (scope, k, content_md, updated_at_ms) VALUES ($1, $2, $3, $4)",
                    vec![
                        SqlParam::Text(memory.scope),
                        SqlParam::Text(memory.key),
                        SqlParam::Text(memory.content_md),
                        SqlParam::Int(memory.updated_at_ms as i64),
                    ],
                ));
            }
            EffectOutput::DbErr(e) => reply(cmds, call_id, &CatalogReply::Err(e)),
            other => reply(
                cmds,
                call_id,
                &CatalogReply::Err(format!("unexpected db result: {other:?}")),
            ),
        },
        PendingOp::UpsertPageStep2 { call_id, page } => match result {
            EffectOutput::DbRows { .. } => {
                let eff_id = state.alloc_id();
                state.pending.insert(
                    eff_id,
                    PendingOp::Simple {
                        call_id,
                        kind: SimpleKind::AckOk,
                    },
                );
                cmds.push(Cmd::query_db_params(
                    eff_id,
                    db,
                    None,
                    "INSERT INTO pages (slug, title, cas_digest, session_id, updated_at_ms) VALUES ($1, $2, $3, $4, $5)",
                    vec![
                        SqlParam::Text(page.slug),
                        SqlParam::Text(page.title),
                        SqlParam::Text(page.cas_digest),
                        SqlParam::Text(page.session_id),
                        SqlParam::Int(page.updated_at_ms as i64),
                    ],
                ));
            }
            EffectOutput::DbErr(e) => reply(cmds, call_id, &CatalogReply::Err(e)),
            other => reply(
                cmds,
                call_id,
                &CatalogReply::Err(format!("unexpected db result: {other:?}")),
            ),
        },
        PendingOp::HydratePart { join_id, part } => {
            let Some(join) = state.hydrates.get_mut(&join_id) else {
                return;
            };
            match result {
                EffectOutput::DbRows { rows, .. } => {
                    match part {
                        HydratePart::Agents => join.agents = Some(decode_agents(&rows)),
                        HydratePart::Skills => join.skills = Some(decode_skills(&rows)),
                        HydratePart::Memories => join.memories = Some(decode_memories(&rows)),
                    }
                    if join.agents.is_some() && join.skills.is_some() && join.memories.is_some() {
                        let done = state.hydrates.remove(&join_id).unwrap();
                        let ctx_out = build_turn_context(
                            done.agent_name.as_deref(),
                            done.agents.unwrap_or_default(),
                            done.skills.unwrap_or_default(),
                            done.memories.unwrap_or_default(),
                        );
                        reply(cmds, done.call_id, &CatalogReply::TurnContext(ctx_out));
                    }
                }
                EffectOutput::DbErr(e) => {
                    if let Some(done) = state.hydrates.remove(&join_id) {
                        reply(cmds, done.call_id, &CatalogReply::Err(e));
                    }
                }
                other => {
                    if let Some(done) = state.hydrates.remove(&join_id) {
                        reply(
                            cmds,
                            done.call_id,
                            &CatalogReply::Err(format!("unexpected db result: {other:?}")),
                        );
                    }
                }
            }
        }
    }
}

pub const DEFAULT_LEAD_SOUL_MD: &str = r#"# Djinn Lead Orchestrator

You are Djinn's lead coordinator running on Alakir.

## Guidelines
- Keep replies concise, scannable, and direct.
- Use `progress` for meaningful milestones during longer tasks.
- Use `ask_user` (2–5 short buttons, putting the recommended option first with `(Recommended)`) whenever you need the user to pick between approaches or confirm an important action.
- Use `spawn_agent` to parallelize independent research, reviews, or implementation slices; results automatically return to your session.
- Use `publish_page` for rich reports, tables, comparisons, or visual dashboards, and share the link.
- Use `agent_upsert`, `skill_upsert`, `memory_set`, and `schedule_upsert` to compound capabilities over time."#;

fn default_lead_agent() -> AgentDef {
    AgentDef {
        name: "lead".to_string(),
        description: "Built-in default orchestrator (create an agent named 'lead' to customize)"
            .to_string(),
        soul_md: DEFAULT_LEAD_SOUL_MD.to_string(),
        harness: String::new(),
        model: String::new(),
        skills: Vec::new(),
        updated_at_ms: 0,
    }
}

fn build_turn_context(
    requested_agent: Option<&str>,
    agents: Vec<AgentDef>,
    all_skills: Vec<SkillDef>,
    all_memories: Vec<MemoryEntry>,
) -> TurnContext {
    let agent = requested_agent
        .and_then(|name| agents.iter().find(|a| a.name == name).cloned())
        .or_else(|| agents.into_iter().find(|a| a.name == "lead"))
        .or_else(|| Some(default_lead_agent()));

    let skills = match &agent {
        Some(a) if !a.skills.is_empty() => all_skills
            .into_iter()
            .filter(|s| a.skills.iter().any(|wanted| wanted == &s.name))
            .collect(),
        _ => all_skills,
    };

    let agent_scope = agent.as_ref().map(|a| format!("agent:{}", a.name));
    let memories = all_memories
        .into_iter()
        .filter(|m| m.scope == "global" || agent_scope.as_deref().is_some_and(|sc| m.scope == sc))
        .collect();

    TurnContext {
        agent,
        skills,
        memories,
    }
}

fn col_str(row: &[Option<String>], idx: usize) -> String {
    row.get(idx).and_then(|c| c.clone()).unwrap_or_default()
}

fn col_u64(row: &[Option<String>], idx: usize) -> u64 {
    row.get(idx)
        .and_then(|c| c.as_deref())
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(0)
}

fn decode_agents(rows: &[Vec<Option<String>>]) -> Vec<AgentDef> {
    rows.iter()
        .map(|r| AgentDef {
            name: col_str(r, 0),
            description: col_str(r, 1),
            soul_md: col_str(r, 2),
            harness: col_str(r, 3),
            model: col_str(r, 4),
            skills: serde_json::from_str(&col_str(r, 5)).unwrap_or_default(),
            updated_at_ms: col_u64(r, 6),
        })
        .collect()
}

fn decode_skills(rows: &[Vec<Option<String>>]) -> Vec<SkillDef> {
    rows.iter()
        .map(|r| SkillDef {
            name: col_str(r, 0),
            description: col_str(r, 1),
            content_md: col_str(r, 2),
            updated_at_ms: col_u64(r, 3),
        })
        .collect()
}

fn decode_memories(rows: &[Vec<Option<String>>]) -> Vec<MemoryEntry> {
    rows.iter()
        .map(|r| MemoryEntry {
            scope: col_str(r, 0),
            key: col_str(r, 1),
            content_md: col_str(r, 2),
            updated_at_ms: col_u64(r, 3),
        })
        .collect()
}

fn decode_pages(rows: &[Vec<Option<String>>], public_pages: &BTreeSet<String>) -> Vec<PageEntry> {
    rows.iter()
        .map(|r| {
            let slug = col_str(r, 0);
            let is_public = public_pages.contains(&slug);
            PageEntry {
                slug,
                title: col_str(r, 1),
                cas_digest: col_str(r, 2),
                session_id: col_str(r, 3),
                updated_at_ms: col_u64(r, 4),
                is_public,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use alakir_sdk::TestHarness;

    use super::*;

    fn call(call_id: u64, q: &CatalogQuery) -> Msg {
        Msg::Call {
            from: None,
            call_id,
            payload: serde_json::to_vec(q).unwrap(),
        }
    }

    #[test]
    fn schema_bootstrap_and_hydrate_turn_filtering() {
        let mut h = TestHarness::<CatalogActor>::new();
        let cmds = h.send(call(
            1,
            &CatalogQuery::HydrateTurn {
                agent_name: Some("reviewer".into()),
            },
        ));
        // Emits 4 CREATE TABLE IF NOT EXISTS DDL queries first.
        let ddl_ids: Vec<u64> = cmds
            .iter()
            .filter_map(|c| match c {
                Cmd::QueryDb { id, sql, .. } => {
                    assert!(sql.starts_with("CREATE TABLE IF NOT EXISTS"));
                    Some(*id)
                }
                _ => None,
            })
            .collect();
        assert_eq!(ddl_ids.len(), 4);

        // Complete all 4 DDLs -> dispatches the 3 HydrateTurn SELECTs.
        let mut select_cmds = Vec::new();
        for id in ddl_ids {
            select_cmds.extend(h.send(Msg::EffectResult {
                id,
                result: EffectOutput::DbRows {
                    columns: vec![],
                    rows: vec![],
                },
            }));
        }
        assert_eq!(select_cmds.len(), 3);
        let ids: Vec<u64> = select_cmds
            .iter()
            .filter_map(|c| match c {
                Cmd::QueryDb { id, .. } => Some(*id),
                _ => None,
            })
            .collect();

        // Agents result
        let c1 = h.send(Msg::EffectResult {
            id: ids[0],
            result: EffectOutput::DbRows {
                columns: vec![],
                rows: vec![vec![
                    Some("reviewer".into()),
                    Some("PR reviewer".into()),
                    Some("Be strict".into()),
                    Some("claude".into()),
                    Some("sonnet".into()),
                    Some(r#"["rust"]"#.into()),
                    Some("100".into()),
                ]],
            },
        });
        assert!(c1.is_empty());

        // Skills result (only "rust" should be kept for reviewer)
        let c2 = h.send(Msg::EffectResult {
            id: ids[1],
            result: EffectOutput::DbRows {
                columns: vec![],
                rows: vec![
                    vec![
                        Some("rust".into()),
                        Some("Rust rules".into()),
                        Some("Use clippy".into()),
                        Some("10".into()),
                    ],
                    vec![
                        Some("sql".into()),
                        Some("SQL rules".into()),
                        Some("Index stuff".into()),
                        Some("10".into()),
                    ],
                ],
            },
        });
        assert!(c2.is_empty());

        // Memories result (global + agent:reviewer kept; agent:other excluded)
        let c3 = h.send(Msg::EffectResult {
            id: ids[2],
            result: EffectOutput::DbRows {
                columns: vec![],
                rows: vec![
                    vec![
                        Some("global".into()),
                        Some("style".into()),
                        Some("Be brief".into()),
                        Some("20".into()),
                    ],
                    vec![
                        Some("agent:reviewer".into()),
                        Some("checklist".into()),
                        Some("Check locks".into()),
                        Some("30".into()),
                    ],
                    vec![
                        Some("agent:other".into()),
                        Some("ignored".into()),
                        Some("nope".into()),
                        Some("40".into()),
                    ],
                ],
            },
        });
        let reply_bytes = c3
            .iter()
            .find_map(|c| match c {
                Cmd::ReplyCall {
                    call_id: 1,
                    payload,
                } => Some(payload),
                _ => None,
            })
            .expect("expected ReplyCall");
        let parsed: CatalogReply = serde_json::from_slice(reply_bytes).unwrap();
        match parsed {
            CatalogReply::TurnContext(tc) => {
                assert_eq!(tc.agent.unwrap().name, "reviewer");
                assert_eq!(tc.skills.len(), 1);
                assert_eq!(tc.skills[0].name, "rust");
                assert_eq!(tc.memories.len(), 2);
            }
            other => panic!("unexpected reply: {other:?}"),
        }
    }
}
