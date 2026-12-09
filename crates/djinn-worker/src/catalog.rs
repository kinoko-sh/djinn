//! `Catalog` Durable Object (`Catalog/main`) — single typed boundary over Mini-Neon Postgres
//! (logical `main` database) for dynamic `agents`, `skills`, `memories`, and `pages`.

use std::collections::{BTreeMap, BTreeSet};

use alakir_sdk::{Ctx, DbResult, ElmActor, ElmCmd, Msg, Reply, SqlParam, actor};
use djinn_proto::{
    AgentDef, CatalogQuery, CatalogReply, MemoryEntry, PageEntry, SkillDef, TurnContext,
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
    #[serde(alias = "call_id")]
    reply: Reply<CatalogReply>,
    query: CatalogQuery,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct HydrateJoin {
    #[serde(alias = "call_id")]
    reply: Option<Reply<CatalogReply>>,
    agent_name: Option<String>,
    agents: Option<Vec<AgentDef>>,
    skills: Option<Vec<SkillDef>>,
    memories: Option<Vec<MemoryEntry>>,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum SimpleKind {
    AckOk,
    ListAgents,
    ListSkills,
    ListMemories,
    ListPages,
    GetPage,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub enum HydratePart {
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
    #[serde(default, alias = "next_id")]
    next_join_id: u64,
    hydrates: BTreeMap<u64, HydrateJoin>,
    #[serde(default)]
    public_pages: BTreeSet<String>,
}

impl CatalogState {
    fn alloc_join_id(&mut self) -> u64 {
        self.next_join_id = self.next_join_id.wrapping_add(1).max(1);
        self.next_join_id
    }
}

#[derive(Msg)]
pub enum CatalogMsg {
    #[call]
    Call(CatalogQuery, Reply<CatalogReply>),
    #[effect]
    SchemaInitDone { res: DbResult },
    #[effect]
    SimpleDone {
        reply: Reply<CatalogReply>,
        kind: SimpleKind,
        res: DbResult,
    },
    #[effect]
    UpsertAgentStep2 {
        reply: Reply<CatalogReply>,
        agent: AgentDef,
        res: DbResult,
    },
    #[effect]
    UpsertSkillStep2 {
        reply: Reply<CatalogReply>,
        skill: SkillDef,
        res: DbResult,
    },
    #[effect]
    UpsertMemoryStep2 {
        reply: Reply<CatalogReply>,
        memory: MemoryEntry,
        res: DbResult,
    },
    #[effect]
    UpsertPageStep2 {
        reply: Reply<CatalogReply>,
        page: PageEntry,
        res: DbResult,
    },
    #[effect]
    HydratePartDone {
        join_id: u64,
        part: HydratePart,
        res: DbResult,
    },
}

pub struct CatalogActor;

#[actor]
impl ElmActor for CatalogActor {
    type State = CatalogState;
    type Msg = CatalogMsg;

    fn update(
        mut state: Self::State,
        msg: Self::Msg,
        ctx: &mut Ctx,
    ) -> (Self::State, ElmCmd<Self::Msg>) {
        match msg {
            CatalogMsg::Call(query, reply) => {
                if state.schema_ready {
                    let cmd = dispatch_query(&mut state, reply, query, ctx);
                    (state, cmd)
                } else {
                    state.init_waiters.push(WaitingCall { reply, query });
                    let cmd = if !state.init_in_flight {
                        start_schema_init(&mut state, ctx)
                    } else {
                        ElmCmd::none()
                    };
                    (state, cmd)
                }
            }
            CatalogMsg::SchemaInitDone { res: Ok(_) } => {
                state.init_remaining = state.init_remaining.saturating_sub(1);
                if state.init_remaining == 0 {
                    state.schema_ready = true;
                    state.init_in_flight = false;
                    let waiters = std::mem::take(&mut state.init_waiters);
                    let cmds = waiters
                        .into_iter()
                        .map(|w| dispatch_query(&mut state, w.reply, w.query, ctx))
                        .collect();
                    return (state, cmds);
                }
                (state, ElmCmd::none())
            }
            CatalogMsg::SchemaInitDone { res: Err(e) } => {
                ctx.error(format!("catalog schema init failed: {e}"));
                state.init_in_flight = false;
                state.init_remaining = 0;
                let msg = CatalogReply::Err(format!("db init failed: {e}"));
                let cmds = std::mem::take(&mut state.init_waiters)
                    .into_iter()
                    .map(|w| w.reply.send(&msg))
                    .collect();
                (state, cmds)
            }
            CatalogMsg::SimpleDone { reply, kind, res } => {
                let out = match res {
                    Ok(db) => match kind {
                        SimpleKind::AckOk => CatalogReply::Ok,
                        SimpleKind::ListAgents => CatalogReply::Agents(decode_agents(&db.rows)),
                        SimpleKind::ListSkills => CatalogReply::Skills(decode_skills(&db.rows)),
                        SimpleKind::ListMemories => {
                            CatalogReply::Memories(decode_memories(&db.rows))
                        }
                        SimpleKind::ListPages => {
                            CatalogReply::Pages(decode_pages(&db.rows, &state.public_pages))
                        }
                        SimpleKind::GetPage => CatalogReply::Page(
                            decode_pages(&db.rows, &state.public_pages)
                                .into_iter()
                                .next(),
                        ),
                    },
                    Err(e) => CatalogReply::Err(e.0),
                };
                (state, reply.send(&out))
            }
            CatalogMsg::UpsertAgentStep2 { reply, agent, res } => match res {
                Ok(_) => {
                    let skills_json =
                        serde_json::to_string(&agent.skills).unwrap_or_else(|_| "[]".into());
                    let cmd = ctx
                        .db("main")
                        .query("INSERT INTO agents (name, description, soul_md, harness, model, skills_json, updated_at_ms) VALUES ($1, $2, $3, $4, $5, $6, $7)")
                        .params([
                            SqlParam::Text(agent.name),
                            SqlParam::Text(agent.description),
                            SqlParam::Text(agent.soul_md),
                            SqlParam::Text(agent.harness),
                            SqlParam::Text(agent.model),
                            SqlParam::Text(skills_json),
                            SqlParam::Int(agent.updated_at_ms as i64),
                        ])
                        .then(CatalogMsg::on_simple_done(reply, SimpleKind::AckOk));
                    (state, cmd)
                }
                Err(e) => (state, reply.send(&CatalogReply::Err(e.0))),
            },
            CatalogMsg::UpsertSkillStep2 { reply, skill, res } => match res {
                Ok(_) => {
                    let cmd = ctx
                        .db("main")
                        .query("INSERT INTO skills (name, description, content_md, updated_at_ms) VALUES ($1, $2, $3, $4)")
                        .params([
                            SqlParam::Text(skill.name),
                            SqlParam::Text(skill.description),
                            SqlParam::Text(skill.content_md),
                            SqlParam::Int(skill.updated_at_ms as i64),
                        ])
                        .then(CatalogMsg::on_simple_done(reply, SimpleKind::AckOk));
                    (state, cmd)
                }
                Err(e) => (state, reply.send(&CatalogReply::Err(e.0))),
            },
            CatalogMsg::UpsertMemoryStep2 { reply, memory, res } => match res {
                Ok(_) => {
                    let cmd = ctx
                        .db("main")
                        .query("INSERT INTO memories (scope, k, content_md, updated_at_ms) VALUES ($1, $2, $3, $4)")
                        .params([
                            SqlParam::Text(memory.scope),
                            SqlParam::Text(memory.key),
                            SqlParam::Text(memory.content_md),
                            SqlParam::Int(memory.updated_at_ms as i64),
                        ])
                        .then(CatalogMsg::on_simple_done(reply, SimpleKind::AckOk));
                    (state, cmd)
                }
                Err(e) => (state, reply.send(&CatalogReply::Err(e.0))),
            },
            CatalogMsg::UpsertPageStep2 { reply, page, res } => match res {
                Ok(_) => {
                    let cmd = ctx
                        .db("main")
                        .query("INSERT INTO pages (slug, title, cas_digest, session_id, updated_at_ms) VALUES ($1, $2, $3, $4, $5)")
                        .params([
                            SqlParam::Text(page.slug),
                            SqlParam::Text(page.title),
                            SqlParam::Text(page.cas_digest),
                            SqlParam::Text(page.session_id),
                            SqlParam::Int(page.updated_at_ms as i64),
                        ])
                        .then(CatalogMsg::on_simple_done(reply, SimpleKind::AckOk));
                    (state, cmd)
                }
                Err(e) => (state, reply.send(&CatalogReply::Err(e.0))),
            },
            CatalogMsg::HydratePartDone { join_id, part, res } => {
                let Some(join) = state.hydrates.get_mut(&join_id) else {
                    return (state, ElmCmd::none());
                };
                match res {
                    Ok(db) => {
                        match part {
                            HydratePart::Agents => join.agents = Some(decode_agents(&db.rows)),
                            HydratePart::Skills => join.skills = Some(decode_skills(&db.rows)),
                            HydratePart::Memories => {
                                join.memories = Some(decode_memories(&db.rows))
                            }
                        }
                        if join.agents.is_some() && join.skills.is_some() && join.memories.is_some()
                        {
                            let done = state.hydrates.remove(&join_id).unwrap();
                            let ctx_out = build_turn_context(
                                done.agent_name.as_deref(),
                                done.agents.unwrap_or_default(),
                                done.skills.unwrap_or_default(),
                                done.memories.unwrap_or_default(),
                            );
                            let cmd = done
                                .reply
                                .map(|r| r.send(&CatalogReply::TurnContext(ctx_out)))
                                .unwrap_or_else(ElmCmd::none);
                            return (state, cmd);
                        }
                        (state, ElmCmd::none())
                    }
                    Err(e) => {
                        let cmd = state
                            .hydrates
                            .remove(&join_id)
                            .and_then(|done| done.reply)
                            .map(|r| r.send(&CatalogReply::Err(e.0)))
                            .unwrap_or_else(ElmCmd::none);
                        (state, cmd)
                    }
                }
            }
        }
    }
}

fn start_schema_init(state: &mut CatalogState, ctx: &Ctx) -> ElmCmd<CatalogMsg> {
    state.init_in_flight = true;
    state.init_remaining = DDL_STMTS.len();
    DDL_STMTS
        .iter()
        .map(|sql| {
            ctx.db("main")
                .query(*sql)
                .then(CatalogMsg::on_schema_init_done())
        })
        .collect()
}

fn dispatch_query(
    state: &mut CatalogState,
    reply: Reply<CatalogReply>,
    query: CatalogQuery,
    ctx: &Ctx,
) -> ElmCmd<CatalogMsg> {
    let now_ms = ctx.now_ms();
    match query {
        CatalogQuery::ListAgents => ctx
            .db("main")
            .query("SELECT name, description, soul_md, harness, model, skills_json, updated_at_ms FROM agents ORDER BY name ASC")
            .then(CatalogMsg::on_simple_done(reply, SimpleKind::ListAgents)),
        CatalogQuery::UpsertAgent(mut agent) => {
            agent.name = agent.name.trim().to_string();
            if agent.name.is_empty() {
                return reply.send(&CatalogReply::Err("agent name required".into()));
            }
            agent.updated_at_ms = now_ms;
            let name = agent.name.clone();
            ctx.db("main")
                .query("DELETE FROM agents WHERE name = $1")
                .param(SqlParam::Text(name))
                .then(CatalogMsg::on_upsert_agent_step2(reply, agent))
        }
        CatalogQuery::DeleteAgent { name } => ctx
            .db("main")
            .query("DELETE FROM agents WHERE name = $1")
            .param(SqlParam::Text(name))
            .then(CatalogMsg::on_simple_done(reply, SimpleKind::AckOk)),
        CatalogQuery::ListSkills => ctx
            .db("main")
            .query("SELECT name, description, content_md, updated_at_ms FROM skills ORDER BY name ASC")
            .then(CatalogMsg::on_simple_done(reply, SimpleKind::ListSkills)),
        CatalogQuery::UpsertSkill(mut skill) => {
            skill.name = skill.name.trim().to_string();
            if skill.name.is_empty() {
                return reply.send(&CatalogReply::Err("skill name required".into()));
            }
            skill.updated_at_ms = now_ms;
            let name = skill.name.clone();
            ctx.db("main")
                .query("DELETE FROM skills WHERE name = $1")
                .param(SqlParam::Text(name))
                .then(CatalogMsg::on_upsert_skill_step2(reply, skill))
        }
        CatalogQuery::DeleteSkill { name } => ctx
            .db("main")
            .query("DELETE FROM skills WHERE name = $1")
            .param(SqlParam::Text(name))
            .then(CatalogMsg::on_simple_done(reply, SimpleKind::AckOk)),
        CatalogQuery::ListMemories { scope } => match scope.filter(|s| !s.trim().is_empty()) {
            Some(sc) => ctx
                .db("main")
                .query("SELECT scope, k, content_md, updated_at_ms FROM memories WHERE scope = $1 ORDER BY updated_at_ms DESC")
                .param(SqlParam::Text(sc))
                .then(CatalogMsg::on_simple_done(reply, SimpleKind::ListMemories)),
            None => ctx
                .db("main")
                .query("SELECT scope, k, content_md, updated_at_ms FROM memories ORDER BY updated_at_ms DESC")
                .then(CatalogMsg::on_simple_done(reply, SimpleKind::ListMemories)),
        },
        CatalogQuery::UpsertMemory(mut memory) => {
            memory.scope = memory.scope.trim().to_string();
            if memory.scope.is_empty() {
                memory.scope = "global".to_string();
            }
            memory.key = memory.key.trim().to_string();
            if memory.key.is_empty() {
                return reply.send(&CatalogReply::Err("memory key required".into()));
            }
            memory.updated_at_ms = now_ms;
            let scope = memory.scope.clone();
            let key = memory.key.clone();
            ctx.db("main")
                .query("DELETE FROM memories WHERE scope = $1 AND k = $2")
                .params([SqlParam::Text(scope), SqlParam::Text(key)])
                .then(CatalogMsg::on_upsert_memory_step2(reply, memory))
        }
        CatalogQuery::DeleteMemory { scope, key } => ctx
            .db("main")
            .query("DELETE FROM memories WHERE scope = $1 AND k = $2")
            .params([SqlParam::Text(scope), SqlParam::Text(key)])
            .then(CatalogMsg::on_simple_done(reply, SimpleKind::AckOk)),
        CatalogQuery::ListPages => ctx
            .db("main")
            .query("SELECT slug, title, cas_digest, session_id, updated_at_ms FROM pages ORDER BY updated_at_ms DESC")
            .then(CatalogMsg::on_simple_done(reply, SimpleKind::ListPages)),
        CatalogQuery::GetPage { slug } => ctx
            .db("main")
            .query("SELECT slug, title, cas_digest, session_id, updated_at_ms FROM pages WHERE slug = $1")
            .param(SqlParam::Text(slug))
            .then(CatalogMsg::on_simple_done(reply, SimpleKind::GetPage)),
        CatalogQuery::UpsertPage(mut page) => {
            page.slug = page.slug.trim().to_string();
            if page.slug.is_empty() {
                return reply.send(&CatalogReply::Err("page slug required".into()));
            }
            page.updated_at_ms = now_ms;
            if page.is_public {
                state.public_pages.insert(page.slug.clone());
            } else {
                state.public_pages.remove(&page.slug);
            }
            let slug = page.slug.clone();
            ctx.db("main")
                .query("DELETE FROM pages WHERE slug = $1")
                .param(SqlParam::Text(slug))
                .then(CatalogMsg::on_upsert_page_step2(reply, page))
        }
        CatalogQuery::DeletePage { slug } => {
            state.public_pages.remove(&slug);
            ctx.db("main")
                .query("DELETE FROM pages WHERE slug = $1")
                .param(SqlParam::Text(slug))
                .then(CatalogMsg::on_simple_done(reply, SimpleKind::AckOk))
        }
        CatalogQuery::SetPageVisibility { slug, is_public } => {
            let slug = slug.trim().to_string();
            if slug.is_empty() {
                return reply.send(&CatalogReply::Err("page slug required".into()));
            }
            if is_public {
                state.public_pages.insert(slug);
            } else {
                state.public_pages.remove(&slug);
            }
            reply.send(&CatalogReply::Ok)
        }
        CatalogQuery::HydrateTurn { agent_name } => {
            let join_id = state.alloc_join_id();
            state.hydrates.insert(
                join_id,
                HydrateJoin {
                    reply: Some(reply),
                    agent_name,
                    agents: None,
                    skills: None,
                    memories: None,
                },
            );
            ElmCmd::all([
                ctx.db("main")
                    .query("SELECT name, description, soul_md, harness, model, skills_json, updated_at_ms FROM agents ORDER BY name ASC")
                    .then(CatalogMsg::on_hydrate_part_done(join_id, HydratePart::Agents)),
                ctx.db("main")
                    .query("SELECT name, description, content_md, updated_at_ms FROM skills ORDER BY name ASC")
                    .then(CatalogMsg::on_hydrate_part_done(join_id, HydratePart::Skills)),
                ctx.db("main")
                    .query("SELECT scope, k, content_md, updated_at_ms FROM memories ORDER BY updated_at_ms DESC")
                    .then(CatalogMsg::on_hydrate_part_done(join_id, HydratePart::Memories)),
            ])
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
    use alakir_sdk::{Cmd, EffectOutput, TestHarness};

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
