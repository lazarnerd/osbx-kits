//! Harness discovery from `/etc/relay/harnesses.d/*.yaml` (dropped by Kit v3 mixins)
//! merged with built-in harness defaults and `PATH` binary detection.

use crate::adapters::LaunchSpec;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

/// Default system directory where harness mixin kits install discovery manifests.
pub const DEFAULT_MANIFEST_DIR: &str = "/etc/relay/harnesses.d";

/// Declarative descriptor dropped by a harness mixin kit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessManifest {
    /// Canonical harness ID (`claude`, `codex`, `gemini`, `opencode`, `agy`).
    pub id: String,
    /// Human-readable display name.
    pub display_name: String,
    /// Adapter ID implementing import/export (`claude`, `codex`, `gemini`, `opencode`, `agy`).
    pub adapter: String,
    /// Executable name or absolute path.
    pub binary: String,
    /// Default extra CLI arguments prepended on every launch.
    #[serde(default)]
    pub default_args: Vec<String>,
    /// Default environment variables applied on every launch unless overridden by an account or adapter.
    #[serde(default)]
    pub default_env: BTreeMap<String, String>,
    /// Optional description shown in the TUI harness picker.
    #[serde(default)]
    pub description: String,
    /// Whether this harness supports writing compiled native sessions on disk (`true`)
    /// or uses handoff-seed launch mode (`false`).
    #[serde(default = "default_true")]
    pub native_export: bool,
}

impl HarnessManifest {
    /// Apply this manifest's `default_args` (prepended before adapter args) and `default_env`
    /// (without overwriting adapter or per-account overrides) to `spec`.
    pub fn apply_defaults(&self, spec: &mut LaunchSpec) {
        if !self.default_args.is_empty() {
            let mut combined = self.default_args.clone();
            combined.append(&mut spec.args);
            spec.args = combined;
        }
        for (k, v) in &self.default_env {
            spec.env.entry(k.clone()).or_insert_with(|| v.clone());
        }
    }
}

fn default_true() -> bool {
    true
}

/// Discovered harness with runtime availability check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredHarness {
    /// Manifest metadata.
    pub manifest: HarnessManifest,
    /// Resolved executable path, if installed on this machine/sandbox.
    pub resolved_binary: Option<PathBuf>,
}

impl DiscoveredHarness {
    /// Returns `true` if the harness executable is present on disk / `PATH`.
    pub fn is_installed(&self) -> bool {
        self.resolved_binary.is_some()
    }
}

/// Built-in default manifests for the five major harnesses.
pub fn builtin_manifests() -> Vec<HarnessManifest> {
    vec![
        HarnessManifest {
            id: "claude".into(),
            display_name: "Claude Code".into(),
            adapter: "claude".into(),
            binary: "claude".into(),
            default_args: Vec::new(),
            default_env: BTreeMap::new(),
            description: "Anthropic Claude Code CLI".into(),
            native_export: true,
        },
        HarnessManifest {
            id: "codex".into(),
            display_name: "Codex CLI".into(),
            adapter: "codex".into(),
            binary: "codex".into(),
            default_args: Vec::new(),
            default_env: BTreeMap::new(),
            description: "OpenAI Codex coding harness".into(),
            native_export: true,
        },
        HarnessManifest {
            id: "gemini".into(),
            display_name: "Gemini CLI".into(),
            adapter: "gemini".into(),
            binary: "gemini".into(),
            default_args: Vec::new(),
            default_env: BTreeMap::new(),
            description: "Google Gemini CLI".into(),
            native_export: true,
        },
        HarnessManifest {
            id: "opencode".into(),
            display_name: "OpenCode".into(),
            adapter: "opencode".into(),
            binary: "opencode".into(),
            default_args: Vec::new(),
            default_env: BTreeMap::new(),
            description: "OpenCode multi-provider coding harness".into(),
            native_export: true,
        },
        HarnessManifest {
            id: "agy".into(),
            display_name: "Antigravity CLI".into(),
            adapter: "agy".into(),
            binary: "agy".into(),
            default_args: Vec::new(),
            default_env: BTreeMap::new(),
            description: "Google Antigravity CLI".into(),
            native_export: true,
        },
    ]
}

/// Discover all harnesses by loading built-in defaults, overlaying manifests from
/// `manifest_dir` (or `$RELAY_MANIFEST_DIR` / `/etc/relay/harnesses.d`), and probing `PATH`.
pub fn discover_harnesses(manifest_dir: Option<&Path>) -> Vec<DiscoveredHarness> {
    let mut by_id: BTreeMap<String, HarnessManifest> = builtin_manifests()
        .into_iter()
        .map(|m| (m.id.clone(), m))
        .collect();

    let dir = manifest_dir
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("RELAY_MANIFEST_DIR").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from(DEFAULT_MANIFEST_DIR));

    if dir.is_dir()
        && let Ok(entries) = fs::read_dir(&dir)
    {
        for entry in entries.flatten() {
            let path = entry.path();
            let ext = path.extension().and_then(|e| e.to_str());
            if !matches!(ext, Some("yaml" | "yml")) {
                continue;
            }
            if let Ok(raw) = fs::read_to_string(&path)
                && let Ok(m) = serde_yaml_ng::from_str::<HarnessManifest>(&raw)
            {
                by_id.insert(m.id.clone(), m);
            }
        }
    }

    by_id
        .into_values()
        .map(|manifest| {
            let resolved_binary = find_in_path(&manifest.binary);
            DiscoveredHarness {
                manifest,
                resolved_binary,
            }
        })
        .collect()
}

/// Locate an executable by absolute path or `PATH` lookup.
pub fn find_in_path(bin: &str) -> Option<PathBuf> {
    let p = Path::new(bin);
    if p.is_absolute() || bin.contains(std::path::MAIN_SEPARATOR) {
        return p.is_file().then(|| p.to_path_buf());
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(bin);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}
