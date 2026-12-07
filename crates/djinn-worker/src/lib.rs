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
