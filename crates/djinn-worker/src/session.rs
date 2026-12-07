//! `Session` Durable Object — one actor per conversation/Slack thread.
//!
//! Pure Elm state machine:
//! - Deduplicates Slack `event_id`s.
//! - Runs one turn at a time; queues incoming messages while `Running` and coalesces them next.
//! - Stores `TurnInput` in CAS, triggers `POST /v1/jobs/run/djinn-runner`, sets watchdog alarm.
//! - On `JobDone`, updates `claude_session_id` + `session_cas`, replies in Slack thread, drains queue.

use std::collections::BTreeMap;

use alakir_sdk::{
    Actor, Cmd, Ctx, EffectOutput, HttpRequest, HttpResponse, Msg, ObjectKey, ViewCtx,
};
use djinn_proto::{
    AttachmentBlob, CATALOG_CLASS, CATALOG_ID, CatalogQuery, CatalogReply, INDEX_CLASS, INDEX_ID,
    IndexMsg, PendingQuestion, QueuedMessage, RUNNER_JOB_NAME, SessionMsg, SessionQuery,
    SessionSnapshot, SessionStatus, SessionSummary, SlackAttachmentRef, Turn, TurnContext,
    TurnInput, TurnRole, WORKER_NAME_DEFAULT,
};
use serde::{Deserialize, Serialize};

const MAX_SEEN_EVENTS: usize = 64;
const DEFAULT_WATCHDOG_MS: u64 = 10 * 60 * 1_000;
const DEFAULT_HARNESS: &str = "claude";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum RunPhase {
    HydratingContext,
    StoringInput,
    SpawningJob,
    Running,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ActiveRun {
    run_id: String,
    started_at_ms: u64,
    phase: RunPhase,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
enum PendingEffect {
    HydrateContext {
        run_id: String,
        prompt: String,
        #[serde(default)]
        attachments: Vec<SlackAttachmentRef>,
    },
    FetchAttachment {
        run_id: String,
        prompt: String,
        turn_ctx: TurnContext,
        current: SlackAttachmentRef,
        remaining: Vec<SlackAttachmentRef>,
        collected: Vec<AttachmentBlob>,
    },
    StoreAttachment {
        run_id: String,
        prompt: String,
        turn_ctx: TurnContext,
        current: SlackAttachmentRef,
        remaining: Vec<SlackAttachmentRef>,
        collected: Vec<AttachmentBlob>,
    },
    StoreTurnInput {
        run_id: String,
    },
    SpawnJob {
        run_id: String,
    },
    PostSlackReply {
        run_id: String,
    },
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionState {
    pub id: String,
    pub channel: String,
    pub thread_ts: String,
    pub reply_to_slack: bool,
    pub claude_session_id: Option<String>,
    pub session_cas: Option<String>,
    active: Option<ActiveRun>,
    pub queue: Vec<QueuedMessage>,
    pub turns: Vec<Turn>,
    seen_events: Vec<String>,
    next_effect_id: u64,
    pending_effects: BTreeMap<u64, PendingEffect>,
    pub updated_at_ms: u64,
    #[serde(default)]
    pub total_cost_micro_usd: u64,
    #[serde(default)]
    pub agent_name: Option<String>,
    #[serde(default)]
    pub parent_session_id: Option<String>,
    #[serde(default)]
    pub inline_soul_md: Option<String>,
    #[serde(default)]
    pub children: Vec<String>,
    #[serde(default)]
    active_message_ts: Vec<String>,
    #[serde(default)]
    pub pending_question: Option<PendingQuestion>,
}

impl SessionState {
    fn status(&self) -> SessionStatus {
        if self.active.is_some() {
            SessionStatus::Running
        } else {
            SessionStatus::Idle
        }
    }

    fn alloc_effect(&mut self, eff: PendingEffect) -> u64 {
        self.next_effect_id = self.next_effect_id.wrapping_add(1).max(1);
        let id = self.next_effect_id;
        self.pending_effects.insert(id, eff);
        id
    }

    pub fn summary(&self) -> SessionSummary {
        let last_preview = self
            .turns
            .last()
            .map(|t| truncate_preview(&t.text, 120))
            .or_else(|| self.queue.last().map(|q| truncate_preview(&q.text, 120)))
            .unwrap_or_default();
        SessionSummary {
            id: self.id.clone(),
            channel: self.channel.clone(),
            thread_ts: self.thread_ts.clone(),
            status: self.status(),
            turn_count: self.turns.len(),
            queued_count: self.queue.len(),
            last_preview,
            updated_at_ms: self.updated_at_ms,
            total_cost_micro_usd: self.total_cost_micro_usd,
            agent_name: self.agent_name.clone(),
            parent_session_id: self.parent_session_id.clone(),
            children: self.children.clone(),
        }
    }

    pub fn snapshot(&self) -> SessionSnapshot {
        SessionSnapshot {
            id: self.id.clone(),
            channel: self.channel.clone(),
            thread_ts: self.thread_ts.clone(),
            reply_to_slack: self.reply_to_slack,
            status: self.status(),
            active_run_id: self.active.as_ref().map(|a| a.run_id.clone()),
            claude_session_id: self.claude_session_id.clone(),
            session_cas: self.session_cas.clone(),
            queued: self.queue.clone(),
            turns: self.turns.clone(),
            updated_at_ms: self.updated_at_ms,
            total_cost_micro_usd: self.total_cost_micro_usd,
            agent_name: self.agent_name.clone(),
            parent_session_id: self.parent_session_id.clone(),
            children: self.children.clone(),
            pending_question: self.pending_question.clone(),
        }
    }
}

pub struct SessionActor;

impl Actor for SessionActor {
    type State = SessionState;

    fn update(mut state: Self::State, msg: Msg, ctx: &mut Ctx) -> (Self::State, Vec<Cmd>) {
        if state.id.is_empty()
            && let Some(key) = ctx.self_key()
        {
            state.id = key.id.clone();
        }

        let mut cmds = Vec::new();
        match msg {
            Msg::Cast { payload, .. } | Msg::Actor { payload, .. } => {
                match serde_json::from_slice::<SessionMsg>(&payload) {
                    Ok(SessionMsg::UserMessage {
                        event_id,
                        channel,
                        thread_ts,
                        message_ts,
                        user,
                        text,
                        reply_to_slack,
                        only_if_active,
                        agent_name,
                        parent_session_id,
                        inline_soul_md,
                        attachments,
                    }) => {
                        if let Some(p) = parent_session_id.filter(|s| !s.is_empty()) {
                            state.parent_session_id = Some(p);
                        }
                        if let Some(soul) = inline_soul_md.filter(|s| !s.trim().is_empty()) {
                            state.inline_soul_md = Some(soul);
                        }
                        handle_user_message(
                            &mut state,
                            event_id,
                            channel,
                            thread_ts,
                            message_ts,
                            user,
                            text,
                            reply_to_slack,
                            only_if_active,
                            agent_name,
                            attachments,
                            ctx,
                            &mut cmds,
                        );
                    }
                    Ok(SessionMsg::Progress { run_id, text }) => {
                        handle_progress(&mut state, run_id, text, ctx, &mut cmds);
                    }
                    Ok(SessionMsg::AskOptions {
                        run_id,
                        question,
                        options,
                    }) => {
                        handle_ask_options(&mut state, run_id, question, options, ctx, &mut cmds);
                    }
                    Ok(SessionMsg::Cancel { reason }) => {
                        handle_cancel(&mut state, reason, ctx, &mut cmds);
                    }
                    Ok(SessionMsg::RegisterChild { child_id }) => {
                        if !child_id.is_empty() && !state.children.contains(&child_id) {
                            state.children.push(child_id);
                            state.updated_at_ms = ctx.now_ms();
                            emit_index_upsert(&state, ctx, &mut cmds);
                        }
                    }
                    Ok(SessionMsg::ChildDone {
                        child_id,
                        agent_name,
                        reply,
                        error,
                    }) => {
                        let label = agent_name.unwrap_or_else(|| "sub-agent".into());
                        let body = match error {
                            Some(e) => {
                                format!("[Sub-agent {child_id} ({label}) failed]\nError: {e}")
                            }
                            None => format!("[Sub-agent {child_id} ({label}) finished]\n{reply}"),
                        };
                        let ch = state.channel.clone();
                        let ts = state.thread_ts.clone();
                        let to_slack = state.reply_to_slack;
                        handle_user_message(
                            &mut state,
                            format!("child-done:{child_id}:{}", ctx.now_ms()),
                            ch,
                            ts,
                            None,
                            format!("sub-agent:{label}"),
                            body,
                            to_slack,
                            false,
                            None,
                            Vec::new(),
                            ctx,
                            &mut cmds,
                        );
                    }
                    Ok(SessionMsg::JobDone {
                        run_id,
                        reply,
                        claude_session_id,
                        session_cas,
                        error,
                        cost_micro_usd,
                        num_turns,
                        duration_ms,
                    }) => {
                        handle_job_done(
                            &mut state,
                            run_id,
                            reply,
                            claude_session_id,
                            session_cas,
                            error,
                            RunMetrics {
                                cost_micro_usd,
                                num_turns,
                                duration_ms,
                            },
                            ctx,
                            &mut cmds,
                        );
                    }
                    Err(e) => {
                        ctx.warn(format!("session ignoring invalid cast payload: {e}"));
                    }
                }
            }
            Msg::Call {
                call_id, payload, ..
            } => {
                let query = serde_json::from_slice::<SessionQuery>(&payload)
                    .unwrap_or(SessionQuery::Snapshot);
                match query {
                    SessionQuery::Snapshot => {
                        let bytes = serde_json::to_vec(&state.snapshot()).unwrap_or_default();
                        cmds.push(Cmd::reply_call(call_id, bytes));
                    }
                }
            }
            Msg::EffectResult { id, result } => {
                handle_effect_result(&mut state, id, result, ctx, &mut cmds);
            }
            Msg::Alarm { tag, .. } => {
                if let Some(run_id) = tag.strip_prefix("watchdog:")
                    && state.active.as_ref().is_some_and(|a| a.run_id == run_id)
                {
                    ctx.warn(format!(
                        "session {} watchdog fired for run {run_id}",
                        state.id
                    ));
                    finish_run(
                        &mut state,
                        run_id.to_string(),
                        String::new(),
                        Some("agent job timed out".to_string()),
                        RunMetrics::default(),
                        ctx,
                        &mut cmds,
                    );
                }
            }
            Msg::Http(req) => {
                cmds.push(Cmd::reply_http(
                    req.id,
                    HttpResponse::json(200, &state.snapshot()),
                ));
            }
        }
        (state, cmds)
    }

    fn view(state: &Self::State, _req: HttpRequest, _ctx: &mut ViewCtx) -> Option<HttpResponse> {
        Some(HttpResponse::json(200, &state.snapshot()))
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct RunMetrics {
    cost_micro_usd: Option<u64>,
    num_turns: Option<u32>,
    duration_ms: Option<u64>,
}

fn parse_agent_prefix(text: &str) -> (Option<String>, String) {
    let trimmed = text.trim();
    if let Some(rest) = trimmed.strip_prefix("/agent ") {
        let rest = rest.trim_start();
        if let Some((name, prompt)) = rest.split_once(char::is_whitespace) {
            let name = name.trim();
            let prompt = prompt.trim();
            if !name.is_empty() && !prompt.is_empty() {
                return (Some(name.to_string()), prompt.to_string());
            }
        }
    }
    (None, trimmed.to_string())
}

#[allow(clippy::too_many_arguments)]
fn handle_user_message(
    state: &mut SessionState,
    event_id: String,
    channel: String,
    thread_ts: String,
    message_ts: Option<String>,
    user: String,
    text: String,
    reply_to_slack: bool,
    only_if_active: bool,
    agent_name: Option<String>,
    attachments: Vec<SlackAttachmentRef>,
    ctx: &mut Ctx,
    cmds: &mut Vec<Cmd>,
) {
    if only_if_active && state.turns.is_empty() && state.active.is_none() {
        ctx.debug("ignoring untagged channel thread reply for inactive session");
        return;
    }

    if !event_id.is_empty() {
        if state.seen_events.iter().any(|e| e == &event_id) {
            ctx.debug(format!("deduped event {event_id}"));
            return;
        }
        state.seen_events.push(event_id);
        if state.seen_events.len() > MAX_SEEN_EVENTS {
            state.seen_events.remove(0);
        }
    }

    let (prefix_agent, clean_text) = parse_agent_prefix(&text);
    if let Some(name) = agent_name.or(prefix_agent).filter(|s| !s.trim().is_empty()) {
        state.agent_name = Some(name);
    }

    if state.channel.is_empty() {
        state.channel = channel;
    }
    if state.thread_ts.is_empty() {
        state.thread_ts = thread_ts;
    }
    state.reply_to_slack = reply_to_slack;
    state.updated_at_ms = ctx.now_ms();
    state.pending_question = None;

    let message_ts = message_ts.filter(|s| !s.is_empty());

    // `!stop` or `!cancel` aborts the active run immediately instead of queueing.
    if state.active.is_some()
        && matches!(
            clean_text.trim().to_ascii_lowercase().as_str(),
            "!stop" | "!cancel"
        )
    {
        if let Some(ts) = message_ts.as_deref() {
            post_slack_reaction(state, "reactions.add", ts, "octagonal_sign", ctx, cmds);
        }
        handle_cancel(state, Some(format!("Cancelled by {user}")), ctx, cmds);
        return;
    }

    if let Some(ts) = message_ts.as_deref() {
        post_slack_reaction(state, "reactions.add", ts, "eyes", ctx, cmds);
    }

    if state.active.is_some() {
        state.queue.push(QueuedMessage {
            user,
            text: clean_text,
            at_ms: ctx.now_ms(),
            message_ts,
            attachments,
        });
        emit_index_upsert(state, ctx, cmds);
        return;
    }

    if let Some(ts) = message_ts {
        state.active_message_ts.push(ts);
    }
    state.turns.push(Turn {
        role: TurnRole::User,
        author: user,
        text: clean_text.clone(),
        at_ms: ctx.now_ms(),
        run_id: None,
        cost_micro_usd: None,
        num_turns: None,
        duration_ms: None,
    });
    start_turn(state, clean_text, attachments, ctx, cmds);
    emit_index_upsert(state, ctx, cmds);
}

fn start_turn(
    state: &mut SessionState,
    prompt: String,
    attachments: Vec<SlackAttachmentRef>,
    ctx: &mut Ctx,
    cmds: &mut Vec<Cmd>,
) {
    let run_id = ctx.uuid_v4();
    state.active = Some(ActiveRun {
        run_id: run_id.clone(),
        started_at_ms: ctx.now_ms(),
        phase: RunPhase::HydratingContext,
    });
    state.updated_at_ms = ctx.now_ms();

    let watchdog_ms = ctx
        .env("DJINN_WATCHDOG_MS")
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_WATCHDOG_MS);
    cmds.push(Cmd::set_alarm(
        ctx.now_ms().saturating_add(watchdog_ms),
        watchdog_tag(&run_id),
    ));

    let target = ObjectKey::new(worker_name(ctx), CATALOG_CLASS, CATALOG_ID);
    let payload = serde_json::to_vec(&CatalogQuery::HydrateTurn {
        agent_name: state.agent_name.clone(),
    })
    .unwrap_or_default();
    let eff_id = state.alloc_effect(PendingEffect::HydrateContext {
        run_id,
        prompt,
        attachments,
    });
    cmds.push(Cmd::call_do(eff_id, target, payload, Some(5_000)));
}

#[allow(clippy::too_many_arguments)]
fn advance_attachments(
    state: &mut SessionState,
    run_id: String,
    prompt: String,
    turn_ctx: TurnContext,
    mut remaining: Vec<SlackAttachmentRef>,
    collected: Vec<AttachmentBlob>,
    ctx: &Ctx,
    cmds: &mut Vec<Cmd>,
) {
    let Some(token) = ctx.env("SLACK_BOT_TOKEN").filter(|s| !s.is_empty()) else {
        store_turn_input(state, run_id, prompt, turn_ctx, collected, ctx, cmds);
        return;
    };
    if remaining.is_empty() {
        store_turn_input(state, run_id, prompt, turn_ctx, collected, ctx, cmds);
        return;
    }
    let current = remaining.remove(0);
    let url = current.url.clone();
    let mut headers = BTreeMap::new();
    headers.insert("authorization".to_string(), format!("Bearer {token}"));
    let eff_id = state.alloc_effect(PendingEffect::FetchAttachment {
        run_id,
        prompt,
        turn_ctx,
        current,
        remaining,
        collected,
    });
    cmds.push(Cmd::HttpFetch {
        id: eff_id,
        method: "GET".into(),
        url,
        headers,
        body: Vec::new(),
        timeout_ms: Some(15_000),
        detached: false,
    });
}

fn store_turn_input(
    state: &mut SessionState,
    run_id: String,
    prompt: String,
    turn_ctx: TurnContext,
    attachments: Vec<AttachmentBlob>,
    ctx: &Ctx,
    cmds: &mut Vec<Cmd>,
) {
    let default_harness = ctx
        .env("DJINN_HARNESS")
        .unwrap_or(DEFAULT_HARNESS)
        .to_string();
    let harness = turn_ctx
        .agent
        .as_ref()
        .map(|a| a.harness.trim())
        .filter(|s| !s.is_empty())
        .map(String::from)
        .unwrap_or(default_harness);
    let model = turn_ctx
        .agent
        .as_ref()
        .map(|a| a.model.trim())
        .filter(|s| !s.is_empty())
        .map(String::from);
    let agent_soul = turn_ctx
        .agent
        .as_ref()
        .map(|a| a.soul_md.trim())
        .filter(|s| !s.is_empty());
    let inline_soul = state
        .inline_soul_md
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let system_prompt = match (agent_soul, inline_soul) {
        (Some(a), Some(b)) => Some(format!("{a}\n\n{b}")),
        (Some(a), None) => Some(a.to_string()),
        (None, Some(b)) => Some(b.to_string()),
        (None, None) => None,
    };

    let input = TurnInput {
        run_id: run_id.clone(),
        session_id: state.id.clone(),
        worker_name: worker_name(ctx),
        prompt,
        harness,
        claude_session_id: state.claude_session_id.clone(),
        session_cas: state.session_cas.clone(),
        model,
        system_prompt,
        skills: turn_ctx.skills,
        memories: turn_ctx.memories,
        attachments,
    };
    let input_bytes = serde_json::to_vec(&input).unwrap_or_default();
    if let Some(active) = state.active.as_mut() {
        active.phase = RunPhase::StoringInput;
    }
    let eff_id = state.alloc_effect(PendingEffect::StoreTurnInput { run_id });
    cmds.push(Cmd::cas_put(eff_id, input_bytes));
}

fn handle_effect_result(
    state: &mut SessionState,
    id: u64,
    result: EffectOutput,
    ctx: &mut Ctx,
    cmds: &mut Vec<Cmd>,
) {
    let Some(pending) = state.pending_effects.remove(&id) else {
        return;
    };
    match pending {
        PendingEffect::HydrateContext {
            run_id,
            prompt,
            attachments,
        } => {
            if !state.active.as_ref().is_some_and(|a| a.run_id == run_id) {
                return;
            }
            let turn_ctx = match result {
                EffectOutput::DoReply { payload } => {
                    match serde_json::from_slice::<CatalogReply>(&payload) {
                        Ok(CatalogReply::TurnContext(tc)) => tc,
                        Ok(CatalogReply::Err(e)) => {
                            ctx.warn(format!("catalog hydrate error (continuing empty): {e}"));
                            TurnContext::default()
                        }
                        _ => TurnContext::default(),
                    }
                }
                EffectOutput::DoErr(e) => {
                    ctx.warn(format!("catalog call failed (continuing empty): {e}"));
                    TurnContext::default()
                }
                _ => TurnContext::default(),
            };
            advance_attachments(
                state,
                run_id,
                prompt,
                turn_ctx,
                attachments,
                Vec::new(),
                ctx,
                cmds,
            );
        }
        PendingEffect::FetchAttachment {
            run_id,
            prompt,
            turn_ctx,
            current,
            remaining,
            collected,
        } => {
            if !state.active.as_ref().is_some_and(|a| a.run_id == run_id) {
                return;
            }
            match result {
                EffectOutput::Http { status, body, .. }
                    if (200..300).contains(&status) && !body.is_empty() =>
                {
                    let eff_id = state.alloc_effect(PendingEffect::StoreAttachment {
                        run_id,
                        prompt,
                        turn_ctx,
                        current,
                        remaining,
                        collected,
                    });
                    cmds.push(Cmd::cas_put(eff_id, body));
                }
                other => {
                    ctx.warn(format!(
                        "slack attachment '{}' fetch failed (skipping): {other:?}",
                        current.name
                    ));
                    advance_attachments(
                        state, run_id, prompt, turn_ctx, remaining, collected, ctx, cmds,
                    );
                }
            }
        }
        PendingEffect::StoreAttachment {
            run_id,
            prompt,
            turn_ctx,
            current,
            remaining,
            mut collected,
        } => {
            if !state.active.as_ref().is_some_and(|a| a.run_id == run_id) {
                return;
            }
            match result {
                EffectOutput::CasPutOk { digest } => {
                    collected.push(AttachmentBlob {
                        name: current.name,
                        mimetype: current.mimetype,
                        cas_digest: digest,
                    });
                }
                other => {
                    ctx.warn(format!(
                        "slack attachment '{}' CAS put failed (skipping): {other:?}",
                        current.name
                    ));
                }
            }
            advance_attachments(
                state, run_id, prompt, turn_ctx, remaining, collected, ctx, cmds,
            );
        }
        PendingEffect::StoreTurnInput { run_id } => {
            if !state.active.as_ref().is_some_and(|a| a.run_id == run_id) {
                return;
            }
            match result {
                EffectOutput::CasPutOk { digest } => {
                    if let Some(active) = state.active.as_mut() {
                        active.phase = RunPhase::SpawningJob;
                    }
                    spawn_runner_job(state, &run_id, &digest, ctx, cmds);
                }
                EffectOutput::CasErr(e) => {
                    finish_run(
                        state,
                        run_id,
                        String::new(),
                        Some(format!("failed to store turn input in CAS: {e}")),
                        RunMetrics::default(),
                        ctx,
                        cmds,
                    );
                }
                other => {
                    finish_run(
                        state,
                        run_id,
                        String::new(),
                        Some(format!("unexpected CAS effect result: {other:?}")),
                        RunMetrics::default(),
                        ctx,
                        cmds,
                    );
                }
            }
        }
        PendingEffect::SpawnJob { run_id } => {
            if !state.active.as_ref().is_some_and(|a| a.run_id == run_id) {
                return;
            }
            match result {
                EffectOutput::JobStarted { job_run_id } => {
                    ctx.debug(format!("spawned djinn-runner job_run_id={job_run_id}"));
                    if let Some(active) = state.active.as_mut() {
                        active.phase = RunPhase::Running;
                    }
                }
                EffectOutput::JobErr(e) => {
                    finish_run(
                        state,
                        run_id,
                        String::new(),
                        Some(format!("failed to spawn runner job: {e}")),
                        RunMetrics::default(),
                        ctx,
                        cmds,
                    );
                }
                other => {
                    finish_run(
                        state,
                        run_id,
                        String::new(),
                        Some(format!("unexpected run-job effect result: {other:?}")),
                        RunMetrics::default(),
                        ctx,
                        cmds,
                    );
                }
            }
        }
        PendingEffect::PostSlackReply { run_id } => {
            if let EffectOutput::Http { status, body, .. } = result {
                if !(200..300).contains(&status) {
                    ctx.warn(format!(
                        "slack postMessage failed for run {run_id} ({status}): {}",
                        String::from_utf8_lossy(&body)
                    ));
                }
            } else if let EffectOutput::HttpErr(e) = result {
                ctx.warn(format!("slack postMessage error for run {run_id}: {e}"));
            }
        }
    }
}

fn spawn_runner_job(
    state: &mut SessionState,
    run_id: &str,
    input_cas: &str,
    ctx: &mut Ctx,
    cmds: &mut Vec<Cmd>,
) {
    let job_name = ctx.env("DJINN_RUNNER_JOB").unwrap_or(RUNNER_JOB_NAME);

    let mut env = BTreeMap::new();
    env.insert("INPUT_CAS".to_string(), input_cas.to_string());
    env.insert("SESSION_ID".to_string(), state.id.clone());
    env.insert("WORKER_NAME".to_string(), worker_name(ctx));
    env.insert("RUN_ID".to_string(), run_id.to_string());

    let eff_id = state.alloc_effect(PendingEffect::SpawnJob {
        run_id: run_id.to_string(),
    });
    cmds.push(Cmd::run_job(eff_id, job_name, env));
}

#[allow(clippy::too_many_arguments)]
fn handle_job_done(
    state: &mut SessionState,
    run_id: String,
    reply: String,
    claude_session_id: Option<String>,
    session_cas: Option<String>,
    error: Option<String>,
    metrics: RunMetrics,
    ctx: &mut Ctx,
    cmds: &mut Vec<Cmd>,
) {
    if !state.active.as_ref().is_some_and(|a| a.run_id == run_id) {
        ctx.debug(format!("ignoring stale JobDone for run {run_id}"));
        return;
    }
    if let Some(sid) = claude_session_id
        && !sid.is_empty()
    {
        state.claude_session_id = Some(sid);
    }
    if let Some(cas) = session_cas
        && !cas.is_empty()
    {
        state.session_cas = Some(cas);
    }
    finish_run(state, run_id, reply, error, metrics, ctx, cmds);
}

fn handle_progress(
    state: &mut SessionState,
    run_id: String,
    text: String,
    ctx: &mut Ctx,
    cmds: &mut Vec<Cmd>,
) {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return;
    }
    if !state.active.as_ref().is_some_and(|a| a.run_id == run_id) {
        return;
    }
    state.updated_at_ms = ctx.now_ms();
    state.turns.push(Turn {
        role: TurnRole::Progress,
        author: "djinn".to_string(),
        text: trimmed.to_string(),
        at_ms: ctx.now_ms(),
        run_id: Some(run_id.clone()),
        cost_micro_usd: None,
        num_turns: None,
        duration_ms: None,
    });
    post_slack_message(state, &run_id, trimmed, ctx, cmds);
    emit_index_upsert(state, ctx, cmds);
}

fn handle_ask_options(
    state: &mut SessionState,
    run_id: String,
    question: String,
    options: Vec<String>,
    ctx: &mut Ctx,
    cmds: &mut Vec<Cmd>,
) {
    let q = question.trim();
    let clean_opts: Vec<String> = options
        .into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .take(5)
        .collect();
    if q.is_empty() || clean_opts.len() < 2 {
        return;
    }
    if !state.active.as_ref().is_some_and(|a| a.run_id == run_id) {
        return;
    }
    state.updated_at_ms = ctx.now_ms();
    state.pending_question = Some(PendingQuestion {
        question: q.to_string(),
        options: clean_opts.clone(),
        asked_at_ms: ctx.now_ms(),
    });
    post_slack_options(state, &run_id, q, &clean_opts, ctx, cmds);
    emit_index_upsert(state, ctx, cmds);
}

fn handle_cancel(
    state: &mut SessionState,
    reason: Option<String>,
    ctx: &mut Ctx,
    cmds: &mut Vec<Cmd>,
) {
    state.queue.clear();
    let Some(active) = state.active.clone() else {
        return;
    };
    finish_run(
        state,
        active.run_id,
        String::new(),
        Some(reason.unwrap_or_else(|| "Cancelled by user".into())),
        RunMetrics::default(),
        ctx,
        cmds,
    );
}

fn post_slack_message(
    state: &mut SessionState,
    run_id: &str,
    text: &str,
    ctx: &Ctx,
    cmds: &mut Vec<Cmd>,
) {
    if state.reply_to_slack
        && !state.channel.is_empty()
        && let Some(token) = ctx.env("SLACK_BOT_TOKEN")
        && !token.is_empty()
    {
        let mrkdwn = crate::slack::markdown_to_slack_mrkdwn(text);
        let chunks = crate::slack::chunk_slack_text(&mrkdwn, crate::slack::SLACK_CHUNK_MAX_CHARS);
        for chunk in chunks {
            let body = serde_json::to_vec(&crate::slack::PostMessageBody {
                channel: &state.channel,
                thread_ts: &state.thread_ts,
                text: &chunk,
            })
            .unwrap_or_default();
            let mut headers = BTreeMap::new();
            headers.insert(
                "content-type".to_string(),
                "application/json; charset=utf-8".to_string(),
            );
            headers.insert("authorization".to_string(), format!("Bearer {token}"));
            let eff_id = state.alloc_effect(PendingEffect::PostSlackReply {
                run_id: run_id.to_string(),
            });
            cmds.push(Cmd::HttpFetch {
                id: eff_id,
                method: "POST".into(),
                url: "https://slack.com/api/chat.postMessage".into(),
                headers,
                body,
                timeout_ms: Some(10_000),
                detached: false,
            });
        }
    }
}

fn post_slack_options(
    state: &mut SessionState,
    run_id: &str,
    question: &str,
    options: &[String],
    ctx: &Ctx,
    cmds: &mut Vec<Cmd>,
) {
    if state.reply_to_slack
        && !state.channel.is_empty()
        && let Some(token) = ctx.env("SLACK_BOT_TOKEN")
        && !token.is_empty()
    {
        let blocks = crate::slack::build_options_blocks(&state.id, question, options);
        let fallback = crate::slack::markdown_to_slack_mrkdwn(question);
        let body = serde_json::to_vec(&crate::slack::PostBlocksBody {
            channel: &state.channel,
            thread_ts: &state.thread_ts,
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
        let eff_id = state.alloc_effect(PendingEffect::PostSlackReply {
            run_id: run_id.to_string(),
        });
        cmds.push(Cmd::HttpFetch {
            id: eff_id,
            method: "POST".into(),
            url: "https://slack.com/api/chat.postMessage".into(),
            headers,
            body,
            timeout_ms: Some(10_000),
            detached: false,
        });
    }
}

fn post_slack_reaction(
    state: &SessionState,
    method: &str,
    timestamp: &str,
    emoji: &str,
    ctx: &Ctx,
    cmds: &mut Vec<Cmd>,
) {
    if state.reply_to_slack
        && !state.channel.is_empty()
        && !timestamp.is_empty()
        && let Some(token) = ctx.env("SLACK_BOT_TOKEN")
        && !token.is_empty()
    {
        let body = serde_json::to_vec(&crate::slack::ReactionBody {
            channel: &state.channel,
            timestamp,
            name: emoji,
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
            url: format!("https://slack.com/api/{method}"),
            headers,
            body,
            timeout_ms: Some(5_000),
            detached: true,
        });
    }
}

fn finish_run(
    state: &mut SessionState,
    run_id: String,
    reply: String,
    error: Option<String>,
    metrics: RunMetrics,
    ctx: &mut Ctx,
    cmds: &mut Vec<Cmd>,
) {
    state.active = None;
    state.updated_at_ms = ctx.now_ms();
    if let Some(cost) = metrics.cost_micro_usd {
        state.total_cost_micro_usd = state.total_cost_micro_usd.saturating_add(cost);
    }
    cmds.push(Cmd::cancel_alarm(watchdog_tag(&run_id)));

    let (role, text_out) = match &error {
        Some(err) => (TurnRole::Error, format!("Error: {err}")),
        None => (TurnRole::Assistant, reply.clone()),
    };
    let skip_empty_after_question =
        error.is_none() && state.pending_question.is_some() && text_out.trim().is_empty();
    if !skip_empty_after_question {
        state.turns.push(Turn {
            role,
            author: "djinn".to_string(),
            text: text_out.clone(),
            at_ms: ctx.now_ms(),
            run_id: Some(run_id.clone()),
            cost_micro_usd: metrics.cost_micro_usd,
            num_turns: metrics.num_turns,
            duration_ms: metrics.duration_ms,
        });

        post_slack_message(state, &run_id, &text_out, ctx, cmds);
    }

    let done_emoji = if error.is_some() {
        "x"
    } else {
        "white_check_mark"
    };
    for ts in std::mem::take(&mut state.active_message_ts) {
        post_slack_reaction(state, "reactions.remove", &ts, "eyes", ctx, cmds);
        post_slack_reaction(state, "reactions.add", &ts, done_emoji, ctx, cmds);
    }

    // If this is a sub-agent session, notify the parent Session DO so it can synthesize results.
    if let Some(parent_id) = state.parent_session_id.clone() {
        let target = ObjectKey::new(worker_name(ctx), djinn_proto::SESSION_CLASS, parent_id);
        let payload = serde_json::to_vec(&SessionMsg::ChildDone {
            child_id: state.id.clone(),
            agent_name: state.agent_name.clone(),
            reply,
            error,
        })
        .unwrap_or_default();
        cmds.push(Cmd::cast_do(target, payload));
    }

    // Drain any queued messages into a single coalesced follow-up turn.
    if !state.queue.is_empty() {
        let queued = std::mem::take(&mut state.queue);
        let mut prompt_parts = Vec::with_capacity(queued.len());
        let mut attachments = Vec::new();
        for q in queued {
            if let Some(ts) = q.message_ts.filter(|s| !s.is_empty()) {
                state.active_message_ts.push(ts);
            }
            attachments.extend(q.attachments);
            prompt_parts.push(q.text.clone());
            state.turns.push(Turn {
                role: TurnRole::User,
                author: q.user,
                text: q.text,
                at_ms: q.at_ms,
                run_id: None,
                cost_micro_usd: None,
                num_turns: None,
                duration_ms: None,
            });
        }
        let coalesced = prompt_parts.join("\n\n");
        start_turn(state, coalesced, attachments, ctx, cmds);
    }

    emit_index_upsert(state, ctx, cmds);
}

fn emit_index_upsert(state: &SessionState, ctx: &Ctx, cmds: &mut Vec<Cmd>) {
    let target = ObjectKey::new(worker_name(ctx), INDEX_CLASS, INDEX_ID);
    let payload = serde_json::to_vec(&IndexMsg::Upsert(state.summary())).unwrap_or_default();
    cmds.push(Cmd::cast_do(target, payload));
}

fn worker_name(ctx: &Ctx) -> String {
    ctx.self_key()
        .map(|k| k.worker.clone())
        .or_else(|| ctx.env("DJINN_WORKER_NAME").map(String::from))
        .unwrap_or_else(|| WORKER_NAME_DEFAULT.to_string())
}

fn watchdog_tag(run_id: &str) -> String {
    format!("watchdog:{run_id}")
}

fn truncate_preview(s: &str, max_chars: usize) -> String {
    let first_line = s.lines().next().unwrap_or("");
    let mut out: String = first_line.chars().take(max_chars).collect();
    if first_line.chars().count() > max_chars {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use alakir_sdk::TestHarness;

    use super::*;

    fn test_harness() -> TestHarness<SessionActor> {
        let mut h = TestHarness::<SessionActor>::new();
        h.self_key = Some(ObjectKey::new("djinn", "Session", "C1:1700.1"));
        h.env.insert("SLACK_BOT_TOKEN".into(), "xoxb-test".into());
        h.env.insert("ALAKIR_API_TOKEN".into(), "tok-123".into());
        h
    }

    fn cast_msg(msg: &SessionMsg) -> Msg {
        Msg::Cast {
            from: None,
            payload: serde_json::to_vec(msg).unwrap(),
        }
    }

    fn complete_hydrate(
        h: &mut TestHarness<SessionActor>,
        cmds: &[Cmd],
        tc: TurnContext,
    ) -> Vec<Cmd> {
        let hydrate_id = cmds
            .iter()
            .find_map(|c| match c {
                Cmd::CallDo { id, target, .. } if target.class == CATALOG_CLASS => Some(*id),
                _ => None,
            })
            .expect("expected CallDo to Catalog");
        h.send(Msg::EffectResult {
            id: hydrate_id,
            result: EffectOutput::DoReply {
                payload: serde_json::to_vec(&CatalogReply::TurnContext(tc)).unwrap(),
            },
        })
    }

    #[test]
    fn full_turn_queue_coalesce_and_dedupe() {
        let mut h = test_harness();

        // 1. First user message hydrates context via Catalog, then puts TurnInput into CAS.
        let cmds = h.send(cast_msg(&SessionMsg::UserMessage {
            event_id: "Ev1".into(),
            channel: "C1".into(),
            thread_ts: "1700.1".into(),
            message_ts: Some("1700.1".into()),
            user: "U1".into(),
            text: "/agent reviewer hello".into(),
            reply_to_slack: true,
            only_if_active: false,
            agent_name: None,
            parent_session_id: None,
            inline_soul_md: None,
            attachments: Vec::new(),
        }));
        assert_eq!(h.state.status(), SessionStatus::Running);
        assert_eq!(h.state.agent_name.as_deref(), Some("reviewer"));
        assert!(cmds.iter().any(|c| matches!(c, Cmd::SetAlarm { .. })));
        assert!(cmds.iter().any(|c| matches!(
            c,
            Cmd::HttpFetch { url, body, detached: true, .. }
                if url == "https://slack.com/api/reactions.add"
                    && std::str::from_utf8(body).unwrap_or("").contains("\"eyes\"")
        )));

        let cmds = complete_hydrate(&mut h, &cmds, TurnContext::default());
        let (cas_eff_id, run_id) = cmds
            .iter()
            .find_map(|c| match c {
                Cmd::CasPut { id, data } => {
                    let ti: TurnInput = serde_json::from_slice(data).unwrap();
                    assert_eq!(ti.prompt, "hello");
                    Some((*id, ti.run_id))
                }
                _ => None,
            })
            .expect("expected CasPut");

        // Duplicate event_id is ignored.
        let dup = h.send(cast_msg(&SessionMsg::UserMessage {
            event_id: "Ev1".into(),
            channel: "C1".into(),
            thread_ts: "1700.1".into(),
            message_ts: Some("1700.1".into()),
            user: "U1".into(),
            text: "hello".into(),
            reply_to_slack: true,
            only_if_active: false,
            agent_name: None,
            parent_session_id: None,
            inline_soul_md: None,
            attachments: Vec::new(),
        }));
        assert!(dup.is_empty());

        // 2. CAS put succeeds -> spawns runner job via first-class Cmd::RunJob.
        let cmds = h.send(Msg::EffectResult {
            id: cas_eff_id,
            result: EffectOutput::CasPutOk {
                digest: "sha256:aaa".into(),
            },
        });
        let spawn_eff_id = cmds
            .iter()
            .find_map(|c| match c {
                Cmd::RunJob { id, job, env } => {
                    assert_eq!(job, "djinn-runner");
                    assert_eq!(env.get("INPUT_CAS").map(String::as_str), Some("sha256:aaa"));
                    Some(*id)
                }
                _ => None,
            })
            .expect("expected Cmd::RunJob");
        h.send(Msg::EffectResult {
            id: spawn_eff_id,
            result: EffectOutput::JobStarted { job_run_id: 7 },
        });

        // 3. Two messages arrive while Running -> queued.
        h.send(cast_msg(&SessionMsg::UserMessage {
            event_id: "Ev2".into(),
            channel: "C1".into(),
            thread_ts: "1700.1".into(),
            message_ts: Some("1700.2".into()),
            user: "U1".into(),
            text: "also check tests".into(),
            reply_to_slack: true,
            only_if_active: true,
            agent_name: None,
            parent_session_id: None,
            inline_soul_md: None,
            attachments: Vec::new(),
        }));
        h.send(cast_msg(&SessionMsg::UserMessage {
            event_id: "Ev3".into(),
            channel: "C1".into(),
            thread_ts: "1700.1".into(),
            message_ts: Some("1700.3".into()),
            user: "U2".into(),
            text: "and clippy".into(),
            reply_to_slack: true,
            only_if_active: true,
            agent_name: None,
            parent_session_id: None,
            inline_soul_md: None,
            attachments: Vec::new(),
        }));
        assert_eq!(h.state.queue.len(), 2);

        // 4. JobDone arrives -> replies to Slack + swaps :eyes: -> :white_check_mark: + coalesces queued messages into turn 2.
        let cmds = h.send(cast_msg(&SessionMsg::JobDone {
            run_id: run_id.clone(),
            reply: "hi there".into(),
            claude_session_id: Some("cs-1".into()),
            session_cas: Some("sha256:bbb".into()),
            error: None,
            cost_micro_usd: Some(12_500),
            num_turns: Some(3),
            duration_ms: Some(4_200),
        }));
        assert_eq!(h.state.total_cost_micro_usd, 12_500);
        assert!(cmds.iter().any(|c| matches!(
            c,
            Cmd::HttpFetch { url, .. } if url == "https://slack.com/api/chat.postMessage"
        )));
        assert!(cmds.iter().any(|c| matches!(
            c,
            Cmd::HttpFetch { url, body, detached: true, .. }
                if url == "https://slack.com/api/reactions.remove"
                    && std::str::from_utf8(body).unwrap_or("").contains("\"eyes\"")
        )));
        assert!(cmds.iter().any(|c| matches!(
            c,
            Cmd::HttpFetch { url, body, detached: true, .. }
                if url == "https://slack.com/api/reactions.add"
                    && std::str::from_utf8(body).unwrap_or("").contains("\"white_check_mark\"")
        )));
        assert_eq!(h.state.active_message_ts, vec!["1700.2", "1700.3"]);
        assert_eq!(h.state.claude_session_id.as_deref(), Some("cs-1"));
        assert_eq!(h.state.session_cas.as_deref(), Some("sha256:bbb"));
        assert!(h.state.queue.is_empty());
        assert_eq!(h.state.status(), SessionStatus::Running);

        // Complete turn 2 hydration -> verify coalesced TurnInput carries prior session_id & session_cas.
        let cmds = complete_hydrate(&mut h, &cmds, TurnContext::default());
        let next_input: TurnInput = cmds
            .iter()
            .find_map(|c| match c {
                Cmd::CasPut { data, .. } => Some(serde_json::from_slice(data).unwrap()),
                _ => None,
            })
            .expect("expected next CasPut");
        assert_eq!(next_input.prompt, "also check tests\n\nand clippy");
        assert_eq!(next_input.claude_session_id.as_deref(), Some("cs-1"));
        assert_eq!(next_input.session_cas.as_deref(), Some("sha256:bbb"));
    }

    #[test]
    fn watchdog_recovers_wedged_session() {
        let mut h = test_harness();
        let cmds = h.send(cast_msg(&SessionMsg::UserMessage {
            event_id: "Ev1".into(),
            channel: "C1".into(),
            thread_ts: "1700.1".into(),
            message_ts: Some("1700.1".into()),
            user: "U1".into(),
            text: "hang".into(),
            reply_to_slack: true,
            only_if_active: false,
            agent_name: None,
            parent_session_id: None,
            inline_soul_md: None,
            attachments: Vec::new(),
        }));
        let alarm_tag = cmds
            .iter()
            .find_map(|c| match c {
                Cmd::SetAlarm { tag, .. } => Some(tag.clone()),
                _ => None,
            })
            .unwrap();

        let cmds = h.send(Msg::Alarm {
            tag: alarm_tag,
            fired_at_ms: h.now_ms + DEFAULT_WATCHDOG_MS,
        });
        assert_eq!(h.state.status(), SessionStatus::Idle);
        assert_eq!(h.state.turns.last().unwrap().role, TurnRole::Error);
        assert!(cmds.iter().any(|c| matches!(
            c,
            Cmd::HttpFetch { url, .. } if url == "https://slack.com/api/chat.postMessage"
        )));
        assert!(cmds.iter().any(|c| matches!(
            c,
            Cmd::HttpFetch { url, body, detached: true, .. }
                if url == "https://slack.com/api/reactions.add"
                    && std::str::from_utf8(body).unwrap_or("").contains("\"x\"")
        )));
    }

    #[test]
    fn spawn_job_error_unblocks_session() {
        let mut h = test_harness();
        let cmds = h.send(cast_msg(&SessionMsg::UserMessage {
            event_id: "Ev1".into(),
            channel: "C1".into(),
            thread_ts: "1700.1".into(),
            message_ts: None,
            user: "U1".into(),
            text: "hi".into(),
            reply_to_slack: false,
            only_if_active: false,
            agent_name: None,
            parent_session_id: None,
            inline_soul_md: None,
            attachments: Vec::new(),
        }));
        let cmds = complete_hydrate(&mut h, &cmds, TurnContext::default());
        let cas_id = cmds
            .iter()
            .find_map(|c| match c {
                Cmd::CasPut { id, .. } => Some(*id),
                _ => None,
            })
            .unwrap();

        let cmds = h.send(Msg::EffectResult {
            id: cas_id,
            result: EffectOutput::CasPutOk {
                digest: "sha256:aaa".into(),
            },
        });
        let eff1 = cmds
            .iter()
            .find_map(|c| match c {
                Cmd::RunJob { id, job, .. } => {
                    assert_eq!(job, "djinn-runner");
                    Some(*id)
                }
                _ => None,
            })
            .unwrap();

        h.send(Msg::EffectResult {
            id: eff1,
            result: EffectOutput::JobErr("capability denied".into()),
        });
        assert_eq!(h.state.status(), SessionStatus::Idle);
        assert_eq!(h.state.turns.last().unwrap().role, TurnRole::Error);
    }

    #[test]
    fn untagged_channel_thread_reply_ignored_until_session_is_active() {
        let mut h = test_harness();
        // Inactive session ignores `only_if_active: true`.
        let cmds = h.send(cast_msg(&SessionMsg::UserMessage {
            event_id: "C1:1700.2".into(),
            channel: "C1".into(),
            thread_ts: "1700.1".into(),
            message_ts: Some("1700.2".into()),
            user: "U1".into(),
            text: "unrelated human chat".into(),
            reply_to_slack: true,
            only_if_active: true,
            agent_name: None,
            parent_session_id: None,
            inline_soul_md: None,
            attachments: Vec::new(),
        }));
        assert!(cmds.is_empty());
        assert!(h.state.turns.is_empty());

        // Once activated by an @mention, subsequent untagged thread replies trigger normally.
        let cmds = h.send(cast_msg(&SessionMsg::UserMessage {
            event_id: "C1:1700.3".into(),
            channel: "C1".into(),
            thread_ts: "1700.1".into(),
            message_ts: Some("1700.3".into()),
            user: "U1".into(),
            text: "help me".into(),
            reply_to_slack: true,
            only_if_active: false,
            agent_name: None,
            parent_session_id: None,
            inline_soul_md: None,
            attachments: Vec::new(),
        }));
        assert!(!cmds.is_empty());
        assert_eq!(h.state.status(), SessionStatus::Running);

        // Untagged follow-up in the same thread gets queued.
        h.send(cast_msg(&SessionMsg::UserMessage {
            event_id: "C1:1700.4".into(),
            channel: "C1".into(),
            thread_ts: "1700.1".into(),
            message_ts: Some("1700.4".into()),
            user: "U1".into(),
            text: "follow up without tagging".into(),
            reply_to_slack: true,
            only_if_active: true,
            agent_name: None,
            parent_session_id: None,
            inline_soul_md: None,
            attachments: Vec::new(),
        }));
        assert_eq!(h.state.queue.len(), 1);
    }

    #[test]
    fn progress_posts_to_slack_and_child_notifies_parent() {
        let mut h = test_harness();
        h.self_key = Some(ObjectKey::new("djinn", "Session", "sub:C1:1700.1:1"));
        let cmds = h.send(cast_msg(&SessionMsg::UserMessage {
            event_id: "EvChild".into(),
            channel: "C1".into(),
            thread_ts: "1700.1".into(),
            message_ts: None,
            user: "parent".into(),
            text: "audit sql".into(),
            reply_to_slack: true,
            only_if_active: false,
            agent_name: Some("auditor".into()),
            parent_session_id: Some("C1:1700.1".into()),
            inline_soul_md: Some("Focus only on SQL injection".into()),
            attachments: Vec::new(),
        }));
        let cmds = complete_hydrate(&mut h, &cmds, TurnContext::default());
        let run_id = cmds
            .iter()
            .find_map(|c| match c {
                Cmd::CasPut { data, .. } => {
                    let ti: TurnInput = serde_json::from_slice(data).unwrap();
                    assert_eq!(
                        ti.system_prompt.as_deref(),
                        Some("Focus only on SQL injection")
                    );
                    Some(ti.run_id)
                }
                _ => None,
            })
            .unwrap();

        // Mid-turn progress posts directly to Slack.
        let p_cmds = h.send(cast_msg(&SessionMsg::Progress {
            run_id: run_id.clone(),
            text: "scanning queries...".into(),
        }));
        assert!(p_cmds.iter().any(|c| matches!(
            c,
            Cmd::HttpFetch { url, .. } if url == "https://slack.com/api/chat.postMessage"
        )));
        assert_eq!(h.state.turns.last().unwrap().role, TurnRole::Progress);

        // Finishing child casts ChildDone back to parent Session DO.
        let done_cmds = h.send(cast_msg(&SessionMsg::JobDone {
            run_id,
            reply: "all clean".into(),
            claude_session_id: None,
            session_cas: None,
            error: None,
            cost_micro_usd: None,
            num_turns: None,
            duration_ms: None,
        }));
        let child_cast = done_cmds
            .iter()
            .find_map(|c| match c {
                Cmd::CastDo { target, payload } if target.class == "Session" => {
                    assert_eq!(target.id, "C1:1700.1");
                    Some(serde_json::from_slice::<SessionMsg>(payload).unwrap())
                }
                _ => None,
            })
            .expect("expected ChildDone cast to parent");
        assert!(matches!(child_cast, SessionMsg::ChildDone { reply, .. } if reply == "all clean"));
    }

    #[test]
    fn ask_options_posts_block_kit_and_cancel_aborts_run() {
        let mut h = test_harness();
        let cmds = h.send(cast_msg(&SessionMsg::UserMessage {
            event_id: "EvOpt1".into(),
            channel: "C1".into(),
            thread_ts: "1700.1".into(),
            message_ts: Some("1700.1".into()),
            user: "U1".into(),
            text: "deploy?".into(),
            reply_to_slack: true,
            only_if_active: false,
            agent_name: None,
            parent_session_id: None,
            inline_soul_md: None,
            attachments: Vec::new(),
        }));
        let cmds = complete_hydrate(&mut h, &cmds, TurnContext::default());
        let run_id = cmds
            .iter()
            .find_map(|c| match c {
                Cmd::CasPut { data, .. } => {
                    let ti: TurnInput = serde_json::from_slice(data).unwrap();
                    Some(ti.run_id)
                }
                _ => None,
            })
            .unwrap();

        // AskOptions stores pending_question and posts Block Kit buttons.
        let opt_cmds = h.send(cast_msg(&SessionMsg::AskOptions {
            run_id: run_id.clone(),
            question: "Deploy **now**?".into(),
            options: vec!["Yes (Recommended)".into(), "Not yet".into()],
        }));
        assert!(h.state.pending_question.is_some());
        assert!(opt_cmds.iter().any(|c| matches!(
            c,
            Cmd::HttpFetch { url, body, .. }
                if url == "https://slack.com/api/chat.postMessage"
                    && std::str::from_utf8(body).unwrap_or("").contains("\"blocks\"")
        )));

        // `!stop` cancels the active run immediately instead of queueing.
        let stop_cmds = h.send(cast_msg(&SessionMsg::UserMessage {
            event_id: "EvStop".into(),
            channel: "C1".into(),
            thread_ts: "1700.1".into(),
            message_ts: Some("1700.2".into()),
            user: "U1".into(),
            text: "!stop".into(),
            reply_to_slack: true,
            only_if_active: true,
            agent_name: None,
            parent_session_id: None,
            inline_soul_md: None,
            attachments: Vec::new(),
        }));
        assert_eq!(h.state.status(), SessionStatus::Idle);
        assert!(h.state.pending_question.is_none());
        assert!(h.state.queue.is_empty());
        assert!(
            stop_cmds
                .iter()
                .any(|c| matches!(c, Cmd::CancelAlarm { .. }))
        );
    }
}
