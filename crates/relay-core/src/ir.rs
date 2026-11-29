//! Canonical intermediate representation (IR) for coding sessions, memories, instructions,
//! skills, and MCP server definitions.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use uuid::Uuid;

/// Current canonical IR schema version.
pub const SCHEMA_VERSION: u32 = 1;

/// Canonical representation of a coding session across harnesses.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CanonicalSession {
    /// IR schema version (`1`).
    pub schema_version: u32,
    /// Stable UUID for this relay session.
    pub id: String,
    /// Human-readable session title.
    pub title: String,
    /// UTC creation timestamp.
    pub created_at: DateTime<Utc>,
    /// UTC last-modified timestamp.
    pub updated_at: DateTime<Utc>,
    /// Absolute workspace / working directory path.
    pub workdir: String,
    /// Git branch active during the session, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
    /// Harness that originally created this session (`claude`, `codex`, `gemini`, `opencode`, `agy`).
    pub origin_harness: String,
    /// Most recent harness that ran this session.
    pub last_harness: String,
    /// Most recent account/subscription profile name used for this session, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_account: Option<String>,
    /// Optional user-assigned tags.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    /// Per-harness native session IDs (used for lossless same-harness resume).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub native_ids: BTreeMap<String, String>,
    /// Ordered conversation and tool turns.
    #[serde(default)]
    pub turns: Vec<Turn>,
}

impl CanonicalSession {
    /// Create a brand-new empty session for `harness` in `workdir`.
    pub fn new(
        title: impl Into<String>,
        workdir: impl Into<String>,
        harness: impl Into<String>,
    ) -> Self {
        let now = Utc::now();
        let harness = harness.into();
        Self {
            schema_version: SCHEMA_VERSION,
            id: Uuid::new_v4().to_string(),
            title: title.into(),
            created_at: now,
            updated_at: now,
            workdir: workdir.into(),
            git_branch: None,
            origin_harness: harness.clone(),
            last_harness: harness,
            last_account: None,
            tags: Vec::new(),
            native_ids: BTreeMap::new(),
            turns: Vec::new(),
        }
    }

    /// Count user + assistant conversational turns.
    pub fn message_count(&self) -> usize {
        self.turns
            .iter()
            .filter(|t| matches!(t, Turn::User { .. } | Turn::Assistant { .. }))
            .count()
    }

    /// Count tool invocations recorded in this session.
    pub fn tool_call_count(&self) -> usize {
        self.turns
            .iter()
            .filter(|t| matches!(t, Turn::ToolCall { .. }))
            .count()
    }
}

/// Normalized tool category shared across harnesses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    /// Reading a file or directory listing.
    ReadFile,
    /// Patching or editing part of an existing file.
    EditFile,
    /// Creating or overwriting a whole file.
    WriteFile,
    /// Executing a shell / terminal command.
    Shell,
    /// Searching files by content or glob pattern.
    Search,
    /// Fetching web pages or running web search.
    Web,
    /// Any harness-specific or unmapped tool (subagents, browser, plan mode, etc.).
    Other,
}

impl ToolKind {
    /// Classify a harness-specific tool name into a normalized [`ToolKind`].
    pub fn classify(raw_name: &str) -> Self {
        let lower = raw_name.to_ascii_lowercase();
        match lower.as_str() {
            "read" | "read_file" | "view_file" | "read_many_files" | "list_dir" | "ls" => {
                Self::ReadFile
            }
            "edit"
            | "multiedit"
            | "edit_file"
            | "apply_patch"
            | "replace"
            | "replace_file_content"
            | "multi_replace_file_content" => Self::EditFile,
            "write" | "write_file" | "write_to_file" | "create_file" => Self::WriteFile,
            "bash" | "shell" | "exec_command" | "run_command" | "run_shell_command"
            | "terminal" => Self::Shell,
            "grep" | "glob" | "grep_search" | "find_by_name" | "search_files" | "ripgrep" => {
                Self::Search
            }
            "webfetch" | "websearch" | "web_fetch" | "web_search" | "search_web" => Self::Web,
            _ => Self::Other,
        }
    }
}

/// File or artifact reference attached to a user turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentRef {
    /// Path or URI of the attachment.
    pub path: String,
    /// Optional MIME type or kind hint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

/// One normalized event/turn in a [`CanonicalSession`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Turn {
    /// User prompt turn.
    User {
        /// Plain text content of the user prompt.
        text: String,
        /// Optional referenced files/attachments.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<AttachmentRef>,
        /// Optional UTC timestamp.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<DateTime<Utc>>,
    },
    /// Assistant response turn.
    Assistant {
        /// Visible assistant response text.
        text: String,
        /// Optional plain-text reasoning summary (never encrypted/signed blobs).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning_summary: Option<String>,
        /// Model identifier that produced this turn, if recorded.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        /// Optional UTC timestamp.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<DateTime<Utc>>,
    },
    /// Tool invocation emitted by the assistant.
    ToolCall {
        /// Call identifier matching a subsequent [`Turn::ToolResult`].
        call_id: String,
        /// Normalized tool category.
        tool: ToolKind,
        /// Original harness-specific tool name.
        raw_name: String,
        /// Normalized key arguments (`path`, `command`, `pattern`, `query`, `content`, etc.).
        #[serde(default)]
        args: Value,
        /// Optional UTC timestamp.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<DateTime<Utc>>,
    },
    /// Output returned from a tool call.
    ToolResult {
        /// Call identifier matching the preceding [`Turn::ToolCall`].
        call_id: String,
        /// Output text returned to the model.
        output: String,
        /// Exit code for shell commands, if known.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exit_code: Option<i32>,
        /// Whether the tool reported an error.
        #[serde(default)]
        is_error: bool,
        /// Whether `output` was truncated.
        #[serde(default)]
        truncated: bool,
        /// Optional UTC timestamp.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<DateTime<Utc>>,
    },
    /// System or harness notice (hook output, mode transition, etc.).
    SystemNote {
        /// Informational text.
        text: String,
        /// Optional UTC timestamp.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<DateTime<Utc>>,
    },
    /// Compacted history summary produced by a harness.
    CompactionSummary {
        /// Summary text covering earlier turns.
        summary: String,
        /// Optional UTC timestamp.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        timestamp: Option<DateTime<Utc>>,
    },
}

/// Scope of a persisted memory entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemoryScope {
    /// Applies across all projects for this user.
    User,
    /// Scoped to a specific workspace/project.
    Project,
}

/// Canonical memory entry (YAML frontmatter + Markdown body).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryEntry {
    /// Stable slug / identifier (filename stem).
    pub slug: String,
    /// Short display name.
    pub name: String,
    /// One-line description of what this memory covers.
    #[serde(default)]
    pub description: String,
    /// User-global or project-scoped memory.
    pub scope: MemoryScope,
    /// Project workspace path when `scope == MemoryScope::Project`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_dir: Option<String>,
    /// Memory category (`user`, `feedback`, `project`, `reference`).
    #[serde(default = "default_memory_kind")]
    pub kind: String,
    /// Origin harness that authored or last modified this memory.
    #[serde(default)]
    pub source_harness: Option<String>,
    /// Markdown body.
    pub body: String,
}

fn default_memory_kind() -> String {
    "project".to_owned()
}

/// Canonical instruction document (compiled into `CLAUDE.md`, `AGENTS.md`, `GEMINI.md`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstructionDoc {
    /// Scope (`user` or `project`).
    pub scope: MemoryScope,
    /// Optional workspace path for project-scoped instructions.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project_dir: Option<String>,
    /// Markdown instructions content.
    pub content: String,
}

/// Canonical skill directory (`SKILL.md` + optional companion files).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkillEntry {
    /// Skill directory name.
    pub name: String,
    /// Short description parsed from frontmatter, if present.
    #[serde(default)]
    pub description: String,
    /// Raw `SKILL.md` contents.
    pub skill_md: String,
}

/// Transport for a canonical MCP server definition.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "transport", rename_all = "snake_case")]
pub enum McpTransport {
    /// Local stdio subprocess MCP server.
    Stdio {
        /// Executable name or path.
        command: String,
        /// Command-line arguments.
        #[serde(default)]
        args: Vec<String>,
        /// Extra environment variables.
        #[serde(default)]
        env: BTreeMap<String, String>,
    },
    /// Remote HTTP / SSE MCP endpoint.
    Remote {
        /// Endpoint URL.
        url: String,
        /// Optional HTTP headers.
        #[serde(default)]
        headers: BTreeMap<String, String>,
    },
}

/// Canonical MCP server configuration shared across harnesses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerConfig {
    /// Logical server name.
    pub name: String,
    /// Transport configuration.
    #[serde(flatten)]
    pub transport: McpTransport,
}

/// A named subscription / account profile for a coding harness (e.g., `claude` → `personal`,
/// `work`, `max-2`). Each profile isolates auth and native state in its own config directory
/// (e.g., `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, `GEMINI_CLI_HOME`) and optional environment overrides.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountProfile {
    /// Short unique name within the harness (e.g., `personal`, `work`).
    pub name: String,
    /// Target harness ID (`claude`, `codex`, `gemini`, `opencode`, `agy`).
    pub harness: String,
    /// Optional human-readable label (e.g., `Claude Max (Work)`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
    /// Optional custom config/state directory; defaults to `<accounts root>/<harness>/<name>`
    /// (`$RELAY_ACCOUNTS_HOME`, else `$RELAY_HOME/accounts`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_dir: Option<std::path::PathBuf>,
    /// Extra environment variables injected when launching under this subscription.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// Whether this subscription is the default for `harness`.
    #[serde(default)]
    pub is_default: bool,
}

/// Build the composite raw-snapshot / native-ID key for `(harness, account)`.
pub fn harness_account_key(harness: &str, account: Option<&str>) -> String {
    match account.map(str::trim).filter(|a| !a.is_empty()) {
        Some(acc) => format!("{harness}@{acc}"),
        None => harness.to_owned(),
    }
}

/// First line of every prompt produced by [`render_handoff_prompt`].
pub const HANDOFF_HEADER: &str = "# Relay Session Handoff";

/// Whether `text` is a handoff prompt rendered by [`render_handoff_prompt`], optionally wrapped by
/// the target harness (e.g. Antigravity's `<USER_REQUEST>` envelope).
pub fn is_handoff_seed(text: &str) -> bool {
    let body = text.trim_start();
    let body = body.strip_prefix("<USER_REQUEST>").unwrap_or(body);
    body.trim_start().starts_with(HANDOFF_HEADER)
}

/// Render a structured, human- and model-readable handoff prompt from a [`CanonicalSession`]
/// and relevant memories. Used for harnesses whose native session store cannot be written
/// directly (e.g., daemon-managed stores like `agy`) or as a universal fallback.
pub fn render_handoff_prompt(session: &CanonicalSession, memories: &[MemoryEntry]) -> String {
    let mut out = String::new();
    out.push_str(HANDOFF_HEADER);
    out.push_str("\n\n");
    out.push_str(&format!("- **Session ID:** `{}`\n", session.id));
    out.push_str(&format!("- **Title:** {}\n", session.title));
    out.push_str(&format!("- **Workspace:** `{}`\n", session.workdir));
    if let Some(branch) = &session.git_branch {
        out.push_str(&format!("- **Git Branch:** `{branch}`\n"));
    }
    out.push_str(&format!(
        "- **Previous Harness:** `{}` (origin: `{}`)\n\n",
        session.last_harness, session.origin_harness
    ));

    if !memories.is_empty() {
        out.push_str("## Relevant Memories\n\n");
        for m in memories {
            out.push_str(&format!(
                "### {} ({})\n{}\n\n",
                m.name,
                m.kind,
                m.body.trim()
            ));
        }
    }

    out.push_str("## Prior Conversation & Actions\n\n");
    for turn in &session.turns {
        match turn {
            Turn::User { text, .. } => {
                out.push_str(&format!("**User:**\n{}\n\n", text.trim()));
            }
            Turn::Assistant { text, .. } => {
                if !text.trim().is_empty() {
                    out.push_str(&format!("**Assistant:**\n{}\n\n", text.trim()));
                }
            }
            Turn::ToolCall {
                raw_name,
                tool,
                args,
                ..
            } => {
                let compact_args = serde_json::to_string(args).unwrap_or_default();
                let preview = truncate_str(&compact_args, 240);
                out.push_str(&format!(
                    "- *Tool call* `{raw_name}` (`{tool:?}`): `{preview}`\n"
                ));
            }
            Turn::ToolResult {
                output,
                is_error,
                exit_code,
                ..
            } => {
                let status = if *is_error {
                    "error"
                } else if let Some(code) = exit_code {
                    if *code == 0 { "ok" } else { "non-zero" }
                } else {
                    "ok"
                };
                let preview = truncate_str(output.trim(), 320);
                out.push_str(&format!("  - *Result ({status}):* `{preview}`\n"));
            }
            Turn::SystemNote { text, .. } => {
                out.push_str(&format!("> *System note:* {}\n\n", text.trim()));
            }
            Turn::CompactionSummary { summary, .. } => {
                out.push_str(&format!(
                    "### Earlier Context Summary\n{}\n\n",
                    summary.trim()
                ));
            }
        }
    }

    out.push_str(
        "Continue this session from the state above. Confirm briefly what you see and proceed.\n",
    );
    out
}

/// Truncate a string cleanly on a UTF-8 char boundary.
pub fn truncate_str(s: &str, max_chars: usize) -> String {
    let mut chars = s.chars();
    let head: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}
