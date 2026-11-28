//! Claude Code adapter (`~/.claude/projects/<project-slug>/<uuid>.jsonl`).
//!
//! - Import is strictly version-tolerant: unknown event types (`api-request`, `cost-state`,
//!   `file-history-snapshot`, `atis-latch`, etc.) and local slash-command exit envelopes are
//!   skipped cleanly.
//! - Provider-bound `thinking` signatures and `redacted_thinking` blocks are stripped from
//!   the canonical IR and preserved only in `raw/claude/` for lossless same-harness resume.
//! - Export normalizes tool arguments to Claude Code's tool schemas, groups parallel `tool_use`
//!   calls into a single `assistant` turn immediately followed by a single `user` turn with all
//!   matching `tool_result` blocks, and degrades unmapped or unpaired tool calls safely to text.

use crate::adapters::{HarnessAdapter, HarnessEnv, LaunchSpec, NativeExport, title_from_turns};
use crate::ir::{CanonicalSession, ToolKind, Turn, truncate_str};
use crate::{RelayError, Result};
use chrono::{DateTime, Utc};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Adapter for Anthropic's Claude Code CLI.
pub struct ClaudeAdapter;

/// Encode a workspace path into Claude Code's project directory slug
/// (e.g. `/home/nerd/workspaces/10_PROJECTS/osbx-env` -> `-home-nerd-workspaces-10-PROJECTS-osbx-env`).
///
/// Claude Code replaces every non-ASCII-alphanumeric character with `-`.
pub fn project_slug(workdir: &str) -> String {
    workdir
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

fn str_field(obj: &Map<String, Value>, keys: &[&str]) -> Option<String> {
    for &k in keys {
        if let Some(s) = obj.get(k).and_then(Value::as_str)
            && !s.is_empty()
        {
            return Some(s.to_owned());
        }
    }
    None
}

fn u64_field(obj: &Map<String, Value>, keys: &[&str]) -> Option<u64> {
    for &k in keys {
        if let Some(v) = obj.get(k) {
            if let Some(n) = v.as_u64() {
                return Some(n);
            }
            if let Some(s) = v.as_str()
                && let Ok(n) = s.parse::<u64>()
            {
                return Some(n);
            }
        }
    }
    None
}

/// Normalize a canonical `(ToolKind, args)` into a Claude Code native tool name and input object.
/// Returns `None` if the tool or its arguments do not cleanly map to a Claude Code tool schema,
/// in which case the caller degrades the tool call safely to a plain-text summary.
fn normalize_claude_tool(kind: ToolKind, args: &Value) -> Option<(&'static str, Value)> {
    let obj = args.as_object()?;
    match kind {
        ToolKind::ReadFile => {
            let file_path = str_field(obj, &["file_path", "Path", "path", "TargetFile", "file"])?;
            let mut out = Map::new();
            out.insert("file_path".into(), Value::String(file_path));
            if let Some(offset) = u64_field(obj, &["offset", "StartLine"]) {
                out.insert("offset".into(), json!(offset));
            }
            if let Some(limit) = u64_field(obj, &["limit"]) {
                out.insert("limit".into(), json!(limit));
            }
            Some(("Read", Value::Object(out)))
        }
        ToolKind::EditFile => {
            let file_path = str_field(obj, &["file_path", "Path", "path", "TargetFile"])?;
            let old_string = str_field(
                obj,
                &["old_string", "Target", "TargetContent", "oldText", "old"],
            )?;
            let new_string = str_field(
                obj,
                &[
                    "new_string",
                    "Replacement",
                    "ReplacementContent",
                    "newText",
                    "new",
                ],
            )?;
            Some((
                "Edit",
                json!({
                    "file_path": file_path,
                    "old_string": old_string,
                    "new_string": new_string,
                }),
            ))
        }
        ToolKind::WriteFile => {
            let file_path = str_field(obj, &["file_path", "Path", "path", "TargetFile"])?;
            let content = str_field(obj, &["content", "Content", "CodeContent"])?;
            Some((
                "Write",
                json!({
                    "file_path": file_path,
                    "content": content,
                }),
            ))
        }
        ToolKind::Shell => {
            let command = str_field(obj, &["command", "CommandLine", "cmd"])?;
            let mut out = Map::new();
            out.insert("command".into(), Value::String(command));
            if let Some(desc) = str_field(obj, &["description", "toolSummary"]) {
                out.insert("description".into(), Value::String(desc));
            }
            Some(("Bash", Value::Object(out)))
        }
        ToolKind::Search => {
            let pattern = str_field(obj, &["pattern", "Query", "query", "Pattern"])?;
            let mut out = Map::new();
            out.insert("pattern".into(), Value::String(pattern));
            if let Some(path) = str_field(obj, &["path", "SearchPath", "SearchDirectory"]) {
                out.insert("path".into(), Value::String(path));
            }
            Some(("Grep", Value::Object(out)))
        }
        ToolKind::Web => {
            let url = str_field(obj, &["url", "Url", "URL"])?;
            let prompt = str_field(obj, &["prompt", "query"]).unwrap_or_else(|| "Summarize".into());
            Some(("WebFetch", json!({ "url": url, "prompt": prompt })))
        }
        ToolKind::Other => None,
    }
}

fn sanitize_tool_use_id(raw: &str, fallback_idx: usize) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
        .collect();
    if cleaned.is_empty() {
        format!("relay_call_{fallback_idx}")
    } else {
        cleaned
    }
}

fn is_local_command_noise(s: &str) -> bool {
    let t = s.trim();
    (t.starts_with("<command-name>") && t.contains("</command-name>"))
        || (t.starts_with("<local-command-stdout>") && t.ends_with("</local-command-stdout>"))
        || (t.starts_with("<local-command-caveat>") && t.ends_with("</local-command-caveat>"))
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

fn turn_timestamp(turn: &Turn, fallback: DateTime<Utc>) -> DateTime<Utc> {
    match turn {
        Turn::User { timestamp, .. }
        | Turn::Assistant { timestamp, .. }
        | Turn::ToolCall { timestamp, .. }
        | Turn::ToolResult { timestamp, .. }
        | Turn::SystemNote { timestamp, .. }
        | Turn::CompactionSummary { timestamp, .. } => timestamp.unwrap_or(fallback),
    }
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
                        if !s.trim().is_empty() && !is_local_command_noise(s) {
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
                                        && !is_local_command_noise(t)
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

        // Index all ToolResults by call_id so every emitted `tool_use` is guaranteed to have a
        // matching `tool_result` in the immediately following `user` message.
        let mut results_by_id: BTreeMap<&str, (&str, bool, DateTime<Utc>)> = BTreeMap::new();
        for turn in &session.turns {
            if let Turn::ToolResult {
                call_id,
                output,
                is_error,
                timestamp,
                ..
            } = turn
                && !call_id.is_empty()
            {
                results_by_id.insert(
                    call_id.as_str(),
                    (
                        output.as_str(),
                        *is_error,
                        timestamp.unwrap_or(session.updated_at),
                    ),
                );
            }
        }

        let mut parent_uuid: Option<String> = None;
        let mut consumed_results: BTreeSet<String> = BTreeSet::new();
        let mut call_seq: usize = 0;

        let push_record = |lines: &mut Vec<String>,
                           parent_uuid: &mut Option<String>,
                           uuid: String,
                           rec: Value|
         -> Result<()> {
            lines.push(serde_json::to_string(&rec)?);
            *parent_uuid = Some(uuid);
            Ok(())
        };

        let mut i = 0;
        while i < session.turns.len() {
            let turn = &session.turns[i];
            match turn {
                Turn::User { text, .. } => {
                    let uuid = Uuid::new_v4().to_string();
                    let ts = turn_timestamp(turn, session.updated_at).to_rfc3339();
                    let rec = json!({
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
                    });
                    push_record(&mut lines, &mut parent_uuid, uuid, rec)?;
                    i += 1;
                }
                Turn::Assistant { .. } | Turn::ToolCall { .. } => {
                    // Group contiguous assistant text + tool calls into one `assistant` message so
                    // parallel tool_use blocks are valid for Anthropic's Messages API, followed
                    // immediately by one `user` message carrying all paired `tool_result` blocks.
                    let group_ts = turn_timestamp(turn, session.updated_at).to_rfc3339();
                    let mut assistant_blocks: Vec<Value> = Vec::new();
                    let mut paired_tool_results: Vec<Value> = Vec::new();
                    let mut degraded_result_texts: Vec<String> = Vec::new();
                    let mut result_ts: Option<DateTime<Utc>> = None;
                    let mut claude_model: Option<&str> = None;

                    while i < session.turns.len() {
                        match &session.turns[i] {
                            Turn::Assistant { text, model, .. } => {
                                if claude_model.is_none()
                                    && let Some(m) = model.as_deref()
                                    && m.starts_with("claude-")
                                {
                                    claude_model = Some(m);
                                }
                                if !text.trim().is_empty() {
                                    assistant_blocks.push(json!({ "type": "text", "text": text }));
                                }
                                i += 1;
                            }
                            Turn::ToolCall {
                                call_id,
                                tool,
                                raw_name,
                                args,
                                ..
                            } => {
                                call_seq += 1;
                                let matched_result =
                                    if !call_id.is_empty() && !consumed_results.contains(call_id) {
                                        results_by_id.get(call_id.as_str()).copied()
                                    } else {
                                        None
                                    };

                                if let Some((mapped, norm_input)) =
                                    normalize_claude_tool(*tool, args)
                                    && let Some((out, is_err, rts)) = matched_result
                                {
                                    let safe_id = sanitize_tool_use_id(call_id, call_seq);
                                    assistant_blocks.push(json!({
                                        "type": "tool_use",
                                        "id": safe_id,
                                        "name": mapped,
                                        "input": norm_input,
                                    }));
                                    paired_tool_results.push(json!({
                                        "type": "tool_result",
                                        "tool_use_id": safe_id,
                                        "content": out,
                                        "is_error": is_err,
                                    }));
                                    result_ts = Some(rts);
                                    consumed_results.insert(call_id.clone());
                                } else {
                                    let summary = format!(
                                        "[Prior harness tool `{raw_name}` called with args: {}]",
                                        truncate_str(
                                            &serde_json::to_string(args).unwrap_or_default(),
                                            300
                                        )
                                    );
                                    assistant_blocks
                                        .push(json!({ "type": "text", "text": summary }));
                                    if let Some((out, _, rts)) = matched_result {
                                        if !out.trim().is_empty() {
                                            degraded_result_texts.push(format!(
                                                "[Tool result for `{raw_name}`]: {}",
                                                truncate_str(out, 1000)
                                            ));
                                            result_ts = Some(rts);
                                        }
                                        consumed_results.insert(call_id.clone());
                                    }
                                }
                                i += 1;
                            }
                            _ => break,
                        }
                    }

                    if !assistant_blocks.is_empty() {
                        let asst_uuid = Uuid::new_v4().to_string();
                        let stop_reason = if !paired_tool_results.is_empty() {
                            "tool_use"
                        } else {
                            "end_turn"
                        };
                        let asst_rec = json!({
                            "type": "assistant",
                            "uuid": asst_uuid,
                            "parentUuid": parent_uuid,
                            "sessionId": native_id,
                            "cwd": session.workdir,
                            "gitBranch": session.git_branch,
                            "isSidechain": false,
                            "userType": "external",
                            "timestamp": group_ts,
                            "version": "2.1.0",
                            "message": {
                                "id": format!("msg_{}", &asst_uuid[..8]),
                                "type": "message",
                                "role": "assistant",
                                "model": claude_model.unwrap_or("claude-sonnet-4-6"),
                                "content": assistant_blocks,
                                "stop_reason": stop_reason,
                            }
                        });
                        push_record(&mut lines, &mut parent_uuid, asst_uuid, asst_rec)?;
                    }

                    if !paired_tool_results.is_empty() || !degraded_result_texts.is_empty() {
                        let mut user_blocks = paired_tool_results;
                        for txt in degraded_result_texts {
                            user_blocks.push(json!({ "type": "text", "text": txt }));
                        }
                        let user_uuid = Uuid::new_v4().to_string();
                        let rts = result_ts.unwrap_or(session.updated_at).to_rfc3339();
                        let user_rec = json!({
                            "type": "user",
                            "uuid": user_uuid,
                            "parentUuid": parent_uuid,
                            "sessionId": native_id,
                            "cwd": session.workdir,
                            "gitBranch": session.git_branch,
                            "isSidechain": false,
                            "userType": "external",
                            "timestamp": rts,
                            "version": "2.1.0",
                            "message": {
                                "role": "user",
                                "content": user_blocks,
                            }
                        });
                        push_record(&mut lines, &mut parent_uuid, user_uuid, user_rec)?;
                    }
                }
                Turn::ToolResult {
                    call_id, output, ..
                } => {
                    if !consumed_results.contains(call_id) && !output.trim().is_empty() {
                        let uuid = Uuid::new_v4().to_string();
                        let ts = turn_timestamp(turn, session.updated_at).to_rfc3339();
                        let rec = json!({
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
                        });
                        push_record(&mut lines, &mut parent_uuid, uuid, rec)?;
                    }
                    i += 1;
                }
                Turn::SystemNote { text, .. } => {
                    let uuid = Uuid::new_v4().to_string();
                    let ts = turn_timestamp(turn, session.updated_at).to_rfc3339();
                    let rec = json!({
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
                            "content": format!("[Relay note]: {text}"),
                        }
                    });
                    push_record(&mut lines, &mut parent_uuid, uuid, rec)?;
                    i += 1;
                }
                Turn::CompactionSummary { summary, .. } => {
                    let uuid = Uuid::new_v4().to_string();
                    let ts = turn_timestamp(turn, session.updated_at).to_rfc3339();
                    let rec = json!({
                        "type": "system",
                        "subtype": "compact_boundary",
                        "uuid": uuid,
                        "parentUuid": parent_uuid,
                        "sessionId": native_id,
                        "cwd": session.workdir,
                        "timestamp": ts,
                        "content": summary,
                    });
                    push_record(&mut lines, &mut parent_uuid, uuid, rec)?;
                    i += 1;
                }
            }
        }

        // Claude Code refuses `--resume <id>` with "No conversation found" when a JSONL contains
        // only metadata lines and zero user/assistant messages. Ensure at least one user message.
        if parent_uuid.is_none() {
            let uuid = Uuid::new_v4().to_string();
            let rec = json!({
                "type": "user",
                "uuid": uuid,
                "parentUuid": Value::Null,
                "sessionId": native_id,
                "cwd": session.workdir,
                "gitBranch": session.git_branch,
                "isSidechain": false,
                "userType": "external",
                "timestamp": session.updated_at.to_rfc3339(),
                "version": "2.1.0",
                "message": {
                    "role": "user",
                    "content": format!(
                        "[Relay resumed session {:?} (origin: {}, no prior turns recorded)]",
                        session.title, session.origin_harness
                    ),
                }
            });
            lines.push(serde_json::to_string(&rec)?);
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
