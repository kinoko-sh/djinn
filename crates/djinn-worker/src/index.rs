//! `Index` Durable Object (`Index/main`) — registry of active & recent sessions for the UI.

use std::collections::BTreeMap;

use alakir_sdk::{Actor, Cmd, Ctx, HttpRequest, HttpResponse, Msg, ViewCtx};
use djinn_proto::{IndexMsg, IndexQuery, SessionSummary};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct IndexState {
    pub sessions: BTreeMap<String, SessionSummary>,
}

impl IndexState {
    pub fn sorted_list(&self) -> Vec<SessionSummary> {
        let mut list: Vec<SessionSummary> = self.sessions.values().cloned().collect();
        list.sort_by(|a, b| {
            b.updated_at_ms
                .cmp(&a.updated_at_ms)
                .then_with(|| a.id.cmp(&b.id))
        });
        list
    }
}

pub struct IndexActor;

impl Actor for IndexActor {
    type State = IndexState;

    fn update(mut state: Self::State, msg: Msg, ctx: &mut Ctx) -> (Self::State, Vec<Cmd>) {
        match msg {
            Msg::Cast { payload, .. } | Msg::Actor { payload, .. } => {
                match serde_json::from_slice::<IndexMsg>(&payload) {
                    Ok(IndexMsg::Upsert(summary)) => {
                        state.sessions.insert(summary.id.clone(), summary);
                    }
                    Ok(IndexMsg::Delete { id }) => {
                        state.sessions.remove(&id);
                    }
                    Err(e) => ctx.warn(format!("index ignoring invalid cast: {e}")),
                }
                (state, Vec::new())
            }
            Msg::Call {
                call_id, payload, ..
            } => {
                let query =
                    serde_json::from_slice::<IndexQuery>(&payload).unwrap_or(IndexQuery::List);
                let bytes = match query {
                    IndexQuery::List => {
                        serde_json::to_vec(&state.sorted_list()).unwrap_or_default()
                    }
                };
                (state, vec![Cmd::reply_call(call_id, bytes)])
            }
            Msg::Http(req) => (
                state.clone(),
                vec![Cmd::reply_http(
                    req.id,
                    HttpResponse::json(200, &state.sorted_list()),
                )],
            ),
            _ => (state, Vec::new()),
        }
    }

    fn view(state: &Self::State, _req: HttpRequest, _ctx: &mut ViewCtx) -> Option<HttpResponse> {
        Some(HttpResponse::json(200, &state.sorted_list()))
    }
}
