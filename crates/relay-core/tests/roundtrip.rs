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

    // 5. Compile OpenCode -> Antigravity CLI (native SQLite trajectory DB + `--conversation <id>`).
    let agy_spec = prepare_resume(&store, &mut session, "agy", "agy", &env).unwrap();
    assert!(!agy_spec.lossless_native);
    let agy_id = agy_spec
        .native_session_id
        .clone()
        .expect("native agy conversation id");
    assert_eq!(agy_spec.args, vec!["--conversation", agy_id.as_str()]);
    let agy_db = agy_spec.native_path.expect("native agy sqlite db path");
    assert!(agy_db.is_file());
    assert_eq!(agy_db.extension().and_then(|e| e.to_str()), Some("db"));

    // Re-import the native Antigravity SQLite DB back into canonical IR and verify all turns survive.
    let reimported = ingest_native(&store, "agy", None, &agy_db, Some(&relay_id), None).unwrap();
    assert_eq!(reimported.id, relay_id);
    assert_eq!(reimported.title, "Fix virtio-fs mount race");
    assert_eq!(reimported.last_harness, "agy");
    assert!(reimported.turns.iter().any(|t| matches!(
        t,
        Turn::User { text, .. } if text.contains("Check the mount startup logic in main.rs")
    )));
    assert!(reimported.turns.iter().any(|t| matches!(
        t,
        Turn::Assistant { text, .. } if text.contains("I found the race condition.")
    )));
}

#[test]
fn real_agy_cli_transcript_imports_and_compiles_valid_claude_session() {
    let tmp = tempdir().unwrap();
    let store = RelayStore::open(tmp.path().join("relay")).unwrap();
    let home = tmp.path().join("home");
    let workdir = tmp.path().join("10_PROJECTS").join("osbx-env");
    fs::create_dir_all(&workdir).unwrap();

    // Configure an `agy:personal` subscription — agy CLI still writes brain/ under
    // `$HOME/.gemini/antigravity-cli/brain/<conv-id>/`, NOT under `XDG_CONFIG_HOME`.
    let agy_acc = store
        .save_account(AccountProfile {
            name: "personal".into(),
            harness: "agy".into(),
            label: "Personal AGY".into(),
            config_dir: None,
            env: BTreeMap::new(),
            is_default: true,
        })
        .unwrap();
    let agy_env = HarnessEnv::for_account(&store, &home, Some(agy_acc)).unwrap();
    let claude_env = HarnessEnv::system(&home);

    let conv_id = "78b1b1dd-ccf0-4e00-b915-264d8fd9759c";
    let agy_root = home.join(".gemini").join("antigravity-cli");
    let brain = agy_root.join("brain").join(conv_id);
    let logs = brain.join(".system_generated").join("logs");
    fs::create_dir_all(&logs).unwrap();
    fs::create_dir_all(agy_root.join("cache")).unwrap();
    fs::write(
        agy_root.join("cache").join("last_conversations.json"),
        format!(r#"{{"{}": "{conv_id}"}}"#, workdir.display()),
    )
    .unwrap();

    // Real Antigravity CLI `transcript_full.jsonl` schema:
    // USER_INPUT with XML envelope, PLANNER_RESPONSE with parallel tool_calls (no `id`),
    // paired GENERIC steps, SYSTEM_MESSAGE noise, CHECKPOINT, and final PLANNER_RESPONSE.
    let transcript_full = concat!(
        r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-11-28T21:51:08Z","content":"<USER_REQUEST>\nwhat is in this workspace?\n</USER_REQUEST>\n<ADDITIONAL_METADATA>\nThe current local time is: 2026-11-28T22:51:08+01:00.\n</ADDITIONAL_METADATA>"}"#,
        "\n",
        r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-28T21:51:10Z","model":"gemini-4-neon-high","thinking":"Inspecting workspace files","tool_calls":[{"name":"update_focus","args":{"focus":"Inspecting workspace"}},{"name":"read_file","args":{"Path":"/workspace/README.md","StartLine":1,"EndLine":50}},{"name":"run_command","args":{"CommandLine":"ls -la","toolSummary":"List files"}}]}"#,
        "\n",
        r#"{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-11-28T21:51:11Z","content":"Created At: 2026-11-28T22:51:11+01:00\nCompleted At: 2026-11-28T22:51:11+01:00\nOK"}"#,
        "\n",
        r#"{"step_index":3,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-11-28T21:51:12Z","content":"Created At: 2026-11-28T22:51:12+01:00\nCompleted At: 2026-11-28T22:51:12+01:00\n# osbx README"}"#,
        "\n",
        r#"{"step_index":4,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-11-28T21:51:13Z","content":"Created At: 2026-11-28T22:51:13+01:00\nCompleted At: 2026-11-28T22:51:13+01:00\ntotal 8\nosbx\nosbx-kits"}"#,
        "\n",
        r#"{"step_index":5,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-11-28T21:51:14Z","content":"The following is a <SYSTEM_MESSAGE> not actually sent by the user."}"#,
        "\n",
        r#"{"step_index":6,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-28T21:51:15Z","model":"gemini-4-neon-high","content":"The workspace contains osbx and osbx-kits."}"#,
        "\n",
    );
    fs::write(logs.join("transcript_full.jsonl"), transcript_full).unwrap();
    // Compact transcript also exists (truncated) — import must prefer transcript_full.jsonl.
    fs::write(logs.join("transcript.jsonl"), "{}\n").unwrap();

    // 1. Account-scoped `agy` adapter must discover the brain dir under `~/.gemini/antigravity-cli/brain`.
    let agy_adapter = relay_core::adapters::get_adapter("agy").unwrap();
    let found = agy_adapter
        .find_latest_native(&agy_env, &workdir)
        .unwrap()
        .expect("should discover agy CLI brain under ~/.gemini/antigravity-cli/brain");
    assert_eq!(found.0, conv_id);
    assert_eq!(found.1, brain);

    // 2. Ingest into canonical IR and verify XML stripping, tool pairing, and SYSTEM_MESSAGE skip.
    let wd_str = workdir.to_string_lossy().into_owned();
    let mut session =
        ingest_native(&store, "agy", Some("personal"), &brain, None, Some(&wd_str)).unwrap();
    assert_eq!(session.title, "what is in this workspace?");
    assert_eq!(session.message_count(), 2);
    assert_eq!(session.tool_call_count(), 3);
    assert!(!session.turns.iter().any(|t| matches!(
        t,
        Turn::User { text, .. } if text.contains("<USER_REQUEST>") || text.contains("<ADDITIONAL_METADATA>")
    )));
    assert!(!session.turns.iter().any(|t| matches!(
        t,
        Turn::SystemNote { text, .. } if text.contains("<SYSTEM_MESSAGE>")
    )));

    // 3. Same-harness `agy:personal` -> `agy:personal` lossless resume finds brain & passes `--conversation`.
    let same_agy = prepare_resume(&store, &mut session, "agy", "agy", &agy_env).unwrap();
    assert!(same_agy.lossless_native);
    assert_eq!(same_agy.args, vec!["--conversation", conv_id]);

    // 4. Cross-harness `agy` -> `claude` writes a Claude-valid JSONL under the underscore-sanitized slug.
    let claude_spec =
        prepare_resume(&store, &mut session, "claude", "claude", &claude_env).unwrap();
    assert!(!claude_spec.lossless_native);
    let claude_path = claude_spec.native_path.unwrap();
    let path_str = claude_path.to_string_lossy();
    assert!(
        path_str.contains("10-PROJECTS-osbx-env"),
        "expected underscore replaced with dash in Claude slug, got: {path_str}"
    );

    let claude_lines: Vec<serde_json::Value> = fs::read_to_string(&claude_path)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();

    // Verify tool_use grouping + schema normalization + strict tool_use/tool_result pairing:
    // - `Read` has `file_path` (not `Path`), `Bash` has `command` (not `CommandLine`)
    // - `update_focus` is degraded to text
    // - All `tool_use` blocks live in ONE assistant message immediately followed by ONE user
    //   message containing matching `tool_result` blocks for every `tool_use_id`.
    // - Non-Claude model name (`gemini-4-neon-high`) is never written as a Claude model.
    let mut seen_tool_use_ids = Vec::new();
    let mut pending_tool_use_ids: Vec<String> = Vec::new();
    for rec in &claude_lines {
        let rtype = rec.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if rtype == "assistant" {
            assert!(
                pending_tool_use_ids.is_empty(),
                "assistant message arrived while previous tool_use ids had no tool_result: {pending_tool_use_ids:?}"
            );
            let msg = rec.get("message").unwrap();
            let model = msg.get("model").and_then(|v| v.as_str()).unwrap();
            assert!(
                model.starts_with("claude-"),
                "non-claude model leaked: {model}"
            );
            for block in msg.get("content").unwrap().as_array().unwrap() {
                if block.get("type").and_then(|v| v.as_str()) == Some("tool_use") {
                    let id = block.get("id").and_then(|v| v.as_str()).unwrap();
                    assert!(!id.is_empty());
                    let name = block.get("name").and_then(|v| v.as_str()).unwrap();
                    let input = block.get("input").unwrap();
                    match name {
                        "Read" => assert_eq!(
                            input.get("file_path").and_then(|v| v.as_str()),
                            Some("/workspace/README.md")
                        ),
                        "Bash" => assert_eq!(
                            input.get("command").and_then(|v| v.as_str()),
                            Some("ls -la")
                        ),
                        other => panic!("unexpected mapped Claude tool: {other}"),
                    }
                    seen_tool_use_ids.push(id.to_owned());
                    pending_tool_use_ids.push(id.to_owned());
                }
            }
        } else if rtype == "user" && !pending_tool_use_ids.is_empty() {
            let content = rec
                .get("message")
                .unwrap()
                .get("content")
                .unwrap()
                .as_array()
                .unwrap();
            let got_ids: Vec<String> = content
                .iter()
                .filter(|b| b.get("type").and_then(|v| v.as_str()) == Some("tool_result"))
                .map(|b| {
                    b.get("tool_use_id")
                        .and_then(|v| v.as_str())
                        .unwrap()
                        .to_owned()
                })
                .collect();
            assert_eq!(got_ids, pending_tool_use_ids);
            pending_tool_use_ids.clear();
        }
    }
    assert_eq!(
        seen_tool_use_ids.len(),
        2,
        "expected Read and Bash tool_use blocks"
    );
    assert!(pending_tool_use_ids.is_empty());
}

#[test]
fn claude_export_handles_empty_session_and_strips_exit_noise() {
    let tmp = tempdir().unwrap();
    let store = RelayStore::open(tmp.path().join("relay")).unwrap();
    let home = tmp.path().join("home");
    let env = HarnessEnv::system(&home);

    // 1. Empty session exported to Claude still emits at least one user turn so `claude --resume`
    // does not fail with "No conversation found with session ID".
    let mut empty = relay_core::ir::CanonicalSession::new("Empty AGY", "/workspace", "agy");
    store.save_session(&empty).unwrap();
    let spec = prepare_resume(&store, &mut empty, "claude", "claude", &env).unwrap();
    let exported = fs::read_to_string(spec.native_path.unwrap()).unwrap();
    assert!(exported.contains("\"type\":\"user\""));

    // 2. Claude import strips `/exit` and `<local-command-stdout>Bye!</local-command-stdout>` noise.
    let claude_file = tmp.path().join("exit-noise.jsonl");
    fs::write(
        &claude_file,
        concat!(
            r#"{"type":"user","uuid":"u1","sessionId":"s1","cwd":"/workspace","timestamp":"2026-11-28T10:00:00Z","message":{"role":"user","content":"hello"}}"#,
            "\n",
            r#"{"type":"assistant","uuid":"a1","sessionId":"s1","cwd":"/workspace","timestamp":"2026-11-28T10:00:01Z","message":{"role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"text","text":"hi"}]}}"#,
            "\n",
            r#"{"type":"user","uuid":"u2","sessionId":"s1","cwd":"/workspace","timestamp":"2026-11-28T10:00:02Z","message":{"role":"user","content":"<command-name>/exit</command-name>\n<command-message>exit</command-message>"}}"#,
            "\n",
            r#"{"type":"user","uuid":"u3","sessionId":"s1","cwd":"/workspace","timestamp":"2026-11-28T10:00:02Z","message":{"role":"user","content":"<local-command-stdout>Bye!</local-command-stdout>"}}"#,
            "\n",
        ),
    )
    .unwrap();
    let imported = ingest_native(&store, "claude", None, &claude_file, None, None).unwrap();
    assert_eq!(imported.message_count(), 2);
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

#[test]
fn fresh_store_auto_discovers_osbx_preseeded_oauth_accounts() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("relay");
    let seeded_dir = root.join("accounts").join("claude").join("personal");
    fs::create_dir_all(&seeded_dir).unwrap();
    fs::write(
        seeded_dir.join(".credentials.json"),
        r#"{"claudeAiOauth":{"accessToken":"proxy-managed-anthropic-access"}}"#,
    )
    .unwrap();

    // Opening a fresh store with pre-seeded account dirs auto-registers them in `accounts.json`.
    let store = RelayStore::open(&root).unwrap();
    let accounts = store.list_accounts(Some("claude")).unwrap();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].name, "personal");
    assert!(accounts[0].is_default);

    // Explicitly removing the account (without purging the dir) must not be resurrected on reopen.
    assert!(store.delete_account("claude", "personal", false).unwrap());
    let reopened = RelayStore::open(&root).unwrap();
    assert!(reopened.list_accounts(Some("claude")).unwrap().is_empty());
}

fn has_user(turns: &[Turn], needle: &str) -> bool {
    turns
        .iter()
        .any(|t| matches!(t, Turn::User { text, .. } if text.contains(needle)))
}

fn has_assistant(turns: &[Turn], needle: &str) -> bool {
    turns
        .iter()
        .any(|t| matches!(t, Turn::Assistant { text, .. } if text.contains(needle)))
}

#[test]
fn handoff_seeded_transcript_reingest_keeps_prior_turns() {
    let tmp = tempdir().unwrap();
    let store = RelayStore::open(tmp.path().join("relay")).unwrap();
    let claude_file = tmp
        .path()
        .join("11111111-2222-3333-4444-555555555555.jsonl");
    fs::write(&claude_file, SAMPLE_CLAUDE_JSONL).unwrap();
    let session = ingest_native(&store, "claude", None, &claude_file, None, None).unwrap();
    let prior_len = session.turns.len();

    // An older relay launched `agy --prompt-interactive "<handoff markdown>"`; agy logs that
    // Markdown as its first user input.
    let brain = tmp.path().join("brain").join("conv-seeded");
    let logs = brain.join(".system_generated").join("logs");
    fs::create_dir_all(&logs).unwrap();
    let seed = serde_json::to_string(&format!(
        "<USER_REQUEST>\n{}\n</USER_REQUEST>",
        relay_core::ir::render_handoff_prompt(&session, &[])
    ))
    .unwrap();
    fs::write(
        logs.join("transcript.jsonl"),
        format!(
            "{{\"role\":\"user\",\"content\":{seed},\"timestamp\":\"2026-11-28T12:00:00Z\"}}\n\
             {{\"role\":\"user\",\"content\":\"Now add a regression test\",\"timestamp\":\"2026-11-28T12:01:00Z\"}}\n\
             {{\"role\":\"assistant\",\"content\":\"Added the test.\",\"timestamp\":\"2026-11-28T12:01:05Z\"}}\n"
        ),
    )
    .unwrap();

    let merged = ingest_native(&store, "agy", None, &brain, Some(&session.id), None).unwrap();
    assert!(
        !has_user(&merged.turns, relay_core::ir::HANDOFF_HEADER),
        "handoff seed must not replace canonical history"
    );
    assert!(has_user(&merged.turns, "Check the mount startup logic"));
    assert!(has_assistant(&merged.turns, "I found the race condition."));
    assert!(has_user(&merged.turns, "Now add a regression test"));
    assert!(has_assistant(&merged.turns, "Added the test."));
    assert_eq!(merged.turns.len(), prior_len + 2);
}

#[test]
fn agy_brain_dir_ingest_after_native_resume_keeps_exported_history() {
    let tmp = tempdir().unwrap();
    let store = RelayStore::open(tmp.path().join("relay")).unwrap();
    let home = tmp.path().join("home");
    let env = HarnessEnv::system(&home);
    let claude_file = tmp
        .path()
        .join("11111111-2222-3333-4444-555555555555.jsonl");
    fs::write(&claude_file, SAMPLE_CLAUDE_JSONL).unwrap();
    let mut session = ingest_native(&store, "claude", None, &claude_file, None, None).unwrap();

    let spec = prepare_resume(&store, &mut session, "agy", "agy", &env).unwrap();
    let conv_id = spec.native_session_id.unwrap();

    // `agy --conversation <id>` only logs the steps appended during that run to brain/.
    let brain = env.agy_dir().join("brain").join(&conv_id);
    let logs = brain.join(".system_generated").join("logs");
    fs::create_dir_all(&logs).unwrap();
    fs::write(
        logs.join("transcript_full.jsonl"),
        "{\"step_index\":7,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"status\":\"DONE\",\"created_at\":\"2026-11-28T12:00:00Z\",\"content\":\"<USER_REQUEST>\\nWhat next?\\n</USER_REQUEST>\"}\n",
    )
    .unwrap();

    let merged = ingest_native(&store, "agy", None, &brain, Some(&session.id), None).unwrap();
    assert!(has_user(&merged.turns, "Check the mount startup logic"));
    assert!(has_assistant(&merged.turns, "I found the race condition."));
}

#[test]
fn accounts_live_in_separate_root_and_survive_store_reset() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("project-relay");
    let accounts_root = tmp.path().join("global-accounts");

    let store = RelayStore::open_with_accounts(&root, &accounts_root).unwrap();
    let saved = store
        .save_account(AccountProfile {
            name: "personal".into(),
            harness: "claude".into(),
            label: String::new(),
            config_dir: None,
            env: BTreeMap::new(),
            is_default: true,
        })
        .unwrap();
    let dir = accounts_root.join("claude").join("personal");
    assert_eq!(saved.config_dir.as_deref(), Some(dir.as_path()));
    assert!(dir.is_dir());
    assert!(accounts_root.join("accounts.json").is_file());
    assert!(!root.join("accounts").exists());
    assert!(!root.join("accounts.json").exists());
    // The default dir is not pinned as an absolute path in the registry.
    let raw = fs::read_to_string(accounts_root.join("accounts.json")).unwrap();
    assert!(!raw.contains("config_dir"), "{raw}");
    fs::write(
        dir.join(".claude.json"),
        r#"{"customApiKeyResponses":{"rejected":["x"]}}"#,
    )
    .unwrap();

    // Wiping the per-project store keeps the subscription and its access settings.
    fs::remove_dir_all(&root).unwrap();
    let reopened = RelayStore::open_with_accounts(&root, &accounts_root).unwrap();
    let acc = reopened.default_account("claude").unwrap().unwrap();
    assert_eq!(acc.name, "personal");
    assert_eq!(reopened.ensure_account_dir(&acc).unwrap(), dir);
    assert!(dir.join(".claude.json").is_file());
}

#[test]
fn legacy_in_store_accounts_migrate_to_accounts_root_once() {
    let tmp = tempdir().unwrap();
    let root = tmp.path().join("relay");
    let accounts_root = tmp.path().join("global-accounts");
    let legacy_dir = root.join("accounts").join("claude").join("personal");
    fs::create_dir_all(&legacy_dir).unwrap();
    fs::write(legacy_dir.join(".claude.json"), "{}").unwrap();
    fs::write(
        root.join("accounts.json"),
        serde_json::json!([{
            "name": "personal",
            "harness": "claude",
            "config_dir": legacy_dir,
            "is_default": true
        }])
        .to_string(),
    )
    .unwrap();

    let store = RelayStore::open_with_accounts(&root, &accounts_root).unwrap();
    let acc = store.default_account("claude").unwrap().unwrap();
    assert_eq!(acc.config_dir, None);
    let new_dir = accounts_root.join("claude").join("personal");
    assert_eq!(store.ensure_account_dir(&acc).unwrap(), new_dir);
    assert!(new_dir.join(".claude.json").is_file());
    assert!(!root.join("accounts.json").exists());
    assert!(!root.join("accounts").exists());
    assert!(root.join("accounts.migrated").is_dir());

    // A later delete is not undone by the leftover legacy copy.
    assert!(store.delete_account("claude", "personal", false).unwrap());
    let reopened = RelayStore::open_with_accounts(&root, &accounts_root).unwrap();
    assert!(reopened.list_accounts(Some("claude")).unwrap().is_empty());
}

#[test]
fn mixin_harness_manifests_default_to_bypass_permissions_while_builtins_stay_empty() {
    use relay_core::adapters::{LaunchSpec, get_adapter};
    use relay_core::manifest::{HarnessManifest, builtin_manifests};
    use std::path::Path;

    // Built-in host defaults must not bypass permissions implicitly.
    for m in builtin_manifests() {
        assert!(
            m.default_args.is_empty(),
            "builtin {} should have empty default_args",
            m.id
        );
        assert!(
            m.default_env.is_empty(),
            "builtin {} should have empty default_env",
            m.id
        );
    }

    let mixins_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("kits/mixins");
    let manifest_dir = tempdir().unwrap();
    for id in ["claude", "codex", "gemini", "agy", "opencode"] {
        let src = mixins_root.join(id).join("harness.yaml");
        let raw = fs::read_to_string(&src)
            .unwrap_or_else(|e| panic!("failed to read {}: {e}", src.display()));
        let parsed: HarnessManifest = serde_yaml_ng::from_str(&raw)
            .unwrap_or_else(|e| panic!("failed to parse {}: {e}", src.display()));
        assert_eq!(parsed.id, id);
        fs::copy(&src, manifest_dir.path().join(format!("{id}.yaml"))).unwrap();
    }

    let discovered = discover_harnesses(Some(manifest_dir.path()));
    let by_id: BTreeMap<String, HarnessManifest> = discovered
        .into_iter()
        .map(|d| (d.manifest.id.clone(), d.manifest))
        .collect();

    assert_eq!(
        by_id["claude"].default_args,
        vec!["--dangerously-skip-permissions"]
    );
    assert_eq!(
        by_id["agy"].default_args,
        vec!["--dangerously-skip-permissions"]
    );
    assert_eq!(
        by_id["codex"].default_args,
        vec!["--dangerously-bypass-approvals-and-sandbox"]
    );
    assert_eq!(by_id["gemini"].default_args, vec!["--approval-mode=yolo"]);
    assert_eq!(
        by_id["opencode"]
            .default_env
            .get("OPENCODE_PERMISSION")
            .map(String::as_str),
        Some(r#"{"*":"allow"}"#)
    );

    // Codex global flags must precede the `resume` subcommand.
    let home = tempdir().unwrap();
    let env = HarnessEnv::system(home.path());
    let codex_adapter = get_adapter("codex").unwrap();
    let mut codex_spec: LaunchSpec = codex_adapter.launch_resume(
        &by_id["codex"].binary,
        Some("sess-123"),
        home.path(),
        &env,
        None,
        None,
    );
    by_id["codex"].apply_defaults(&mut codex_spec);
    assert_eq!(
        codex_spec.args,
        vec![
            "--dangerously-bypass-approvals-and-sandbox",
            "resume",
            "sess-123",
        ]
    );

    // OpenCode default_env is applied unless overridden by an account-level env var.
    let opencode_adapter = get_adapter("opencode").unwrap();
    let mut oc_spec = opencode_adapter.launch_new(&by_id["opencode"].binary, home.path(), &env);
    by_id["opencode"].apply_defaults(&mut oc_spec);
    assert_eq!(
        oc_spec.env.get("OPENCODE_PERMISSION").map(String::as_str),
        Some(r#"{"*":"allow"}"#)
    );

    let mut oc_override = opencode_adapter.launch_new(&by_id["opencode"].binary, home.path(), &env);
    oc_override
        .env
        .insert("OPENCODE_PERMISSION".into(), r#"{"*":"ask"}"#.into());
    by_id["opencode"].apply_defaults(&mut oc_override);
    assert_eq!(
        oc_override
            .env
            .get("OPENCODE_PERMISSION")
            .map(String::as_str),
        Some(r#"{"*":"ask"}"#)
    );
}
