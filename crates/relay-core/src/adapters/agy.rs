//! Google Antigravity CLI (`agy`) adapter.
//!
//! - **Import:** reads Antigravity native SQLite conversations
//!   (`~/.gemini/antigravity-cli/conversations/<conv-id>.db`), brain transcript logs
//!   (`~/.gemini/antigravity-cli/brain/<conv-id>/.system_generated/logs/transcript_full.jsonl` or
//!   `transcript.jsonl`), or Antigravity Desktop/IDE equivalents under `~/.gemini/antigravity/`,
//!   plus optional Markdown artifacts (`implementation_plan.md`, `task.md`, `walkthrough.md`).
//! - **Export / Cross-harness resume:** compiles the canonical IR directly into a native
//!   Antigravity SQLite trajectory database (`~/.gemini/antigravity-cli/conversations/<conv-id>.db`,
//!   `PRAGMA user_version = 1`) with native `USER_INPUT` and `PLANNER_RESPONSE` protobuf steps and
//!   launches `agy --conversation <conv-id>`, so `agy` natively restores the conversation history
//!   without injecting a Markdown handoff-seed prompt.

use crate::Result;
use crate::adapters::{HarnessAdapter, HarnessEnv, LaunchSpec, NativeExport, title_from_turns};
use crate::ir::{CanonicalSession, ToolKind, Turn, truncate_str};
use chrono::{DateTime, TimeZone, Utc};
use rusqlite::{Connection, OpenFlags, params};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use uuid::Uuid;

/// Maximum inline prompt length if launching `agy` in handoff-seed fallback mode.
const MAX_INLINE_PROMPT_BYTES: usize = 60_000;

/// Antigravity protobuf step type constants (from `CortexStepType`).
const STEP_TYPE_USER_INPUT: i64 = 14;
const STEP_TYPE_PLANNER_RESPONSE: i64 = 15;
/// Antigravity protobuf step status `DONE`.
const STEP_STATUS_DONE: i64 = 3;
/// Antigravity protobuf step source constants (`MODEL = 2`, `USER_EXPLICIT = 4`).
const STEP_SOURCE_MODEL: u64 = 2;
const STEP_SOURCE_USER_EXPLICIT: u64 = 4;
/// Antigravity CLI `trajectory_meta` constants (`trajectory_type = 4`, `source = 17`).
const CLI_TRAJECTORY_TYPE: i64 = 4;
const CLI_TRAJECTORY_SOURCE: i64 = 17;

const AGY_DB_SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS `trajectory_meta` (`trajectory_id` text,`cascade_id` text,`trajectory_type` integer,`source` integer,PRIMARY KEY (`trajectory_id`));
CREATE TABLE IF NOT EXISTS `steps` (`idx` integer,`step_type` integer NOT NULL DEFAULT 0,`status` integer NOT NULL DEFAULT 0,`has_subtrajectory` numeric NOT NULL DEFAULT false,`metadata` blob,`error_details` blob,`permissions` blob,`task_details` blob,`render_info` blob,`step_payload` blob,`step_format` integer NOT NULL DEFAULT 0,PRIMARY KEY (`idx`));
CREATE INDEX IF NOT EXISTS `idx_steps_status` ON `steps`(`status`);
CREATE INDEX IF NOT EXISTS `idx_steps_step_type` ON `steps`(`step_type`);
CREATE TABLE IF NOT EXISTS `gen_metadata` (`idx` integer,`data` blob,`size` integer NOT NULL DEFAULT 0,PRIMARY KEY (`idx`));
CREATE TABLE IF NOT EXISTS `executor_metadata` (`idx` integer,`data` blob,PRIMARY KEY (`idx`));
CREATE TABLE IF NOT EXISTS `parent_references` (`idx` integer,`data` blob,PRIMARY KEY (`idx`));
CREATE TABLE IF NOT EXISTS `trajectory_metadata_blob` (`id` text DEFAULT "main",`data` blob,PRIMARY KEY (`id`));
CREATE TABLE IF NOT EXISTS `battle_mode_infos` (`idx` integer,`data` blob,PRIMARY KEY (`idx`));
"#;

/// Adapter for Google's Antigravity CLI (`agy`).
pub struct AgyAdapter;

// ---- Minimal Protobuf wire encoder / decoder ---------------------------------------------------

fn pb_encode_varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(byte);
            break;
        }
        out.push(byte | 0x80);
    }
}

fn pb_push_varint(out: &mut Vec<u8>, field: u32, v: u64) {
    pb_encode_varint(out, (field as u64) << 3);
    pb_encode_varint(out, v);
}

fn pb_push_bytes(out: &mut Vec<u8>, field: u32, data: &[u8]) {
    pb_encode_varint(out, ((field as u64) << 3) | 2);
    pb_encode_varint(out, data.len() as u64);
    out.extend_from_slice(data);
}

fn pb_push_str(out: &mut Vec<u8>, field: u32, s: &str) {
    pb_push_bytes(out, field, s.as_bytes());
}

fn pb_encode_timestamp(ts: DateTime<Utc>) -> Vec<u8> {
    let mut buf = Vec::with_capacity(16);
    let secs = ts.timestamp().max(0) as u64;
    let nanos = ts.timestamp_subsec_nanos() as u64;
    pb_push_varint(&mut buf, 1, secs);
    if nanos > 0 {
        pb_push_varint(&mut buf, 2, nanos);
    }
    buf
}

fn pb_decode_varint(buf: &[u8], pos: &mut usize) -> Option<u64> {
    let mut val = 0u64;
    let mut shift = 0u32;
    while *pos < buf.len() {
        let b = buf[*pos];
        *pos += 1;
        val |= ((b & 0x7f) as u64).checked_shl(shift)?;
        if b & 0x80 == 0 {
            return Some(val);
        }
        shift += 7;
        if shift >= 64 {
            return None;
        }
    }
    None
}

enum PbField<'a> {
    Varint(u64),
    Bytes(&'a [u8]),
}

fn pb_iter_fields(buf: &[u8]) -> Vec<(u32, PbField<'_>)> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < buf.len() {
        let Some(tag) = pb_decode_varint(buf, &mut pos) else {
            break;
        };
        let field = (tag >> 3) as u32;
        let wt = tag & 7;
        if field == 0 {
            break;
        }
        match wt {
            0 => {
                let Some(v) = pb_decode_varint(buf, &mut pos) else {
                    break;
                };
                out.push((field, PbField::Varint(v)));
            }
            1 => {
                if pos + 8 > buf.len() {
                    break;
                }
                pos += 8;
            }
            2 => {
                let Some(len) = pb_decode_varint(buf, &mut pos) else {
                    break;
                };
                let len = len as usize;
                if pos + len > buf.len() {
                    break;
                }
                out.push((field, PbField::Bytes(&buf[pos..pos + len])));
                pos += len;
            }
            5 => {
                if pos + 4 > buf.len() {
                    break;
                }
                pos += 4;
            }
            _ => break,
        }
    }
    out
}

fn pb_decode_timestamp(buf: &[u8]) -> Option<DateTime<Utc>> {
    let mut secs: i64 = 0;
    let mut nanos: u32 = 0;
    for (f, val) in pb_iter_fields(buf) {
        if let PbField::Varint(v) = val {
            match f {
                1 => secs = v as i64,
                2 => nanos = v as u32,
                _ => {}
            }
        }
    }
    (secs > 0).then(|| Utc.timestamp_opt(secs, nanos).single())?
}

fn pb_decode_step_created_at(meta: &[u8]) -> Option<DateTime<Utc>> {
    for (f, val) in pb_iter_fields(meta) {
        if f == 1
            && let PbField::Bytes(ts_bytes) = val
        {
            return pb_decode_timestamp(ts_bytes);
        }
    }
    None
}

fn pb_decode_workspace_path(tmb: &[u8]) -> Option<String> {
    for (f, val) in pb_iter_fields(tmb) {
        if f == 7
            && let PbField::Bytes(b) = val
            && let Ok(uri) = std::str::from_utf8(b)
            && let Some(path) = uri.strip_prefix("file://")
            && !path.is_empty()
        {
            return Some(path.to_owned());
        }
        if f == 1
            && let PbField::Bytes(ws) = val
        {
            for (wf, wv) in pb_iter_fields(ws) {
                if wf == 1
                    && let PbField::Bytes(b) = wv
                    && let Ok(uri) = std::str::from_utf8(b)
                    && let Some(path) = uri.strip_prefix("file://")
                    && !path.is_empty()
                {
                    return Some(path.to_owned());
                }
            }
        }
    }
    None
}

fn pb_encode_step_metadata(
    ts: DateTime<Utc>,
    source: u64,
    trajectory_id: &str,
    step_idx: u64,
    cascade_id: &str,
) -> Vec<u8> {
    let mut meta = Vec::with_capacity(128);
    let ts_pb = pb_encode_timestamp(ts);
    pb_push_bytes(&mut meta, 1, &ts_pb);
    pb_push_varint(&mut meta, 3, source);
    pb_push_bytes(&mut meta, 8, &ts_pb);

    let mut step_ref = Vec::with_capacity(96);
    pb_push_str(&mut step_ref, 1, trajectory_id);
    pb_push_varint(&mut step_ref, 2, step_idx);
    pb_push_str(&mut step_ref, 4, cascade_id);
    pb_push_bytes(&mut meta, 20, &step_ref);
    meta
}

fn pb_encode_user_input_step(
    ts: DateTime<Utc>,
    trajectory_id: &str,
    step_idx: u64,
    cascade_id: &str,
    text: &str,
) -> (Vec<u8>, Vec<u8>) {
    let meta = pb_encode_step_metadata(
        ts,
        STEP_SOURCE_USER_EXPLICIT,
        trajectory_id,
        step_idx,
        cascade_id,
    );
    let mut item = Vec::with_capacity(text.len() + 8);
    pb_push_str(&mut item, 1, text);

    let mut body = Vec::with_capacity(text.len() * 2 + 16);
    pb_push_str(&mut body, 2, text);
    pb_push_bytes(&mut body, 3, &item);

    let mut payload = Vec::with_capacity(meta.len() + body.len() + 16);
    pb_push_varint(&mut payload, 1, STEP_TYPE_USER_INPUT as u64);
    pb_push_varint(&mut payload, 4, STEP_STATUS_DONE as u64);
    pb_push_bytes(&mut payload, 5, &meta);
    pb_push_bytes(&mut payload, 19, &body);
    (meta, payload)
}

fn pb_encode_planner_response_step(
    ts: DateTime<Utc>,
    trajectory_id: &str,
    step_idx: u64,
    cascade_id: &str,
    text: &str,
) -> (Vec<u8>, Vec<u8>) {
    let meta = pb_encode_step_metadata(ts, STEP_SOURCE_MODEL, trajectory_id, step_idx, cascade_id);
    let resp_id = format!("relay_{step_idx}");

    let mut body = Vec::with_capacity(text.len() * 2 + 32);
    pb_push_str(&mut body, 1, text);
    pb_push_str(&mut body, 6, &resp_id);
    pb_push_str(&mut body, 8, text);

    let mut payload = Vec::with_capacity(meta.len() + body.len() + 16);
    pb_push_varint(&mut payload, 1, STEP_TYPE_PLANNER_RESPONSE as u64);
    pb_push_varint(&mut payload, 4, STEP_STATUS_DONE as u64);
    pb_push_bytes(&mut payload, 5, &meta);
    pb_push_bytes(&mut payload, 20, &body);
    (meta, payload)
}

fn pb_encode_trajectory_metadata_blob(
    workdir: &str,
    created_at: DateTime<Utc>,
    trajectory_id: &str,
    cascade_id: &str,
) -> Vec<u8> {
    let ws_uri = if workdir.starts_with("file://") {
        workdir.to_owned()
    } else {
        format!("file://{workdir}")
    };
    let mut ws_msg = Vec::with_capacity(ws_uri.len() + 8);
    pb_push_str(&mut ws_msg, 1, &ws_uri);

    let mut tmb = Vec::with_capacity(ws_uri.len() * 2 + 128);
    pb_push_bytes(&mut tmb, 1, &ws_msg);
    pb_push_bytes(&mut tmb, 2, &pb_encode_timestamp(created_at));
    pb_push_str(&mut tmb, 3, trajectory_id);
    pb_push_str(&mut tmb, 6, cascade_id);
    pb_push_str(&mut tmb, 7, &ws_uri);
    tmb
}

fn remove_db_sidecars(db_path: &Path) {
    for suffix in ["-wal", "-shm"] {
        let mut sidecar = db_path.as_os_str().to_os_string();
        sidecar.push(suffix);
        let _ = fs::remove_file(PathBuf::from(sidecar));
    }
}

fn invalidate_summary_cache(state_dir: &Path, cascade_id: &str) {
    let summary_db = state_dir.join("conversation_summaries.db");
    if !summary_db.is_file() {
        return;
    }
    if let Ok(conn) = Connection::open(&summary_db) {
        let _ = conn.execute(
            "DELETE FROM conversation_summaries WHERE conversation_id = ?1",
            params![cascade_id],
        );
        let _ = conn.execute(
            "DELETE FROM conversations_fts WHERE conversation_id = ?1",
            params![cascade_id],
        );
    }
}

fn db_effective_mtime(db_path: &Path) -> Option<SystemTime> {
    let mut best = fs::metadata(db_path).ok()?.modified().ok();
    let mut wal = db_path.as_os_str().to_os_string();
    wal.push("-wal");
    if let Ok(wm) = fs::metadata(PathBuf::from(wal)).and_then(|m| m.modified())
        && best.is_none_or(|b| wm > b)
    {
        best = Some(wm);
    }
    best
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

fn append_brain_artifacts(brain_dir: &Path, turns: &mut Vec<Turn>, last_ts: Option<DateTime<Utc>>) {
    for artifact in ["implementation_plan.md", "task.md", "walkthrough.md"] {
        let p = brain_dir.join(artifact);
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

fn import_transcript_jsonl(
    transcript_path: &Path,
    brain_dir: Option<&Path>,
    conv_id: String,
    workdir_hint: Option<&str>,
) -> Result<CanonicalSession> {
    let raw = fs::read_to_string(transcript_path)?;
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

    if let Some(bdir) = brain_dir {
        append_brain_artifacts(bdir, &mut turns, last_ts);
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

fn import_sqlite_db(db_path: &Path, workdir_hint: Option<&str>) -> Result<CanonicalSession> {
    let conn = Connection::open_with_flags(db_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let stem = db_path
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| Uuid::new_v4().to_string());

    let conv_id: String = conn
        .query_row(
            "SELECT cascade_id FROM trajectory_meta LIMIT 1",
            [],
            |row| row.get(0),
        )
        .ok()
        .filter(|s: &String| !s.trim().is_empty())
        .unwrap_or(stem);

    // If a sibling brain/<conv_id> transcript exists and has at least as many steps or richer tool
    // details, prefer it while still preserving workdir from the DB if not hinted.
    let db_workdir: Option<String> = conn
        .query_row(
            "SELECT data FROM trajectory_metadata_blob WHERE id = 'main' LIMIT 1",
            [],
            |row| row.get::<_, Vec<u8>>(0),
        )
        .ok()
        .and_then(|blob| pb_decode_workspace_path(&blob));

    let effective_workdir_hint = workdir_hint.or(db_workdir.as_deref());
    let sibling_brain = db_path
        .parent()
        .and_then(Path::parent)
        .map(|state_dir| state_dir.join("brain").join(&conv_id));

    let mut turns = Vec::new();
    let mut first_ts: Option<DateTime<Utc>> = None;
    let mut last_ts: Option<DateTime<Utc>> = None;

    let mut stmt =
        conn.prepare("SELECT step_type, metadata, step_payload FROM steps ORDER BY idx ASC")?;
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, i64>(0)?,
            row.get::<_, Option<Vec<u8>>>(1)?,
            row.get::<_, Option<Vec<u8>>>(2)?,
        ))
    })?;

    for row in rows {
        let (step_type, meta_opt, payload_opt) = row?;
        let ts = meta_opt.as_deref().and_then(pb_decode_step_created_at);
        if let Some(t) = ts {
            if first_ts.is_none() {
                first_ts = Some(t);
            }
            last_ts = Some(t);
        }
        let Some(payload) = payload_opt else {
            continue;
        };

        match step_type {
            STEP_TYPE_USER_INPUT => {
                let mut text = None;
                for (f, val) in pb_iter_fields(&payload) {
                    if f == 19
                        && let PbField::Bytes(body) = val
                    {
                        for (bf, bv) in pb_iter_fields(body) {
                            if bf == 2
                                && let PbField::Bytes(s) = bv
                                && let Ok(st) = std::str::from_utf8(s)
                                && !st.trim().is_empty()
                            {
                                text = Some(clean_user_input(st));
                                break;
                            }
                            if text.is_none()
                                && bf == 3
                                && let PbField::Bytes(item) = bv
                            {
                                for (itf, itv) in pb_iter_fields(item) {
                                    if itf == 1
                                        && let PbField::Bytes(s) = itv
                                        && let Ok(st) = std::str::from_utf8(s)
                                        && !st.trim().is_empty()
                                    {
                                        text = Some(clean_user_input(st));
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
                if let Some(t) = text
                    && !t.is_empty()
                {
                    turns.push(Turn::User {
                        text: t,
                        attachments: Vec::new(),
                        timestamp: ts,
                    });
                }
            }
            STEP_TYPE_PLANNER_RESPONSE => {
                let mut text = None;
                let mut thinking = None;
                for (f, val) in pb_iter_fields(&payload) {
                    if f == 20
                        && let PbField::Bytes(body) = val
                    {
                        for (bf, bv) in pb_iter_fields(body) {
                            if (bf == 1 || (bf == 8 && text.is_none()))
                                && let PbField::Bytes(s) = bv
                                && let Ok(st) = std::str::from_utf8(s)
                                && !st.trim().is_empty()
                            {
                                text = Some(st.to_owned());
                            } else if bf == 3
                                && thinking.is_none()
                                && let PbField::Bytes(s) = bv
                                && let Ok(st) = std::str::from_utf8(s)
                                && !st.trim().is_empty()
                            {
                                thinking = Some(truncate_str(st.trim(), 240));
                            }
                        }
                    }
                }
                if let Some(t) = text {
                    turns.push(Turn::Assistant {
                        text: t,
                        reasoning_summary: thinking,
                        model: None,
                        timestamp: ts,
                    });
                }
            }
            _ => {}
        }
    }

    if let Some(bdir) = sibling_brain.as_deref().filter(|p| p.is_dir()) {
        if let Some(transcript) = brain_transcript_path(bdir)
            && let Ok(from_transcript) = import_transcript_jsonl(
                &transcript,
                Some(bdir),
                conv_id.clone(),
                effective_workdir_hint,
            )
            && from_transcript.message_count() >= turns.len()
        {
            return Ok(from_transcript);
        }
        append_brain_artifacts(bdir, &mut turns, last_ts);
    }

    let workdir = effective_workdir_hint.unwrap_or(".").to_owned();
    let title = title_from_turns(&turns, &format!("Antigravity {conv_id}"));
    let now = Utc::now();
    let mut session = CanonicalSession::new(title, workdir, "agy");
    session.created_at = first_ts.unwrap_or(now);
    session.updated_at = last_ts.unwrap_or(now);
    session.native_ids.insert("agy".into(), conv_id);
    session.turns = turns;
    Ok(session)
}

impl HarnessAdapter for AgyAdapter {
    fn id(&self) -> &'static str {
        "agy"
    }

    fn supports_native_export(&self) -> bool {
        true
    }

    fn import_native(
        &self,
        native_path: &Path,
        workdir_hint: Option<&str>,
    ) -> Result<CanonicalSession> {
        if native_path.is_file() && native_path.extension().and_then(|e| e.to_str()) == Some("db") {
            return import_sqlite_db(native_path, workdir_hint);
        }

        // Accept either a brain/<conv-id> directory or a transcript[_full].jsonl file directly.
        if native_path.is_dir() {
            let cid = native_path
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| Uuid::new_v4().to_string());
            // Prefer the sibling conversation DB: after `agy --conversation <id>` resumes a
            // relay-exported DB, the brain transcript only logs the newly appended steps, while
            // the DB holds the full trajectory. `import_sqlite_db` still switches to the brain
            // transcript when it is at least as complete.
            if let Some(state_dir) = native_path.parent().and_then(Path::parent) {
                let db_path = state_dir.join("conversations").join(format!("{cid}.db"));
                if db_path.is_file() {
                    return import_sqlite_db(&db_path, workdir_hint);
                }
            }
            if let Some(t) = brain_transcript_path(native_path) {
                return import_transcript_jsonl(&t, Some(native_path), cid, workdir_hint);
            }
            let fallback = native_path
                .join(".system_generated")
                .join("logs")
                .join("transcript.jsonl");
            return import_transcript_jsonl(&fallback, Some(native_path), cid, workdir_hint);
        }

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
        import_transcript_jsonl(native_path, brain.as_deref(), cid, workdir_hint)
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
        let trajectory_id = Uuid::new_v4().to_string();

        let state_dir = env.agy_dir();
        let conv_dir = state_dir.join("conversations");
        fs::create_dir_all(&conv_dir)?;
        let out_path = conv_dir.join(format!("{native_id}.db"));

        // Remove any previous SQLite files and stale summary cache rows so `agy` reconciles the
        // updated trajectory cleanly on launch.
        let _ = fs::remove_file(&out_path);
        remove_db_sidecars(&out_path);
        invalidate_summary_cache(&state_dir, &native_id);

        let conn = Connection::open(&out_path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.execute_batch(AGY_DB_SCHEMA)?;
        conn.pragma_update(None, "user_version", 1i64)?;

        conn.execute(
            "INSERT INTO trajectory_meta (trajectory_id, cascade_id, trajectory_type, source) VALUES (?1, ?2, ?3, ?4)",
            params![trajectory_id, native_id, CLI_TRAJECTORY_TYPE, CLI_TRAJECTORY_SOURCE],
        )?;

        let tmb = pb_encode_trajectory_metadata_blob(
            &session.workdir,
            session.created_at,
            &trajectory_id,
            &native_id,
        );
        conn.execute(
            "INSERT INTO trajectory_metadata_blob (id, data) VALUES ('main', ?1)",
            params![tmb],
        )?;

        // Pair tool results by call_id so tool actions executed in another harness can be
        // summarized inline inside their corresponding assistant turn.
        let mut results_by_id: BTreeMap<&str, (&str, bool)> = BTreeMap::new();
        for turn in &session.turns {
            if let Turn::ToolResult {
                call_id,
                output,
                is_error,
                ..
            } = turn
                && !call_id.is_empty()
            {
                results_by_id.insert(call_id.as_str(), (output.as_str(), *is_error));
            }
        }

        let mut step_idx: i64 = 0;
        let insert_step = |idx: &mut i64,
                           step_type: i64,
                           meta: Vec<u8>,
                           payload: Vec<u8>|
         -> Result<()> {
            conn.execute(
                    "INSERT INTO steps (idx, step_type, status, has_subtrajectory, metadata, step_payload, step_format) VALUES (?1, ?2, ?3, 0, ?4, ?5, 0)",
                    params![*idx, step_type, STEP_STATUS_DONE, meta, payload],
                )?;
            *idx += 1;
            Ok(())
        };

        let mut i = 0;
        while i < session.turns.len() {
            match &session.turns[i] {
                Turn::User { text, .. } => {
                    let ts = turn_timestamp(&session.turns[i], session.updated_at);
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        let (meta, payload) = pb_encode_user_input_step(
                            ts,
                            &trajectory_id,
                            step_idx as u64,
                            &native_id,
                            trimmed,
                        );
                        insert_step(&mut step_idx, STEP_TYPE_USER_INPUT, meta, payload)?;
                    }
                    i += 1;
                }
                Turn::SystemNote { text, .. } => {
                    let ts = turn_timestamp(&session.turns[i], session.updated_at);
                    let trimmed = text.trim();
                    if !trimmed.is_empty() {
                        let note = format!("[Relay note]: {trimmed}");
                        let (meta, payload) = pb_encode_user_input_step(
                            ts,
                            &trajectory_id,
                            step_idx as u64,
                            &native_id,
                            &note,
                        );
                        insert_step(&mut step_idx, STEP_TYPE_USER_INPUT, meta, payload)?;
                    }
                    i += 1;
                }
                Turn::CompactionSummary { summary, .. } => {
                    let ts = turn_timestamp(&session.turns[i], session.updated_at);
                    let trimmed = summary.trim();
                    if !trimmed.is_empty() {
                        let body = format!("[Earlier context summary]\n\n{trimmed}");
                        let (meta, payload) = pb_encode_planner_response_step(
                            ts,
                            &trajectory_id,
                            step_idx as u64,
                            &native_id,
                            &body,
                        );
                        insert_step(&mut step_idx, STEP_TYPE_PLANNER_RESPONSE, meta, payload)?;
                    }
                    i += 1;
                }
                Turn::Assistant { .. } | Turn::ToolCall { .. } | Turn::ToolResult { .. } => {
                    let group_ts = turn_timestamp(&session.turns[i], session.updated_at);
                    let mut tool_notes: Vec<String> = Vec::new();
                    let mut text_parts: Vec<String> = Vec::new();

                    while i < session.turns.len() {
                        match &session.turns[i] {
                            Turn::Assistant { text, .. } => {
                                if !text.trim().is_empty() {
                                    text_parts.push(text.trim().to_owned());
                                }
                                i += 1;
                            }
                            Turn::ToolCall {
                                call_id,
                                raw_name,
                                args,
                                ..
                            } => {
                                let args_preview = truncate_str(
                                    &serde_json::to_string(args).unwrap_or_default(),
                                    200,
                                );
                                let note = if let Some((out, is_err)) =
                                    results_by_id.get(call_id.as_str())
                                {
                                    let status = if *is_err { "error" } else { "ok" };
                                    format!(
                                        "- `{raw_name}` (`{args_preview}`) → ({status}) `{}`",
                                        truncate_str(out.trim(), 240)
                                    )
                                } else {
                                    format!("- `{raw_name}` (`{args_preview}`)")
                                };
                                tool_notes.push(note);
                                i += 1;
                            }
                            Turn::ToolResult { .. } => {
                                // Already paired onto its ToolCall above.
                                i += 1;
                            }
                            _ => break,
                        }
                    }

                    let mut combined = String::new();
                    if !tool_notes.is_empty() {
                        combined.push_str("Prior tool actions:\n");
                        for line in &tool_notes {
                            combined.push_str(line);
                            combined.push('\n');
                        }
                        if !text_parts.is_empty() {
                            combined.push('\n');
                        }
                    }
                    combined.push_str(&text_parts.join("\n\n"));

                    if !combined.trim().is_empty() {
                        let (meta, payload) = pb_encode_planner_response_step(
                            group_ts,
                            &trajectory_id,
                            step_idx as u64,
                            &native_id,
                            combined.trim(),
                        );
                        insert_step(&mut step_idx, STEP_TYPE_PLANNER_RESPONSE, meta, payload)?;
                    }
                }
            }
        }

        if step_idx == 0 {
            let fallback = format!(
                "[Relay resumed session {:?} (origin: {}, no prior turns recorded)]",
                session.title, session.origin_harness
            );
            let (meta, payload) = pb_encode_user_input_step(
                session.updated_at,
                &trajectory_id,
                0,
                &native_id,
                &fallback,
            );
            insert_step(&mut step_idx, STEP_TYPE_USER_INPUT, meta, payload)?;
        }

        // Checkpoint WAL into the main .db file so the exported DB is self-contained on disk.
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");

        Ok(NativeExport {
            native_id,
            native_path: out_path,
        })
    }

    fn restore_raw_snapshot(
        &self,
        _session: &CanonicalSession,
        native_id: &str,
        raw_dir: &Path,
        env: &HarnessEnv,
    ) -> Result<Option<PathBuf>> {
        // 1. Prefer the live conversation DB on disk (preserving all native daemon state).
        for state_dir in env.agy_state_dirs() {
            let db = state_dir
                .join("conversations")
                .join(format!("{native_id}.db"));
            if db.is_file() {
                return Ok(Some(db));
            }
        }
        // 2. Restore a previously saved raw `.db` snapshot back into `~/.gemini/antigravity-cli/conversations/`.
        if raw_dir.is_dir()
            && let Some(src_db) = fs::read_dir(raw_dir)?
                .flatten()
                .map(|e| e.path())
                .find(|p| p.extension().and_then(|e| e.to_str()) == Some("db"))
        {
            let state_dir = env.agy_dir();
            let dst_dir = state_dir.join("conversations");
            fs::create_dir_all(&dst_dir)?;
            let dst = dst_dir.join(format!("{native_id}.db"));
            remove_db_sidecars(&dst);
            invalidate_summary_cache(&state_dir, native_id);
            fs::copy(&src_db, &dst)?;
            return Ok(Some(dst));
        }
        // 3. Fallback: existing brain directory on disk.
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
            let cached_id = last_conversation_for_workdir(&state_dir, workdir);
            let mut best: Option<(SystemTime, bool, String, PathBuf)> = None;

            // Scan `brain/<id>` transcripts first (richest step/tool representation).
            let brain_root = state_dir.join("brain");
            if brain_root.is_dir() {
                for entry in fs::read_dir(&brain_root)? {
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
                            Some((bm, bmatch, _, _)) => {
                                mtime > *bm || (mtime == *bm && matches_workdir && !*bmatch)
                            }
                        };
                        if is_better {
                            best = Some((mtime, matches_workdir, id, dir));
                        }
                    }
                }
            }

            // Also scan `conversations/<id>.db` for conversations that don't have a brain log yet.
            let conv_root = state_dir.join("conversations");
            if conv_root.is_dir() {
                for entry in fs::read_dir(&conv_root)? {
                    let entry = entry?;
                    let db = entry.path();
                    if !db.is_file() || db.extension().and_then(|e| e.to_str()) != Some("db") {
                        continue;
                    }
                    let id = db
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    if let Some(mtime) = db_effective_mtime(&db) {
                        let matches_workdir = cached_id.as_deref() == Some(id.as_str());
                        let is_better = match &best {
                            None => true,
                            Some((bm, bmatch, bid, _)) => {
                                // Prefer brain dir when referring to the same conversation ID.
                                if bid == &id {
                                    false
                                } else {
                                    mtime > *bm || (mtime == *bm && matches_workdir && !*bmatch)
                                }
                            }
                        };
                        if is_better {
                            best = Some((mtime, matches_workdir, id, db));
                        }
                    }
                }
            }

            if let Some((_, _, id, path)) = best {
                return Ok(Some((id, path)));
            }
        }
        Ok(None)
    }
}
