//! Claude Code adapter (`~/.claude/projects/<project-slug>/<uuid>.jsonl`).
//!
//! - Import is strictly version-tolerant: unknown event types (`api-request`, `cost-state`,
//!   `file-history-snapshot`, `atis-latch`, etc.) are skipped cleanly.
//! - Provider-bound `thinking` signatures and `redacted_thinking` blocks are stripped from
//!   the canonical IR and preserved only in `raw/claude/` for lossless same-harness resume.

use crate::adapters::{HarnessAdapter, HarnessEnv, LaunchSpec, NativeExport, title_from_turns};
use crate::ir::{CanonicalSession, ToolKind, Turn, truncate_str};
use crate::{RelayError, Result};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Adapter for Anthropic's Claude Code CLI.
pub struct ClaudeAdapter;

/// Encode a workspace path into Claude Code's project directory slug
/// (e.g. `/home/agent/osbx` -> `-home-agent-osbx`).
pub fn project_slug(workdir: &str) -> String {
    workdir
        .chars()
        .map(|c| {
            if c == '/' || c == '\\' || c == ':' || c == '.' || c == ' ' {
                '-'
            } else {
                c
            }
        })
        .collect()
}

fn claude_tool_name(kind: ToolKind) -> Option<&'static str> {
    match kind {
        ToolKind::ReadFile => Some("Read"),
        ToolKind::EditFile => Some("Edit"),
        ToolKind::WriteFile => Some("Write"),
        ToolKind::Shell => Some("Bash"),
        ToolKind::Search => Some("Grep"),
        ToolKind::Web => Some("WebFetch"),
        ToolKind::Other => None,
    }
}

fn extract_text_content(val: &Value) -> String {
    if let Some(s) = val.as_str() {
        return s.to_owned();
    }
    if let Some(arr) = val.as_array() {
        let mut parts = Vec::new();
        for item in arr {
            if item.get("type").and_then(Value::as_str) == Some("text")
                && let Some(t) = item.get("text").and_then(Value::as_str)
            {
                parts.push(t);
            }
        }
        return parts.join("\n");
    }
    String::new()
}

fn parse_ts(v: Option<&Value>) -> Option<DateTime<Utc>> {
    v.and_then(Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc))
}

impl HarnessAdapter for ClaudeAdapter {
    fn id(&self) -> &'static str {
        "claude"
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
        let mut title: Option<String> = None;
        let mut workdir: Option<String> = workdir_hint.map(str::to_owned);
        let mut git_branch: Option<String> = None;
        let mut first_ts: Option<DateTime<Utc>> = None;
        let mut last_ts: Option<DateTime<Utc>> = None;
        let mut turns = Vec::new();

        for line in raw.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Ok(obj) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            if let Some(sid) = obj.get("sessionId").and_then(Value::as_str) {
                native_id = sid.to_owned();
            }
            if workdir.is_none()
                && let Some(cwd) = obj.get("cwd").and_then(Value::as_str)
                && !cwd.is_empty()
            {
                workdir = Some(cwd.to_owned());
            }
            if let Some(br) = obj.get("gitBranch").and_then(Value::as_str)
                && !br.is_empty()
            {
                git_branch = Some(br.to_owned());
            }
            let ts = parse_ts(obj.get("timestamp"));
            if let Some(t) = ts {
                if first_ts.is_none() {
                    first_ts = Some(t);
                }
                last_ts = Some(t);
            }

            let kind = obj.get("type").and_then(Value::as_str).unwrap_or("");
            match kind {
                "ai-title" => {
                    if let Some(t) = obj.get("aiTitle").and_then(Value::as_str)
                        && !t.trim().is_empty()
                    {
                        title = Some(t.trim().to_owned());
                    }
                }
                "user" => {
                    if obj.get("isMeta").and_then(Value::as_bool) == Some(true) {
                        continue;
                    }
                    let Some(msg) = obj.get("message") else {
                        continue;
                    };
                    let Some(content) = msg.get("content") else {
                        continue;
                    };
                    if let Some(s) = content.as_str() {
                        if !s.trim().is_empty() {
                            turns.push(Turn::User {
                                text: s.to_owned(),
                                attachments: Vec::new(),
                                timestamp: ts,
                            });
                        }
                    } else if let Some(blocks) = content.as_array() {
                        let mut text_parts = Vec::new();
                        for b in blocks {
                            match b.get("type").and_then(Value::as_str).unwrap_or("") {
                                "text" => {
                                    if let Some(t) = b.get("text").and_then(Value::as_str)
                                        && !t.trim().is_empty()
                                    {
                                        text_parts.push(t.to_owned());
                                    }
                                }
                                "tool_result" => {
                                    let call_id = b
                                        .get("tool_use_id")
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .to_owned();
                                    let output = b
                                        .get("content")
                                        .map(extract_text_content)
                                        .unwrap_or_default();
                                    let is_error =
                                        b.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                                    turns.push(Turn::ToolResult {
                                        call_id,
                                        output,
                                        exit_code: None,
                                        is_error,
                                        truncated: false,
                                        timestamp: ts,
                                    });
                                }
                                _ => {}
                            }
                        }
                        if !text_parts.is_empty() {
                            turns.push(Turn::User {
                                text: text_parts.join("\n"),
                                attachments: Vec::new(),
                                timestamp: ts,
                            });
                        }
                    }
                }
                "assistant" => {
                    let Some(msg) = obj.get("message") else {
                        continue;
                    };
                    let model = msg.get("model").and_then(Value::as_str).map(str::to_owned);
                    let Some(content) = msg.get("content") else {
                        continue;
                    };
                    if let Some(s) = content.as_str() {
                        if !s.trim().is_empty() {
                            turns.push(Turn::Assistant {
                                text: s.to_owned(),
                                reasoning_summary: None,
                                model,
                                timestamp: ts,
                            });
                        }
                    } else if let Some(blocks) = content.as_array() {
                        let mut text_parts = Vec::new();
                        let mut reasoning_summary: Option<String> = None;
                        let mut pending_calls = Vec::new();

                        for b in blocks {
                            match b.get("type").and_then(Value::as_str).unwrap_or("") {
                                "text" => {
                                    if let Some(t) = b.get("text").and_then(Value::as_str)
                                        && !t.trim().is_empty()
                                    {
                                        text_parts.push(t.to_owned());
                                    }
                                }
                                // Drop cryptographic `signature` and ignore `redacted_thinking`.
                                // Keep only a short unsigned plain-text summary if present.
                                "thinking" => {
                                    if reasoning_summary.is_none()
                                        && let Some(t) = b.get("thinking").and_then(Value::as_str)
                                        && !t.trim().is_empty()
                                    {
                                        reasoning_summary = Some(truncate_str(t.trim(), 240));
                                    }
                                }
                                "redacted_thinking" => {}
                                "tool_use" => {
                                    let call_id = b
                                        .get("id")
                                        .and_then(Value::as_str)
                                        .unwrap_or("")
                                        .to_owned();
                                    let raw_name = b
                                        .get("name")
                                        .and_then(Value::as_str)
                                        .unwrap_or("unknown")
                                        .to_owned();
                                    let args = b.get("input").cloned().unwrap_or(Value::Null);
                                    pending_calls.push(Turn::ToolCall {
                                        call_id,
                                        tool: ToolKind::classify(&raw_name),
                                        raw_name,
                                        args,
                                        timestamp: ts,
                                    });
                                }
                                _ => {}
                            }
                        }

                        if !text_parts.is_empty() {
                            turns.push(Turn::Assistant {
                                text: text_parts.join("\n"),
                                reasoning_summary,
                                model,
                                timestamp: ts,
                            });
                        }
                        turns.extend(pending_calls);
                    }
                }
                "system" => {
                    if obj.get("subtype").and_then(Value::as_str) == Some("compact_boundary")
                        && let Some(summary) = obj.get("content").and_then(Value::as_str)
                    {
                        turns.push(Turn::CompactionSummary {
                            summary: summary.to_owned(),
                            timestamp: ts,
                        });
                    }
                }
                _ => {}
            }
        }

        let workdir = workdir.unwrap_or_else(|| ".".to_owned());
        let title = title.unwrap_or_else(|| title_from_turns(&turns, &format!("Claude {stem}")));
        let now = Utc::now();
        let mut session = CanonicalSession::new(title, workdir, "claude");
        session.created_at = first_ts.unwrap_or(now);
        session.updated_at = last_ts.unwrap_or(now);
        session.git_branch = git_branch;
        session.native_ids.insert("claude".into(), native_id);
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
        let slug = project_slug(&session.workdir);
        let dir = env.claude_dir().join("projects").join(&slug);
        fs::create_dir_all(&dir)?;
        let out_path = dir.join(format!("{native_id}.jsonl"));

        let mut lines = Vec::new();
        lines.push(serde_json::to_string(&json!({
            "type": "ai-title",
            "sessionId": native_id,
            "aiTitle": session.title,
        }))?);

        let mut parent_uuid: Option<String> = None;
        let mut degraded_call_ids = std::collections::BTreeSet::new();

        for turn in &session.turns {
            let uuid = Uuid::new_v4().to_string();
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

            let record = match turn {
                Turn::User { text, .. } => Some(json!({
                    "type": "user",
                    "uuid": uuid,
                    "parentUuid": parent_uuid,
                    "sessionId": native_id,
                    "cwd": session.workdir,
                    "gitBranch": session.git_branch,
                    "isSidechain": false,
                    "userType": "external",
                    "timestamp": ts,
                    "version": "2.1.0",
                    "message": {
                        "role": "user",
                        "content": text,
                    }
                })),
                Turn::Assistant { text, model, .. } => Some(json!({
                    "type": "assistant",
                    "uuid": uuid,
                    "parentUuid": parent_uuid,
                    "sessionId": native_id,
                    "cwd": session.workdir,
                    "gitBranch": session.git_branch,
                    "isSidechain": false,
                    "userType": "external",
                    "timestamp": ts,
                    "version": "2.1.0",
                    "message": {
                        "id": format!("msg_{}", &uuid[..8]),
                        "type": "message",
                        "role": "assistant",
                        "model": model.as_deref().unwrap_or("claude-sonnet-4-6"),
                        "content": [{ "type": "text", "text": text }],
                        "stop_reason": "end_turn",
                    }
                })),
                Turn::ToolCall {
                    call_id,
                    tool,
                    raw_name,
                    args,
                    ..
                } => {
                    if let Some(mapped) = claude_tool_name(*tool) {
                        Some(json!({
                            "type": "assistant",
                            "uuid": uuid,
                            "parentUuid": parent_uuid,
                            "sessionId": native_id,
                            "cwd": session.workdir,
                            "gitBranch": session.git_branch,
                            "isSidechain": false,
                            "userType": "external",
                            "timestamp": ts,
                            "version": "2.1.0",
                            "message": {
                                "id": format!("msg_{}", &uuid[..8]),
                                "type": "message",
                                "role": "assistant",
                                "model": "claude-sonnet-4-6",
                                "content": [{
                                    "type": "tool_use",
                                    "id": call_id,
                                    "name": mapped,
                                    "input": args,
                                }],
                                "stop_reason": "tool_use",
                            }
                        }))
                    } else {
                        // Degrade unknown/harness-specific tools into a safe text summary.
                        degraded_call_ids.insert(call_id.clone());
                        let summary = format!(
                            "[Prior harness tool `{raw_name}` called with args: {}]",
                            truncate_str(&serde_json::to_string(args).unwrap_or_default(), 300)
                        );
                        Some(json!({
                            "type": "assistant",
                            "uuid": uuid,
                            "parentUuid": parent_uuid,
                            "sessionId": native_id,
                            "cwd": session.workdir,
                            "gitBranch": session.git_branch,
                            "isSidechain": false,
                            "userType": "external",
                            "timestamp": ts,
                            "version": "2.1.0",
                            "message": {
                                "id": format!("msg_{}", &uuid[..8]),
                                "type": "message",
                                "role": "assistant",
                                "model": "claude-sonnet-4-6",
                                "content": [{ "type": "text", "text": summary }],
                                "stop_reason": "end_turn",
                            }
                        }))
                    }
                }
                Turn::ToolResult {
                    call_id,
                    output,
                    is_error,
                    ..
                } => {
                    if degraded_call_ids.contains(call_id) {
                        Some(json!({
                            "type": "user",
                            "uuid": uuid,
                            "parentUuid": parent_uuid,
                            "sessionId": native_id,
                            "cwd": session.workdir,
                            "gitBranch": session.git_branch,
                            "isSidechain": false,
                            "userType": "external",
                            "timestamp": ts,
                            "version": "2.1.0",
                            "message": {
                                "role": "user",
                                "content": format!("[Tool result for {call_id}]: {}", truncate_str(output, 1000)),
                            }
                        }))
                    } else {
                        Some(json!({
                            "type": "user",
                            "uuid": uuid,
                            "parentUuid": parent_uuid,
                            "sessionId": native_id,
                            "cwd": session.workdir,
                            "gitBranch": session.git_branch,
                            "isSidechain": false,
                            "userType": "external",
                            "timestamp": ts,
                            "version": "2.1.0",
                            "message": {
                                "role": "user",
                                "content": [{
                                    "type": "tool_result",
                                    "tool_use_id": call_id,
                                    "content": output,
                                    "is_error": is_error,
                                }],
                            }
                        }))
                    }
                }
                Turn::SystemNote { text, .. } => Some(json!({
                    "type": "user",
                    "uuid": uuid,
                    "parentUuid": parent_uuid,
                    "sessionId": native_id,
                    "cwd": session.workdir,
                    "isSidechain": false,
                    "userType": "external",
                    "timestamp": ts,
                    "version": "2.1.0",
                    "message": {
                        "role": "user",
                        "content": format!("[Relay note]: {text}"),
                    }
                })),
                Turn::CompactionSummary { summary, .. } => Some(json!({
                    "type": "system",
                    "subtype": "compact_boundary",
                    "uuid": uuid,
                    "parentUuid": parent_uuid,
                    "sessionId": native_id,
                    "cwd": session.workdir,
                    "timestamp": ts,
                    "content": summary,
                })),
            };

            if let Some(rec) = record {
                lines.push(serde_json::to_string(&rec)?);
                parent_uuid = Some(uuid);
            }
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
        native_id: &str,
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
        let slug = project_slug(&session.workdir);
        let dst_dir = env.claude_dir().join("projects").join(&slug);
        fs::create_dir_all(&dst_dir)?;
        let dst = dst_dir.join(format!("{native_id}.jsonl"));
        fs::copy(&src, &dst)?;
        Ok(Some(dst))
    }

    fn launch_new(&self, binary: &str, workdir: &Path, env: &HarnessEnv) -> LaunchSpec {
        LaunchSpec {
            harness: "claude".into(),
            account: env.account_name().map(str::to_owned),
            binary: binary.to_owned(),
            args: Vec::new(),
            workdir: workdir.to_path_buf(),
            env: env.launch_env("claude"),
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
            Some(id) => vec!["--resume".into(), id.to_owned()],
            None => Vec::new(),
        };
        LaunchSpec {
            harness: "claude".into(),
            account: env.account_name().map(str::to_owned),
            binary: binary.to_owned(),
            args,
            workdir: workdir.to_path_buf(),
            env: env.launch_env("claude"),
            native_session_id: native_id.map(str::to_owned),
            native_path: None,
            lossless_native: false,
            handoff_file: None,
        }
    }

    fn find_latest_native(
        &self,
        env: &HarnessEnv,
        workdir: &Path,
    ) -> Result<Option<(String, PathBuf)>> {
        let slug = project_slug(&workdir.to_string_lossy());
        let dir = env.claude_dir().join("projects").join(slug);
        if !dir.is_dir() {
            return Ok(None);
        }
        let mut best: Option<(std::time::SystemTime, String, PathBuf)> = None;
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
                continue;
            }
            let mtime = entry
                .metadata()
                .and_then(|m| m.modified())
                .map_err(RelayError::Io)?;
            let id = path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            if best.as_ref().is_none_or(|(t, _, _)| mtime > *t) {
                best = Some((mtime, id, path));
            }
        }
        Ok(best.map(|(_, id, p)| (id, p)))
    }
}
