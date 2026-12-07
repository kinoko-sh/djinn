//! `djinn-runner` — ephemeral Alakir Job that hydrates a session from CAS via `ALAKIR_SOCK`,
//! runs the configured pluggable harness (e.g. `claude` with BYOSub OAuth), persists the
//! updated session back to CAS, and casts `SessionMsg::JobDone` back to `Session/<id>`.

mod harness;
mod mcp;
mod sock;

use std::process::ExitCode;

use djinn_proto::{SESSION_CLASS, SessionArchive, SessionMsg, TurnInput, WORKER_NAME_DEFAULT};

use crate::harness::select_harness;
use crate::sock::AlakirSock;

fn main() -> ExitCode {
    if std::env::args().any(|a| a == "--mcp") {
        return mcp::run_mcp_stdio();
    }

    let sock = match AlakirSock::from_env() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("djinn-runner: {e}");
            return ExitCode::FAILURE;
        }
    };

    let fallback_worker =
        std::env::var("WORKER_NAME").unwrap_or_else(|_| WORKER_NAME_DEFAULT.into());
    let fallback_session = std::env::var("SESSION_ID").unwrap_or_default();
    let fallback_run_id = std::env::var("RUN_ID").unwrap_or_default();

    match run_turn(&sock) {
        Ok((worker, session_id, msg)) => {
            if let Err(e) = send_job_done(&sock, &worker, &session_id, &msg) {
                eprintln!("djinn-runner: failed to cast JobDone: {e}");
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Err((target_opt, err_msg)) => {
            eprintln!("djinn-runner: turn error: {err_msg}");
            let (worker, session_id, run_id) =
                target_opt.unwrap_or((fallback_worker, fallback_session, fallback_run_id));
            if !session_id.is_empty() && !run_id.is_empty() {
                let msg = SessionMsg::JobDone {
                    run_id,
                    reply: String::new(),
                    claude_session_id: None,
                    session_cas: None,
                    error: Some(err_msg),
                    cost_micro_usd: None,
                    num_turns: None,
                    duration_ms: None,
                };
                if let Err(e) = send_job_done(&sock, &worker, &session_id, &msg) {
                    eprintln!("djinn-runner: failed to cast error JobDone: {e}");
                    return ExitCode::FAILURE;
                }
            }
            ExitCode::FAILURE
        }
    }
}

type TurnTarget = (String, String, String);

fn run_turn(
    sock: &AlakirSock,
) -> Result<(String, String, SessionMsg), (Option<TurnTarget>, String)> {
    let input_cas =
        std::env::var("INPUT_CAS").map_err(|_| (None, "INPUT_CAS env var not set".to_string()))?;
    let raw_input = sock
        .cas_get(&input_cas)
        .map_err(|e| (None, format!("fetch INPUT_CAS {input_cas}: {e}")))?;
    let mut input: TurnInput =
        serde_json::from_slice(&raw_input).map_err(|e| (None, format!("decode TurnInput: {e}")))?;

    let target = (
        input.worker_name.clone(),
        input.session_id.clone(),
        input.run_id.clone(),
    );

    if !input.attachments.is_empty() {
        let work_dir = std::env::var("DJINN_WORK_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir().join("djinn-work"));
        let att_dir = work_dir.join(".djinn-attachments");
        let _ = std::fs::create_dir_all(&att_dir);
        let mut saved = Vec::new();
        for (idx, att) in input.attachments.iter().enumerate() {
            match sock.cas_get(&att.cas_digest) {
                Ok(bytes) => {
                    let safe: String = att
                        .name
                        .chars()
                        .map(|c| {
                            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                                c
                            } else {
                                '_'
                            }
                        })
                        .collect();
                    let safe = safe.trim_matches('.');
                    let fname = if safe.is_empty() {
                        format!("attachment-{idx}")
                    } else {
                        format!("{idx}-{safe}")
                    };
                    let path = att_dir.join(&fname);
                    if std::fs::write(&path, &bytes).is_ok() {
                        saved.push(format!(
                            "- .djinn-attachments/{fname} ({}, {} bytes)",
                            if att.mimetype.is_empty() {
                                "application/octet-stream"
                            } else {
                                &att.mimetype
                            },
                            bytes.len()
                        ));
                    }
                }
                Err(e) => {
                    eprintln!("djinn-runner: failed to fetch attachment {}: {e}", att.name);
                }
            }
        }
        if !saved.is_empty() {
            input.prompt.push_str("\n\n[Attached files saved in workdir — use the Read tool to inspect images/files:]\n");
            input.prompt.push_str(&saved.join("\n"));
        }
    }

    let prior_archive = match &input.session_cas {
        Some(digest) if !digest.is_empty() => {
            let bytes = sock.cas_get(digest).map_err(|e| {
                (
                    Some(target.clone()),
                    format!("fetch session_cas {digest}: {e}"),
                )
            })?;
            let arch: SessionArchive = ciborium::from_reader(bytes.as_slice())
                .map_err(|e| (Some(target.clone()), format!("decode SessionArchive: {e}")))?;
            Some(arch)
        }
        _ => None,
    };

    let harness = select_harness(&input.harness).map_err(|e| (Some(target.clone()), e))?;
    let out = harness
        .run(&input, prior_archive.as_ref())
        .map_err(|e| (Some(target.clone()), e))?;

    let new_session_cas = match out.archive {
        Some(arch) => {
            let mut buf = Vec::new();
            ciborium::into_writer(&arch, &mut buf)
                .map_err(|e| (Some(target.clone()), format!("encode SessionArchive: {e}")))?;
            let digest = sock
                .cas_put(&buf)
                .map_err(|e| (Some(target.clone()), format!("upload session_cas: {e}")))?;
            Some(digest)
        }
        None => input.session_cas.clone(),
    };

    let msg = SessionMsg::JobDone {
        run_id: input.run_id,
        reply: out.reply,
        claude_session_id: out.claude_session_id,
        session_cas: new_session_cas,
        error: None,
        cost_micro_usd: out.cost_micro_usd,
        num_turns: out.num_turns,
        duration_ms: out.duration_ms,
    };
    Ok((input.worker_name, input.session_id, msg))
}

fn send_job_done(
    sock: &AlakirSock,
    worker: &str,
    session_id: &str,
    msg: &SessionMsg,
) -> Result<(), String> {
    let payload = serde_json::to_vec(msg).map_err(|e| e.to_string())?;
    sock.cast_do(worker, SESSION_CLASS, session_id, &payload)
        .map_err(|e| e.to_string())
}
