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
