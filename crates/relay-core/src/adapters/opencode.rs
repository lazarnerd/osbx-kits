//! OpenCode adapter (`~/.local/share/opencode/storage/` JSON layout and single-file export JSON).

use crate::Result;
use crate::adapters::{HarnessAdapter, HarnessEnv, LaunchSpec, NativeExport, title_from_turns};
use crate::ir::{CanonicalSession, ToolKind, Turn, truncate_str};
use crate::store::project_hash;
use chrono::{DateTime, TimeZone, Utc};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Adapter for OpenCode.
pub struct OpenCodeAdapter;

fn opencode_tool_name(kind: ToolKind) -> Option<&'static str> {
    match kind {
        ToolKind::ReadFile => Some("read"),
        ToolKind::EditFile => Some("edit"),
        ToolKind::WriteFile => Some("write"),
        ToolKind::Shell => Some("bash"),
        ToolKind::Search => Some("grep"),
        ToolKind::Web => Some("webfetch"),
        ToolKind::Other => None,
    }
}

fn parse_epoch_ms(v: Option<&Value>) -> Option<DateTime<Utc>> {
    let ms = v?.as_i64()?;
    Utc.timestamp_millis_opt(ms).single()
}

impl HarnessAdapter for OpenCodeAdapter {
    fn id(&self) -> &'static str {
        "opencode"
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

        let info = doc.get("info").unwrap_or(&doc);
        let native_id = info
            .get("id")
            .and_then(Value::as_str)
            .unwrap_or(&stem)
            .to_owned();
        let workdir = info
            .get("directory")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| workdir_hint.map(str::to_owned))
            .unwrap_or_else(|| ".".to_owned());
        let created = info
            .get("time")
            .and_then(|t| parse_epoch_ms(t.get("created")))
            .unwrap_or_else(Utc::now);
        let updated = info
            .get("time")
            .and_then(|t| parse_epoch_ms(t.get("updated")))
            .unwrap_or(created);

        let mut turns = Vec::new();
        if let Some(messages) = doc.get("messages").and_then(Value::as_array) {
            for msg in messages {
                let minfo = msg.get("info").unwrap_or(msg);
                let role = minfo.get("role").and_then(Value::as_str).unwrap_or("");
                let model = minfo
                    .get("modelID")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let ts = minfo
                    .get("time")
                    .and_then(|t| parse_epoch_ms(t.get("created")));
                let parts = msg
                    .get("parts")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();

                let mut text_parts = Vec::new();
                let mut reasoning_summary = None;
                let mut tool_turns = Vec::new();

                for part in parts {
                    match part.get("type").and_then(Value::as_str).unwrap_or("") {
                        "text" => {
                            if let Some(t) = part.get("text").and_then(Value::as_str)
                                && !t.trim().is_empty()
                            {
                                text_parts.push(t.to_owned());
                            }
                        }
                        "reasoning" => {
                            if reasoning_summary.is_none()
                                && let Some(t) = part.get("text").and_then(Value::as_str)
                                && !t.trim().is_empty()
                            {
                                reasoning_summary = Some(truncate_str(t.trim(), 240));
                            }
                        }
                        "tool" => {
                            let call_id = part
                                .get("callID")
                                .or_else(|| part.get("id"))
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_owned();
                            let raw_name = part
                                .get("tool")
                                .and_then(Value::as_str)
                                .unwrap_or("unknown")
                                .to_owned();
                            let state = part.get("state").unwrap_or(&Value::Null);
                            let args = state.get("input").cloned().unwrap_or(Value::Null);
                            tool_turns.push(Turn::ToolCall {
                                call_id: call_id.clone(),
                                tool: ToolKind::classify(&raw_name),
                                raw_name,
                                args,
                                timestamp: ts,
                            });
                            if let Some(out) = state.get("output").and_then(Value::as_str) {
                                let is_error = state
                                    .get("status")
                                    .and_then(Value::as_str)
                                    .is_some_and(|s| s == "error");
                                tool_turns.push(Turn::ToolResult {
                                    call_id,
                                    output: out.to_owned(),
                                    exit_code: None,
                                    is_error,
                                    truncated: false,
                                    timestamp: ts,
                                });
                            }
                        }
                        _ => {}
                    }
                }

                if !text_parts.is_empty() {
                    match role {
                        "user" => turns.push(Turn::User {
                            text: text_parts.join("\n"),
                            attachments: Vec::new(),
                            timestamp: ts,
                        }),
                        "assistant" => turns.push(Turn::Assistant {
                            text: text_parts.join("\n"),
                            reasoning_summary,
                            model,
                            timestamp: ts,
                        }),
                        _ => {}
                    }
                }
                turns.extend(tool_turns);
            }
        }

        let title = info
            .get("title")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| title_from_turns(&turns, &format!("OpenCode {stem}")));

        let mut session = CanonicalSession::new(title, workdir, "opencode");
        session.created_at = created;
        session.updated_at = updated;
        session.native_ids.insert("opencode".into(), native_id);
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
            .unwrap_or_else(|| format!("ses_{}", Uuid::new_v4().simple()));
        let phash = project_hash(&session.workdir);
        let dir = env.opencode_storage_dir().join("session").join(&phash);
        fs::create_dir_all(&dir)?;
        let out_path = dir.join(format!("{native_id}.json"));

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
            let msg_id = format!("msg_{}", Uuid::new_v4().simple());
            let created_ms = match turn {
                Turn::User { timestamp, .. }
                | Turn::Assistant { timestamp, .. }
                | Turn::ToolCall { timestamp, .. }
                | Turn::ToolResult { timestamp, .. }
                | Turn::SystemNote { timestamp, .. }
                | Turn::CompactionSummary { timestamp, .. } => {
                    timestamp.unwrap_or(session.updated_at).timestamp_millis()
                }
            };

            match turn {
                Turn::User { text, .. } => messages.push(json!({
                    "info": {
                        "id": msg_id,
                        "sessionID": native_id,
                        "role": "user",
                        "time": { "created": created_ms },
                    },
                    "parts": [{ "type": "text", "text": text }],
                })),
                Turn::Assistant { text, model, .. } => messages.push(json!({
                    "info": {
                        "id": msg_id,
                        "sessionID": native_id,
                        "role": "assistant",
                        "modelID": model.as_deref().unwrap_or("default"),
                        "time": { "created": created_ms },
                    },
                    "parts": [{ "type": "text", "text": text }],
                })),
                Turn::ToolCall {
                    call_id,
                    tool,
                    raw_name,
                    args,
                    ..
                } => {
                    let (out_str, is_err) =
                        results_by_id.get(call_id).copied().unwrap_or(("", false));
                    if let Some(mapped) = opencode_tool_name(*tool) {
                        messages.push(json!({
                            "info": {
                                "id": msg_id,
                                "sessionID": native_id,
                                "role": "assistant",
                                "time": { "created": created_ms },
                            },
                            "parts": [{
                                "type": "tool",
                                "callID": call_id,
                                "tool": mapped,
                                "state": {
                                    "status": if is_err { "error" } else { "completed" },
                                    "input": args,
                                    "output": out_str,
                                }
                            }],
                        }));
                    } else {
                        messages.push(json!({
                            "info": {
                                "id": msg_id,
                                "sessionID": native_id,
                                "role": "assistant",
                                "time": { "created": created_ms },
                            },
                            "parts": [{
                                "type": "text",
                                "text": format!(
                                    "[Prior harness tool `{raw_name}` args={} -> {}]",
                                    truncate_str(&serde_json::to_string(args).unwrap_or_default(), 200),
                                    truncate_str(out_str, 400)
                                )
                            }],
                        }));
                    }
                }
                Turn::ToolResult { .. } => {}
                Turn::SystemNote { text, .. } => messages.push(json!({
                    "info": {
                        "id": msg_id,
                        "sessionID": native_id,
                        "role": "user",
                        "time": { "created": created_ms },
                    },
                    "parts": [{ "type": "text", "text": format!("[Relay note]: {text}") }],
                })),
                Turn::CompactionSummary { summary, .. } => messages.push(json!({
                    "info": {
                        "id": msg_id,
                        "sessionID": native_id,
                        "role": "assistant",
                        "time": { "created": created_ms },
                    },
                    "parts": [{ "type": "text", "text": format!("[Prior summary]: {summary}") }],
                })),
            }
        }

        let payload = json!({
            "info": {
                "id": native_id,
                "title": session.title,
                "directory": session.workdir,
                "time": {
                    "created": session.created_at.timestamp_millis(),
                    "updated": session.updated_at.timestamp_millis(),
                }
            },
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
        let phash = project_hash(&session.workdir);
        let dst_dir = env.opencode_storage_dir().join("session").join(phash);
        fs::create_dir_all(&dst_dir)?;
        let dst = dst_dir.join(format!("{native_id}.json"));
        fs::copy(&src, &dst)?;
        Ok(Some(dst))
    }

    fn launch_new(&self, binary: &str, workdir: &Path, env: &HarnessEnv) -> LaunchSpec {
        LaunchSpec {
            harness: "opencode".into(),
            account: env.account_name().map(str::to_owned),
            binary: binary.to_owned(),
            args: Vec::new(),
            workdir: workdir.to_path_buf(),
            env: env.launch_env("opencode"),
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
            Some(id) => vec!["--session".into(), id.to_owned()],
            None => Vec::new(),
        };
        LaunchSpec {
            harness: "opencode".into(),
            account: env.account_name().map(str::to_owned),
            binary: binary.to_owned(),
            args,
            workdir: workdir.to_path_buf(),
            env: env.launch_env("opencode"),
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
        let phash = project_hash(&workdir.to_string_lossy());
        let dir = env.opencode_storage_dir().join("session").join(phash);
        if !dir.is_dir() {
            return Ok(None);
        }
        let mut best: Option<(std::time::SystemTime, String, PathBuf)> = None;
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let p = entry.path();
            if p.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            if let Ok(mtime) = entry.metadata().and_then(|m| m.modified()) {
                let id = p
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                if best.as_ref().is_none_or(|(t, _, _)| mtime > *t) {
                    best = Some((mtime, id, p));
                }
            }
        }
        Ok(best.map(|(_, id, p)| (id, p)))
    }
}
