//! Google Gemini CLI adapter (`~/.gemini/tmp/<sha256(workdir)>/chats/session-<id>.json`).
//!
//! - Drops `thoughtSignature` / provider-bound thought metadata on import.

use crate::Result;
use crate::adapters::{HarnessAdapter, HarnessEnv, LaunchSpec, NativeExport, title_from_turns};
use crate::ir::{CanonicalSession, ToolKind, Turn, truncate_str};
use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Adapter for Google's Gemini CLI harness.
pub struct GeminiAdapter;

/// Gemini CLI keys project temp folders by the hex SHA-256 of the project path.
pub fn gemini_project_hash(workdir: &str) -> String {
    let mut h = Sha256::new();
    h.update(workdir.as_bytes());
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn gemini_tool_name(kind: ToolKind) -> Option<&'static str> {
    match kind {
        ToolKind::ReadFile => Some("read_file"),
        ToolKind::EditFile => Some("replace"),
        ToolKind::WriteFile => Some("write_file"),
        ToolKind::Shell => Some("run_shell_command"),
        ToolKind::Search => Some("grep"),
        ToolKind::Web => Some("web_fetch"),
        ToolKind::Other => None,
    }
}

fn parse_ts(v: Option<&Value>) -> Option<DateTime<Utc>> {
    v.and_then(Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc))
}

impl HarnessAdapter for GeminiAdapter {
    fn id(&self) -> &'static str {
        "gemini"
    }

    fn import_native(
        &self,
        native_path: &Path,
        workdir_hint: Option<&str>,
    ) -> Result<CanonicalSession> {
        let raw = fs::read_to_string(native_path)?;
        let doc: Value = serde_json::from_str(&raw)?;
        let stem = native_path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| Uuid::new_v4().to_string());

        let native_id = doc
            .get("sessionId")
            .and_then(Value::as_str)
            .unwrap_or(&stem)
            .to_owned();
        let start_ts = parse_ts(doc.get("startTime"));
        let last_ts = parse_ts(doc.get("lastUpdated"));
        let mut turns = Vec::new();

        if let Some(messages) = doc.get("messages").and_then(Value::as_array) {
            for msg in messages {
                let ts = parse_ts(msg.get("timestamp"));
                let mtype = msg.get("type").and_then(Value::as_str).unwrap_or("");
                let content = msg
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                match mtype {
                    "user" => {
                        if !content.trim().is_empty() {
                            turns.push(Turn::User {
                                text: content,
                                attachments: Vec::new(),
                                timestamp: ts,
                            });
                        }
                    }
                    "gemini" => {
                        // Drop `thoughtSignature`; keep plain-text thought summary if present.
                        let reasoning_summary = msg
                            .get("thoughts")
                            .and_then(Value::as_array)
                            .and_then(|arr| {
                                let parts: Vec<&str> = arr
                                    .iter()
                                    .filter_map(|t| {
                                        t.get("description")
                                            .or_else(|| t.get("subject"))
                                            .and_then(Value::as_str)
                                    })
                                    .collect();
                                (!parts.is_empty()).then(|| truncate_str(&parts.join(" — "), 240))
                            });
                        if !content.trim().is_empty() {
                            turns.push(Turn::Assistant {
                                text: content,
                                reasoning_summary,
                                model: msg.get("model").and_then(Value::as_str).map(str::to_owned),
                                timestamp: ts,
                            });
                        }
                        if let Some(calls) = msg.get("toolCalls").and_then(Value::as_array) {
                            for c in calls {
                                let call_id =
                                    c.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
                                let raw_name = c
                                    .get("name")
                                    .and_then(Value::as_str)
                                    .unwrap_or("unknown")
                                    .to_owned();
                                let args = c.get("args").cloned().unwrap_or(Value::Null);
                                turns.push(Turn::ToolCall {
                                    call_id: call_id.clone(),
                                    tool: ToolKind::classify(&raw_name),
                                    raw_name,
                                    args,
                                    timestamp: ts,
                                });
                                if let Some(res) = c.get("result") {
                                    let output =
                                        res.as_str().map(str::to_owned).unwrap_or_else(|| {
                                            serde_json::to_string(res).unwrap_or_default()
                                        });
                                    let is_error = c
                                        .get("status")
                                        .and_then(Value::as_str)
                                        .is_some_and(|s| s.eq_ignore_ascii_case("error"));
                                    turns.push(Turn::ToolResult {
                                        call_id,
                                        output,
                                        exit_code: None,
                                        is_error,
                                        truncated: false,
                                        timestamp: ts,
                                    });
                                }
                            }
                        }
                    }
                    "info" if !content.trim().is_empty() => {
                        turns.push(Turn::SystemNote {
                            text: content,
                            timestamp: ts,
                        });
                    }
                    _ => {}
                }
            }
        }

        let workdir = workdir_hint.unwrap_or(".").to_owned();
        let title = doc
            .get("title")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| title_from_turns(&turns, &format!("Gemini {stem}")));
        let now = Utc::now();
        let mut session = CanonicalSession::new(title, workdir, "gemini");
        session.created_at = start_ts.unwrap_or(now);
        session.updated_at = last_ts.unwrap_or(now);
        session.native_ids.insert("gemini".into(), native_id);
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
        let phash = gemini_project_hash(&session.workdir);
        let dir = env.gemini_dir().join("tmp").join(&phash).join("chats");
        fs::create_dir_all(&dir)?;
        let out_path = dir.join(format!("session-{native_id}.json"));

        // Pair ToolCall with subsequent ToolResult by call_id so Gemini's embedded `toolCalls` array is accurate.
        let mut results_by_id: BTreeMap<String, (&str, bool)> = BTreeMap::new();
        for t in &session.turns {
            if let Turn::ToolResult {
                call_id,
                output,
                is_error,
                ..
            } = t
            {
                results_by_id.insert(call_id.clone(), (output.as_str(), *is_error));
            }
        }

        let mut messages = Vec::new();
        for turn in &session.turns {
            let id = Uuid::new_v4().to_string();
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

            match turn {
                Turn::User { text, .. } => messages.push(json!({
                    "id": id,
                    "timestamp": ts,
                    "type": "user",
                    "content": text,
                })),
                Turn::Assistant { text, model, .. } => messages.push(json!({
                    "id": id,
                    "timestamp": ts,
                    "type": "gemini",
                    "model": model.as_deref().unwrap_or("gemini-2.5-pro"),
                    "content": text,
                })),
                Turn::ToolCall {
                    call_id,
                    tool,
                    raw_name,
                    args,
                    ..
                } => {
                    let (result_text, is_err) =
                        results_by_id.get(call_id).copied().unwrap_or(("", false));
                    if let Some(mapped) = gemini_tool_name(*tool) {
                        messages.push(json!({
                            "id": id,
                            "timestamp": ts,
                            "type": "gemini",
                            "content": "",
                            "toolCalls": [{
                                "id": call_id,
                                "name": mapped,
                                "args": args,
                                "result": result_text,
                                "status": if is_err { "error" } else { "success" },
                            }]
                        }));
                    } else {
                        messages.push(json!({
                            "id": id,
                            "timestamp": ts,
                            "type": "info",
                            "content": format!(
                                "[Prior harness tool `{raw_name}` args={} -> {}]",
                                truncate_str(&serde_json::to_string(args).unwrap_or_default(), 200),
                                truncate_str(result_text, 400)
                            ),
                        }));
                    }
                }
                Turn::ToolResult { .. } => {
                    // Already attached to its ToolCall above.
                }
                Turn::SystemNote { text, .. } => messages.push(json!({
                    "id": id,
                    "timestamp": ts,
                    "type": "info",
                    "content": text,
                })),
                Turn::CompactionSummary { summary, .. } => messages.push(json!({
                    "id": id,
                    "timestamp": ts,
                    "type": "info",
                    "content": format!("[Prior summary]: {summary}"),
                })),
            }
        }

        let payload = json!({
            "sessionId": native_id,
            "projectHash": phash,
            "title": session.title,
            "startTime": session.created_at.to_rfc3339(),
            "lastUpdated": session.updated_at.to_rfc3339(),
            "messages": messages,
        });
        fs::write(&out_path, serde_json::to_vec_pretty(&payload)?)?;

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
            .find(|p| p.extension().and_then(|e| e.to_str()) == Some("json"));
        let Some(src) = src else {
            return Ok(None);
        };
        let phash = gemini_project_hash(&session.workdir);
        let dst_dir = env.gemini_dir().join("tmp").join(phash).join("chats");
        fs::create_dir_all(&dst_dir)?;
        let dst = dst_dir.join(format!("session-{native_id}.json"));
        fs::copy(&src, &dst)?;
        Ok(Some(dst))
    }

    fn launch_new(&self, binary: &str, workdir: &Path, env: &HarnessEnv) -> LaunchSpec {
        LaunchSpec {
            harness: "gemini".into(),
            account: env.account_name().map(str::to_owned),
            binary: binary.to_owned(),
            args: Vec::new(),
            workdir: workdir.to_path_buf(),
            env: env.launch_env("gemini"),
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
            harness: "gemini".into(),
            account: env.account_name().map(str::to_owned),
            binary: binary.to_owned(),
            args,
            workdir: workdir.to_path_buf(),
            env: env.launch_env("gemini"),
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
        let phash = gemini_project_hash(&workdir.to_string_lossy());
        let dir = env.gemini_dir().join("tmp").join(phash).join("chats");
        if !dir.is_dir() {
            return Ok(None);
        }
        let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            if let Ok(mtime) = entry.metadata().and_then(|m| m.modified())
                && best.as_ref().is_none_or(|(t, _)| mtime > *t)
            {
                best = Some((mtime, path));
            }
        }
        if let Some((_, p)) = best {
            let id = fs::read_to_string(&p)
                .ok()
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                .and_then(|v| v.get("sessionId")?.as_str().map(str::to_owned))
                .unwrap_or_else(|| {
                    p.file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default()
                });
            return Ok(Some((id, p)));
        }
        Ok(None)
    }
}
