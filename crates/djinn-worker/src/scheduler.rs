//! `Scheduler` Durable Object (`Scheduler/main`) — recurring prompts driven by native Alakir DO alarms.
//!
//! Supports both fixed intervals (`interval_secs >= 60`) and 5-field wall-clock cron expressions
//! (`min hour dom month dow`, e.g. `"0 9 * * 1-5"`) with timezone + EU/US DST awareness.

use std::collections::BTreeMap;

use alakir_sdk::{
    Ctx, ElmActor, ElmCmd, HttpReply, HttpRequest, HttpResponse, Msg, Reply, ViewCtx, actor,
};
use djinn_proto::{ScheduleDef, SchedulerQuery, SchedulerReply, SessionMsg};
use serde::{Deserialize, Serialize};

use crate::Session;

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

#[derive(Msg)]
pub enum SchedulerMsg {
    #[call]
    Call(SchedulerQuery, Reply<SchedulerReply>),
    #[alarm]
    Alarm { tag: String, fired_at_ms: u64 },
    #[http_fallback]
    Http(HttpReply),
}

pub struct SchedulerActor;

#[actor]
impl ElmActor for SchedulerActor {
    type State = SchedulerState;
    type Msg = SchedulerMsg;

    fn update(
        mut state: Self::State,
        msg: Self::Msg,
        ctx: &mut Ctx,
    ) -> (Self::State, ElmCmd<Self::Msg>) {
        match msg {
            SchedulerMsg::Call(SchedulerQuery::List, reply) => {
                let list = state.sorted_list();
                (state, reply.send(&SchedulerReply::Schedules(list)))
            }
            SchedulerMsg::Call(SchedulerQuery::Upsert(mut sched), reply) => {
                sched.id = sanitize_id(&sched.id);
                sched.prompt = sched.prompt.trim().to_string();
                sched.channel = sched.channel.trim().to_string();
                sched.timezone = sched.timezone.trim().to_string();
                sched.cron = sched
                    .cron
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                sched.agent_name = sched
                    .agent_name
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                if sched.id.is_empty() || sched.prompt.is_empty() {
                    return (
                        state,
                        reply.send(&SchedulerReply::Err(
                            "schedule id and prompt are required".into(),
                        )),
                    );
                }
                if sched.cron.is_none() {
                    sched.interval_secs = sched.interval_secs.max(MIN_INTERVAL_SECS);
                }
                let now = ctx.now_ms();
                if let Some(existing) = state.schedules.get(&sched.id) {
                    sched.last_run_ms = existing.last_run_ms;
                    sched.last_session_id = existing.last_session_id.clone();
                    sched.run_count = existing.run_count;
                }
                let next_ms = match compute_next_run_ms(&sched, now) {
                    Ok(ms) => ms,
                    Err(e) => return (state, reply.send(&SchedulerReply::Err(e))),
                };
                let tag = alarm_tag(&sched.id);
                let alarm_cmd = if sched.enabled {
                    sched.next_run_ms = next_ms;
                    ElmCmd::set_alarm(next_ms, tag)
                } else {
                    sched.next_run_ms = 0;
                    ElmCmd::cancel_alarm(tag)
                };
                state.schedules.insert(sched.id.clone(), sched);
                (state, alarm_cmd.and(reply.send(&SchedulerReply::Ok)))
            }
            SchedulerMsg::Call(SchedulerQuery::Delete { id }, reply) => {
                state.schedules.remove(&id);
                (
                    state,
                    ElmCmd::cancel_alarm(alarm_tag(&id)).and(reply.send(&SchedulerReply::Ok)),
                )
            }
            SchedulerMsg::Call(SchedulerQuery::TriggerNow { id }, reply) => {
                let now = ctx.now_ms();
                match fire_schedule(&mut state, &id, now, false, ctx) {
                    Some((session_id, cmd)) => (
                        state,
                        cmd.and(reply.send(&SchedulerReply::Triggered { session_id })),
                    ),
                    None => (
                        state,
                        reply.send(&SchedulerReply::Err(format!("schedule '{id}' not found"))),
                    ),
                }
            }
            SchedulerMsg::Alarm { tag, fired_at_ms } => {
                let Some(id) = tag.strip_prefix("sched:") else {
                    return (state, ElmCmd::none());
                };
                let now = fired_at_ms.max(ctx.now_ms());
                if !state.schedules.get(id).is_some_and(|s| s.enabled) {
                    return (state, ElmCmd::none());
                }
                let cmd = fire_schedule(&mut state, id, now, true, ctx)
                    .map(|(_, c)| c)
                    .unwrap_or_else(ElmCmd::none);
                (state, cmd)
            }
            SchedulerMsg::Http(reply) => {
                let list = state.sorted_list();
                (state, reply.json(200, &list))
            }
        }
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
) -> Option<(String, ElmCmd<SchedulerMsg>)> {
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
        attachments: Vec::new(),
    };
    let mut cmds = ctx.do_cast::<Session, _>(session_id.clone(), &msg);

    sched.last_run_ms = Some(now_ms);
    sched.last_session_id = Some(session_id.clone());
    sched.run_count = sched.run_count.saturating_add(1);
    if rearm && sched.enabled {
        match compute_next_run_ms(sched, now_ms) {
            Ok(next_ms) => {
                sched.next_run_ms = next_ms;
                cmds.push(ElmCmd::set_alarm(next_ms, alarm_tag(id)));
            }
            Err(_) => {
                sched.enabled = false;
                sched.next_run_ms = 0;
            }
        }
    }
    Some((session_id, cmds))
}

fn compute_next_run_ms(sched: &ScheduleDef, after_ms: u64) -> Result<u64, String> {
    if let Some(expr) = sched.cron.as_deref() {
        next_cron_fire_ms(expr, &sched.timezone, sched.tz_offset_mins, after_ms)
    } else {
        let secs = sched.interval_secs.max(MIN_INTERVAL_SECS);
        Ok(after_ms.saturating_add(secs.saturating_mul(1_000)))
    }
}

// ─── Pure-Rust 5-Field Cron + Timezone / DST Evaluator ─────────────────────────

struct CronSpec {
    mins: u64,   // bits 0..59
    hours: u32,  // bits 0..23
    doms: u32,   // bits 1..31
    months: u16, // bits 1..12
    dows: u8,    // bits 0..6 (0 = Sun)
    dom_any: bool,
    dow_any: bool,
}

fn parse_cron(expr: &str) -> Result<CronSpec, String> {
    let parts: Vec<&str> = expr.split_whitespace().collect();
    if parts.len() != 5 {
        return Err("cron must have 5 fields: min hour dom month dow".into());
    }
    let mins = parse_field(parts[0], 0, 59, false)?;
    let hours = parse_field(parts[1], 0, 23, false)? as u32;
    let doms = parse_field(parts[2], 1, 31, false)? as u32;
    let months = parse_field(parts[3], 1, 12, false)? as u16;
    let dows = parse_field(parts[4], 0, 7, true)? as u8;
    Ok(CronSpec {
        mins,
        hours,
        doms,
        months,
        dows,
        dom_any: parts[2] == "*",
        dow_any: parts[4] == "*",
    })
}

fn parse_field(field: &str, min: u32, max: u32, wrap_sunday: bool) -> Result<u64, String> {
    let mut mask = 0u64;
    for part in field.split(',') {
        let (range_part, step) = match part.split_once('/') {
            Some((lhs, s)) => {
                let st: u32 = s.parse().map_err(|_| format!("invalid cron step '{s}'"))?;
                if st == 0 {
                    return Err("cron step must be >= 1".into());
                }
                (lhs, st)
            }
            None => (part, 1),
        };
        let (start, end) = if range_part == "*" {
            (min, max)
        } else if let Some((a, b)) = range_part.split_once('-') {
            let s: u32 = a.parse().map_err(|_| format!("invalid cron value '{a}'"))?;
            let e: u32 = b.parse().map_err(|_| format!("invalid cron value '{b}'"))?;
            (s, e)
        } else {
            let v: u32 = range_part
                .parse()
                .map_err(|_| format!("invalid cron value '{range_part}'"))?;
            (v, if part.contains('/') { max } else { v })
        };
        if start < min || end > max || start > end {
            return Err(format!("cron field '{part}' out of range {min}..={max}"));
        }
        let mut v = start;
        while v <= end {
            let bit = if wrap_sunday && v == 7 { 0 } else { v };
            mask |= 1u64 << bit;
            v = v.saturating_add(step);
        }
    }
    if mask == 0 {
        return Err(format!("empty cron field '{field}'"));
    }
    Ok(mask)
}

/// Compute the next UTC epoch millisecond strictly after `after_ms` matching `cron` in `tz`.
pub fn next_cron_fire_ms(
    expr: &str,
    tz: &str,
    fallback_offset_mins: i32,
    after_ms: u64,
) -> Result<u64, String> {
    let spec = parse_cron(expr)?;
    // Start at the next whole minute strictly after `after_ms`.
    let mut utc_min = (after_ms / 60_000) + 1;
    // Search up to 4 years of minutes (handles Feb 29).
    let max_utc_min = utc_min + 4 * 366 * 1_440;

    while utc_min <= max_utc_min {
        let offset_mins = tz_offset_minutes(tz, fallback_offset_mins, utc_min as i64 * 60);
        let local_min = (utc_min as i64) + (offset_mins as i64);
        let days = local_min.div_euclid(1_440);
        let min_of_day = local_min.rem_euclid(1_440) as u32;
        let hour = min_of_day / 60;
        let minute = min_of_day % 60;
        let (_year, month, day) = civil_from_days(days);
        let dow = (days + 4).rem_euclid(7) as u32; // 1970-01-01 was Thursday (4)

        if (spec.months & (1u16 << month)) == 0 {
            // Skip to the start of the next local day.
            utc_min += (1_440 - min_of_day) as u64;
            continue;
        }
        let dom_match = (spec.doms & (1u32 << day)) != 0;
        let dow_match = (spec.dows & (1u8 << dow)) != 0;
        let day_ok = if spec.dom_any && spec.dow_any {
            true
        } else if spec.dom_any {
            dow_match
        } else if spec.dow_any {
            dom_match
        } else {
            dom_match || dow_match
        };
        if !day_ok {
            utc_min += (1_440 - min_of_day) as u64;
            continue;
        }
        if (spec.hours & (1u32 << hour)) == 0 {
            utc_min += (60 - minute) as u64;
            continue;
        }
        if (spec.mins & (1u64 << minute)) != 0 {
            return Ok(utc_min * 60_000);
        }
        utc_min += 1;
    }
    Err(format!("cron '{expr}' has no matching time within 4 years"))
}

/// Howard Hinnant's civil-from-days algorithm (days since 1970-01-01 -> (year, month 1..12, day 1..31)).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + i64::from(m <= 2);
    (y, m as u32, d as u32)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - i64::from(m <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = (y - era * 400) as u64;
    let m = m as u64;
    let d = d as u64;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + (doe as i64) - 719_468
}

/// Last Sunday of `month` (1..=12) in `year` as days since 1970-01-01.
fn last_sunday_days(year: i64, month: u32) -> i64 {
    let next_m_first = if month == 12 {
        days_from_civil(year + 1, 1, 1)
    } else {
        days_from_civil(year, month + 1, 1)
    };
    let last_day = next_m_first - 1;
    let dow = (last_day + 4).rem_euclid(7);
    last_day - dow
}

/// Nth Sunday (1-indexed) of `month` in `year` as days since 1970-01-01.
fn nth_sunday_days(year: i64, month: u32, n: i64) -> i64 {
    let first = days_from_civil(year, month, 1);
    let dow = (first + 4).rem_euclid(7);
    let offset = (7 - dow) % 7;
    first + offset + (n - 1) * 7
}

fn is_eu_dst(utc_secs: i64) -> bool {
    let (year, _, _) = civil_from_days(utc_secs.div_euclid(86_400));
    let start = last_sunday_days(year, 3) * 86_400 + 3_600; // 01:00 UTC
    let end = last_sunday_days(year, 10) * 86_400 + 3_600; // 01:00 UTC
    utc_secs >= start && utc_secs < end
}

fn is_us_dst(utc_secs: i64, std_offset_mins: i32) -> bool {
    let (year, _, _) = civil_from_days(utc_secs.div_euclid(86_400));
    // Starts 02:00 local standard time on 2nd Sunday of March; ends 02:00 local DST on 1st Sunday of Nov.
    let start = nth_sunday_days(year, 3, 2) * 86_400 + (2 * 60 - std_offset_mins) as i64 * 60;
    let end = nth_sunday_days(year, 11, 1) * 86_400 + (2 * 60 - (std_offset_mins + 60)) as i64 * 60;
    utc_secs >= start && utc_secs < end
}

/// Return UTC offset in minutes for common IANA timezones (with EU/US DST), falling back to `fallback_offset_mins`.
fn tz_offset_minutes(tz: &str, fallback_offset_mins: i32, utc_secs: i64) -> i32 {
    match tz {
        "" => fallback_offset_mins,
        "UTC" | "Etc/UTC" => 0,
        "Europe/London" => {
            if is_eu_dst(utc_secs) {
                60
            } else {
                0
            }
        }
        "Europe/Madrid" | "Europe/Paris" | "Europe/Berlin" | "Europe/Amsterdam"
        | "Europe/Zurich" => {
            if is_eu_dst(utc_secs) {
                120
            } else {
                60
            }
        }
        "America/New_York" => {
            if is_us_dst(utc_secs, -300) {
                -240
            } else {
                -300
            }
        }
        "America/Chicago" => {
            if is_us_dst(utc_secs, -360) {
                -300
            } else {
                -360
            }
        }
        "America/Los_Angeles" => {
            if is_us_dst(utc_secs, -480) {
                -420
            } else {
                -480
            }
        }
        "Asia/Tokyo" => 540,
        _ => fallback_offset_mins,
    }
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

#[cfg(test)]
mod tests {
    use alakir_sdk::{Cmd, ObjectKey, TestHarness};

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

    #[test]
    fn wall_clock_cron_madrid_winter_summer_and_weekdays() {
        // 2026-01-15 07:30 UTC -> Madrid winter (CET = UTC+1) is 08:30 -> 09:00 Madrid = 08:00 UTC.
        let jan_utc = (days_from_civil(2026, 1, 15) * 86_400 + 7 * 3600 + 30 * 60) as u64 * 1000;
        let next = next_cron_fire_ms("0 9 * * *", "Europe/Madrid", 0, jan_utc).unwrap();
        let want = (days_from_civil(2026, 1, 15) * 86_400 + 8 * 3600) as u64 * 1000;
        assert_eq!(next, want);

        // 2026-07-15 06:30 UTC -> Madrid summer (CEST = UTC+2) is 08:30 -> 09:00 Madrid = 07:00 UTC.
        let jul_utc = (days_from_civil(2026, 7, 15) * 86_400 + 6 * 3600 + 30 * 60) as u64 * 1000;
        let next = next_cron_fire_ms("0 9 * * *", "Europe/Madrid", 0, jul_utc).unwrap();
        let want = (days_from_civil(2026, 7, 15) * 86_400 + 7 * 3600) as u64 * 1000;
        assert_eq!(next, want);

        // 2026-12-05 is Saturday -> `30 8 * * 1-5` skips to Monday 2026-12-07 08:30 UTC.
        let sat_utc = (days_from_civil(2026, 12, 5) * 86_400 + 10 * 3600) as u64 * 1000;
        let next = next_cron_fire_ms("30 8 * * 1-5", "UTC", 0, sat_utc).unwrap();
        let want = (days_from_civil(2026, 12, 7) * 86_400 + 8 * 3600 + 30 * 60) as u64 * 1000;
        assert_eq!(next, want);

        // Invalid cron rejected cleanly.
        assert!(next_cron_fire_ms("bad cron", "UTC", 0, sat_utc).is_err());
    }
}
