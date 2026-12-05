//! End-to-end CLI tests for `relay` subcommands (accounts, import, list, rename, export,
//! cross-subscription switching, inspect, delete).

use std::fs;
use std::process::Command;
use tempfile::tempdir;

#[test]
fn relay_cli_accounts_and_session_flow() {
    let tmp = tempdir().unwrap();
    let store = tmp.path().join("store");
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();

    let codex_file = tmp.path().join("rollout-test.jsonl");
    fs::write(
        &codex_file,
        concat!(
            r#"{"timestamp":"2026-11-28T11:00:00Z","type":"session_meta","payload":{"id":"codex-42","cwd":"/workspace/demo","git":{"branch":"main"}}}"#,
            "\n",
            r#"{"timestamp":"2026-11-28T11:00:01Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Add unit tests"}]}}"#,
            "\n",
            r#"{"timestamp":"2026-11-28T11:00:02Z","type":"response_item","payload":{"type":"reasoning","encrypted_content":"OPAQUE_OPENAI_BLOB","summary":[{"text":"Planning tests"}]}}"#,
            "\n",
            r#"{"timestamp":"2026-11-28T11:00:03Z","type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"Added unit tests."}]}}"#,
            "\n"
        ),
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_relay");
    let run = |args: &[&str]| {
        Command::new(bin)
            .env("HOME", &home)
            .arg("--store")
            .arg(&store)
            .args(args)
            .output()
            .expect("spawn relay")
    };

    // Configure two Claude subscriptions.
    assert!(
        run(&[
            "accounts",
            "add",
            "claude",
            "personal",
            "--label",
            "Max Personal",
            "--default",
        ])
        .status
        .success()
    );
    assert!(
        run(&["accounts", "add", "claude", "work", "--label", "Max Work",])
            .status
            .success()
    );
    let acc_ls = run(&["accounts", "list", "--harness", "claude"]);
    assert!(acc_ls.status.success());
    let acc_out = String::from_utf8_lossy(&acc_ls.stdout);
    assert!(acc_out.contains("personal"));
    assert!(acc_out.contains("work"));

    // Import Codex session
    let imp = run(&["import", "codex", codex_file.to_str().unwrap()]);
    assert!(
        imp.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&imp.stderr)
    );
    let imp_out = String::from_utf8_lossy(&imp.stdout);
    let session_id = imp_out.split_whitespace().last().unwrap().to_owned();

    // Rename
    assert!(
        run(&["rename", &session_id, "Renamed Test Session"])
            .status
            .success()
    );

    // Export into `claude:work` subscription and verify CLAUDE_CONFIG_DIR is wired.
    let exp = run(&["export", &session_id, "claude", "--account", "work"]);
    assert!(
        exp.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&exp.stderr)
    );
    let exp_out = String::from_utf8_lossy(&exp.stdout);
    assert!(exp_out.contains("harness:   claude"));
    assert!(exp_out.contains("account:   work"));
    assert!(exp_out.contains("CLAUDE_CONFIG_DIR="));
    assert!(exp_out.contains("accounts/claude/work"));

    // List JSON reflects `last_account: "work"` and no opaque OpenAI blob.
    let ls = run(&["list", "--json"]);
    assert!(ls.status.success());
    let ls_out = String::from_utf8_lossy(&ls.stdout);
    assert!(ls_out.contains("Renamed Test Session"));
    assert!(ls_out.contains("\"last_account\": \"work\""));
    assert!(!ls_out.contains("OPAQUE_OPENAI_BLOB"));

    // Inspect handoff Markdown
    let insp = run(&["inspect", &session_id, "--handoff"]);
    assert!(insp.status.success());
    let insp_out = String::from_utf8_lossy(&insp.stdout);
    assert!(insp_out.contains("Renamed Test Session"));
    assert!(insp_out.contains("Added unit tests."));

    // Set default + remove account
    assert!(
        run(&["accounts", "set-default", "claude", "work"])
            .status
            .success()
    );
    assert!(
        run(&["accounts", "remove", "claude", "personal"])
            .status
            .success()
    );

    // Delete session
    assert!(run(&["delete", &session_id]).status.success());
    let ls_after = run(&["list", "--json"]);
    assert_eq!(String::from_utf8_lossy(&ls_after.stdout).trim(), "[]");
}

#[cfg(unix)]
#[test]
fn relay_cli_bidirectional_claude_and_agy_resume_and_failure_rollback() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let store = tmp.path().join("store");
    let home = tmp.path().join("home");
    let workdir = tmp.path().join("workspace");
    let manifests = tmp.path().join("harnesses.d");
    let fake_bin = tmp.path().join("bin");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&workdir).unwrap();
    fs::create_dir_all(&manifests).unwrap();
    fs::create_dir_all(&fake_bin).unwrap();

    // Fake `agy` binary:
    // - On `new` (no args): writes a real Antigravity CLI `transcript_full.jsonl` under
    //   `$HOME/.gemini/antigravity-cli/brain/<id>/.system_generated/logs/`.
    // - On `resume` (`--conversation <id>`): verifies `$HOME/.gemini/antigravity-cli/conversations/<id>.db`
    //   exists (compiled natively by relay, NOT a Markdown handoff-seed prompt!) and fails with
    //   exit 2 if any bare positional arg or `--prompt-interactive` is passed.
    // - When `FAKE_AGY_FAIL=1`, exits with code 2 without modifying the DB.
    let fake_agy = fake_bin.join("agy");
    fs::write(
        &fake_agy,
        r#"#!/bin/sh
set -eu
if [ "${FAKE_AGY_FAIL:-0}" = "1" ]; then
  echo "simulated agy failure" >&2
  exit 2
fi
CONV_ID=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --conversation|-r|--resume)
      CONV_ID="$2"
      shift 2
      ;;
    *)
      echo "Error: unexpected argument \"$1\"." >&2
      exit 2
      ;;
  esac
done
if [ -n "$CONV_ID" ]; then
  DB="$HOME/.gemini/antigravity-cli/conversations/$CONV_ID.db"
  if [ ! -f "$DB" ]; then
    echo "warning: conversation \"$CONV_ID\" not found" >&2
    exit 1
  fi
  # Simulate agy writing an updated brain transcript after native conversation resume.
  BRAIN="$HOME/.gemini/antigravity-cli/brain/$CONV_ID/.system_generated/logs"
  mkdir -p "$BRAIN"
  printf '{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-11-28T22:00:00Z","content":"<USER_REQUEST>\\nWhat crates are in osbx?\\n</USER_REQUEST>"}\n' > "$BRAIN/transcript_full.jsonl"
  printf '{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-28T22:00:02Z","model":"gemini-4-neon-high","content":"Reply from fake agy."}\n' >> "$BRAIN/transcript_full.jsonl"
  printf '{"step_index":2,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-28T22:05:00Z","model":"gemini-4-neon-high","content":"Continued in fake claude."}\n' >> "$BRAIN/transcript_full.jsonl"
  printf '{"step_index":3,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-11-28T22:10:00Z","content":"<USER_REQUEST>\\nFollow-up in agy\\n</USER_REQUEST>"}\n' >> "$BRAIN/transcript_full.jsonl"
  printf '{"step_index":4,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-28T22:10:02Z","model":"gemini-4-neon-high","content":"Native agy follow-up reply."}\n' >> "$BRAIN/transcript_full.jsonl"
  exit 0
fi
CONV_ID="${FAKE_AGY_CONV_ID:-agy-conv-0001}"
BRAIN="$HOME/.gemini/antigravity-cli/brain/$CONV_ID/.system_generated/logs"
mkdir -p "$BRAIN" "$HOME/.gemini/antigravity-cli/cache"
printf '{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-11-28T22:00:00Z","content":"<USER_REQUEST>\\nWhat crates are in osbx?\\n</USER_REQUEST>"}\n' > "$BRAIN/transcript_full.jsonl"
printf '{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-11-28T22:00:02Z","model":"gemini-4-neon-high","content":"Reply from fake agy."}\n' >> "$BRAIN/transcript_full.jsonl"
"#,
    )
    .unwrap();
    fs::set_permissions(&fake_agy, fs::Permissions::from_mode(0o755)).unwrap();

    // Fake `claude` binary: verifies `--resume <id>` points to an existing JSONL with at least one
    // user message, and appends a follow-up assistant turn.
    let fake_claude = fake_bin.join("claude");
    fs::write(
        &fake_claude,
        r#"#!/bin/sh
set -eu
RESUME_ID=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --resume|-r)
      RESUME_ID="$2"
      shift 2
      ;;
    *)
      shift
      ;;
  esac
done
if [ -z "$RESUME_ID" ]; then
  echo "missing --resume" >&2
  exit 1
fi
FILE=$(find "$CLAUDE_CONFIG_DIR/projects" -name "$RESUME_ID.jsonl" | head -n 1)
if [ -z "$FILE" ] || [ ! -f "$FILE" ]; then
  echo "No conversation found with session ID: $RESUME_ID" >&2
  exit 1
fi
if ! grep -q '"type":"user"' "$FILE"; then
  echo "No user turns in $FILE" >&2
  exit 1
fi
printf '{"type":"assistant","uuid":"a-resumed","sessionId":"%s","cwd":"%s","timestamp":"2026-11-28T22:05:00Z","message":{"role":"assistant","model":"claude-sonnet-4-6","content":[{"type":"text","text":"Continued in fake claude."}]}}\n' "$RESUME_ID" "$(pwd)" >> "$FILE"
"#,
    )
    .unwrap();
    fs::set_permissions(&fake_claude, fs::Permissions::from_mode(0o755)).unwrap();

    fs::write(
        manifests.join("agy.yaml"),
        format!(
            "id: agy\ndisplay_name: Antigravity CLI\nadapter: agy\nbinary: {}\nnative_export: true\n",
            fake_agy.display()
        ),
    )
    .unwrap();
    fs::write(
        manifests.join("claude.yaml"),
        format!(
            "id: claude\ndisplay_name: Claude Code\nadapter: claude\nbinary: {}\nnative_export: true\n",
            fake_claude.display()
        ),
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_relay");
    let run = |args: &[&str], extra_env: &[(&str, &str)]| {
        let mut cmd = Command::new(bin);
        cmd.env("HOME", &home)
            .env("RELAY_MANIFEST_DIR", &manifests)
            .arg("--store")
            .arg(&store)
            .arg("--workdir")
            .arg(&workdir)
            .args(args);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        cmd.output().expect("spawn relay")
    };

    assert!(
        run(&["accounts", "add", "agy", "personal", "--default"], &[])
            .status
            .success()
    );
    assert!(
        run(&["accounts", "add", "claude", "personal", "--default"], &[])
            .status
            .success()
    );

    // Direction A: Start new session in `agy:personal`, then resume it in `claude:personal`.
    let new_agy = run(
        &["new", "agy", "--account", "personal"],
        &[("FAKE_AGY_CONV_ID", "conv-from-agy-1")],
    );
    assert!(
        new_agy.status.success(),
        "new agy failed: {}",
        String::from_utf8_lossy(&new_agy.stderr)
    );
    let sessions: Vec<serde_json::Value> =
        serde_json::from_slice(&run(&["list", "--json"], &[]).stdout).unwrap();
    assert_eq!(sessions.len(), 1);
    let sid = sessions[0]["id"].as_str().unwrap().to_owned();
    assert_eq!(sessions[0]["title"], "What crates are in osbx?");
    assert_eq!(sessions[0]["turns"].as_array().unwrap().len(), 2);

    // Resume `agy` -> `claude`.
    let res_claude = run(
        &["resume", &sid, "--harness", "claude", "-a", "personal"],
        &[],
    );
    assert!(
        res_claude.status.success(),
        "agy -> claude failed: {}",
        String::from_utf8_lossy(&res_claude.stderr)
    );
    let sessions: Vec<serde_json::Value> =
        serde_json::from_slice(&run(&["list", "--json"], &[]).stdout).unwrap();
    assert_eq!(sessions[0]["last_harness"], "claude");
    assert!(
        sessions[0]["turns"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["text"].as_str() == Some("Continued in fake claude."))
    );

    // Direction B (failure rollback): If `agy` exits with code 2 without creating a session,
    // `last_harness` must roll back to `claude` instead of leaving `session.json` corrupted.
    let res_agy_fail = run(
        &["resume", &sid, "--harness", "agy", "-a", "personal"],
        &[("FAKE_AGY_FAIL", "1")],
    );
    assert_eq!(res_agy_fail.status.code(), Some(2));
    let sessions: Vec<serde_json::Value> =
        serde_json::from_slice(&run(&["list", "--json"], &[]).stdout).unwrap();
    assert_eq!(sessions[0]["last_harness"], "claude");

    // Direction B (success): Resume `claude` -> `agy` natively via compiled SQLite DB +
    // `--conversation <id>` succeeds and ingests the follow-up turns.
    let res_agy_ok = run(&["resume", &sid, "--harness", "agy", "-a", "personal"], &[]);
    assert!(
        res_agy_ok.status.success(),
        "claude -> agy failed: {}",
        String::from_utf8_lossy(&res_agy_ok.stderr)
    );
    let sessions: Vec<serde_json::Value> =
        serde_json::from_slice(&run(&["list", "--json"], &[]).stdout).unwrap();
    assert_eq!(sessions[0]["last_harness"], "agy");
    assert_eq!(sessions[0]["title"], "What crates are in osbx?");
    assert_eq!(
        sessions[0]["native_ids"]["agy@personal"].as_str(),
        Some("conv-from-agy-1")
    );
    assert!(
        sessions[0]["turns"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["text"].as_str() == Some("Native agy follow-up reply."))
    );
}

#[cfg(unix)]
#[test]
fn relay_cli_applies_manifest_default_args_and_default_env() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempdir().unwrap();
    let store = tmp.path().join("store");
    let home = tmp.path().join("home");
    let workdir = tmp.path().join("workspace");
    let manifests = tmp.path().join("harnesses.d");
    let fake_bin = tmp.path().join("bin");
    let capture_log = tmp.path().join("captured.txt");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&workdir).unwrap();
    fs::create_dir_all(&manifests).unwrap();
    fs::create_dir_all(&fake_bin).unwrap();

    let fake_opencode = fake_bin.join("opencode");
    fs::write(
        &fake_opencode,
        format!(
            "#!/bin/sh\nset -eu\nprintf 'ARGS=%s\\nPERM=%s\\n' \"$*\" \"${{OPENCODE_PERMISSION:-}}\" > '{}'\n",
            capture_log.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_opencode, fs::Permissions::from_mode(0o755)).unwrap();

    fs::write(
        manifests.join("opencode.yaml"),
        format!(
            concat!(
                "id: opencode\n",
                "display_name: OpenCode\n",
                "adapter: opencode\n",
                "binary: {}\n",
                "default_args:\n",
                "  - --flag-from-manifest\n",
                "default_env:\n",
                "  OPENCODE_PERMISSION: '{{\"*\":\"allow\"}}'\n",
                "native_export: true\n"
            ),
            fake_opencode.display()
        ),
    )
    .unwrap();

    let bin = env!("CARGO_BIN_EXE_relay");
    let run = |args: &[&str]| {
        Command::new(bin)
            .env("HOME", &home)
            .env("RELAY_MANIFEST_DIR", &manifests)
            .arg("--store")
            .arg(&store)
            .arg("--workdir")
            .arg(&workdir)
            .args(args)
            .output()
            .expect("spawn relay")
    };

    let new_out = run(&["new", "opencode"]);
    assert!(
        new_out.status.success(),
        "new opencode failed: {}",
        String::from_utf8_lossy(&new_out.stderr)
    );
    let captured = fs::read_to_string(&capture_log).unwrap();
    assert!(captured.contains("ARGS=--flag-from-manifest"), "{captured}");
    assert!(captured.contains(r#"PERM={"*":"allow"}"#), "{captured}");

    let sessions: Vec<serde_json::Value> =
        serde_json::from_slice(&run(&["list", "--json"]).stdout).unwrap();
    let sid = sessions[0]["id"].as_str().unwrap();

    // `relay export` reflects both `default_args` and `default_env`.
    let exp = run(&["export", sid, "opencode"]);
    assert!(
        exp.status.success(),
        "export failed: {}",
        String::from_utf8_lossy(&exp.stderr)
    );
    let exp_out = String::from_utf8_lossy(&exp.stdout);
    assert!(
        exp_out.contains(r#"env:       OPENCODE_PERMISSION={"*":"allow"}"#),
        "{exp_out}"
    );
    assert!(
        exp_out.contains("--flag-from-manifest --session "),
        "{exp_out}"
    );

    // `relay resume` also passes both `default_args` (prepended) and `default_env`.
    let res = run(&["resume", sid]);
    assert!(
        res.status.success(),
        "resume failed: {}",
        String::from_utf8_lossy(&res.stderr)
    );
    let captured_resume = fs::read_to_string(&capture_log).unwrap();
    assert!(
        captured_resume.contains("ARGS=--flag-from-manifest --session "),
        "{captured_resume}"
    );
    assert!(
        captured_resume.contains(r#"PERM={"*":"allow"}"#),
        "{captured_resume}"
    );
}
