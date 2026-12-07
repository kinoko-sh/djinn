//! Shared wire protocol between `djinn-worker` (Elm-Wasm DOs) and `djinn-runner` (Nix Job).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub const WORKER_NAME_DEFAULT: &str = "djinn";
pub const SESSION_CLASS: &str = "Session";
pub const INDEX_CLASS: &str = "Index";
pub const INDEX_ID: &str = "main";
pub const CATALOG_CLASS: &str = "Catalog";
pub const CATALOG_ID: &str = "main";
pub const SCHEDULER_CLASS: &str = "Scheduler";
pub const SCHEDULER_ID: &str = "main";
pub const DB_NAME_DEFAULT: &str = "djinn";
pub const RUNNER_JOB_NAME: &str = "djinn-runner";

/// Reference to a Slack-hosted file/image attached to an incoming message.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlackAttachmentRef {
    pub name: String,
    #[serde(default)]
    pub mimetype: String,
    pub url: String,
}

/// Content-addressed attachment hydrated into the runner workdir.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentBlob {
    pub name: String,
    #[serde(default)]
    pub mimetype: String,
    pub cas_digest: String,
}

/// Inbound message delivered via `CastDo` to `Session/<id>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionMsg {
    UserMessage {
        event_id: String,
        channel: String,
        thread_ts: String,
        user: String,
        text: String,
        /// When `true`, replies are posted back to Slack `chat.postMessage`.
        #[serde(default = "default_true")]
        reply_to_slack: bool,
        /// When `true`, ignore if this session has no prior turns (used for untagged channel thread replies).
        #[serde(default)]
        only_if_active: bool,
        /// Optional dynamic agent profile to assign to this session (e.g. `"lead"`, `"reviewer"`).
        #[serde(default)]
        agent_name: Option<String>,
        /// Optional parent session ID (for sub-agents spawned via MCP; wakes parent on completion).
        #[serde(default)]
        parent_session_id: Option<String>,
        /// Optional one-off inline system prompt / SOUL override (for ad-hoc sub-agents).
        #[serde(default)]
        inline_soul_md: Option<String>,
        /// Exact Slack message timestamp (`ev.ts`) used for ack/done emoji reactions.
        #[serde(default)]
        message_ts: Option<String>,
        /// Optional Slack file/image attachments to download into CAS for this turn.
        #[serde(default)]
        attachments: Vec<SlackAttachmentRef>,
    },
    /// Live mid-turn progress update emitted by the runner's `progress` MCP tool.
    Progress { run_id: String, text: String },
    /// Interactive question with clickable option buttons (Slack Block Kit + Web UI).
    AskOptions {
        run_id: String,
        question: String,
        options: Vec<String>,
    },
    /// Abort the currently active run (and clear queued follow-ups).
    Cancel {
        #[serde(default)]
        reason: Option<String>,
    },
    /// Records a spawned child session ID on the parent session for UI visibility.
    RegisterChild { child_id: String },
    /// Delivered by a child `Session` DO to its parent `Session` DO upon completion.
    ChildDone {
        child_id: String,
        #[serde(default)]
        agent_name: Option<String>,
        reply: String,
        #[serde(default)]
        error: Option<String>,
    },
    JobDone {
        run_id: String,
        reply: String,
        #[serde(default)]
        claude_session_id: Option<String>,
        #[serde(default)]
        session_cas: Option<String>,
        #[serde(default)]
        error: Option<String>,
        #[serde(default)]
        cost_micro_usd: Option<u64>,
        #[serde(default)]
        num_turns: Option<u32>,
        #[serde(default)]
        duration_ms: Option<u64>,
    },
}

fn default_true() -> bool {
    true
}

/// Request sent via `CallDo` to `Session/<id>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionQuery {
    Snapshot,
}

/// Inbound message delivered to `Index/main`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum IndexMsg {
    Upsert(SessionSummary),
    Delete { id: String },
}

/// Request sent via `CallDo` to `Index/main`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum IndexQuery {
    List,
}

/// Dynamic agent persona stored in Mini-Neon (`agents` table).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentDef {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub soul_md: String,
    #[serde(default)]
    pub harness: String,
    #[serde(default)]
    pub model: String,
    /// Empty means inherit all global skills; non-empty restricts to named skills.
    #[serde(default)]
    pub skills: Vec<String>,
    #[serde(default)]
    pub updated_at_ms: u64,
}

/// Reusable skill stored in Mini-Neon (`skills` table), hydrated to `.claude/skills/<name>/SKILL.md`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillDef {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub content_md: String,
    #[serde(default)]
    pub updated_at_ms: u64,
}

/// Shared memory entry stored in Mini-Neon (`memories` table), hydrated into `CLAUDE.md`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryEntry {
    pub scope: String,
    pub key: String,
    #[serde(default)]
    pub content_md: String,
    #[serde(default)]
    pub updated_at_ms: u64,
}

/// Agent-published HTML/report page stored in CAS and indexed in Mini-Neon (`pages` table).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PageEntry {
    pub slug: String,
    #[serde(default)]
    pub title: String,
    pub cas_digest: String,
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub updated_at_ms: u64,
    #[serde(default)]
    pub is_public: bool,
}

/// Recurring scheduled prompt managed by `Scheduler/main` via Alakir DO alarms.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduleDef {
    pub id: String,
    pub prompt: String,
    #[serde(default)]
    pub agent_name: Option<String>,
    /// Optional Slack channel ID to post results to; blank runs as a web session.
    #[serde(default)]
    pub channel: String,
    /// Interval in seconds (used when `cron` is `None`; clamped to >= 60).
    #[serde(default)]
    pub interval_secs: u64,
    /// Optional 5-field wall-clock cron expression (`min hour dom month dow`, e.g. `"0 9 * * 1-5"`).
    #[serde(default)]
    pub cron: Option<String>,
    /// IANA timezone name for wall-clock cron (e.g. `"Europe/Madrid"`, `"UTC"`, `"America/New_York"`).
    #[serde(default)]
    pub timezone: String,
    /// Fallback UTC offset in minutes when `timezone` is blank or unrecognized.
    #[serde(default)]
    pub tz_offset_mins: i32,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub next_run_ms: u64,
    #[serde(default)]
    pub last_run_ms: Option<u64>,
    #[serde(default)]
    pub last_session_id: Option<String>,
    #[serde(default)]
    pub run_count: u64,
}

/// Typed RPC requests sent via `CallDo` to `Scheduler/main`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SchedulerQuery {
    List,
    Upsert(ScheduleDef),
    Delete { id: String },
    TriggerNow { id: String },
}

/// Typed RPC replies returned by `Scheduler/main`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum SchedulerReply {
    Ok,
    Schedules(Vec<ScheduleDef>),
    Triggered { session_id: String },
    Err(String),
}

/// Hydrated per-turn dynamic context fetched from `Catalog/main` and snapshotted into CAS.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnContext {
    #[serde(default)]
    pub agent: Option<AgentDef>,
    #[serde(default)]
    pub skills: Vec<SkillDef>,
    #[serde(default)]
    pub memories: Vec<MemoryEntry>,
}

/// Typed RPC requests sent via `CallDo` to `Catalog/main` (backed by Mini-Neon Postgres).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CatalogQuery {
    ListAgents,
    UpsertAgent(AgentDef),
    DeleteAgent {
        name: String,
    },
    ListSkills,
    UpsertSkill(SkillDef),
    DeleteSkill {
        name: String,
    },
    ListMemories {
        #[serde(default)]
        scope: Option<String>,
    },
    UpsertMemory(MemoryEntry),
    DeleteMemory {
        scope: String,
        key: String,
    },
    ListPages,
    GetPage {
        slug: String,
    },
    UpsertPage(PageEntry),
    DeletePage {
        slug: String,
    },
    SetPageVisibility {
        slug: String,
        is_public: bool,
    },
    HydrateTurn {
        #[serde(default)]
        agent_name: Option<String>,
    },
}

/// Typed RPC replies returned by `Catalog/main`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CatalogReply {
    Ok,
    Agents(Vec<AgentDef>),
    Skills(Vec<SkillDef>),
    Memories(Vec<MemoryEntry>),
    Pages(Vec<PageEntry>),
    Page(Option<PageEntry>),
    TurnContext(TurnContext),
    Err(String),
}

/// Payload stored in CAS by `Session` DO and read by `djinn-runner` via `INPUT_CAS`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TurnInput {
    pub run_id: String,
    pub session_id: String,
    pub worker_name: String,
    pub prompt: String,
    pub harness: String,
    #[serde(default)]
    pub claude_session_id: Option<String>,
    #[serde(default)]
    pub session_cas: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub system_prompt: Option<String>,
    #[serde(default)]
    pub skills: Vec<SkillDef>,
    #[serde(default)]
    pub memories: Vec<MemoryEntry>,
    #[serde(default)]
    pub attachments: Vec<AttachmentBlob>,
}

/// Immutable CBOR archive of harness session files stored in S3 CAS.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionArchive {
    /// Relative paths under the harness session root (e.g. `<slug>/<id>.jsonl`) -> file bytes.
    pub files: BTreeMap<String, Vec<u8>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionStatus {
    Idle,
    Running,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TurnRole {
    User,
    Assistant,
    Progress,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Turn {
    pub role: TurnRole,
    pub author: String,
    pub text: String,
    pub at_ms: u64,
    #[serde(default)]
    pub run_id: Option<String>,
    #[serde(default)]
    pub cost_micro_usd: Option<u64>,
    #[serde(default)]
    pub num_turns: Option<u32>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedMessage {
    pub user: String,
    pub text: String,
    pub at_ms: u64,
    #[serde(default)]
    pub message_ts: Option<String>,
    #[serde(default)]
    pub attachments: Vec<SlackAttachmentRef>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: String,
    pub channel: String,
    pub thread_ts: String,
    pub status: SessionStatus,
    pub turn_count: usize,
    pub queued_count: usize,
    pub last_preview: String,
    pub updated_at_ms: u64,
    #[serde(default)]
    pub total_cost_micro_usd: u64,
    #[serde(default)]
    pub agent_name: Option<String>,
    #[serde(default)]
    pub parent_session_id: Option<String>,
    #[serde(default)]
    pub children: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingQuestion {
    pub question: String,
    pub options: Vec<String>,
    pub asked_at_ms: u64,
}

/// Full read-only snapshot returned by `SessionQuery::Snapshot` for the HTML/JSON UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub id: String,
    pub channel: String,
    pub thread_ts: String,
    pub reply_to_slack: bool,
    pub status: SessionStatus,
    pub active_run_id: Option<String>,
    pub claude_session_id: Option<String>,
    pub session_cas: Option<String>,
    pub queued: Vec<QueuedMessage>,
    pub turns: Vec<Turn>,
    pub updated_at_ms: u64,
    #[serde(default)]
    pub total_cost_micro_usd: u64,
    #[serde(default)]
    pub agent_name: Option<String>,
    #[serde(default)]
    pub parent_session_id: Option<String>,
    #[serde(default)]
    pub children: Vec<String>,
    #[serde(default)]
    pub pending_question: Option<PendingQuestion>,
}
