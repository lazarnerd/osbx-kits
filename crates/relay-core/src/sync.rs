//! Pre-launch & post-exit context synchronization across harnesses:
//! - Instructions (`CLAUDE.md`, `AGENTS.md`, `GEMINI.md`) via non-destructive managed blocks
//! - Memories (Claude `MEMORY.md` + per-topic `.md`, shared `.relay/MEMORY.md`)
//! - Skills (`SKILL.md` synced to `.claude/skills`, `.agents/skills`, `~/.gemini/skills`)
//! - MCP server configs (`.mcp.json`, `~/.gemini/settings.json`, `~/.codex/mcp.json`)

use crate::Result;
use crate::adapters::HarnessEnv;
use crate::adapters::claude::project_slug;
use crate::ir::{McpServerConfig, McpTransport, MemoryEntry, MemoryScope, SkillEntry};
use crate::store::{RelayStore, sanitize_slug, split_frontmatter};
use serde_json::{Map, Value, json};
use std::fs;
use std::path::{Path, PathBuf};

const BLOCK_BEGIN: &str = "<!-- relay:begin -->";
const BLOCK_END: &str = "<!-- relay:end -->";

/// Summary of files synchronized before launching or after exiting a harness.
#[derive(Debug, Clone, Default)]
pub struct SyncReport {
    /// Files materialized or updated on disk.
    pub written_files: Vec<PathBuf>,
    /// Memory slugs newly imported back into the canonical store.
    pub imported_memories: Vec<String>,
    /// Skill names newly imported back into the canonical store.
    pub imported_skills: Vec<String>,
}

/// Materialize canonical memories, instructions, skills, and MCP servers for `target_harness`
/// inside `env` (respecting per-subscription config dirs like `CLAUDE_CONFIG_DIR`) before
/// launching it in `workdir`.
pub fn sync_before_launch(
    store: &RelayStore,
    target_harness: &str,
    env: &HarnessEnv,
    workdir: &Path,
) -> Result<SyncReport> {
    let mut report = SyncReport::default();
    let workdir_str = workdir.to_string_lossy().into_owned();
    let memories = store.list_memories(Some(&workdir_str))?;
    let user_instr = store.load_instructions(MemoryScope::User, None)?;
    let proj_instr = store.load_instructions(MemoryScope::Project, Some(&workdir_str))?;
    let skills = store.list_skills()?;
    let mcp = store.load_mcp()?;

    // 1. Compile combined canonical instructions + memory index snippet.
    let mut compiled_block = String::new();
    if let Some(doc) = &user_instr
        && !doc.content.trim().is_empty()
    {
        compiled_block.push_str(doc.content.trim());
        compiled_block.push_str("\n\n");
    }
    if let Some(doc) = &proj_instr
        && !doc.content.trim().is_empty()
    {
        compiled_block.push_str(doc.content.trim());
        compiled_block.push_str("\n\n");
    }
    if !memories.is_empty() {
        compiled_block.push_str("## Relay Shared Memories\n\n");
        for m in &memories {
            compiled_block.push_str(&format!(
                "- **{}** ({}): {}\n",
                m.name,
                m.kind,
                m.body.trim()
            ));
        }
    }

    if !compiled_block.trim().is_empty() {
        let instr_targets = match target_harness {
            "claude" => vec![env.claude_dir().join("CLAUDE.md")],
            "codex" => vec![env.codex_dir().join("AGENTS.md")],
            "gemini" => vec![env.gemini_dir().join("GEMINI.md")],
            "opencode" => vec![env.opencode_config_dir().join("AGENTS.md")],
            "agy" => vec![env.agy_config_dir().join("AGENTS.md")],
            _ => vec![],
        };
        for target in instr_targets {
            upsert_managed_block(&target, compiled_block.trim())?;
            report.written_files.push(target);
        }
    }

    // 2. Materialize Claude-native memory folder (and shared `.relay/memory/`).
    if !memories.is_empty() {
        if target_harness == "claude" {
            let slug = project_slug(&workdir_str);
            let mem_dir = env.claude_dir().join("projects").join(slug).join("memory");
            fs::create_dir_all(&mem_dir)?;
            let mut index = String::from("# Memory Index (synced by relay)\n\n");
            for m in &memories {
                let fname = format!("{}.md", sanitize_slug(&m.slug));
                let file_path = mem_dir.join(&fname);
                let body = format!(
                    "---\nname: {}\ndescription: {}\ntype: {}\n---\n\n{}\n",
                    m.name, m.description, m.kind, m.body
                );
                fs::write(&file_path, body)?;
                report.written_files.push(file_path);
                index.push_str(&format!("- [{}]({}) — {}\n", m.name, fname, m.description));
            }
            let idx_path = mem_dir.join("MEMORY.md");
            fs::write(&idx_path, index)?;
            report.written_files.push(idx_path);
        } else {
            let mem_file = store
                .root()
                .join("compiled")
                .join(format!("{target_harness}-memory.md"));
            if let Some(p) = mem_file.parent() {
                fs::create_dir_all(p)?;
            }
            let mut content = String::from("# Relay Memories\n\n");
            for m in &memories {
                content.push_str(&format!("## {} ({})\n{}\n\n", m.name, m.kind, m.body));
            }
            fs::write(&mem_file, content)?;
            report.written_files.push(mem_file);
        }
    }

    // 3. Materialize canonical skills into harness-specific user skill roots.
    if !skills.is_empty() {
        let skill_root = match target_harness {
            "claude" => Some(env.claude_dir().join("skills")),
            "codex" | "opencode" => Some(env.home.join(".agents").join("skills")),
            "gemini" => Some(env.gemini_dir().join("skills")),
            "agy" => Some(env.agy_config_dir().join("skills")),
            _ => None,
        };
        if let Some(root) = skill_root {
            for sk in &skills {
                let dst = root.join(sanitize_slug(&sk.name)).join("SKILL.md");
                if let Some(p) = dst.parent() {
                    fs::create_dir_all(p)?;
                }
                fs::write(&dst, &sk.skill_md)?;
                report.written_files.push(dst);
            }
        }
    }

    // 4. Materialize MCP server configs.
    if !mcp.is_empty() {
        match target_harness {
            "claude" => {
                let p = env.claude_dir().join("mcp.json");
                write_mcp_servers_json(&p, &mcp)?;
                report.written_files.push(p);
            }
            "gemini" => {
                let p = env.gemini_dir().join("settings.json");
                write_mcp_servers_json(&p, &mcp)?;
                report.written_files.push(p);
            }
            "codex" => {
                let p = env.codex_dir().join("mcp.json");
                write_mcp_servers_json(&p, &mcp)?;
                report.written_files.push(p);
            }
            "opencode" => {
                let p = env.opencode_config_dir().join("mcp.json");
                write_mcp_servers_json(&p, &mcp)?;
                report.written_files.push(p);
            }
            "agy" => {
                let p = env.agy_config_dir().join("mcp_config.json");
                write_mcp_servers_json(&p, &mcp)?;
                report.written_files.push(p);
            }
            _ => {}
        }
    }

    Ok(report)
}

/// Scan harness-specific memory & skill directories after a harness exits and ingest newly
/// created/edited memories and skills back into the canonical [`RelayStore`].
pub fn ingest_after_exit(
    store: &RelayStore,
    harness: &str,
    env: &HarnessEnv,
    workdir: &Path,
) -> Result<SyncReport> {
    let mut report = SyncReport::default();
    let workdir_str = workdir.to_string_lossy().into_owned();

    // Ingest Claude project memories back into canonical store.
    if harness == "claude" {
        let slug = project_slug(&workdir_str);
        let mem_dir = env.claude_dir().join("projects").join(slug).join("memory");
        if mem_dir.is_dir() {
            for entry in fs::read_dir(&mem_dir)? {
                let entry = entry?;
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("md") {
                    continue;
                }
                let stem = path
                    .file_stem()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default();
                if stem.eq_ignore_ascii_case("MEMORY") {
                    continue;
                }
                let raw = fs::read_to_string(&path)?;
                let (fm, body) = split_frontmatter(&raw);
                let name = fm
                    .as_ref()
                    .and_then(|m| m.get("name"))
                    .and_then(|v| v.as_str())
                    .unwrap_or(&stem)
                    .to_owned();
                let description = fm
                    .as_ref()
                    .and_then(|m| m.get("description"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_owned();
                let kind = fm
                    .as_ref()
                    .and_then(|m| m.get("type").or_else(|| m.get("kind")))
                    .and_then(|v| v.as_str())
                    .unwrap_or("project")
                    .to_owned();
                let mem = MemoryEntry {
                    slug: stem.clone(),
                    name,
                    description,
                    scope: MemoryScope::Project,
                    project_dir: Some(workdir_str.clone()),
                    kind,
                    source_harness: Some("claude".into()),
                    body: body.trim().to_owned(),
                };
                store.save_memory(&mem)?;
                report.imported_memories.push(stem);
            }
        }
    }

    // Ingest workspace skills from `.claude/skills` and `.agents/skills`.
    for rel in [".claude/skills", ".agents/skills"] {
        let dir = workdir.join(rel);
        if !dir.is_dir() {
            continue;
        }
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let skill_md_path = entry.path().join("SKILL.md");
            if !skill_md_path.is_file() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let skill_md = fs::read_to_string(&skill_md_path)?;
            let (fm, _) = split_frontmatter(&skill_md);
            let description = fm
                .as_ref()
                .and_then(|m| m.get("description"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_owned();
            store.save_skill(&SkillEntry {
                name: name.clone(),
                description,
                skill_md,
            })?;
            report.imported_skills.push(name);
        }
    }

    Ok(report)
}

/// Insert or replace the `<!-- relay:begin --> ... <!-- relay:end -->` block inside `path`
/// without clobbering any user-authored content outside the markers.
pub fn upsert_managed_block(path: &Path, body: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let existing = fs::read_to_string(path).unwrap_or_default();
    let block = format!("{BLOCK_BEGIN}\n{body}\n{BLOCK_END}");

    let updated = if let (Some(start), Some(end)) =
        (existing.find(BLOCK_BEGIN), existing.find(BLOCK_END))
        && start < end
    {
        let end_after = end + BLOCK_END.len();
        format!("{}{block}{}", &existing[..start], &existing[end_after..])
    } else if existing.trim().is_empty() {
        format!("{block}\n")
    } else {
        format!("{}\n\n{block}\n", existing.trim_end())
    };

    fs::write(path, updated)?;
    Ok(())
}

fn write_mcp_servers_json(path: &Path, servers: &[McpServerConfig]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut root: Map<String, Value> = fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default();

    let mut mcp_map = Map::new();
    for s in servers {
        let entry = match &s.transport {
            McpTransport::Stdio { command, args, env } => json!({
                "command": command,
                "args": args,
                "env": env,
            }),
            McpTransport::Remote { url, headers } => json!({
                "url": url,
                "headers": headers,
            }),
        };
        mcp_map.insert(s.name.clone(), entry);
    }
    root.insert("mcpServers".into(), Value::Object(mcp_map));
    fs::write(path, serde_json::to_vec_pretty(&Value::Object(root))?)?;
    Ok(())
}
