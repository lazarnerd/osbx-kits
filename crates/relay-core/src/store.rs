//! Two-tier persistent canonical store (`$RELAY_HOME` or `~/.local/share/relay`):
//!
//! ```text
//! relay/
//!   sessions/<uuid>/
//!     session.json            Canonical IR
//!     raw/<harness>/...       Untouched native snapshot for lossless same-harness resume
//!   memory/
//!     user/<slug>.md
//!     project/<hash>/<slug>.md
//!   instructions/
//!     global.md
//!     projects/<hash>.md
//!   skills/<name>/SKILL.md
//!   mcp.json
//! ```
//!
//! Subscriptions live in a separate accounts root (`$RELAY_ACCOUNTS_HOME`, else
//! `<store>/accounts`), so logins and harness access settings can sit on a host-global mount
//! that outlives the per-project store:
//!
//! ```text
//! relay-accounts/
//!   accounts.json             Registered subscriptions
//!   <harness>/<name>/         Isolated harness config dir (CLAUDE_CONFIG_DIR, CODEX_HOME, ...)
//! ```

use crate::ir::{
    AccountProfile, CanonicalSession, InstructionDoc, McpServerConfig, MemoryEntry, MemoryScope,
    SkillEntry,
};
use crate::{RelayError, Result};
use chrono::Utc;
use sha2::{Digest, Sha256};
use std::fs;
use std::path::{Path, PathBuf};

/// Persistent canonical state store for `relay`.
///
/// Subscriptions (`accounts.json` plus each `<harness>/<name>/` config dir holding the harness's
/// login, onboarding state and answered prompts) live under a separate *accounts root*
/// (`$RELAY_ACCOUNTS_HOME`, else `<root>/accounts`). Pointing it at a host-global mount keeps
/// logins and access settings when the per-project canonical store is wiped.
#[derive(Debug, Clone)]
pub struct RelayStore {
    root: PathBuf,
    accounts_root: PathBuf,
}

impl RelayStore {
    /// Open or initialize the store at `root`, with the accounts root from
    /// `$RELAY_ACCOUNTS_HOME` (else `<root>/accounts`).
    pub fn open(root: impl Into<PathBuf>) -> Result<Self> {
        let root = root.into();
        let accounts_root = std::env::var_os("RELAY_ACCOUNTS_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| root.join("accounts"));
        Self::open_with_accounts(root, accounts_root)
    }

    /// Open or initialize the store at `root` with subscriptions kept under `accounts_root`.
    ///
    /// Accounts registered in an older store layout (`<root>/accounts.json` and
    /// `<root>/accounts/<harness>/<name>/`) are migrated into `accounts_root` once. On a fresh
    /// accounts root (no `accounts.json` yet), any pre-seeded `<harness>/<name>/` directories
    /// (such as OAuth credential files written on boot by `osbx`) are auto-registered.
    pub fn open_with_accounts(
        root: impl Into<PathBuf>,
        accounts_root: impl Into<PathBuf>,
    ) -> Result<Self> {
        let root = root.into();
        let accounts_root = accounts_root.into();
        fs::create_dir_all(root.join("sessions"))?;
        fs::create_dir_all(root.join("memory").join("user"))?;
        fs::create_dir_all(root.join("memory").join("project"))?;
        fs::create_dir_all(root.join("instructions").join("projects"))?;
        fs::create_dir_all(root.join("skills"))?;
        fs::create_dir_all(&accounts_root)?;
        let store = Self {
            root,
            accounts_root,
        };
        store.migrate_legacy_accounts()?;
        store.discover_preseeded_accounts()?;
        Ok(store)
    }

    /// Root directory holding `accounts.json` and per-subscription config dirs.
    pub fn accounts_root(&self) -> &Path {
        &self.accounts_root
    }

    fn accounts_file(&self) -> PathBuf {
        self.accounts_root.join("accounts.json")
    }

    /// Move accounts from the pre-split layout (`<root>/accounts.json`, config dirs under
    /// `<root>/accounts/`) into the accounts root. Existing entries and directories in the
    /// accounts root win; the legacy files are renamed with a `.migrated` suffix afterwards so a
    /// deleted account is never resurrected.
    fn migrate_legacy_accounts(&self) -> Result<()> {
        let legacy_file = self.root.join("accounts.json");
        let legacy_dirs = self.root.join("accounts");
        let separate = legacy_dirs != self.accounts_root;

        let mut legacy: Vec<AccountProfile> = if legacy_file.is_file() {
            serde_json::from_slice(&fs::read(&legacy_file)?)?
        } else {
            Vec::new()
        };
        if separate && legacy_dirs.is_dir() {
            copy_missing(&legacy_dirs, &self.accounts_root)?;
        }
        if legacy_file.is_file() {
            let mut all = self.list_accounts(None)?;
            let has_default: Vec<String> = all
                .iter()
                .filter(|a| a.is_default)
                .map(|a| a.harness.clone())
                .collect();
            for mut acc in legacy.drain(..) {
                if all
                    .iter()
                    .any(|a| a.harness == acc.harness && a.name == acc.name)
                {
                    continue;
                }
                if acc.config_dir.as_deref()
                    == Some(&legacy_dirs.join(&acc.harness).join(&acc.name))
                {
                    acc.config_dir = None;
                }
                if has_default.contains(&acc.harness) {
                    acc.is_default = false;
                }
                all.push(acc);
            }
            self.write_accounts(&all)?;
            fs::rename(&legacy_file, self.root.join("accounts.json.migrated"))?;
        }
        if separate && legacy_dirs.is_dir() {
            fs::rename(&legacy_dirs, self.root.join("accounts.migrated"))?;
        }
        Ok(())
    }

    fn discover_preseeded_accounts(&self) -> Result<()> {
        if self.accounts_file().is_file() {
            return Ok(());
        }
        let mut discovered = Vec::new();
        for h_entry in fs::read_dir(&self.accounts_root)? {
            let h_entry = h_entry?;
            if !h_entry.file_type()?.is_dir() {
                continue;
            }
            let harness = h_entry.file_name().to_string_lossy().into_owned();
            if harness.starts_with('.') {
                continue;
            }
            let mut names = Vec::new();
            for a_entry in fs::read_dir(h_entry.path())? {
                let a_entry = a_entry?;
                if !a_entry.file_type()?.is_dir() {
                    continue;
                }
                let name = a_entry.file_name().to_string_lossy().into_owned();
                if !name.starts_with('.') {
                    names.push(name);
                }
            }
            names.sort();
            for (idx, name) in names.into_iter().enumerate() {
                discovered.push(AccountProfile {
                    name,
                    harness: harness.clone(),
                    label: String::new(),
                    config_dir: None,
                    env: std::collections::BTreeMap::new(),
                    is_default: idx == 0,
                });
            }
        }
        if !discovered.is_empty() {
            self.write_accounts(&discovered)?;
        }
        Ok(())
    }

    /// Resolve the default store root (`$RELAY_HOME`, else `$XDG_DATA_HOME/relay`,
    /// else `~/.local/share/relay`).
    pub fn default_root() -> PathBuf {
        if let Some(h) = std::env::var_os("RELAY_HOME") {
            return PathBuf::from(h);
        }
        if let Some(xdg) = std::env::var_os("XDG_DATA_HOME") {
            return PathBuf::from(xdg).join("relay");
        }
        let home = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .unwrap_or_else(|| ".".into());
        PathBuf::from(home)
            .join(".local")
            .join("share")
            .join("relay")
    }

    /// Root directory of this store.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Directory for a single session.
    pub fn session_dir(&self, id: &str) -> PathBuf {
        self.root.join("sessions").join(id)
    }

    /// Raw native snapshot directory for `(session_id, harness)`.
    pub fn raw_dir(&self, session_id: &str, harness: &str) -> PathBuf {
        self.session_dir(session_id).join("raw").join(harness)
    }

    /// Save (create or overwrite) a [`CanonicalSession`] atomically.
    pub fn save_session(&self, session: &CanonicalSession) -> Result<()> {
        let dir = self.session_dir(&session.id);
        fs::create_dir_all(&dir)?;
        let path = dir.join("session.json");
        let tmp = dir.join("session.json.tmp");
        let json = serde_json::to_vec_pretty(session)?;
        fs::write(&tmp, json)?;
        fs::rename(&tmp, &path)?;
        Ok(())
    }

    /// Load a session by ID (exact match or unique prefix).
    pub fn load_session(&self, id_or_prefix: &str) -> Result<CanonicalSession> {
        let direct = self.session_dir(id_or_prefix).join("session.json");
        if direct.is_file() {
            let data = fs::read(&direct)?;
            return Ok(serde_json::from_slice(&data)?);
        }
        let all = self.list_sessions()?;
        let matches: Vec<CanonicalSession> = all
            .into_iter()
            .filter(|s| s.id.starts_with(id_or_prefix))
            .collect();
        match matches.as_slice() {
            [one] => Ok(one.clone()),
            _ => Err(RelayError::SessionNotFound(id_or_prefix.to_owned())),
        }
    }

    /// List all stored sessions sorted by most recently updated first.
    pub fn list_sessions(&self) -> Result<Vec<CanonicalSession>> {
        let dir = self.root.join("sessions");
        if !dir.is_dir() {
            return Ok(Vec::new());
        }
        let mut sessions = Vec::new();
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path().join("session.json");
            if !path.is_file() {
                continue;
            }
            if let Ok(data) = fs::read(&path)
                && let Ok(s) = serde_json::from_slice::<CanonicalSession>(&data)
            {
                sessions.push(s);
            }
        }
        sessions.sort_by_key(|a| std::cmp::Reverse(a.updated_at));
        Ok(sessions)
    }

    /// Rename a session and update its `updated_at` timestamp.
    pub fn rename_session(
        &self,
        id: &str,
        new_title: impl Into<String>,
    ) -> Result<CanonicalSession> {
        let mut s = self.load_session(id)?;
        s.title = new_title.into();
        s.updated_at = Utc::now();
        self.save_session(&s)?;
        Ok(s)
    }

    /// Permanently delete a session and its raw snapshots.
    pub fn delete_session(&self, id: &str) -> Result<()> {
        let s = self.load_session(id)?;
        let dir = self.session_dir(&s.id);
        if dir.is_dir() {
            fs::remove_dir_all(&dir)?;
        }
        Ok(())
    }

    /// Save a single raw native file snapshot for lossless same-harness resume.
    pub fn save_raw_file(
        &self,
        session_id: &str,
        harness: &str,
        filename: &str,
        bytes: &[u8],
    ) -> Result<PathBuf> {
        let dir = self.raw_dir(session_id, harness);
        fs::create_dir_all(&dir)?;
        let dst = dir.join(filename);
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&dst, bytes)?;
        Ok(dst)
    }

    /// Copy an entire directory tree into `raw/<harness>/`.
    pub fn save_raw_tree(
        &self,
        session_id: &str,
        harness: &str,
        src_dir: &Path,
    ) -> Result<PathBuf> {
        let dst = self.raw_dir(session_id, harness);
        if dst.exists() {
            fs::remove_dir_all(&dst)?;
        }
        copy_dir_all(src_dir, &dst)?;
        Ok(dst)
    }

    /// Check whether a raw native snapshot exists for `(session_id, harness)`.
    pub fn has_raw_snapshot(&self, session_id: &str, harness: &str) -> bool {
        let dir = self.raw_dir(session_id, harness);
        dir.is_dir()
            && fs::read_dir(&dir)
                .map(|mut it| it.next().is_some())
                .unwrap_or(false)
    }

    // ---- Memories --------------------------------------------------------------------------

    fn memory_dir(&self, scope: MemoryScope, project_dir: Option<&str>) -> PathBuf {
        match scope {
            MemoryScope::User => self.root.join("memory").join("user"),
            MemoryScope::Project => {
                let key = project_hash(project_dir.unwrap_or("default"));
                self.root.join("memory").join("project").join(key)
            }
        }
    }

    /// Save a canonical memory entry as YAML-frontmatter Markdown.
    pub fn save_memory(&self, entry: &MemoryEntry) -> Result<PathBuf> {
        let slug = sanitize_slug(&entry.slug);
        let dir = self.memory_dir(entry.scope, entry.project_dir.as_deref());
        fs::create_dir_all(&dir)?;
        let path = dir.join(format!("{slug}.md"));
        let mut fm = serde_yaml_ng::Mapping::new();
        fm.insert("name".into(), entry.name.clone().into());
        fm.insert("description".into(), entry.description.clone().into());
        fm.insert("kind".into(), entry.kind.clone().into());
        if let Some(p) = &entry.project_dir {
            fm.insert("project_dir".into(), p.clone().into());
        }
        if let Some(h) = &entry.source_harness {
            fm.insert("source_harness".into(), h.clone().into());
        }
        let yaml = serde_yaml_ng::to_string(&fm)?;
        let content = format!("---\n{yaml}---\n\n{}\n", entry.body.trim());
        fs::write(&path, content)?;
        Ok(path)
    }

    /// List memories for user scope and (optionally) a specific project directory.
    pub fn list_memories(&self, project_dir: Option<&str>) -> Result<Vec<MemoryEntry>> {
        let mut out = Vec::new();
        read_memory_dir(
            &self.memory_dir(MemoryScope::User, None),
            MemoryScope::User,
            None,
            &mut out,
        )?;
        if let Some(p) = project_dir {
            read_memory_dir(
                &self.memory_dir(MemoryScope::Project, Some(p)),
                MemoryScope::Project,
                Some(p),
                &mut out,
            )?;
        }
        out.sort_by(|a, b| a.scope.cmp(&b.scope).then_with(|| a.slug.cmp(&b.slug)));
        Ok(out)
    }

    /// Delete a memory entry by scope and slug.
    pub fn delete_memory(
        &self,
        scope: MemoryScope,
        project_dir: Option<&str>,
        slug: &str,
    ) -> Result<bool> {
        let path = self
            .memory_dir(scope, project_dir)
            .join(format!("{}.md", sanitize_slug(slug)));
        if path.is_file() {
            fs::remove_file(&path)?;
            return Ok(true);
        }
        Ok(false)
    }

    // ---- Instructions ----------------------------------------------------------------------

    fn instruction_path(&self, scope: MemoryScope, project_dir: Option<&str>) -> PathBuf {
        match scope {
            MemoryScope::User => self.root.join("instructions").join("global.md"),
            MemoryScope::Project => {
                let key = project_hash(project_dir.unwrap_or("default"));
                self.root
                    .join("instructions")
                    .join("projects")
                    .join(format!("{key}.md"))
            }
        }
    }

    /// Save user-global or project-scoped instructions.
    pub fn save_instructions(&self, doc: &InstructionDoc) -> Result<PathBuf> {
        let path = self.instruction_path(doc.scope, doc.project_dir.as_deref());
        if let Some(p) = path.parent() {
            fs::create_dir_all(p)?;
        }
        fs::write(&path, &doc.content)?;
        Ok(path)
    }

    /// Load user-global or project-scoped instructions, if present.
    pub fn load_instructions(
        &self,
        scope: MemoryScope,
        project_dir: Option<&str>,
    ) -> Result<Option<InstructionDoc>> {
        let path = self.instruction_path(scope, project_dir);
        if !path.is_file() {
            return Ok(None);
        }
        Ok(Some(InstructionDoc {
            scope,
            project_dir: project_dir.map(str::to_owned),
            content: fs::read_to_string(&path)?,
        }))
    }

    // ---- Skills ----------------------------------------------------------------------------

    /// Save a canonical skill (`skills/<name>/SKILL.md`).
    pub fn save_skill(&self, skill: &SkillEntry) -> Result<PathBuf> {
        let dir = self.root.join("skills").join(sanitize_slug(&skill.name));
        fs::create_dir_all(&dir)?;
        let path = dir.join("SKILL.md");
        fs::write(&path, &skill.skill_md)?;
        Ok(path)
    }

    /// List all canonical skills stored in the relay store.
    pub fn list_skills(&self) -> Result<Vec<SkillEntry>> {
        let dir = self.root.join("skills");
        if !dir.is_dir() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let skill_path = entry.path().join("SKILL.md");
            if !skill_path.is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let skill_md = fs::read_to_string(&skill_path)?;
            let description =
                extract_frontmatter_field(&skill_md, "description").unwrap_or_default();
            out.push(SkillEntry {
                name,
                description,
                skill_md,
            });
        }
        out.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(out)
    }

    // ---- MCP servers -----------------------------------------------------------------------

    /// Load canonical MCP server definitions from `mcp.json`.
    pub fn load_mcp(&self) -> Result<Vec<McpServerConfig>> {
        let path = self.root.join("mcp.json");
        if !path.is_file() {
            return Ok(Vec::new());
        }
        let data = fs::read(&path)?;
        Ok(serde_json::from_slice(&data)?)
    }

    /// Save canonical MCP server definitions to `mcp.json`.
    pub fn save_mcp(&self, servers: &[McpServerConfig]) -> Result<()> {
        let path = self.root.join("mcp.json");
        fs::write(&path, serde_json::to_vec_pretty(servers)?)?;
        Ok(())
    }

    // ---- Accounts / Subscriptions ----------------------------------------------------------

    /// Default isolated config directory for a harness subscription profile.
    pub fn account_config_dir(&self, harness: &str, account_name: &str) -> PathBuf {
        self.accounts_root
            .join(sanitize_slug(harness))
            .join(sanitize_slug(account_name))
    }

    /// Resolve the effective config directory for an [`AccountProfile`], creating it on disk.
    pub fn ensure_account_dir(&self, account: &AccountProfile) -> Result<PathBuf> {
        let dir = account
            .config_dir
            .clone()
            .unwrap_or_else(|| self.account_config_dir(&account.harness, &account.name));
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    /// Load all saved account/subscription profiles from `accounts.json`.
    pub fn list_accounts(&self, harness: Option<&str>) -> Result<Vec<AccountProfile>> {
        let path = self.accounts_file();
        let mut all: Vec<AccountProfile> = if path.is_file() {
            serde_json::from_slice(&fs::read(&path)?)?
        } else {
            Vec::new()
        };
        if let Some(h) = harness {
            all.retain(|a| a.harness == h);
        }
        all.sort_by(|a, b| {
            a.harness
                .cmp(&b.harness)
                .then_with(|| b.is_default.cmp(&a.is_default))
                .then_with(|| a.name.cmp(&b.name))
        });
        Ok(all)
    }

    /// Find one account profile by `(harness, name)`.
    pub fn get_account(&self, harness: &str, name: &str) -> Result<Option<AccountProfile>> {
        Ok(self
            .list_accounts(Some(harness))?
            .into_iter()
            .find(|a| a.name == name))
    }

    /// Return the default account profile for `harness`, if one is marked `is_default`.
    pub fn default_account(&self, harness: &str) -> Result<Option<AccountProfile>> {
        Ok(self
            .list_accounts(Some(harness))?
            .into_iter()
            .find(|a| a.is_default))
    }

    /// Insert or update an account/subscription profile. If `account.is_default` is `true`,
    /// clears `is_default` on other profiles for the same harness. The returned profile always
    /// carries its resolved `config_dir`; only an explicit override is persisted, so the default
    /// dir follows the accounts root if it moves.
    pub fn save_account(&self, mut account: AccountProfile) -> Result<AccountProfile> {
        account.name = sanitize_slug(&account.name);
        let dir = self.ensure_account_dir(&account)?;
        if dir == self.account_config_dir(&account.harness, &account.name) {
            account.config_dir = None;
        }
        let mut all = self.list_accounts(None)?;
        if account.is_default {
            for a in &mut all {
                if a.harness == account.harness {
                    a.is_default = false;
                }
            }
        }
        if let Some(existing) = all
            .iter_mut()
            .find(|a| a.harness == account.harness && a.name == account.name)
        {
            *existing = account.clone();
        } else {
            all.push(account.clone());
        }
        self.write_accounts(&all)?;
        account.config_dir = Some(dir);
        Ok(account)
    }

    /// Mark `(harness, name)` as the default subscription for `harness`.
    pub fn set_default_account(&self, harness: &str, name: &str) -> Result<AccountProfile> {
        let mut all = self.list_accounts(None)?;
        let mut found = None;
        for a in &mut all {
            if a.harness == harness {
                a.is_default = a.name == name;
                if a.is_default {
                    found = Some(a.clone());
                }
            }
        }
        let Some(chosen) = found else {
            return Err(RelayError::InvalidData(format!(
                "account {name:?} not found for harness {harness:?}"
            )));
        };
        self.write_accounts(&all)?;
        Ok(chosen)
    }

    /// Remove an account/subscription profile from `accounts.json` (leaves its on-disk config
    /// directory untouched unless `purge_dir` is `true`).
    pub fn delete_account(&self, harness: &str, name: &str, purge_dir: bool) -> Result<bool> {
        let mut all = self.list_accounts(None)?;
        let before = all.len();
        let mut removed_dir = None;
        all.retain(|a| {
            let kill = a.harness == harness && a.name == name;
            if kill {
                removed_dir = a.config_dir.clone();
            }
            !kill
        });
        if all.len() == before {
            return Ok(false);
        }
        self.write_accounts(&all)?;
        if purge_dir {
            let dir = removed_dir.unwrap_or_else(|| self.account_config_dir(harness, name));
            if dir.is_dir() {
                fs::remove_dir_all(&dir)?;
            }
        }
        Ok(true)
    }

    fn write_accounts(&self, all: &[AccountProfile]) -> Result<()> {
        let path = self.accounts_file();
        let tmp = self.accounts_root.join("accounts.json.tmp");
        fs::write(&tmp, serde_json::to_vec_pretty(all)?)?;
        fs::rename(&tmp, &path)?;
        Ok(())
    }
}

/// Recursively copy `src` into `dst`, skipping anything that already exists at the destination.
fn copy_missing(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let target = dst.join(entry.file_name());
        let ty = entry.file_type()?;
        if ty.is_dir() {
            copy_missing(&entry.path(), &target)?;
        } else if ty.is_file() && !target.exists() {
            fs::copy(entry.path(), &target)?;
        }
    }
    Ok(())
}

/// Stable short SHA-256 hash of a workspace path for storage keys.
pub fn project_hash(project_dir: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(project_dir.as_bytes());
    let digest = hasher.finalize();
    digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// Sanitize a name into a filesystem-safe slug.
pub fn sanitize_slug(raw: &str) -> String {
    let slug: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = slug.trim_matches('-');
    if trimmed.is_empty() {
        "entry".to_owned()
    } else {
        trimmed.to_owned()
    }
}

fn read_memory_dir(
    dir: &Path,
    scope: MemoryScope,
    project_dir: Option<&str>,
    out: &mut Vec<MemoryEntry>,
) -> Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let slug = path
            .file_stem()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default();
        let raw = fs::read_to_string(&path)?;
        let (fm, body) = split_frontmatter(&raw);
        let name = fm
            .as_ref()
            .and_then(|m| m.get("name"))
            .and_then(|v| v.as_str())
            .unwrap_or(&slug)
            .to_owned();
        let description = fm
            .as_ref()
            .and_then(|m| m.get("description"))
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_owned();
        let kind = fm
            .as_ref()
            .and_then(|m| m.get("kind"))
            .and_then(|v| v.as_str())
            .unwrap_or("project")
            .to_owned();
        let source_harness = fm
            .as_ref()
            .and_then(|m| m.get("source_harness"))
            .and_then(|v| v.as_str())
            .map(str::to_owned);
        let proj = fm
            .as_ref()
            .and_then(|m| m.get("project_dir"))
            .and_then(|v| v.as_str())
            .map(str::to_owned)
            .or_else(|| project_dir.map(str::to_owned));
        out.push(MemoryEntry {
            slug,
            name,
            description,
            scope,
            project_dir: proj,
            kind,
            source_harness,
            body: body.trim().to_owned(),
        });
    }
    Ok(())
}

/// Split optional `---` YAML frontmatter from a Markdown document.
pub fn split_frontmatter(raw: &str) -> (Option<serde_yaml_ng::Mapping>, &str) {
    let Some(rest) = raw
        .strip_prefix("---\n")
        .or_else(|| raw.strip_prefix("---\r\n"))
    else {
        return (None, raw);
    };
    if let Some(pos) = rest.find("\n---") {
        let yaml_str = &rest[..pos];
        let after = &rest[pos + 4..];
        let after = after.strip_prefix('\r').unwrap_or(after);
        let after = after.strip_prefix('\n').unwrap_or(after);
        let parsed = serde_yaml_ng::from_str::<serde_yaml_ng::Mapping>(yaml_str).ok();
        return (parsed, after);
    }
    (None, raw)
}

fn extract_frontmatter_field(raw: &str, field: &str) -> Option<String> {
    let (fm, _) = split_frontmatter(raw);
    fm?.get(field)?.as_str().map(str::to_owned)
}

fn copy_dir_all(src: &Path, dst: &Path) -> Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let ty = entry.file_type()?;
        let dst_path = dst.join(entry.file_name());
        if ty.is_dir() {
            copy_dir_all(&entry.path(), &dst_path)?;
        } else if ty.is_file() {
            fs::copy(entry.path(), dst_path)?;
        }
    }
    Ok(())
}
