//! Google Antigravity CLI (`agy`) adapter.
//!
//! - **Import:** reads Antigravity conversation transcripts
//!   (`~/.gemini/antigravity/brain/<conv-id>/.system_generated/logs/transcript.jsonl` or a direct
//!   `transcript.jsonl` file) plus optional Markdown artifacts (`implementation_plan.md`, `task.md`,
//!   `walkthrough.md`).
//! - **Export / Cross-harness resume:** Antigravity's live conversation store is daemon-managed,
//!   so `supports_native_export()` returns `false`. Cross-harness resume writes a structured
//!   handoff prompt file and launches `agy` seeded with that prompt (while same-harness resume
//!   uses `agy --conversation <id>` if available).

use crate::adapters::{HarnessAdapter, HarnessEnv, LaunchSpec, NativeExport, title_from_turns};
use crate::ir::{CanonicalSession, ToolKind, Turn, truncate_str};
use crate::{RelayError, Result};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use uuid::Uuid;

/// Adapter for Google's Antigravity CLI (`agy`).
pub struct AgyAdapter;

fn parse_ts(v: Option<&Value>) -> Option<DateTime<Utc>> {
    v.and_then(Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|dt| dt.with_timezone(&Utc))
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
        // Accept either a brain/<conv-id> directory or a transcript.jsonl file directly.
        let (transcript_path, brain_dir, conv_id) = if native_path.is_dir() {
            let t = native_path
                .join(".system_generated")
                .join("logs")
                .join("transcript.jsonl");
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

            let role = obj
                .get("role")
                .or_else(|| obj.get("type"))
                .and_then(Value::as_str)
                .unwrap_or("");
            match role {
                "user" => {
                    let text = obj
                        .get("content")
                        .or_else(|| obj.get("text"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if !text.trim().is_empty() {
                        turns.push(Turn::User {
                            text: text.to_owned(),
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
                        for c in calls {
                            let call_id =
                                c.get("id").and_then(Value::as_str).unwrap_or("").to_owned();
                            let raw_name = c
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or("unknown")
                                .to_owned();
                            let args = c
                                .get("arguments")
                                .or_else(|| c.get("args"))
                                .cloned()
                                .unwrap_or(Value::Null);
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
        let brain = env.agy_dir().join("brain").join(native_id);
        Ok(brain.is_dir().then_some(brain))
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
            args.push(prompt.to_owned());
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
        _workdir: &Path,
    ) -> Result<Option<(String, PathBuf)>> {
        let root = env.agy_dir().join("brain");
        if !root.is_dir() {
            return Ok(None);
        }
        let mut best: Option<(std::time::SystemTime, String, PathBuf)> = None;
        for entry in fs::read_dir(&root)? {
            let entry = entry?;
            let dir = entry.path();
            let transcript = dir
                .join(".system_generated")
                .join("logs")
                .join("transcript.jsonl");
            if !transcript.is_file() {
                continue;
            }
            if let Ok(mtime) = fs::metadata(&transcript).and_then(|m| m.modified()) {
                let id = dir
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                if best.as_ref().is_none_or(|(t, _, _)| mtime > *t) {
                    best = Some((mtime, id, dir));
                }
            }
        }
        Ok(best.map(|(_, id, p)| (id, p)))
    }
}
