//! Shared wire protocol between `djinn-worker` (Elm-Wasm DOs) and `djinn-runner` (Nix Job).

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

pub const WORKER_NAME_DEFAULT: &str = "djinn";
pub const SESSION_CLASS: &str = "Session";
pub const INDEX_CLASS: &str = "Index";
pub const INDEX_ID: &str = "main";
pub const RUNNER_JOB_NAME: &str = "djinn-runner";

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
}

/// Request sent via `CallDo` to `Index/main`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum IndexQuery {
    List,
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
}
