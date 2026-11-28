//! OpenAI Codex CLI adapter (`~/.codex/sessions/YYYY/MM/DD/rollout-<ts>-<uuid>.jsonl`).
//!
//! - Drops provider-bound `encrypted_content` on `reasoning` items during canonical import
//!   (preserved only in `raw/codex/` for lossless same-harness resume).

use crate::Result;
use crate::adapters::{HarnessAdapter, HarnessEnv, LaunchSpec, NativeExport, title_from_turns};
use crate::ir::{CanonicalSession, ToolKind, Turn, truncate_str};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Adapter for OpenAI's Codex CLI harness.
pub struct CodexAdapter;

fn codex_tool_name(kind: ToolKind) -> Option<&'static str> {
    match kind {
        ToolKind::ReadFile => Some("read_file"),
        ToolKind::EditFile => Some("apply_patch"),
        ToolKind::WriteFile => Some("write_file"),
        ToolKind::Shell => Some("exec_command"),
        ToolKind::Search => Some("grep_search"),
        ToolKind::Web => Some("web_search"),
        ToolKind::Other => None,
    }
}

fn parse_ts(v: Option<&Value>) -> Option<DateTime<Utc>> {
    v.and_then(Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc))
}

fn extract_codex_text(content: &Value) -> String {
    if let Some(s) = content.as_str() {
        return s.to_owned();
    }
    if let Some(arr) = content.as_array() {
        let mut out = Vec::new();
        for item in arr {
            if let Some(t) = item.get("text").and_then(Value::as_str)
                && !t.is_empty()
            {
                out.push(t);
            }
        }
        return out.join("\n");
    }
    String::new()
}

impl HarnessAdapter for CodexAdapter {
    fn id(&self) -> &'static str {
        "codex"
    }

    fn import_native(
        &self,
        native_path: &Path,
        workdir_hint: Option<&str>,
    ) -> Result<CanonicalSession> {
        let raw = fs::read_to_string(native_path)?;
        let stem = native_path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| Uuid::new_v4().to_string());

        let mut native_id = stem.clone();
        let mut workdir = workdir_hint.map(str::to_owned);
        let mut git_branch = None;
        let mut first_ts: Option<DateTime<Utc>> = None;
        let mut last_ts: Option<DateTime<Utc>> = None;
        let mut turns = Vec::new();
        let mut pending_reasoning: Option<String> = None;

        for line in raw.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Ok(obj) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let ts = parse_ts(obj.get("timestamp"));
            if let Some(t) = ts {
                if first_ts.is_none() {
                    first_ts = Some(t);
                }
                last_ts = Some(t);
            }
            let payload = obj.get("payload").unwrap_or(&obj);
            match obj.get("type").and_then(Value::as_str).unwrap_or("") {
                "session_meta" => {
                    if let Some(id) = payload.get("id").and_then(Value::as_str) {
                        native_id = id.to_owned();
                    }
                    if let Some(cwd) = payload.get("cwd").and_then(Value::as_str)
                        && !cwd.is_empty()
                    {
                        workdir = Some(cwd.to_owned());
                    }
                    if let Some(br) = payload
                        .get("git")
                        .and_then(|g| g.get("branch"))
                        .and_then(Value::as_str)
                    {
                        git_branch = Some(br.to_owned());
                    }
                }
                "response_item" => {
                    match payload.get("type").and_then(Value::as_str).unwrap_or("") {
                        "message" => {
                            let role = payload.get("role").and_then(Value::as_str).unwrap_or("");
                            let text = payload
                                .get("content")
                                .map(extract_codex_text)
                                .unwrap_or_default();
                            if text.trim().is_empty() {
                                continue;
                            }
                            match role {
                                "user" => turns.push(Turn::User {
                                    text,
                                    attachments: Vec::new(),
                                    timestamp: ts,
                                }),
                                "assistant" => turns.push(Turn::Assistant {
                                    text,
                                    reasoning_summary: pending_reasoning.take(),
                                    model: payload
                                        .get("model")
                                        .and_then(Value::as_str)
                                        .map(str::to_owned),
                                    timestamp: ts,
                                }),
                                _ => {}
                            }
                        }
                        "reasoning" => {
                            // Drop `encrypted_content`; keep only unsigned plain-text summary if present.
                            if let Some(summary) = payload.get("summary").and_then(Value::as_array)
                            {
                                let texts: Vec<&str> = summary
                                    .iter()
                                    .filter_map(|s| s.get("text").and_then(Value::as_str))
                                    .collect();
                                if !texts.is_empty() {
                                    pending_reasoning = Some(truncate_str(&texts.join(" "), 240));
                                }
                            }
                        }
                        "function_call" => {
                            let call_id = payload
                                .get("call_id")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned();
                            let raw_name = payload
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("unknown")
                                .to_owned();
                            let args = match payload.get("arguments") {
                                Some(Value::String(s)) => {
                                    serde_json::from_str::<Value>(s).unwrap_or(json!({ "raw": s }))
                                }
                                Some(v) => v.clone(),
                                None => Value::Null,
                            };
                            turns.push(Turn::ToolCall {
                                call_id,
                                tool: ToolKind::classify(&raw_name),
                                raw_name,
                                args,
                                timestamp: ts,
                            });
                        }
                        "function_call_output" => {
                            let call_id = payload
                                .get("call_id")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned();
                            let output = payload
                                .get("output")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned();
                            turns.push(Turn::ToolResult {
                                call_id,
                                output,
                                exit_code: None,
                                is_error: false,
                                truncated: false,
                                timestamp: ts,
                            });
                        }
                        _ => {}
                    }
                }
                "event_msg" => match payload.get("type").and_then(Value::as_str).unwrap_or("") {
                    "user_message" => {
                        if let Some(m) = payload.get("message").and_then(Value::as_str)
                            && !m.trim().is_empty()
                        {
                            turns.push(Turn::User {
                                text: m.to_owned(),
                                attachments: Vec::new(),
                                timestamp: ts,
                            });
                        }
                    }
                    "agent_message" => {
                        if let Some(m) = payload.get("message").and_then(Value::as_str)
                            && !m.trim().is_empty()
                        {
                            turns.push(Turn::Assistant {
                                text: m.to_owned(),
                                reasoning_summary: pending_reasoning.take(),
                                model: None,
                                timestamp: ts,
                            });
                        }
                    }
                    _ => {}
                },
                _ => {}
            }
        }

        let workdir = workdir.unwrap_or_else(|| ".".to_owned());
        let title = title_from_turns(&turns, &format!("Codex {stem}"));
        let now = Utc::now();
        let mut session = CanonicalSession::new(title, workdir, "codex");
        session.created_at = first_ts.unwrap_or(now);
        session.updated_at = last_ts.unwrap_or(now);
        session.git_branch = git_branch;
        session.native_ids.insert("codex".into(), native_id);
        session.turns = turns;
        Ok(session)
    }

    fn export_native(
        &self,
        session: &CanonicalSession,
        env: &HarnessEnv,
        native_id_override: Option<&str>,
    ) -> Result<NativeExport> {
        let native_id = native_id_override
            .map(str::to_owned)
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let dt = session.updated_at;
        let dir = env
            .codex_dir()
            .join("sessions")
            .join(dt.format("%Y").to_string())
            .join(dt.format("%m").to_string())
            .join(dt.format("%d").to_string());
        fs::create_dir_all(&dir)?;
        let out_path = dir.join(format!(
            "rollout-{}-{native_id}.jsonl",
            dt.format("%Y-%m-%dT%H-%M-%S")
        ));

        let mut lines = Vec::new();
        lines.push(serde_json::to_string(&json!({
            "timestamp": session.created_at.to_rfc3339(),
            "type": "session_meta",
            "payload": {
                "id": native_id,
                "timestamp": session.created_at.to_rfc3339(),
                "cwd": session.workdir,
                "originator": "relay",
                "git": session.git_branch.as_ref().map(|b| json!({ "branch": b })),
            }
        }))?);

        let mut degraded_calls = std::collections::BTreeSet::new();

        for turn in &session.turns {
            let ts = match turn {
                Turn::User { timestamp, .. }
                | Turn::Assistant { timestamp, .. }
                | Turn::ToolCall { timestamp, .. }
                | Turn::ToolResult { timestamp, .. }
                | Turn::SystemNote { timestamp, .. }
                | Turn::CompactionSummary { timestamp, .. } => {
                    timestamp.unwrap_or(session.updated_at)
                }
            }
            .to_rfc3339();

            let item = match turn {
                Turn::User { text, .. } => json!({
                    "timestamp": ts,
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [{ "type": "input_text", "text": text }],
                    }
                }),
                Turn::Assistant { text, .. } => json!({
                    "timestamp": ts,
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": text }],
                    }
                }),
                Turn::ToolCall {
                    call_id,
                    tool,
                    raw_name,
                    args,
                    ..
                } => {
                    if let Some(mapped) = codex_tool_name(*tool) {
                        json!({
                            "timestamp": ts,
                            "type": "response_item",
                            "payload": {
                                "type": "function_call",
                                "call_id": call_id,
                                "name": mapped,
                                "arguments": serde_json::to_string(args)?,
                            }
                        })
                    } else {
                        degraded_calls.insert(call_id.clone());
                        json!({
                            "timestamp": ts,
                            "type": "response_item",
                            "payload": {
                                "type": "message",
                                "role": "assistant",
                                "content": [{
                                    "type": "output_text",
                                    "text": format!(
                                        "[Prior harness tool `{raw_name}` args: {}]",
                                        truncate_str(&serde_json::to_string(args).unwrap_or_default(), 300)
                                    )
                                }],
                            }
                        })
                    }
                }
                Turn::ToolResult {
                    call_id, output, ..
                } => {
                    if degraded_calls.contains(call_id) {
                        json!({
                            "timestamp": ts,
                            "type": "response_item",
                            "payload": {
                                "type": "message",
                                "role": "user",
                                "content": [{
                                    "type": "input_text",
                                    "text": format!("[Tool output {call_id}]: {}", truncate_str(output, 1000))
                                }],
                            }
                        })
                    } else {
                        json!({
                            "timestamp": ts,
                            "type": "response_item",
                            "payload": {
                                "type": "function_call_output",
                                "call_id": call_id,
                                "output": output,
                            }
                        })
                    }
                }
                Turn::SystemNote { text, .. } => json!({
                    "timestamp": ts,
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "user",
                        "content": [{ "type": "input_text", "text": format!("[Relay note]: {text}") }],
                    }
                }),
                Turn::CompactionSummary { summary, .. } => json!({
                    "timestamp": ts,
                    "type": "response_item",
                    "payload": {
                        "type": "message",
                        "role": "assistant",
                        "content": [{ "type": "output_text", "text": format!("[Prior summary]: {summary}") }],
                    }
                }),
            };
            lines.push(serde_json::to_string(&item)?);
        }

        let mut payload = lines.join("\n");
        payload.push('\n');
        fs::write(&out_path, payload)?;

        Ok(NativeExport {
            native_id,
            native_path: out_path,
        })
    }

    fn restore_raw_snapshot(
        &self,
        session: &CanonicalSession,
        _native_id: &str,
        raw_dir: &Path,
        env: &HarnessEnv,
    ) -> Result<Option<PathBuf>> {
        let src = fs::read_dir(raw_dir)?
            .flatten()
            .map(|e| e.path())
            .find(|p| p.extension().and_then(|e| e.to_str()) == Some("jsonl"));
        let Some(src) = src else {
            return Ok(None);
        };
        let dt = session.updated_at;
        let dst_dir = env
            .codex_dir()
            .join("sessions")
            .join(dt.format("%Y").to_string())
            .join(dt.format("%m").to_string())
            .join(dt.format("%d").to_string());
        fs::create_dir_all(&dst_dir)?;
        let fname = src
            .file_name()
            .map(|f| f.to_string_lossy().into_owned())
            .unwrap_or_else(|| "rollout.jsonl".to_owned());
        let dst = dst_dir.join(fname);
        fs::copy(&src, &dst)?;
        Ok(Some(dst))
    }

    fn launch_new(&self, binary: &str, workdir: &Path, env: &HarnessEnv) -> LaunchSpec {
        LaunchSpec {
            harness: "codex".into(),
            account: env.account_name().map(str::to_owned),
            binary: binary.to_owned(),
            args: Vec::new(),
            workdir: workdir.to_path_buf(),
            env: env.launch_env("codex"),
            native_session_id: None,
            native_path: None,
            lossless_native: false,
            handoff_file: None,
        }
    }

    fn launch_resume(
        &self,
        binary: &str,
        native_id: Option<&str>,
        workdir: &Path,
        env: &HarnessEnv,
        _handoff_prompt: Option<&str>,
        _handoff_file: Option<PathBuf>,
    ) -> LaunchSpec {
        let args = match native_id {
            Some(id) => vec!["resume".into(), id.to_owned()],
            None => Vec::new(),
        };
        LaunchSpec {
            harness: "codex".into(),
            account: env.account_name().map(str::to_owned),
            binary: binary.to_owned(),
            args,
            workdir: workdir.to_path_buf(),
            env: env.launch_env("codex"),
            native_session_id: native_id.map(str::to_owned),
            native_path: None,
            lossless_native: false,
            handoff_file: None,
        }
    }

    fn find_latest_native(
        &self,
        env: &HarnessEnv,
        _workdir: &Path,
    ) -> Result<Option<(String, PathBuf)>> {
        let root = env.codex_dir().join("sessions");
        if !root.is_dir() {
            return Ok(None);
        }
        let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
        walk_jsonl(&root, &mut best)?;
        if let Some((_, path)) = best {
            let id = read_codex_session_id(&path).unwrap_or_else(|| {
                path.file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default()
            });
            return Ok(Some((id, path)));
        }
        Ok(None)
    }
}

fn walk_jsonl(dir: &Path, best: &mut Option<(std::time::SystemTime, PathBuf)>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let p = entry.path();
        if p.is_dir() {
            walk_jsonl(&p, best)?;
        } else if p.extension().and_then(|e| e.to_str()) == Some("jsonl")
            && let Ok(mtime) = entry.metadata().and_then(|m| m.modified())
            && best.as_ref().is_none_or(|(t, _)| mtime > *t)
        {
            *best = Some((mtime, p));
        }
    }
    Ok(())
}

fn read_codex_session_id(path: &Path) -> Option<String> {
    let raw = fs::read_to_string(path).ok()?;
    let first = raw.lines().find(|l| !l.trim().is_empty())?;
    let v: Value = serde_json::from_str(first).ok()?;
    v.get("payload")?.get("id")?.as_str().map(str::to_owned)
}
