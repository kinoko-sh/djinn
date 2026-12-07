//! Pluggable agent harnesses (`echo` for dev/tests, `claude` for Claude Code BYOSub OAuth).

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::process::Command;

use djinn_proto::{MemoryEntry, SessionArchive, SkillDef, TurnInput};
use serde::Deserialize;

#[derive(Debug, Clone)]
pub struct TurnOutput {
    pub reply: String,
    pub claude_session_id: Option<String>,
    pub archive: Option<SessionArchive>,
    pub cost_micro_usd: Option<u64>,
    pub num_turns: Option<u32>,
    pub duration_ms: Option<u64>,
}

pub trait Harness {
    fn run(
        &self,
        input: &TurnInput,
        prior_archive: Option<&SessionArchive>,
    ) -> Result<TurnOutput, String>;
}

pub fn select_harness(name: &str) -> Result<Box<dyn Harness>, String> {
    match name {
        "echo" => Ok(Box::new(EchoHarness)),
        "claude" => Ok(Box::new(ClaudeHarness::from_env())),
        other => Err(format!(
            "unknown harness '{other}' (expected 'claude' or 'echo')"
        )),
    }
}

/// Instant deterministic harness for local testing and smoke-checking the full DO + CAS loop.
pub struct EchoHarness;

impl Harness for EchoHarness {
    fn run(
        &self,
        input: &TurnInput,
        prior_archive: Option<&SessionArchive>,
    ) -> Result<TurnOutput, String> {
        let mut files = prior_archive.map(|a| a.files.clone()).unwrap_or_default();
        let turn_num = files.len() + 1;
        files.insert(
            format!("echo/turn-{turn_num:04}.txt"),
            input.prompt.as_bytes().to_vec(),
        );
        let sid = input
            .claude_session_id
            .clone()
            .unwrap_or_else(|| format!("echo-{}", input.session_id));
        Ok(TurnOutput {
            reply: format!("echo (turn {turn_num}): {}", input.prompt),
            claude_session_id: Some(sid),
            archive: Some(SessionArchive { files }),
            cost_micro_usd: None,
            num_turns: Some(1),
            duration_ms: Some(1),
        })
    }
}

/// Claude Code CLI harness supporting BYOSub via `CLAUDE_CODE_OAUTH_TOKEN` (from `claude setup-token`).
pub struct ClaudeHarness {
    pub claude_bin: String,
    pub work_dir: PathBuf,
    pub home_dir: PathBuf,
    pub permission_mode: Option<String>,
}

impl ClaudeHarness {
    pub fn from_env() -> Self {
        let claude_bin = std::env::var("DJINN_CLAUDE_BIN").unwrap_or_else(|_| "claude".into());
        // Inside Alakir's systemd PrivateTmp sandbox, /tmp is isolated per job, so fixed
        // paths give Claude an identical project slug across every resumed turn.
        let work_dir = std::env::var("DJINN_WORK_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir().join("djinn-work"));
        let home_dir = std::env::var("DJINN_HOME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir().join("djinn-home"));
        // Default to autonomous execution inside Alakir's systemd sandbox (`DynamicUser`,
        // `ProtectSystem=strict`, `PrivateTmp`). Set `DJINN_CLAUDE_PERMISSION_MODE=default` to opt out.
        let permission_mode = match std::env::var("DJINN_CLAUDE_PERMISSION_MODE") {
            Ok(v) if v.is_empty() || v == "default" => None,
            Ok(v) => Some(v),
            Err(_) => Some("bypassPermissions".into()),
        };
        Self {
            claude_bin,
            work_dir,
            home_dir,
            permission_mode,
        }
    }
}

#[derive(Debug, Deserialize)]
struct ClaudeJsonOutput {
    #[serde(default)]
    result: String,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    is_error: bool,
    #[serde(default)]
    total_cost_usd: Option<f64>,
    #[serde(default)]
    num_turns: Option<u32>,
    #[serde(default)]
    duration_ms: Option<u64>,
}

fn usd_to_micro_usd(usd: f64) -> Option<u64> {
    if usd.is_finite() && usd >= 0.0 {
        Some((usd * 1_000_000.0).round() as u64)
    } else {
        None
    }
}

fn configure_git_home(home_dir: &Path) -> io::Result<()> {
    let mut cfg = String::from(
        "[user]\n\tname = Djinn\n\temail = djinn@dziban.net\n[init]\n\tdefaultBranch = main\n",
    );
    let gh_token = std::env::var("GH_TOKEN")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| std::env::var("GITHUB_TOKEN").ok().filter(|s| !s.is_empty()));
    if let Some(tok) = gh_token {
        cfg.push_str(&format!(
            "[url \"https://x-access-token:{tok}@github.com/\"]\n\tinsteadOf = https://github.com/\n\tinsteadOf = git@github.com:\n"
        ));
    }
    fs::write(home_dir.join(".gitconfig"), cfg)
}

fn sanitize_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    if trimmed.is_empty() {
        "skill".to_string()
    } else {
        trimmed.to_string()
    }
}

fn hydrate_skills_and_memories(
    work_dir: &Path,
    skills: &[SkillDef],
    memories: &[MemoryEntry],
) -> io::Result<()> {
    let skills_root = work_dir.join(".claude").join("skills");
    if skills_root.exists() {
        let _ = fs::remove_dir_all(&skills_root);
    }
    if !skills.is_empty() {
        fs::create_dir_all(&skills_root)?;
        for s in skills {
            let dir = skills_root.join(sanitize_name(&s.name));
            fs::create_dir_all(&dir)?;
            let body = if s.content_md.trim_start().starts_with("---") {
                s.content_md.clone()
            } else {
                let desc = s.description.replace('\n', " ");
                format!(
                    "---\nname: {}\ndescription: {}\n---\n\n{}\n",
                    s.name, desc, s.content_md
                )
            };
            fs::write(dir.join("SKILL.md"), body)?;
        }
    }

    let claude_md = work_dir.join("CLAUDE.md");
    if memories.is_empty() {
        let _ = fs::remove_file(&claude_md);
    } else {
        let mut md = String::from("# Shared Djinn Memory\n\n");
        for m in memories {
            md.push_str(&format!(
                "## [{}] {}\n\n{}\n\n",
                m.scope, m.key, m.content_md
            ));
        }
        fs::write(&claude_md, md)?;
    }
    Ok(())
}

fn write_mcp_config(home_dir: &Path, input: &TurnInput) -> io::Result<Option<PathBuf>> {
    let Ok(sock) = std::env::var("ALAKIR_SOCK") else {
        return Ok(None);
    };
    if sock.is_empty() {
        return Ok(None);
    }
    let exe = std::env::current_exe()?;
    let public_url = std::env::var("DJINN_PUBLIC_URL")
        .unwrap_or_else(|_| "https://djinn.dziban.net".to_string());
    let cfg = serde_json::json!({
        "mcpServers": {
            "djinn": {
                "command": exe.to_string_lossy(),
                "args": ["--mcp"],
                "env": {
                    "ALAKIR_SOCK": sock,
                    "DJINN_WORKER": input.worker_name,
                    "DJINN_SESSION_ID": input.session_id,
                    "DJINN_RUN_ID": input.run_id,
                    "DJINN_PUBLIC_URL": public_url,
                }
            }
        }
    });
    let path = home_dir.join("mcp-config.json");
    fs::write(&path, serde_json::to_vec_pretty(&cfg).unwrap_or_default())?;
    Ok(Some(path))
}

impl Harness for ClaudeHarness {
    fn run(
        &self,
        input: &TurnInput,
        prior_archive: Option<&SessionArchive>,
    ) -> Result<TurnOutput, String> {
        fs::create_dir_all(&self.work_dir)
            .map_err(|e| format!("create work_dir {:?}: {e}", self.work_dir))?;
        let projects_root = self.home_dir.join(".claude").join("projects");
        fs::create_dir_all(&projects_root)
            .map_err(|e| format!("create claude projects dir: {e}"))?;
        configure_git_home(&self.home_dir).map_err(|e| format!("write gitconfig: {e}"))?;
        hydrate_skills_and_memories(&self.work_dir, &input.skills, &input.memories)
            .map_err(|e| format!("hydrate skills/memories: {e}"))?;

        if let Some(archive) = prior_archive {
            restore_archive(&projects_root, archive)
                .map_err(|e| format!("restore session archive: {e}"))?;
        }

        let mut cmd = Command::new(&self.claude_bin);
        cmd.current_dir(&self.work_dir)
            .env("HOME", &self.home_dir)
            .arg("-p")
            .arg(&input.prompt)
            .arg("--output-format")
            .arg("json");

        if let Some(sid) = &input.claude_session_id
            && !sid.is_empty()
        {
            cmd.arg("--resume").arg(sid);
        }
        if let Some(mode) = &self.permission_mode {
            cmd.arg("--permission-mode").arg(mode);
        }
        if let Some(model) = &input.model
            && !model.is_empty()
        {
            cmd.arg("--model").arg(model);
        }
        if let Some(sys) = &input.system_prompt
            && !sys.is_empty()
        {
            cmd.arg("--append-system-prompt").arg(sys);
        }
        if let Some(mcp_cfg) = write_mcp_config(&self.home_dir, input)
            .map_err(|e| format!("write mcp-config.json: {e}"))?
        {
            cmd.arg("--mcp-config").arg(mcp_cfg);
        }
        // If CLAUDE_CODE_OAUTH_TOKEN is set, make sure an empty/stray ANTHROPIC_API_KEY
        // does not override subscription auth.
        if std::env::var("CLAUDE_CODE_OAUTH_TOKEN").is_ok_and(|v| !v.is_empty())
            && std::env::var("ANTHROPIC_API_KEY")
                .map(|v| v.is_empty())
                .unwrap_or(false)
        {
            cmd.env_remove("ANTHROPIC_API_KEY");
        }

        let output = cmd
            .output()
            .map_err(|e| format!("spawn '{}': {e}", self.claude_bin))?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);

        let parsed = parse_claude_output(&stdout);
        if !output.status.success() {
            let detail = parsed
                .as_ref()
                .map(|p| p.result.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| {
                    let s = stderr.trim();
                    if s.is_empty() { stdout.trim() } else { s }
                });
            return Err(format!("claude exited with {}: {detail}", output.status));
        }

        let parsed = parsed.ok_or_else(|| {
            format!(
                "could not parse claude json output: {}",
                stdout.chars().take(400).collect::<String>()
            )
        })?;
        if parsed.is_error {
            return Err(format!("claude reported error: {}", parsed.result));
        }

        let archive =
            pack_archive(&projects_root).map_err(|e| format!("pack session archive: {e}"))?;

        Ok(TurnOutput {
            reply: parsed.result,
            claude_session_id: parsed
                .session_id
                .or_else(|| input.claude_session_id.clone()),
            archive: if archive.files.is_empty() {
                None
            } else {
                Some(archive)
            },
            cost_micro_usd: parsed.total_cost_usd.and_then(usd_to_micro_usd),
            num_turns: parsed.num_turns,
            duration_ms: parsed.duration_ms,
        })
    }
}

/// Claude `--output-format json` outputs a single JSON object (or JSON lines ending in the result).
fn parse_claude_output(stdout: &str) -> Option<ClaudeJsonOutput> {
    let trimmed = stdout.trim();
    if let Ok(parsed) = serde_json::from_str::<ClaudeJsonOutput>(trimmed) {
        return Some(parsed);
    }
    for line in trimmed.lines().rev() {
        let l = line.trim();
        if l.starts_with('{')
            && let Ok(parsed) = serde_json::from_str::<ClaudeJsonOutput>(l)
        {
            return Some(parsed);
        }
    }
    None
}

fn restore_archive(root: &Path, archive: &SessionArchive) -> io::Result<()> {
    for (rel, bytes) in &archive.files {
        let rel_path = Path::new(rel);
        if rel_path.is_absolute()
            || rel_path.components().any(|c| {
                matches!(
                    c,
                    Component::ParentDir | Component::RootDir | Component::Prefix(_)
                )
            })
        {
            return Err(io::Error::other(format!(
                "unsafe archive path rejected: {rel}"
            )));
        }
        let dest = root.join(rel_path);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&dest, bytes)?;
    }
    Ok(())
}

fn pack_archive(root: &Path) -> io::Result<SessionArchive> {
    let mut files = BTreeMap::new();
    if root.exists() {
        walk_dir(root, root, &mut files)?;
    }
    Ok(SessionArchive { files })
}

fn walk_dir(root: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let meta = entry.metadata()?;
        if meta.is_dir() {
            walk_dir(root, &path, out)?;
        } else if meta.is_file() {
            let rel = path
                .strip_prefix(root)
                .map_err(|e| io::Error::other(e.to_string()))?;
            let key = rel.to_string_lossy().replace('\\', "/");
            out.insert(key, fs::read(&path)?);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_claude_json_single_and_multiline() {
        let single = r#"{"type":"result","subtype":"success","is_error":false,"result":"done!","session_id":"sid-42","total_cost_usd":0.0125,"num_turns":3,"duration_ms":4200}"#;
        let p = parse_claude_output(single).unwrap();
        assert_eq!(p.result, "done!");
        assert_eq!(p.session_id.as_deref(), Some("sid-42"));
        assert!(!p.is_error);
        assert_eq!(p.total_cost_usd.and_then(usd_to_micro_usd), Some(12_500));
        assert_eq!(p.num_turns, Some(3));
        assert_eq!(p.duration_ms, Some(4_200));

        let multi = "noise\n{\"result\":\"ok\",\"session_id\":\"s2\",\"is_error\":false}\n";
        let p2 = parse_claude_output(multi).unwrap();
        assert_eq!(p2.result, "ok");
        assert_eq!(p2.session_id.as_deref(), Some("s2"));
    }

    #[test]
    fn archive_rejects_path_traversal() {
        let mut files = BTreeMap::new();
        files.insert("../escape.txt".into(), b"bad".to_vec());
        let arch = SessionArchive { files };
        let tmp = std::env::temp_dir().join(format!("djinn-arch-test-{}", std::process::id()));
        let _ = fs::create_dir_all(&tmp);
        assert!(restore_archive(&tmp, &arch).is_err());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn echo_harness_persists_turns_in_archive() {
        let h = EchoHarness;
        let input = TurnInput {
            run_id: "r1".into(),
            session_id: "C1:1.0".into(),
            worker_name: "djinn".into(),
            prompt: "hi".into(),
            harness: "echo".into(),
            claude_session_id: None,
            session_cas: None,
            model: None,
            system_prompt: None,
            skills: vec![],
            memories: vec![],
            attachments: vec![],
        };
        let out1 = h.run(&input, None).unwrap();
        assert_eq!(out1.reply, "echo (turn 1): hi");
        let out2 = h.run(&input, out1.archive.as_ref()).unwrap();
        assert_eq!(out2.reply, "echo (turn 2): hi");
        assert_eq!(out2.archive.unwrap().files.len(), 2);
    }

    #[test]
    fn hydrates_skills_and_memories_into_workdir() {
        let tmp = std::env::temp_dir().join(format!("djinn-hydrate-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let skills = vec![SkillDef {
            name: "rust style".into(),
            description: "Rust conventions".into(),
            content_md: "Always run clippy.".into(),
            updated_at_ms: 1,
        }];
        let memories = vec![MemoryEntry {
            scope: "global".into(),
            key: "infra".into(),
            content_md: "Cluster runs on UpCloud.".into(),
            updated_at_ms: 2,
        }];
        hydrate_skills_and_memories(&tmp, &skills, &memories).unwrap();

        let skill_md = fs::read_to_string(tmp.join(".claude/skills/rust-style/SKILL.md")).unwrap();
        assert!(skill_md.contains("name: rust style"));
        assert!(skill_md.contains("Always run clippy."));
        let claude_md = fs::read_to_string(tmp.join("CLAUDE.md")).unwrap();
        assert!(claude_md.contains("[global] infra"));
        assert!(claude_md.contains("Cluster runs on UpCloud."));

        let _ = fs::remove_dir_all(&tmp);
    }
}
