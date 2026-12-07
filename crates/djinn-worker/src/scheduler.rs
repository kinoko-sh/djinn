//! `Scheduler` Durable Object (`Scheduler/main`) — recurring prompts driven by native Alakir DO alarms.
//!
//! Each enabled schedule maintains a single tagged alarm (`sched:<id>`). When the alarm fires,
//! `Scheduler` dispatches a fresh `SessionMsg::UserMessage` to `Session/sched:<id>:<epoch>` and
//! arms the next alarm.

use std::collections::BTreeMap;

use alakir_sdk::{Actor, Cmd, Ctx, HttpRequest, HttpResponse, Msg, ObjectKey, ViewCtx};
use djinn_proto::{
    SESSION_CLASS, ScheduleDef, SchedulerQuery, SchedulerReply, SessionMsg, WORKER_NAME_DEFAULT,
};
use serde::{Deserialize, Serialize};

const MIN_INTERVAL_SECS: u64 = 60;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SchedulerState {
    pub schedules: BTreeMap<String, ScheduleDef>,
}

impl SchedulerState {
    pub fn sorted_list(&self) -> Vec<ScheduleDef> {
        let mut list: Vec<ScheduleDef> = self.schedules.values().cloned().collect();
        list.sort_by(|a, b| a.id.cmp(&b.id));
        list
    }
}

pub struct SchedulerActor;

impl Actor for SchedulerActor {
    type State = SchedulerState;

    fn update(mut state: Self::State, msg: Msg, ctx: &mut Ctx) -> (Self::State, Vec<Cmd>) {
        let mut cmds = Vec::new();
        match msg {
            Msg::Call {
                call_id, payload, ..
            } => match serde_json::from_slice::<SchedulerQuery>(&payload) {
                Ok(SchedulerQuery::List) => {
                    reply(
                        &mut cmds,
                        call_id,
                        &SchedulerReply::Schedules(state.sorted_list()),
                    );
                }
                Ok(SchedulerQuery::Upsert(mut sched)) => {
                    sched.id = sanitize_id(&sched.id);
                    sched.prompt = sched.prompt.trim().to_string();
                    sched.channel = sched.channel.trim().to_string();
                    sched.agent_name = sched
                        .agent_name
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty());
                    if sched.id.is_empty() || sched.prompt.is_empty() {
                        reply(
                            &mut cmds,
                            call_id,
                            &SchedulerReply::Err("schedule id and prompt are required".into()),
                        );
                        return (state, cmds);
                    }
                    sched.interval_secs = sched.interval_secs.max(MIN_INTERVAL_SECS);
                    let now = ctx.now_ms();
                    if let Some(existing) = state.schedules.get(&sched.id) {
                        sched.last_run_ms = existing.last_run_ms;
                        sched.last_session_id = existing.last_session_id.clone();
                        sched.run_count = existing.run_count;
                    }
                    let tag = alarm_tag(&sched.id);
                    if sched.enabled {
                        let next_ms = now.saturating_add(sched.interval_secs.saturating_mul(1_000));
                        sched.next_run_ms = next_ms;
                        cmds.push(Cmd::set_alarm(next_ms, tag));
                    } else {
                        sched.next_run_ms = 0;
                        cmds.push(Cmd::cancel_alarm(tag));
                    }
                    state.schedules.insert(sched.id.clone(), sched);
                    reply(&mut cmds, call_id, &SchedulerReply::Ok);
                }
                Ok(SchedulerQuery::Delete { id }) => {
                    state.schedules.remove(&id);
                    cmds.push(Cmd::cancel_alarm(alarm_tag(&id)));
                    reply(&mut cmds, call_id, &SchedulerReply::Ok);
                }
                Ok(SchedulerQuery::TriggerNow { id }) => {
                    let now = ctx.now_ms();
                    if let Some(session_id) =
                        fire_schedule(&mut state, &id, now, false, ctx, &mut cmds)
                    {
                        reply(
                            &mut cmds,
                            call_id,
                            &SchedulerReply::Triggered { session_id },
                        );
                    } else {
                        reply(
                            &mut cmds,
                            call_id,
                            &SchedulerReply::Err(format!("schedule '{id}' not found")),
                        );
                    }
                }
                Err(e) => {
                    reply(
                        &mut cmds,
                        call_id,
                        &SchedulerReply::Err(format!("invalid scheduler query: {e}")),
                    );
                }
            },
            Msg::Alarm { tag, fired_at_ms } => {
                if let Some(id) = tag.strip_prefix("sched:") {
                    let now = fired_at_ms.max(ctx.now_ms());
                    let enabled = state.schedules.get(id).is_some_and(|s| s.enabled);
                    if enabled {
                        fire_schedule(&mut state, id, now, true, ctx, &mut cmds);
                    }
                }
            }
            Msg::Http(req) => {
                cmds.push(Cmd::reply_http(
                    req.id,
                    HttpResponse::json(200, &state.sorted_list()),
                ));
            }
            _ => {}
        }
        (state, cmds)
    }

    fn view(state: &Self::State, _req: HttpRequest, _ctx: &mut ViewCtx) -> Option<HttpResponse> {
        Some(HttpResponse::json(200, &state.sorted_list()))
    }
}

fn fire_schedule(
    state: &mut SchedulerState,
    id: &str,
    now_ms: u64,
    rearm: bool,
    ctx: &Ctx,
    cmds: &mut Vec<Cmd>,
) -> Option<String> {
    let sched = state.schedules.get_mut(id)?;
    let epoch_secs = now_ms / 1_000;
    let session_id = format!("sched:{id}:{epoch_secs}");
    let reply_to_slack = !sched.channel.is_empty();
    let channel = if reply_to_slack {
        sched.channel.clone()
    } else {
        "schedule".to_string()
    };

    let msg = SessionMsg::UserMessage {
        event_id: format!("sched:{id}:{now_ms}"),
        channel,
        thread_ts: String::new(),
        user: format!("schedule:{id}"),
        text: sched.prompt.clone(),
        reply_to_slack,
        only_if_active: false,
        agent_name: sched.agent_name.clone(),
        parent_session_id: None,
        inline_soul_md: None,
        message_ts: None,
    };
    let target = ObjectKey::new(worker_name(ctx), SESSION_CLASS, session_id.clone());
    let payload = serde_json::to_vec(&msg).unwrap_or_default();
    cmds.push(Cmd::cast_do(target, payload));

    sched.last_run_ms = Some(now_ms);
    sched.last_session_id = Some(session_id.clone());
    sched.run_count = sched.run_count.saturating_add(1);
    if rearm && sched.enabled {
        let next_ms = now_ms.saturating_add(sched.interval_secs.saturating_mul(1_000));
        sched.next_run_ms = next_ms;
        cmds.push(Cmd::set_alarm(next_ms, alarm_tag(id)));
    }
    Some(session_id)
}

fn alarm_tag(id: &str) -> String {
    format!("sched:{id}")
}

fn sanitize_id(raw: &str) -> String {
    let cleaned: String = raw
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    cleaned.trim_matches('-').to_string()
}

fn worker_name(ctx: &Ctx) -> String {
    ctx.self_key()
        .map(|k| k.worker.clone())
        .or_else(|| ctx.env("DJINN_WORKER_NAME").map(String::from))
        .unwrap_or_else(|| WORKER_NAME_DEFAULT.to_string())
}

fn reply(cmds: &mut Vec<Cmd>, call_id: u64, val: &SchedulerReply) {
    let bytes = serde_json::to_vec(val).unwrap_or_default();
    cmds.push(Cmd::reply_call(call_id, bytes));
}

#[cfg(test)]
mod tests {
    use alakir_sdk::TestHarness;

    use super::*;

    fn call(id: u64, q: &SchedulerQuery) -> Msg {
        Msg::Call {
            from: None,
            call_id: id,
            payload: serde_json::to_vec(q).unwrap(),
        }
    }

    #[test]
    fn upsert_alarm_fire_rearm_and_delete() {
        let mut h = TestHarness::<SchedulerActor>::new();
        h.now_ms = 1_700_000_000_000;
        h.self_key = Some(ObjectKey::new("djinn", "Scheduler", "main"));

        let cmds = h.send(call(
            1,
            &SchedulerQuery::Upsert(ScheduleDef {
                id: "Morning Check".into(),
                prompt: "Summarize open PRs".into(),
                agent_name: Some("researcher".into()),
                channel: "C42".into(),
                interval_secs: 3600,
                enabled: true,
                ..Default::default()
            }),
        ));
        assert!(cmds.iter().any(|c| matches!(
            c,
            Cmd::SetAlarm { tag, .. } if tag == "sched:morning-check"
        )));
        assert_eq!(h.state.schedules.len(), 1);

        // Alarm fires -> dispatches SessionMsg to Session DO and rearms next alarm.
        let fire_at = h.now_ms + 3_600_000;
        let cmds = h.send(Msg::Alarm {
            tag: "sched:morning-check".into(),
            fired_at_ms: fire_at,
        });
        assert!(cmds.iter().any(|c| matches!(
            c,
            Cmd::CastDo { target, .. } if target.class == "Session" && target.id.starts_with("sched:morning-check:")
        )));
        assert!(cmds.iter().any(|c| matches!(
            c,
            Cmd::SetAlarm { fire_at_ms, tag } if tag == "sched:morning-check" && *fire_at_ms == fire_at + 3_600_000
        )));
        assert_eq!(h.state.schedules["morning-check"].run_count, 1);

        // Delete cancels alarm.
        let cmds = h.send(call(
            2,
            &SchedulerQuery::Delete {
                id: "morning-check".into(),
            },
        ));
        assert!(cmds.iter().any(|c| matches!(
            c,
            Cmd::CancelAlarm { tag } if tag == "sched:morning-check"
        )));
        assert!(h.state.schedules.is_empty());
    }
}
