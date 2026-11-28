//! Bidirectional coding-harness adapters and two-tier (same-account lossless vs.
//! cross-harness / cross-account compiled) resume orchestration.

pub mod agy;
pub mod claude;
pub mod codex;
pub mod gemini;
pub mod opencode;

use crate::ir::{AccountProfile, CanonicalSession, harness_account_key, render_handoff_prompt};
use crate::store::RelayStore;
use crate::{RelayError, Result};
use chrono::Utc;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Resolved filesystem and environment context for a harness invocation, optionally scoped to
/// a named subscription / [`AccountProfile`].
#[derive(Debug, Clone)]
pub struct HarnessEnv {
    /// User's home directory (`$HOME`).
    pub home: PathBuf,
    /// Optional selected account / subscription profile.
    pub account: Option<AccountProfile>,
    /// Resolved isolated config directory for `account`, if any.
    pub config_dir: Option<PathBuf>,
}

impl HarnessEnv {
    /// Default (non-profiled) harness environment rooted at `home`.
    pub fn system(home: impl Into<PathBuf>) -> Self {
        Self {
            home: home.into(),
            account: None,
            config_dir: None,
        }
    }

    /// Resolve a [`HarnessEnv`] for an optional [`AccountProfile`], ensuring its isolated config
    /// directory exists under `store` when an account is active.
    pub fn for_account(
        store: &RelayStore,
        home: impl Into<PathBuf>,
        account: Option<AccountProfile>,
    ) -> Result<Self> {
        let config_dir = match &account {
            Some(acc) => Some(store.ensure_account_dir(acc)?),
            None => None,
        };
        Ok(Self {
            home: home.into(),
            account,
            config_dir,
        })
    }

    /// Active subscription/account name, if any.
    pub fn account_name(&self) -> Option<&str> {
        self.account.as_ref().map(|a| a.name.as_str())
    }

    /// Effective Claude Code config directory (`CLAUDE_CONFIG_DIR` or `~/.claude`).
    pub fn claude_dir(&self) -> PathBuf {
        self.config_dir
            .clone()
            .unwrap_or_else(|| self.home.join(".claude"))
    }

    /// Effective Codex CLI home directory (`CODEX_HOME` or `~/.codex`).
    pub fn codex_dir(&self) -> PathBuf {
        self.config_dir
            .clone()
            .unwrap_or_else(|| self.home.join(".codex"))
    }

    /// Effective Gemini CLI home directory (`GEMINI_CLI_HOME` or `~/.gemini`).
    pub fn gemini_dir(&self) -> PathBuf {
        self.config_dir
            .clone()
            .unwrap_or_else(|| self.home.join(".gemini"))
    }

    /// Effective OpenCode storage directory (`$XDG_DATA_HOME/opencode/storage`).
    pub fn opencode_storage_dir(&self) -> PathBuf {
        match &self.config_dir {
            Some(d) => d.join("opencode").join("storage"),
            None => self
                .home
                .join(".local")
                .join("share")
                .join("opencode")
                .join("storage"),
        }
    }

    /// Effective OpenCode config directory (`$XDG_CONFIG_HOME/opencode`).
    pub fn opencode_config_dir(&self) -> PathBuf {
        match &self.config_dir {
            Some(d) => d.join("opencode"),
            None => self.home.join(".config").join("opencode"),
        }
    }

    /// Effective Antigravity CLI state directory (`~/.gemini/antigravity-cli`).
    ///
    /// Note: `agy` CLI uses `$XDG_CONFIG_HOME/antigravity/` only for credential scoping;
    /// conversations, `brain/` transcripts, and `cache/last_conversations.json` always live
    /// under `~/.gemini/antigravity-cli/`.
    pub fn agy_dir(&self) -> PathBuf {
        self.home.join(".gemini").join("antigravity-cli")
    }

    /// Effective Antigravity global customizations directory (`~/.gemini/config`), where `agy`
    /// discovers global `AGENTS.md`, `skills/`, and `mcp_config.json`.
    pub fn agy_config_dir(&self) -> PathBuf {
        self.home.join(".gemini").join("config")
    }

    /// Candidate Antigravity state directories in priority order:
    /// 1. `~/.gemini/antigravity-cli` (`agy` CLI)
    /// 2. `~/.gemini/antigravity` (Antigravity Desktop / IDE)
    /// 3. Account `config_dir` (if configured, for tests or custom overrides)
    pub fn agy_state_dirs(&self) -> Vec<PathBuf> {
        let mut dirs = vec![
            self.home.join(".gemini").join("antigravity-cli"),
            self.home.join(".gemini").join("antigravity"),
        ];
        if let Some(cfg) = &self.config_dir
            && !dirs.contains(cfg)
        {
            dirs.push(cfg.clone());
        }
        dirs
    }

    /// Environment variables to inject into the spawned harness subprocess so it authenticates
    /// and reads/writes state using the chosen subscription.
    pub fn launch_env(&self, harness: &str) -> BTreeMap<String, String> {
        let mut env = BTreeMap::new();
        if let Some(dir) = &self.config_dir {
            let dir_s = dir.to_string_lossy().into_owned();
            match harness {
                "claude" => {
                    env.insert("CLAUDE_CONFIG_DIR".into(), dir_s);
                }
                "codex" => {
                    env.insert("CODEX_HOME".into(), dir_s);
                }
                "gemini" => {
                    env.insert("GEMINI_CLI_HOME".into(), dir_s);
                }
                "opencode" => {
                    env.insert("XDG_DATA_HOME".into(), dir_s.clone());
                    env.insert("XDG_CONFIG_HOME".into(), dir_s);
                }
                "agy" => {
                    env.insert("XDG_CONFIG_HOME".into(), dir_s);
                    if let Some(acc) = &self.account {
                        env.insert("AGY_ACCOUNT".into(), acc.name.clone());
                    }
                }
                _ => {}
            }
        }
        if let Some(acc) = &self.account {
            // Route outbound proxy traffic to the host-owned per-subscription credential slot
            // (`HTTPS_PROXY=http://<account>@127.0.0.1:3128`) when running inside an osbx sandbox.
            for var in ["HTTPS_PROXY", "HTTP_PROXY", "https_proxy", "http_proxy"] {
                if let Ok(cur) = std::env::var(var)
                    && let Some(rewritten) = with_proxy_user(&cur, &acc.name)
                {
                    env.insert(var.into(), rewritten);
                }
            }
            for (k, v) in &acc.env {
                env.insert(k.clone(), v.clone());
            }
        }
        env
    }
}

/// Inject `user` as the HTTP Basic proxy username into `proxy_url`
/// (e.g. `http://127.0.0.1:3128` -> `http://work@127.0.0.1:3128`).
pub fn with_proxy_user(proxy_url: &str, user: &str) -> Option<String> {
    let trimmed = proxy_url.trim();
    let user = user.trim();
    if trimmed.is_empty() || user.is_empty() {
        return None;
    }
    let (scheme, rest) = trimmed.split_once("://")?;
    let host_part = match rest.find('@') {
        Some(at) => &rest[at + 1..],
        None => rest,
    };
    if host_part.is_empty() {
        return None;
    }
    Some(format!("{scheme}://{user}@{host_part}"))
}

/// Result of compiling a [`CanonicalSession`] into a harness's native on-disk format.
#[derive(Debug, Clone)]
pub struct NativeExport {
    /// Native session identifier to pass to the harness CLI's resume flag.
    pub native_id: String,
    /// Primary native file or directory written on disk.
    pub native_path: PathBuf,
}

/// Complete specification for launching a harness subprocess on the user's PTY.
#[derive(Debug, Clone)]
pub struct LaunchSpec {
    /// Harness identifier (`claude`, `codex`, `gemini`, `opencode`, `agy`).
    pub harness: String,
    /// Selected subscription/account profile name, if any.
    pub account: Option<String>,
    /// Executable name or path.
    pub binary: String,
    /// CLI arguments.
    pub args: Vec<String>,
    /// Working directory for the child process.
    pub workdir: PathBuf,
    /// Extra environment variables (including `CLAUDE_CONFIG_DIR`, `CODEX_HOME`, etc.).
    pub env: BTreeMap<String, String>,
    /// Native session ID if resuming or pre-created.
    pub native_session_id: Option<String>,
    /// Native session file/dir path if known ahead of launch.
    pub native_path: Option<PathBuf>,
    /// Whether this launch used the lossless same-harness & same-account raw snapshot.
    pub lossless_native: bool,
    /// Optional path to a generated handoff Markdown file (for handoff-seed harnesses).
    pub handoff_file: Option<PathBuf>,
}

/// Trait implemented by every coding-harness adapter.
pub trait HarnessAdapter: Send + Sync {
    /// Canonical harness identifier (`claude`, `codex`, `gemini`, `opencode`, `agy`).
    fn id(&self) -> &'static str;

    /// Whether this adapter can write a natively resumable session file on disk.
    fn supports_native_export(&self) -> bool {
        true
    }

    /// Parse a native session file or directory into a [`CanonicalSession`].
    /// Must be strictly version-tolerant (ignore unknown fields/events).
    fn import_native(
        &self,
        native_path: &Path,
        workdir_hint: Option<&str>,
    ) -> Result<CanonicalSession>;

    /// Compile a [`CanonicalSession`] into this harness's native on-disk format using `env`.
    /// When `native_id_override` is `Some`, uses that native ID; otherwise generates a fresh one.
    fn export_native(
        &self,
        session: &CanonicalSession,
        env: &HarnessEnv,
        native_id_override: Option<&str>,
    ) -> Result<NativeExport>;

    /// Restore a previously saved raw snapshot from `raw_dir` back into `env` for lossless
    /// same-harness + same-account resume.
    fn restore_raw_snapshot(
        &self,
        session: &CanonicalSession,
        native_id: &str,
        raw_dir: &Path,
        env: &HarnessEnv,
    ) -> Result<Option<PathBuf>>;

    /// Build a [`LaunchSpec`] to start a brand-new session in `workdir`.
    fn launch_new(&self, binary: &str, workdir: &Path, env: &HarnessEnv) -> LaunchSpec;

    /// Build a [`LaunchSpec`] to resume `native_id` (or seed with `handoff_prompt`).
    fn launch_resume(
        &self,
        binary: &str,
        native_id: Option<&str>,
        workdir: &Path,
        env: &HarnessEnv,
        handoff_prompt: Option<&str>,
        handoff_file: Option<PathBuf>,
    ) -> LaunchSpec;

    /// Locate the most recently modified native session file for `workdir` under `env`.
    fn find_latest_native(
        &self,
        env: &HarnessEnv,
        workdir: &Path,
    ) -> Result<Option<(String, PathBuf)>>;
}

/// Look up an adapter implementation by canonical harness ID.
pub fn get_adapter(id: &str) -> Result<Box<dyn HarnessAdapter>> {
    match id {
        "claude" => Ok(Box::new(claude::ClaudeAdapter)),
        "codex" => Ok(Box::new(codex::CodexAdapter)),
        "gemini" => Ok(Box::new(gemini::GeminiAdapter)),
        "opencode" => Ok(Box::new(opencode::OpenCodeAdapter)),
        "agy" => Ok(Box::new(agy::AgyAdapter)),
        other => Err(RelayError::UnknownHarness(other.to_owned())),
    }
}

/// Return all built-in adapter IDs.
pub fn all_adapter_ids() -> &'static [&'static str] {
    &["claude", "codex", "gemini", "opencode", "agy"]
}

/// Prepare to resume `session` in `(target_harness, env.account)` using the two-tier strategy:
///
/// 1. **Same harness AND same subscription/account** with a raw snapshot on disk:
///    restores the untouched native snapshot into `env`'s isolated config dir → **100% lossless**
///    (keeps thinking signatures, exact tool schemas, and checkpoints).
/// 2. **Different harness OR different subscription/account** (e.g., `claude:personal` → `claude:work`):
///    compiles the canonical IR cleanly into `env`'s isolated config dir (dropping account-bound
///    `session-owner` metadata and provider/org-bound thinking signatures), or writes a structured
///    handoff prompt for harnesses without native file export (`agy`).
pub fn prepare_resume(
    store: &RelayStore,
    session: &mut CanonicalSession,
    target_harness: &str,
    binary: &str,
    env: &HarnessEnv,
) -> Result<LaunchSpec> {
    let adapter = get_adapter(target_harness)?;
    let workdir = PathBuf::from(&session.workdir);
    let target_account = env.account_name();
    let target_key = harness_account_key(target_harness, target_account);

    let same_harness_and_account =
        session.last_harness == target_harness && session.last_account.as_deref() == target_account;

    // Tier 1: lossless same-harness & same-account resume via raw snapshot.
    if same_harness_and_account && store.has_raw_snapshot(&session.id, &target_key) {
        let native_id = session.native_ids.get(&target_key).cloned().or_else(|| {
            target_account
                .is_none()
                .then(|| session.native_ids.get(target_harness).cloned())
                .flatten()
        });
        if let Some(native_id) = native_id {
            let raw_dir = store.raw_dir(&session.id, &target_key);
            if let Some(restored_path) =
                adapter.restore_raw_snapshot(session, &native_id, &raw_dir, env)?
            {
                let mut spec =
                    adapter.launch_resume(binary, Some(&native_id), &workdir, env, None, None);
                spec.native_session_id = Some(native_id);
                spec.native_path = Some(restored_path);
                spec.lossless_native = true;
                return Ok(spec);
            }
        }
    }

    // Tier 2: cross-harness OR cross-account compile from canonical IR.
    if adapter.supports_native_export() {
        let existing_target_id = session.native_ids.get(&target_key).cloned();
        let exported = adapter.export_native(session, env, existing_target_id.as_deref())?;
        session
            .native_ids
            .insert(target_key, exported.native_id.clone());
        session.last_harness = target_harness.to_owned();
        session.last_account = target_account.map(str::to_owned);
        session.updated_at = Utc::now();
        store.save_session(session)?;

        let mut spec =
            adapter.launch_resume(binary, Some(&exported.native_id), &workdir, env, None, None);
        spec.native_session_id = Some(exported.native_id);
        spec.native_path = Some(exported.native_path);
        spec.lossless_native = false;
        Ok(spec)
    } else {
        let memories = store.list_memories(Some(&session.workdir))?;
        let prompt = render_handoff_prompt(session, &memories);
        let handoff_path = store
            .session_dir(&session.id)
            .join(format!("handoff-{target_key}.md"));
        if let Some(p) = handoff_path.parent() {
            fs::create_dir_all(p)?;
        }
        fs::write(&handoff_path, &prompt)?;

        session.last_harness = target_harness.to_owned();
        session.last_account = target_account.map(str::to_owned);
        session.updated_at = Utc::now();
        store.save_session(session)?;

        let mut spec = adapter.launch_resume(
            binary,
            None,
            &workdir,
            env,
            Some(&prompt),
            Some(handoff_path.clone()),
        );
        spec.handoff_file = Some(handoff_path);
        spec.lossless_native = false;
        Ok(spec)
    }
}

/// Import a native session file/dir from `(harness, account)` into `store`, saving both the
/// canonical IR (`session.json`) and the raw native snapshot (`raw/<harness[@account]>/...`).
pub fn ingest_native(
    store: &RelayStore,
    harness: &str,
    account: Option<&str>,
    native_path: &Path,
    existing_session_id: Option<&str>,
    workdir_hint: Option<&str>,
) -> Result<CanonicalSession> {
    let adapter = get_adapter(harness)?;
    let mut imported = adapter.import_native(native_path, workdir_hint)?;
    let key = harness_account_key(harness, account);

    // Re-key the adapter's native_id under `<harness>@<account>` when scoped to a subscription.
    if account.is_some()
        && let Some(nid) = imported.native_ids.remove(harness)
    {
        imported.native_ids.insert(key.clone(), nid);
    }

    if let Some(existing_id) = existing_session_id
        && let Ok(prev) = store.load_session(existing_id)
    {
        splice_handoff_seed(&mut imported.turns, &prev.turns);
        imported.id = prev.id;
        if !prev.title.trim().is_empty() && !prev.title.starts_with("New ") {
            imported.title = prev.title;
        }
        imported.origin_harness = prev.origin_harness;
        imported.created_at = prev.created_at;
        imported.tags = prev.tags;
        for (h, nid) in prev.native_ids {
            imported.native_ids.entry(h).or_insert(nid);
        }
    }

    imported.last_harness = harness.to_owned();
    imported.last_account = account.map(str::to_owned);
    imported.updated_at = Utc::now();

    // Save raw native snapshot keyed by `harness[@account]` for lossless same-account resume.
    if native_path.is_dir() {
        store.save_raw_tree(&imported.id, &key, native_path)?;
    } else if native_path.is_file() {
        let filename = native_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "session.dat".to_owned());
        let bytes = fs::read(native_path)?;
        store.save_raw_file(&imported.id, &key, &filename, &bytes)?;
    }

    store.save_session(&imported)?;
    Ok(imported)
}

/// A handoff-seeded launch records the rendered Markdown as the harness's first user prompt.
/// Replace that seed (and anything before it) with the prior canonical turns it was rendered
/// from, so re-ingesting the harness's transcript never collapses history into one Markdown blob.
fn splice_handoff_seed(turns: &mut Vec<crate::ir::Turn>, prior: &[crate::ir::Turn]) {
    use crate::ir::{Turn, is_handoff_seed};
    if prior.is_empty() {
        return;
    }
    let Some(seed) = turns
        .iter()
        .position(|t| matches!(t, Turn::User { .. }))
        .filter(|&i| matches!(&turns[i], Turn::User { text, .. } if is_handoff_seed(text)))
    else {
        return;
    };
    turns.splice(..=seed, prior.iter().cloned());
}

/// Derive a short fallback title from the first user prompt.
pub(crate) fn title_from_turns(turns: &[crate::ir::Turn], fallback: &str) -> String {
    for t in turns {
        if let crate::ir::Turn::User { text, .. } = t {
            let line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                return crate::ir::truncate_str(trimmed, 72);
            }
        }
    }
    fallback.to_owned()
}
