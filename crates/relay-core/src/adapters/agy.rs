//! Google Antigravity CLI (`agy`) adapter.
//!
//! - **Import:** reads Antigravity conversation transcripts
//!   (`~/.gemini/antigravity-cli/brain/<conv-id>/.system_generated/logs/transcript_full.jsonl` or
//!   `transcript.jsonl`, as well as `~/.gemini/antigravity/brain/<conv-id>` from Antigravity
//!   Desktop/IDE) plus optional Markdown artifacts (`implementation_plan.md`, `task.md`,
//!   `walkthrough.md`).
//! - **Export / Cross-harness resume:** Antigravity's live conversation store is daemon-managed
//!   (SQLite `.db` under `~/.gemini/antigravity-cli/conversations/`), so `supports_native_export()`
//!   returns `false`. Cross-harness resume writes a structured handoff Markdown file and launches
//!   `agy --prompt-interactive <handoff>` (while same-harness resume uses `agy --conversation <id>`).

use crate::adapters::{HarnessAdapter, HarnessEnv, LaunchSpec, NativeExport, title_from_turns};
use crate::ir::{CanonicalSession, ToolKind, Turn, truncate_str};
use crate::{RelayError, Result};
use chrono::{DateTime, Utc};
use serde_json::{Map, Value};
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Maximum inline prompt length passed to `agy --prompt-interactive` before falling back to a
/// summary pointing at `handoff_file` (stays well below Linux's 128 KiB `MAX_ARG_STRLEN`).
const MAX_INLINE_PROMPT_BYTES: usize = 60_000;

/// Adapter for Google's Antigravity CLI (`agy`).
pub struct AgyAdapter;

fn parse_ts(v: Option<&Value>) -> Option<DateTime<Utc>> {
    v.and_then(Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc))
}

/// Locate the preferred transcript JSONL file inside an Antigravity `brain/<conv-id>` directory,
/// preferring `transcript_full.jsonl` (untruncated content and native JSON tool args) over
/// `transcript.jsonl`.
pub fn brain_transcript_path(brain_dir: &Path) -> Option<PathBuf> {
    let logs = brain_dir.join(".system_generated").join("logs");
    let full = logs.join("transcript_full.jsonl");
    if full.is_file() {
        return Some(full);
    }
    let compact = logs.join("transcript.jsonl");
    if compact.is_file() {
        return Some(compact);
    }
    None
}

/// Strip Antigravity's `<USER_REQUEST>...</USER_REQUEST>` and trailing `<ADDITIONAL_METADATA>` /
/// `<USER_SETTINGS_CHANGE>` envelopes from a `USER_INPUT` step's `content`.
fn clean_user_input(raw: &str) -> String {
    const OPEN: &str = "<USER_REQUEST>";
    const CLOSE: &str = "</USER_REQUEST>";
    if let Some(start) = raw.find(OPEN) {
        let after = &raw[start + OPEN.len()..];
        let body = match after.find(CLOSE) {
            Some(end) => &after[..end],
            None => after,
        };
        return body.trim().to_owned();
    }
    raw.trim().to_owned()
}

/// Strip the redundant `Created At: ...` / `Completed At: ...` header lines that Antigravity
/// prepends to `GENERIC` tool result outputs.
fn clean_generic_output(raw: &str) -> String {
    let mut lines = raw.lines().peekable();
    while let Some(line) = lines.peek() {
        let trimmed = line.trim();
        if trimmed.starts_with("Created At:") || trimmed.starts_with("Completed At:") {
            lines.next();
        } else {
            break;
        }
    }
    lines.collect::<Vec<_>>().join("\n").trim().to_owned()
}

/// Unwrap JSON-stringified scalar values produced by compact `transcript.jsonl` (e.g.
/// `{"Path": "\"/workspace/foo.rs\""}` -> `{"Path": "/workspace/foo.rs"}`).
fn unwrap_agy_args(val: Value) -> Value {
    match val {
        Value::Object(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                let unwrapped = match v {
                    Value::String(ref s)
                        if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') =>
                    {
                        serde_json::from_str::<String>(s)
                            .map(Value::String)
                            .unwrap_or(v)
                    }
                    other => other,
                };
                out.insert(k, unwrapped);
            }
            Value::Object(out)
        }
        other => other,
    }
}

/// Look up the last conversation UUID recorded for `workdir` in
/// `<state_dir>/cache/last_conversations.json`, if present.
fn last_conversation_for_workdir(state_dir: &Path, workdir: &Path) -> Option<String> {
    let cache = state_dir.join("cache").join("last_conversations.json");
    let raw = fs::read_to_string(cache).ok()?;
    let map: Value = serde_json::from_str(&raw).ok()?;
    let obj = map.as_object()?;
    let wd_str = workdir.to_string_lossy();
    if let Some(id) = obj.get(wd_str.as_ref()).and_then(Value::as_str) {
        return Some(id.to_owned());
    }
    if let Ok(canon) = fs::canonicalize(workdir) {
        let canon_str = canon.to_string_lossy();
        if let Some(id) = obj.get(canon_str.as_ref()).and_then(Value::as_str) {
            return Some(id.to_owned());
        }
    }
    None
}

impl HarnessAdapter for AgyAdapter {
    fn id(&self) -> &'static str {
        "agy"
    }

    fn supports_native_export(&self) -> bool {
        false
    }

    fn import_native(
        &self,
        native_path: &Path,
        workdir_hint: Option<&str>,
    ) -> Result<CanonicalSession> {
        // Accept either a brain/<conv-id> directory or a transcript[_full].jsonl file directly.
        let (transcript_path, brain_dir, conv_id) = if native_path.is_dir() {
            let t = brain_transcript_path(native_path).unwrap_or_else(|| {
                native_path
                    .join(".system_generated")
                    .join("logs")
                    .join("transcript.jsonl")
            });
            let cid = native_path
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| Uuid::new_v4().to_string());
            (t, Some(native_path.to_path_buf()), cid)
        } else {
            let brain = native_path
                .parent()
                .and_then(|p| p.parent())
                .and_then(|p| p.parent())
                .map(Path::to_path_buf);
            let cid = brain
                .as_ref()
                .and_then(|b| b.file_name())
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| Uuid::new_v4().to_string());
            (native_path.to_path_buf(), brain, cid)
        };

        let raw = fs::read_to_string(&transcript_path)?;
        let mut turns = Vec::new();
        let mut first_ts: Option<DateTime<Utc>> = None;
        let mut last_ts: Option<DateTime<Utc>> = None;
        let mut pending_call_ids: VecDeque<String> = VecDeque::new();
        let mut synthetic_step: usize = 0;

        for line in raw.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            let Ok(obj) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let ts = parse_ts(obj.get("created_at").or_else(|| obj.get("timestamp")));
            if let Some(t) = ts {
                if first_ts.is_none() {
                    first_ts = Some(t);
                }
                last_ts = Some(t);
            }

            let step_idx = obj
                .get("step_index")
                .and_then(Value::as_u64)
                .map(|n| n as usize)
                .unwrap_or(synthetic_step);
            synthetic_step = synthetic_step.saturating_add(1);

            let kind = obj
                .get("role")
                .or_else(|| obj.get("type"))
                .and_then(Value::as_str)
                .unwrap_or("");
            match kind {
                // Real Antigravity transcript schema (`USER_INPUT`, `PLANNER_RESPONSE`, `GENERIC`, `CHECKPOINT`).
                "USER_INPUT" => {
                    pending_call_ids.clear();
                    let raw_text = obj
                        .get("content")
                        .or_else(|| obj.get("text"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let cleaned = clean_user_input(raw_text);
                    if !cleaned.is_empty() {
                        turns.push(Turn::User {
                            text: cleaned,
                            attachments: Vec::new(),
                            timestamp: ts,
                        });
                    }
                }
                "PLANNER_RESPONSE" => {
                    let text = obj
                        .get("content")
                        .or_else(|| obj.get("text"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let reasoning_summary = obj
                        .get("thinking")
                        .or_else(|| obj.get("thought_summary"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .map(|s| truncate_str(s.trim(), 240));
                    if !text.trim().is_empty() {
                        turns.push(Turn::Assistant {
                            text: text.to_owned(),
                            reasoning_summary,
                            model: obj.get("model").and_then(Value::as_str).map(str::to_owned),
                            timestamp: ts,
                        });
                    }
                    if let Some(calls) = obj.get("tool_calls").and_then(Value::as_array) {
                        for (idx, c) in calls.iter().enumerate() {
                            let call_id = c
                                .get("id")
                                .and_then(Value::as_str)
                                .filter(|s| !s.trim().is_empty())
                                .map(str::to_owned)
                                .unwrap_or_else(|| format!("agy_{step_idx}_{idx}"));
                            let raw_name = c
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("unknown")
                                .to_owned();
                            let args = unwrap_agy_args(
                                c.get("arguments")
                                    .or_else(|| c.get("args"))
                                    .cloned()
                                    .unwrap_or(Value::Null),
                            );
                            pending_call_ids.push_back(call_id.clone());
                            turns.push(Turn::ToolCall {
                                call_id,
                                tool: ToolKind::classify(&raw_name),
                                raw_name,
                                args,
                                timestamp: ts,
                            });
                        }
                    }
                }
                "GENERIC" => {
                    if let Some(call_id) = pending_call_ids.pop_front() {
                        let err_str = obj
                            .get("error")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        let raw_content = obj.get("content").and_then(Value::as_str).unwrap_or("");
                        let cleaned = clean_generic_output(raw_content);
                        let output = if !cleaned.is_empty() {
                            cleaned
                        } else {
                            err_str.unwrap_or("").to_owned()
                        };
                        let is_error = err_str.is_some()
                            || obj
                                .get("status")
                                .and_then(Value::as_str)
                                .is_some_and(|s| s.eq_ignore_ascii_case("error"));
                        let truncated = obj
                            .get("truncated_fields")
                            .and_then(Value::as_array)
                            .is_some_and(|a| !a.is_empty());
                        turns.push(Turn::ToolResult {
                            call_id,
                            output,
                            exit_code: None,
                            is_error,
                            truncated,
                            timestamp: ts,
                        });
                    }
                }
                "CHECKPOINT" => {
                    if let Some(summary) = obj.get("content").and_then(Value::as_str)
                        && !summary.trim().is_empty()
                    {
                        turns.push(Turn::CompactionSummary {
                            summary: summary.trim().to_owned(),
                            timestamp: ts,
                        });
                    }
                }
                "SYSTEM_MESSAGE" | "ERROR_MESSAGE" => {
                    // Internal Antigravity runtime/reminder notifications; omit from canonical IR.
                }
                // Legacy / synthetic transcript schema (`role`: `user`, `assistant`, `tool_result`).
                "user" => {
                    pending_call_ids.clear();
                    let text = obj
                        .get("content")
                        .or_else(|| obj.get("text"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let cleaned = clean_user_input(text);
                    if !cleaned.is_empty() {
                        turns.push(Turn::User {
                            text: cleaned,
                            attachments: Vec::new(),
                            timestamp: ts,
                        });
                    }
                }
                "assistant" | "model" => {
                    let text = obj
                        .get("content")
                        .or_else(|| obj.get("text"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let reasoning_summary = obj
                        .get("thought_summary")
                        .or_else(|| obj.get("thinking"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                        .map(|s| truncate_str(s.trim(), 240));
                    if !text.trim().is_empty() {
                        turns.push(Turn::Assistant {
                            text: text.to_owned(),
                            reasoning_summary,
                            model: obj.get("model").and_then(Value::as_str).map(str::to_owned),
                            timestamp: ts,
                        });
                    }
                    if let Some(calls) = obj.get("tool_calls").and_then(Value::as_array) {
                        for (idx, c) in calls.iter().enumerate() {
                            let call_id = c
                                .get("id")
                                .and_then(Value::as_str)
                                .filter(|s| !s.trim().is_empty())
                                .map(str::to_owned)
                                .unwrap_or_else(|| format!("agy_{step_idx}_{idx}"));
                            let raw_name = c
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("unknown")
                                .to_owned();
                            let args = unwrap_agy_args(
                                c.get("arguments")
                                    .or_else(|| c.get("args"))
                                    .cloned()
                                    .unwrap_or(Value::Null),
                            );
                            turns.push(Turn::ToolCall {
                                call_id,
                                tool: ToolKind::classify(&raw_name),
                                raw_name,
                                args,
                                timestamp: ts,
                            });
                        }
                    }
                }
                "tool" | "tool_result" => {
                    let call_id = obj
                        .get("call_id")
                        .or_else(|| obj.get("tool_call_id"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let output = obj
                        .get("output")
                        .or_else(|| obj.get("content"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned();
                    let is_error = obj
                        .get("is_error")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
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

        // Pull key brain artifact summaries as system notes so cross-harness resumes keep plans/walkthroughs.
        if let Some(bdir) = &brain_dir {
            for artifact in ["implementation_plan.md", "task.md", "walkthrough.md"] {
                let p = bdir.join(artifact);
                if p.is_file()
                    && let Ok(body) = fs::read_to_string(&p)
                    && !body.trim().is_empty()
                {
                    turns.push(Turn::SystemNote {
                        text: format!(
                            "Antigravity artifact `{artifact}`:\n{}",
                            truncate_str(body.trim(), 2000)
                        ),
                        timestamp: last_ts,
                    });
                }
            }
        }

        let workdir = workdir_hint.unwrap_or(".").to_owned();
        let title = title_from_turns(&turns, &format!("Antigravity {conv_id}"));
        let now = Utc::now();
        let mut session = CanonicalSession::new(title, workdir, "agy");
        session.created_at = first_ts.unwrap_or(now);
        session.updated_at = last_ts.unwrap_or(now);
        session.native_ids.insert("agy".into(), conv_id);
        session.turns = turns;
        Ok(session)
    }

    fn export_native(
        &self,
        _session: &CanonicalSession,
        _env: &HarnessEnv,
        _native_id_override: Option<&str>,
    ) -> Result<NativeExport> {
        Err(RelayError::InvalidData(
            "Antigravity CLI uses handoff-seed mode rather than synthetic native session files"
                .into(),
        ))
    }

    fn restore_raw_snapshot(
        &self,
        _session: &CanonicalSession,
        native_id: &str,
        _raw_dir: &Path,
        env: &HarnessEnv,
    ) -> Result<Option<PathBuf>> {
        for state_dir in env.agy_state_dirs() {
            let brain = state_dir.join("brain").join(native_id);
            if brain.is_dir() {
                return Ok(Some(brain));
            }
        }
        Ok(None)
    }

    fn launch_new(&self, binary: &str, workdir: &Path, env: &HarnessEnv) -> LaunchSpec {
        LaunchSpec {
            harness: "agy".into(),
            account: env.account_name().map(str::to_owned),
            binary: binary.to_owned(),
            args: Vec::new(),
            workdir: workdir.to_path_buf(),
            env: env.launch_env("agy"),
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
        handoff_prompt: Option<&str>,
        handoff_file: Option<PathBuf>,
    ) -> LaunchSpec {
        let mut args = Vec::new();
        let mut launch_env = env.launch_env("agy");
        if let Some(id) = native_id {
            args.push("--conversation".into());
            args.push(id.to_owned());
        } else if let Some(prompt) = handoff_prompt {
            let effective = if prompt.len() > MAX_INLINE_PROMPT_BYTES {
                if let Some(hf) = &handoff_file {
                    format!(
                        "{}\n\n[Session handoff truncated for CLI argument limit. Read `{}` for the complete transcript before proceeding.]",
                        truncate_str(prompt, 16_000),
                        hf.display()
                    )
                } else {
                    truncate_str(prompt, 32_000)
                }
            } else {
                prompt.to_owned()
            };
            args.push("--prompt-interactive".into());
            args.push(effective);
        }
        if let Some(hf) = &handoff_file {
            launch_env.insert(
                "RELAY_HANDOFF_FILE".into(),
                hf.to_string_lossy().into_owned(),
            );
        }
        LaunchSpec {
            harness: "agy".into(),
            account: env.account_name().map(str::to_owned),
            binary: binary.to_owned(),
            args,
            workdir: workdir.to_path_buf(),
            env: launch_env,
            native_session_id: native_id.map(str::to_owned),
            native_path: None,
            lossless_native: false,
            handoff_file,
        }
    }

    fn find_latest_native(
        &self,
        env: &HarnessEnv,
        workdir: &Path,
    ) -> Result<Option<(String, PathBuf)>> {
        for state_dir in env.agy_state_dirs() {
            let root = state_dir.join("brain");
            if !root.is_dir() {
                continue;
            }
            let cached_id = last_conversation_for_workdir(&state_dir, workdir);
            let mut best: Option<(std::time::SystemTime, bool, String, PathBuf)> = None;
            for entry in fs::read_dir(&root)? {
                let entry = entry?;
                let dir = entry.path();
                if !dir.is_dir() {
                    continue;
                }
                let Some(transcript) = brain_transcript_path(&dir) else {
                    continue;
                };
                if let Ok(mtime) = fs::metadata(&transcript).and_then(|m| m.modified()) {
                    let id = dir
                        .file_name()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    let matches_workdir = cached_id.as_deref() == Some(id.as_str());
                    let is_better = match &best {
                        None => true,
                        Some((best_mtime, best_match, _, _)) => {
                            mtime > *best_mtime
                                || (mtime == *best_mtime && matches_workdir && !*best_match)
                        }
                    };
                    if is_better {
                        best = Some((mtime, matches_workdir, id, dir));
                    }
                }
            }
            if let Some((_, _, id, dir)) = best {
                return Ok(Some((id, dir)));
            }
        }
        Ok(None)
    }
}
