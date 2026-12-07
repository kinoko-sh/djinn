//! Djinn Wasm bundle exporting `EdgeWorker` (default), `Session`, `Index`, `Catalog`, and `Scheduler` DOs.

pub mod catalog;
pub mod edge;
pub mod index;
pub mod scheduler;
pub mod session;
pub mod slack;
pub mod ui;

use alakir_sdk::export_worker;

export_worker! {
    default: crate::edge::EdgeWorker,
    classes: {
        "Session" => crate::session::SessionActor,
        "Index" => crate::index::IndexActor,
        "Catalog" => crate::catalog::CatalogActor,
        "Scheduler" => crate::scheduler::SchedulerActor,
    }
}
