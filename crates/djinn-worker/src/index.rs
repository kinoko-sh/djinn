//! `Index` Durable Object (`Index/main`) — registry of active & recent sessions for the UI.

use std::collections::BTreeMap;

use alakir_sdk::{
    Ctx, ElmActor, ElmCmd, HttpReply, HttpRequest, HttpResponse, Msg, Reply, ViewCtx, actor,
};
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

#[derive(Msg)]
pub enum IndexActorMsg {
    #[cast]
    Cast(IndexMsg),
    #[call]
    Call(IndexQuery, Reply<Vec<SessionSummary>>),
    #[http_fallback]
    Http(HttpReply),
}

pub struct IndexActor;

#[actor]
impl ElmActor for IndexActor {
    type State = IndexState;
    type Msg = IndexActorMsg;

    fn update(
        mut state: Self::State,
        msg: Self::Msg,
        _ctx: &mut Ctx,
    ) -> (Self::State, ElmCmd<Self::Msg>) {
        match msg {
            IndexActorMsg::Cast(IndexMsg::Upsert(summary)) => {
                state.sessions.insert(summary.id.clone(), summary);
                (state, ElmCmd::none())
            }
            IndexActorMsg::Cast(IndexMsg::Delete { id }) => {
                state.sessions.remove(&id);
                (state, ElmCmd::none())
            }
            IndexActorMsg::Call(IndexQuery::List, reply) => {
                let list = state.sorted_list();
                (state, reply.send(&list))
            }
            IndexActorMsg::Http(reply) => {
                let list = state.sorted_list();
                (state, reply.json(200, &list))
            }
        }
    }

    fn view(state: &Self::State, _req: HttpRequest, _ctx: &mut ViewCtx) -> Option<HttpResponse> {
        Some(HttpResponse::json(200, &state.sorted_list()))
    }
}
