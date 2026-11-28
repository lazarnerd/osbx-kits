//! Integration tests for cross-harness round-trip compilation, lossless same-harness &
//! same-subscription snapshots, cross-subscription Claude switching (`CLAUDE_CONFIG_DIR`),
//! thinking-signature stripping, Antigravity handoff mode, and context sync.

use relay_core::adapters::{HarnessEnv, ingest_native, prepare_resume};
use relay_core::ir::{
    AccountProfile, InstructionDoc, McpServerConfig, McpTransport, MemoryEntry, MemoryScope,
    SkillEntry, ToolKind, Turn,
};
use relay_core::manifest::discover_harnesses;
use relay_core::store::RelayStore;
use relay_core::sync::{ingest_after_exit, sync_before_launch, upsert_managed_block};
use std::collections::BTreeMap;
use std::fs;
use tempfile::tempdir;

const SAMPLE_CLAUDE_JSONL: &str = r#"{"type":"ai-title","sessionId":"11111111-2222-3333-4444-555555555555","aiTitle":"Fix virtio-fs mount race"}
{"type":"session-owner","sessionId":"11111111-2222-3333-4444-555555555555","accountUuid":"acct-personal-001","organizationUuid":"org-personal-001"}
{"type":"api-request","sessionId":"11111111-2222-3333-4444-555555555555","version":"2.1"}
{"type":"user","uuid":"u1","parentUuid":null,"sessionId":"11111111-2222-3333-4444-555555555555","cwd":"/workspace/osbx","gitBranch":"fix-mount","timestamp":"2026-11-28T10:00:00Z","message":{"role":"user","content":"Check the mount startup logic in main.rs"}}
{"type":"assistant","uuid":"a1","parentUuid":"u1","sessionId":"11111111-2222-3333-4444-555555555555","cwd":"/workspace/osbx","gitBranch":"fix-mount","timestamp":"2026-11-28T10:00:05Z","message":{"id":"msg_1","role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"thinking","thinking":"Inspecting mount code first","signature":"CRYPTO_SIG_SECRET_DO_NOT_FORWARD"},{"type":"redacted_thinking","data":"ENCRYPTED_BLOB"},{"type":"text","text":"Let me inspect main.rs and run tests."},{"type":"tool_use","id":"call_read_1","name":"Read","input":{"file_path":"src/main.rs"}},{"type":"tool_use","id":"call_custom_1","name":"TodoWrite","input":{"todos":["check race"]}}]}}
{"type":"user","uuid":"u2","parentUuid":"a1","sessionId":"11111111-2222-3333-4444-555555555555","cwd":"/workspace/osbx","gitBranch":"fix-mount","timestamp":"2026-11-28T10:00:06Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"call_read_1","content":"fn main() {}","is_error":false},{"type":"tool_result","tool_use_id":"call_custom_1","content":"ok","is_error":false}]}}
{"type":"assistant","uuid":"a2","parentUuid":"u2","sessionId":"11111111-2222-3333-4444-555555555555","cwd":"/workspace/osbx","gitBranch":"fix-mount","timestamp":"2026-11-28T10:00:10Z","message":{"id":"msg_2","role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"text","text":"I found the race condition."}]}}
"#;

#[test]
fn claude_import_strips_signatures_and_preserves_lossless_raw_snapshot() {
    let tmp = tempdir().unwrap();
    let store = RelayStore::open(tmp.path().join("relay")).unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let env = HarnessEnv::system(&home);

    let claude_file = tmp
        .path()
        .join("11111111-2222-3333-4444-555555555555.jsonl");
    fs::write(&claude_file, SAMPLE_CLAUDE_JSONL).unwrap();

    let mut session = ingest_native(&store, "claude", None, &claude_file, None, None).unwrap();
    assert_eq!(session.title, "Fix virtio-fs mount race");
    assert_eq!(session.workdir, "/workspace/osbx");
    assert_eq!(session.git_branch.as_deref(), Some("fix-mount"));
    assert_eq!(session.message_count(), 3);
    assert_eq!(session.tool_call_count(), 2);

    // Canonical session.json must never contain cryptographic signatures or org/account IDs.
    let canonical_json =
        fs::read_to_string(store.session_dir(&session.id).join("session.json")).unwrap();
    assert!(!canonical_json.contains("CRYPTO_SIG_SECRET_DO_NOT_FORWARD"));
    assert!(!canonical_json.contains("ENCRYPTED_BLOB"));
    assert!(!canonical_json.contains("acct-personal-001"));

    // Tier 1: Same-harness + same-account resume restores raw JSONL byte-for-byte.
    let spec = prepare_resume(&store, &mut session, "claude", "claude", &env).unwrap();
    assert!(spec.lossless_native);
    assert_eq!(
        spec.args,
        vec!["--resume", "11111111-2222-3333-4444-555555555555"]
    );
    let restored = fs::read_to_string(spec.native_path.unwrap()).unwrap();
    assert_eq!(restored, SAMPLE_CLAUDE_JSONL);
}

#[test]
fn claude_subscription_switching_lossless_same_account_and_clean_cross_account() {
    let tmp = tempdir().unwrap();
    let store = RelayStore::open(tmp.path().join("relay")).unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();

    let personal = store
        .save_account(AccountProfile {
            name: "personal".into(),
            harness: "claude".into(),
            label: "Claude Max Personal".into(),
            config_dir: None,
            env: BTreeMap::new(),
            is_default: true,
        })
        .unwrap();
    let work = store
        .save_account(AccountProfile {
            name: "work".into(),
            harness: "claude".into(),
            label: "Claude Max Work".into(),
            config_dir: None,
            env: BTreeMap::new(),
            is_default: false,
        })
        .unwrap();

    let personal_env = HarnessEnv::for_account(&store, &home, Some(personal.clone())).unwrap();
    let work_env = HarnessEnv::for_account(&store, &home, Some(work.clone())).unwrap();

    let claude_file = tmp
        .path()
        .join("11111111-2222-3333-4444-555555555555.jsonl");
    fs::write(&claude_file, SAMPLE_CLAUDE_JSONL).unwrap();

    // Ingest session under `claude:personal`.
    let mut session =
        ingest_native(&store, "claude", Some("personal"), &claude_file, None, None).unwrap();
    assert_eq!(session.last_account.as_deref(), Some("personal"));

    // 1. Same subscription (`personal` -> `personal`): LOSSLESS native snapshot into personal's CLAUDE_CONFIG_DIR.
    let same_spec =
        prepare_resume(&store, &mut session, "claude", "claude", &personal_env).unwrap();
    assert!(same_spec.lossless_native);
    assert_eq!(same_spec.account.as_deref(), Some("personal"));
    let personal_cfg = same_spec.env.get("CLAUDE_CONFIG_DIR").unwrap();
    assert!(personal_cfg.ends_with("accounts/claude/personal"));
    let same_path = same_spec.native_path.unwrap();
    assert!(same_path.starts_with(personal_cfg));
    assert_eq!(fs::read_to_string(&same_path).unwrap(), SAMPLE_CLAUDE_JSONL);

    // 2. Switch subscription (`personal` -> `work`): compiles cleanly from canonical IR into work's
    // CLAUDE_CONFIG_DIR, stripping `personal`'s `session-owner` and `thinking` signatures!
    let switch_spec = prepare_resume(&store, &mut session, "claude", "claude", &work_env).unwrap();
    assert!(!switch_spec.lossless_native);
    assert_eq!(switch_spec.account.as_deref(), Some("work"));
    let work_cfg = switch_spec.env.get("CLAUDE_CONFIG_DIR").unwrap();
    assert!(work_cfg.ends_with("accounts/claude/work"));
    let work_path = switch_spec.native_path.unwrap();
    assert!(work_path.starts_with(work_cfg));

    let work_jsonl = fs::read_to_string(&work_path).unwrap();
    assert!(work_jsonl.contains("I found the race condition."));
    assert!(work_jsonl.contains("Fix virtio-fs mount race"));
    assert!(!work_jsonl.contains("acct-personal-001"));
    assert!(!work_jsonl.contains("CRYPTO_SIG_SECRET_DO_NOT_FORWARD"));
    assert_eq!(session.last_account.as_deref(), Some("work"));

    // 3. Shared memories sync directly into `work`'s isolated CLAUDE_CONFIG_DIR.
    store
        .save_memory(&MemoryEntry {
            slug: "shared-note".into(),
            name: "Shared Note".into(),
            description: "Visible across all Claude subscriptions".into(),
            scope: MemoryScope::User,
            project_dir: None,
            kind: "user".into(),
            source_harness: Some("claude".into()),
            body: "Always verify with clippy.".into(),
        })
        .unwrap();
    sync_before_launch(
        &store,
        "claude",
        &work_env,
        std::path::Path::new("/workspace/osbx"),
    )
    .unwrap();
    let work_claude_md = fs::read_to_string(work_env.claude_dir().join("CLAUDE.md")).unwrap();
    assert!(work_claude_md.contains("Always verify with clippy."));
}

#[test]
fn cross_harness_roundtrip_claude_codex_gemini_opencode_agy() {
    let tmp = tempdir().unwrap();
    let store = RelayStore::open(tmp.path().join("relay")).unwrap();
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let env = HarnessEnv::system(&home);

    let claude_file = tmp
        .path()
        .join("11111111-2222-3333-4444-555555555555.jsonl");
    fs::write(&claude_file, SAMPLE_CLAUDE_JSONL).unwrap();

    // 1. Ingest from Claude.
    let mut session = ingest_native(&store, "claude", None, &claude_file, None, None).unwrap();
    let relay_id = session.id.clone();

    // 2. Compile Claude -> Codex.
    let codex_spec = prepare_resume(&store, &mut session, "codex", "codex", &env).unwrap();
    assert!(!codex_spec.lossless_native);
    assert_eq!(codex_spec.args[0], "resume");
    let codex_path = codex_spec.native_path.unwrap();
    let codex_text = fs::read_to_string(&codex_path).unwrap();
    assert!(codex_text.contains("\"name\":\"read_file\""));
    assert!(codex_text.contains("TodoWrite")); // degraded safely to text
    assert!(!codex_text.contains("CRYPTO_SIG_SECRET_DO_NOT_FORWARD"));

    // Re-ingest Codex and preserve relay session ID + title.
    let mut session =
        ingest_native(&store, "codex", None, &codex_path, Some(&relay_id), None).unwrap();
    assert_eq!(session.id, relay_id);
    assert_eq!(session.title, "Fix virtio-fs mount race");
    assert_eq!(session.origin_harness, "claude");
    assert_eq!(session.last_harness, "codex");

    // 3. Compile Codex -> Gemini.
    let gemini_spec = prepare_resume(&store, &mut session, "gemini", "gemini", &env).unwrap();
    assert!(!gemini_spec.lossless_native);
    let gemini_path = gemini_spec.native_path.unwrap();
    let gemini_text = fs::read_to_string(&gemini_path).unwrap();
    assert!(gemini_text.contains("\"name\": \"read_file\""));

    let mut session = ingest_native(
        &store,
        "gemini",
        None,
        &gemini_path,
        Some(&relay_id),
        Some("/workspace/osbx"),
    )
    .unwrap();
    assert_eq!(session.last_harness, "gemini");

    // 4. Compile Gemini -> OpenCode.
    let oc_spec = prepare_resume(&store, &mut session, "opencode", "opencode", &env).unwrap();
    let oc_path = oc_spec.native_path.unwrap();
    let oc_text = fs::read_to_string(&oc_path).unwrap();
    assert!(oc_text.contains("\"tool\": \"read\""));

    let mut session =
        ingest_native(&store, "opencode", None, &oc_path, Some(&relay_id), None).unwrap();
    assert_eq!(session.last_harness, "opencode");

    // 5. Compile OpenCode -> Antigravity CLI (handoff-seed mode).
    let agy_spec = prepare_resume(&store, &mut session, "agy", "agy", &env).unwrap();
    assert!(!agy_spec.lossless_native);
    let handoff_path = agy_spec.handoff_file.unwrap();
    assert!(handoff_path.is_file());
    let handoff = fs::read_to_string(&handoff_path).unwrap();
    assert!(handoff.contains("Fix virtio-fs mount race"));
    assert!(handoff.contains("I found the race condition."));
}

#[test]
fn agy_brain_transcript_and_artifacts_import_into_claude() {
    let tmp = tempdir().unwrap();
    let store = RelayStore::open(tmp.path().join("relay")).unwrap();
    let home = tmp.path().join("home");
    let env = HarnessEnv::system(&home);
    let brain = tmp.path().join("brain").join("conv-abc-123");
    let logs = brain.join(".system_generated").join("logs");
    fs::create_dir_all(&logs).unwrap();

    let transcript = r#"{"role":"user","content":"Implement relay store","timestamp":"2026-11-28T12:00:00Z"}
{"role":"assistant","content":"Done!","thought_summary":"Wrote store.rs","tool_calls":[{"id":"t1","name":"run_command","arguments":{"CommandLine":"cargo test"}}],"timestamp":"2026-11-28T12:00:05Z"}
{"role":"tool_result","call_id":"t1","output":"test result: ok","is_error":false,"timestamp":"2026-11-28T12:00:06Z"}
"#;
    fs::write(logs.join("transcript.jsonl"), transcript).unwrap();
    fs::write(
        brain.join("implementation_plan.md"),
        "# Plan\n- Build canonical store\n",
    )
    .unwrap();

    let mut session =
        ingest_native(&store, "agy", None, &brain, None, Some("/workspace/relay")).unwrap();
    assert_eq!(session.origin_harness, "agy");
    assert!(session.turns.iter().any(|t| matches!(
        t,
        Turn::ToolCall {
            tool: ToolKind::Shell,
            ..
        }
    )));
    assert!(session.turns.iter().any(|t| matches!(
        t,
        Turn::SystemNote { text, .. } if text.contains("implementation_plan.md")
    )));

    // Compile Agy session into native Claude JSONL!
    let claude_spec = prepare_resume(&store, &mut session, "claude", "claude", &env).unwrap();
    let claude_out = fs::read_to_string(claude_spec.native_path.unwrap()).unwrap();
    assert!(claude_out.contains("\"name\":\"Bash\""));
    assert!(claude_out.contains("implementation_plan.md"));
}

#[test]
fn context_sync_preserves_user_markdown_and_roundtrips_memories_skills_mcp() {
    let tmp = tempdir().unwrap();
    let store = RelayStore::open(tmp.path().join("relay")).unwrap();
    let home = tmp.path().join("home");
    let workdir = tmp.path().join("proj");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&workdir).unwrap();
    let env = HarnessEnv::system(&home);

    // Existing user-written CLAUDE.md must not be clobbered.
    let claude_md = home.join(".claude").join("CLAUDE.md");
    fs::create_dir_all(claude_md.parent().unwrap()).unwrap();
    fs::write(&claude_md, "# Personal Rules\nAlways keep tests green.\n").unwrap();

    store
        .save_instructions(&InstructionDoc {
            scope: MemoryScope::User,
            project_dir: None,
            content: "Prefer Rust 2024 idioms.".into(),
        })
        .unwrap();
    store
        .save_memory(&MemoryEntry {
            slug: "build-gate".into(),
            name: "CI Gate".into(),
            description: "Required clippy gate".into(),
            scope: MemoryScope::Project,
            project_dir: Some(workdir.to_string_lossy().into_owned()),
            kind: "project".into(),
            source_harness: Some("codex".into()),
            body: "Run cargo clippy --workspace --all-targets -- -D warnings.".into(),
        })
        .unwrap();
    store
        .save_skill(&SkillEntry {
            name: "release".into(),
            description: "Release checklist".into(),
            skill_md: "---\nname: release\ndescription: Release checklist\n---\n# Steps\n".into(),
        })
        .unwrap();
    store
        .save_mcp(&[McpServerConfig {
            name: "docs".into(),
            transport: McpTransport::Stdio {
                command: "npx".into(),
                args: vec!["-y".into(), "docs-mcp".into()],
                env: BTreeMap::new(),
            },
        }])
        .unwrap();

    let report = sync_before_launch(&store, "claude", &env, &workdir).unwrap();
    assert!(!report.written_files.is_empty());

    let merged_claude_md = fs::read_to_string(&claude_md).unwrap();
    assert!(merged_claude_md.contains("# Personal Rules"));
    assert!(merged_claude_md.contains("Prefer Rust 2024 idioms."));
    assert!(merged_claude_md.contains("CI Gate"));

    // Updating the managed block twice should remain idempotent.
    upsert_managed_block(&claude_md, "Updated block").unwrap();
    let updated = fs::read_to_string(&claude_md).unwrap();
    assert_eq!(updated.matches("<!-- relay:begin -->").count(), 1);
    assert!(updated.contains("# Personal Rules"));

    // Simulate Claude authoring a new memory file during a session, then ingest it back.
    let slug = relay_core::adapters::claude::project_slug(&workdir.to_string_lossy());
    let mem_dir = home
        .join(".claude")
        .join("projects")
        .join(slug)
        .join("memory");
    fs::write(
        mem_dir.join("new_finding.md"),
        "---\nname: New Finding\ndescription: Learned during Claude run\ntype: project\n---\n\nUse sparse files.\n",
    )
    .unwrap();

    let post = ingest_after_exit(&store, "claude", &env, &workdir).unwrap();
    assert!(post.imported_memories.contains(&"new_finding".to_owned()));

    // Now sync to Gemini and verify the new Claude memory + MCP server are materialized.
    sync_before_launch(&store, "gemini", &env, &workdir).unwrap();
    let gemini_md = fs::read_to_string(home.join(".gemini").join("GEMINI.md")).unwrap();
    assert!(gemini_md.contains("Use sparse files."));
    let gemini_settings = fs::read_to_string(home.join(".gemini").join("settings.json")).unwrap();
    assert!(gemini_settings.contains("\"docs\""));
}

#[test]
fn manifest_discovery_loads_mixin_harnesses_d_overrides() {
    let tmp = tempdir().unwrap();
    let dir = tmp.path().join("harnesses.d");
    fs::create_dir_all(&dir).unwrap();
    let fake_bin = tmp.path().join("custom-claude");
    fs::write(&fake_bin, "#!/bin/sh\n").unwrap();

    fs::write(
        dir.join("claude.yaml"),
        format!(
            "id: claude\ndisplay_name: Custom Claude\nadapter: claude\nbinary: {}\nnative_export: true\n",
            fake_bin.display()
        ),
    )
    .unwrap();

    let found = discover_harnesses(Some(&dir));
    let claude = found.iter().find(|h| h.manifest.id == "claude").unwrap();
    assert_eq!(claude.manifest.display_name, "Custom Claude");
    assert!(claude.is_installed());

    // Proxy URL username injection for osbx host-owned multi-subscription routing.
    assert_eq!(
        relay_core::adapters::with_proxy_user("http://127.0.0.1:3128", "work").as_deref(),
        Some("http://work@127.0.0.1:3128")
    );
    assert_eq!(
        relay_core::adapters::with_proxy_user("http://old@127.0.0.1:3128", "personal").as_deref(),
        Some("http://personal@127.0.0.1:3128")
    );
}
