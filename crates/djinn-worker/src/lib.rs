//! Djinn Wasm bundle exporting `EdgeWorker` (default), `Session` DO, `Index` DO, and `Catalog` DO.

pub mod catalog;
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
        "Catalog" => crate::catalog::CatalogActor,
    }
}
