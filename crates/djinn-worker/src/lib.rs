//! Djinn Wasm bundle exporting `EdgeWorker` (default), `Session` DO, and `Index` DO.

pub mod edge;
pub mod index;
pub mod session;
pub mod slack;
pub mod ui;

use alakir_sdk::export_worker;

export_worker! {
    default: crate::edge::EdgeWorker,
    classes: {
        "Session" => crate::session::SessionActor,
        "Index" => crate::index::IndexActor,
    }
}
