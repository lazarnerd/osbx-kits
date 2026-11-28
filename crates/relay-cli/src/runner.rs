//! Subprocess PTY handoff runner: account/subscription resolution, pre-launch sync + compile,
//! spawn on inherited stdio, and post-exit session & memory ingestion.

use relay_core::adapters::agy::brain_transcript_path;
use relay_core::adapters::{
    HarnessAdapter, HarnessEnv, LaunchSpec, get_adapter, ingest_native, prepare_resume,
};
use relay_core::ir::{AccountProfile, CanonicalSession};
use relay_core::manifest::HarnessManifest;
use relay_core::store::RelayStore;
use relay_core::sync::{ingest_after_exit, sync_before_launch};
use relay_core::{RelayError, Result};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::SystemTime;

/// Resolve the user's home directory (`$HOME` or `$USERPROFILE`).
pub fn user_home() -> PathBuf {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Resolve a [`HarnessEnv`] for `harness` and an optional explicit subscription name.
///
/// - When `requested_account` is `Some(name)`: looks up `(harness, name)` in `store` (errors if
///   not registered).
/// - When `requested_account` is `None`: falls back to `store.default_account(harness)` if one
///   is configured, else the system default (`~/.claude`, `~/.codex`, etc.).
pub fn resolve_env(
    store: &RelayStore,
    harness: &str,
    requested_account: Option<&str>,
) -> Result<HarnessEnv> {
    let home = user_home();
    let profile = match requested_account {
        Some(name) => Some(store.get_account(harness, name)?.ok_or_else(|| {
            RelayError::InvalidData(format!(
                "unknown subscription {name:?} for harness {harness:?} (add with: relay accounts add {harness} {name})"
            ))
        })?),
        None => store.default_account(harness)?,
    };
    HarnessEnv::for_account(store, home, profile)
}

/// Detect the current git branch in `workdir`, if it is a git repo.
pub fn detect_git_branch(workdir: &Path) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(workdir)
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    (!s.is_empty() && s != "HEAD").then_some(s)
}

/// Read the modification timestamp of a native session file or directory.
/// - For directory-based sessions (such as Antigravity's `brain/<conv-id>`), inspect the
///   underlying transcript file's mtime because appending to a nested file does not update the
///   top-level directory's inode mtime.
/// - For SQLite WAL databases (such as Antigravity's `conversations/<conv-id>.db`), take the
///   maximum mtime across the `.db` file and its `-wal` sidecar if present.
fn native_mtime(path: &Path) -> Option<SystemTime> {
    if path.is_dir()
        && let Some(transcript) = brain_transcript_path(path)
    {
        return fs::metadata(transcript).ok()?.modified().ok();
    }
    let mut best = fs::metadata(path).ok()?.modified().ok();
    if path.extension().and_then(|e| e.to_str()) == Some("db") {
        let mut wal = path.as_os_str().to_os_string();
        wal.push("-wal");
        if let Ok(wal_mtime) = fs::metadata(PathBuf::from(wal)).and_then(|m| m.modified())
            && best.is_none_or(|b| wal_mtime > b)
        {
            best = Some(wal_mtime);
        }
    }
    best
}

type NativeStamp = (String, PathBuf, Option<SystemTime>);

fn latest_native_stamp(
    adapter: &dyn HarnessAdapter,
    env: &HarnessEnv,
    workdir: &Path,
) -> Option<NativeStamp> {
    let (id, path) = adapter.find_latest_native(env, workdir).ok().flatten()?;
    let mtime = native_mtime(&path);
    Some((id, path, mtime))
}

fn stamp_advanced(before: Option<&NativeStamp>, after: &NativeStamp) -> bool {
    match before {
        None => true,
        Some((bid, _, bmtime)) => {
            bid != &after.0
                || match (bmtime, after.2) {
                    (Some(b), Some(a)) => a > *b,
                    (None, Some(_)) => true,
                    _ => false,
                }
        }
    }
}

/// Start a brand-new session in `(manifest, account)`, inherit the PTY, and ingest results on exit.
pub fn run_new_session(
    store: &RelayStore,
    manifest: &HarnessManifest,
    workdir: &Path,
    title: Option<&str>,
    account: Option<AccountProfile>,
) -> Result<(CanonicalSession, i32)> {
    let env = HarnessEnv::for_account(store, user_home(), account)?;
    let workdir_str = workdir.to_string_lossy().into_owned();
    let default_title = format!("New {} session", manifest.display_name);
    let mut session =
        CanonicalSession::new(title.unwrap_or(&default_title), &workdir_str, &manifest.id);
    session.last_account = env.account_name().map(str::to_owned);
    session.git_branch = detect_git_branch(workdir);
    store.save_session(&session)?;

    let _ = sync_before_launch(store, &manifest.id, &env, workdir);

    let adapter = get_adapter(&manifest.adapter)?;
    let before = latest_native_stamp(&*adapter, &env, workdir);
    let mut spec = adapter.launch_new(&manifest.binary, workdir, &env);
    if !manifest.default_args.is_empty() {
        let mut combined = manifest.default_args.clone();
        combined.extend(spec.args);
        spec.args = combined;
    }

    let code = spawn_inherited(&spec)?;

    let after = latest_native_stamp(&*adapter, &env, workdir);
    if let Some(stamp) = after
        && stamp_advanced(before.as_ref(), &stamp)
        && let Ok(updated) = ingest_native(
            store,
            &manifest.id,
            env.account_name(),
            &stamp.1,
            Some(&session.id),
            Some(&workdir_str),
        )
    {
        session = updated;
    }
    let _ = ingest_after_exit(store, &manifest.id, &env, workdir);
    Ok((session, code))
}

/// Resume an existing session in `(target_manifest, account)` (lossless if same harness AND same
/// subscription with a raw snapshot; otherwise compiled from canonical IR or handoff-seeded),
/// inherit the PTY, and re-ingest on exit.
pub fn run_resume_session(
    store: &RelayStore,
    session_id: &str,
    target_manifest: &HarnessManifest,
    account: Option<AccountProfile>,
) -> Result<(CanonicalSession, i32, bool)> {
    let env = HarnessEnv::for_account(store, user_home(), account)?;
    let mut session = store.load_session(session_id)?;
    let workdir = PathBuf::from(&session.workdir);

    // Snapshot pre-resume routing metadata so a failed cross-harness launch (e.g. non-zero exit
    // before the target harness creates or modifies a session) does not corrupt `session.json`.
    let prev_harness = session.last_harness.clone();
    let prev_account = session.last_account.clone();
    let prev_updated_at = session.updated_at;

    let _ = sync_before_launch(store, &target_manifest.id, &env, &workdir);

    let adapter = get_adapter(&target_manifest.adapter)?;
    let before = latest_native_stamp(&*adapter, &env, &workdir);

    let mut spec = prepare_resume(
        store,
        &mut session,
        &target_manifest.id,
        &target_manifest.binary,
        &env,
    )?;
    if !target_manifest.default_args.is_empty() {
        let mut combined = target_manifest.default_args.clone();
        combined.extend(spec.args);
        spec.args = combined;
    }
    let lossless = spec.lossless_native;
    let pre_spec_mtime = spec.native_path.as_deref().and_then(native_mtime);

    let code = spawn_inherited(&spec)?;

    // Re-ingest updated native session back into canonical IR + raw snapshot.
    let mut ingested = false;
    if let Some(npath) = spec.native_path.filter(|p| p.exists()) {
        let post_mtime = native_mtime(&npath);
        let modified = post_mtime.is_some() && post_mtime != pre_spec_mtime;
        if (modified || code == 0)
            && let Ok(updated) = ingest_native(
                store,
                &target_manifest.id,
                env.account_name(),
                &npath,
                Some(&session.id),
                Some(&session.workdir),
            )
        {
            session = updated;
            ingested = true;
        }
    } else if let Some(after) = latest_native_stamp(&*adapter, &env, &workdir)
        && stamp_advanced(before.as_ref(), &after)
        && let Ok(updated) = ingest_native(
            store,
            &target_manifest.id,
            env.account_name(),
            &after.1,
            Some(&session.id),
            Some(&session.workdir),
        )
    {
        session = updated;
        ingested = true;
    }

    if !ingested && code != 0 && !lossless {
        session.last_harness = prev_harness;
        session.last_account = prev_account;
        session.updated_at = prev_updated_at;
        let _ = store.save_session(&session);
    }

    let _ = ingest_after_exit(store, &target_manifest.id, &env, &workdir);
    Ok((session, code, lossless))
}

fn spawn_inherited(spec: &LaunchSpec) -> Result<i32> {
    let mut cmd = Command::new(&spec.binary);
    cmd.args(&spec.args)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    if spec.workdir.is_dir() {
        cmd.current_dir(&spec.workdir);
    }
    for (k, v) in &spec.env {
        cmd.env(k, v);
    }
    let status = cmd.status().map_err(|e| {
        RelayError::Io(std::io::Error::new(
            e.kind(),
            format!("failed to launch {:?}: {e}", spec.binary),
        ))
    })?;
    Ok(status.code().unwrap_or(1))
}
