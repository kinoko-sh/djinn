//! Djinn Wasm bundle exporting `EdgeWorker` (default), `Session`, `Index`, `Catalog`, and `Scheduler` DOs.

pub mod catalog;
pub mod edge;
pub mod index;
pub mod scheduler;
pub mod session;
pub mod slack;
pub mod ui;

use alakir_sdk::{do_ref, export_worker};
use djinn_proto::{
    CatalogQuery, CatalogReply, IndexMsg, IndexQuery, SchedulerQuery, SchedulerReply, SessionMsg,
    SessionQuery, SessionSnapshot, SessionSummary,
};

do_ref!(pub Session, call = SessionQuery => SessionSnapshot, cast = SessionMsg);
do_ref!(pub Index, call = IndexQuery => Vec<SessionSummary>, cast = IndexMsg);
do_ref!(pub Catalog, call = CatalogQuery => CatalogReply);
do_ref!(pub Scheduler, call = SchedulerQuery => SchedulerReply);

export_worker! {
    default: crate::edge::EdgeWorker,
    classes: {
        "Session" => crate::session::SessionActor,
        "Index" => crate::index::IndexActor,
        "Catalog" => crate::catalog::CatalogActor,
        "Scheduler" => crate::scheduler::SchedulerActor,
    },
    needs: {
        databases: ["main"],
        jobs: ["runner"],
        secrets: ["SLACK_SIGNING_SECRET", "SLACK_BOT_TOKEN", "ALAKIR_API_TOKEN"],
        dos: ["Session", "Index", "Catalog", "Scheduler"],
        cas: ["read", "write"],
        egress: ["slack.com", "files.slack.com"],
    }
}

#[cfg(test)]
mod upgrade_tests {
    use alakir_sdk::{
        Cmd, Msg, StepContext, StepInput, StepOutput, decode_cbor, dispatch_step, encode_cbor,
    };
    use djinn_proto::{
        CatalogQuery, IndexQuery, SchedulerQuery, SchedulerReply, SessionQuery, SessionSnapshot,
        SessionSummary,
    };

    /// Verify pre-Elm raw CBOR state blobs from `main` (without `__alakir_elm_v1` wrapper and
    /// with legacy `CatalogState.next_id` / `call_id` fields) decode cleanly without trapping.
    #[test]
    fn legacy_raw_cbor_states_upgrade_cleanly_to_elm_actors() {
        // 1. Legacy Index/main raw CBOR state.
        let legacy_index = serde_json::json!({
            "sessions": {
                "C1:1.0": {
                    "id": "C1:1.0",
                    "channel": "C1",
                    "thread_ts": "1.0",
                    "status": "idle",
                    "turn_count": 2,
                    "queued_count": 0,
                    "last_preview": "hello",
                    "updated_at_ms": 100
                }
            }
        });
        let step_in = encode_cbor(&StepInput {
            class: "Index".into(),
            state: encode_cbor(&legacy_index).unwrap(),
            msg: Msg::Call {
                from: None,
                call_id: 1,
                payload: serde_json::to_vec(&IndexQuery::List).unwrap(),
            },
            ctx: StepContext {
                worker: "djinn".into(),
                ..Default::default()
            },
        })
        .unwrap();
        let out: StepOutput =
            decode_cbor(&dispatch_step::<crate::index::IndexActor>(&step_in)).unwrap();
        let list: Vec<SessionSummary> = out
            .cmds
            .iter()
            .find_map(|c| match c {
                Cmd::ReplyCall { payload, .. } => serde_json::from_slice(payload).ok(),
                _ => None,
            })
            .expect("expected Index List reply");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].id, "C1:1.0");

        // 2. Legacy Catalog/main raw CBOR state using old `next_id` + `call_id` field names.
        let legacy_catalog = serde_json::json!({
            "schema_ready": true,
            "init_in_flight": false,
            "init_remaining": 0,
            "init_waiters": [],
            "next_id": 5,
            "pending": {},
            "hydrates": {},
            "public_pages": ["demo"]
        });
        let step_in = encode_cbor(&StepInput {
            class: "Catalog".into(),
            state: encode_cbor(&legacy_catalog).unwrap(),
            msg: Msg::Call {
                from: None,
                call_id: 2,
                payload: serde_json::to_vec(&CatalogQuery::ListAgents).unwrap(),
            },
            ctx: StepContext {
                worker: "djinn".into(),
                ..Default::default()
            },
        })
        .unwrap();
        let out: StepOutput =
            decode_cbor(&dispatch_step::<crate::catalog::CatalogActor>(&step_in)).unwrap();
        assert!(
            out.cmds
                .iter()
                .any(|c| matches!(c, Cmd::QueryDb { db, .. } if db == "main")),
            "expected QueryDb on logical 'main' db after upgrading legacy CatalogState"
        );

        // 3. Legacy Scheduler/main raw CBOR state.
        let legacy_sched = serde_json::json!({
            "schedules": {
                "daily": {
                    "id": "daily",
                    "name": "Daily",
                    "cron": "0 9 * * *",
                    "prompt": "ping",
                    "enabled": true,
                    "created_at_ms": 1,
                    "updated_at_ms": 1
                }
            }
        });
        let step_in = encode_cbor(&StepInput {
            class: "Scheduler".into(),
            state: encode_cbor(&legacy_sched).unwrap(),
            msg: Msg::Call {
                from: None,
                call_id: 3,
                payload: serde_json::to_vec(&SchedulerQuery::List).unwrap(),
            },
            ctx: StepContext {
                worker: "djinn".into(),
                ..Default::default()
            },
        })
        .unwrap();
        let out: StepOutput =
            decode_cbor(&dispatch_step::<crate::scheduler::SchedulerActor>(&step_in)).unwrap();
        let reply: SchedulerReply = out
            .cmds
            .iter()
            .find_map(|c| match c {
                Cmd::ReplyCall { payload, .. } => serde_json::from_slice(payload).ok(),
                _ => None,
            })
            .expect("expected Scheduler List reply");
        assert!(matches!(reply, SchedulerReply::Schedules(list) if list.len() == 1));

        // 4. Legacy Session/* raw CBOR state with old `next_effect_id` & `pending_effects`.
        let legacy_session = serde_json::json!({
            "id": "C1:1.0",
            "channel": "C1",
            "thread_ts": "1.0",
            "reply_to_slack": true,
            "claude_session_id": "claude-123",
            "session_cas": null,
            "active": null,
            "queue": [],
            "turns": [],
            "seen_events": ["ev1"],
            "updated_at_ms": 20,
            "next_effect_id": 9,
            "pending_effects": {}
        });
        let step_in = encode_cbor(&StepInput {
            class: "Session".into(),
            state: encode_cbor(&legacy_session).unwrap(),
            msg: Msg::Call {
                from: None,
                call_id: 4,
                payload: serde_json::to_vec(&SessionQuery::Snapshot).unwrap(),
            },
            ctx: StepContext {
                worker: "djinn".into(),
                ..Default::default()
            },
        })
        .unwrap();
        let out: StepOutput =
            decode_cbor(&dispatch_step::<crate::session::SessionActor>(&step_in)).unwrap();
        let snap: SessionSnapshot = out
            .cmds
            .iter()
            .find_map(|c| match c {
                Cmd::ReplyCall { payload, .. } => serde_json::from_slice(payload).ok(),
                _ => None,
            })
            .expect("expected Session Snapshot reply");
        assert_eq!(snap.id, "C1:1.0");
        assert_eq!(snap.claude_session_id.as_deref(), Some("claude-123"));
    }
}
