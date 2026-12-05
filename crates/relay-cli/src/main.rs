//! `relay` CLI & TUI entrypoint.
//!
//! Running `relay` with no arguments opens the interactive TUI session manager.
//! Subcommands provide scriptable access to session import/export, cross-harness and
//! cross-subscription resume, account management, context sync, and harness discovery.

mod runner;
mod tui;

use clap::{Parser, Subcommand};
use relay_core::adapters::{ingest_native, prepare_resume};
use relay_core::ir::{AccountProfile, render_handoff_prompt};
use relay_core::manifest::discover_harnesses;
use relay_core::store::RelayStore;
use relay_core::sync::sync_before_launch;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::process::ExitCode;

#[derive(Parser)]
#[command(
    name = "relay",
    version,
    about = "Cross-harness coding session manager TUI & compiler for osbx"
)]
struct Cli {
    /// Override the canonical store root (default: $RELAY_HOME or ~/.local/share/relay).
    #[arg(long, global = true)]
    store: Option<PathBuf>,

    /// Working directory for new sessions and context sync (default: current directory).
    #[arg(short = 'w', long, global = true)]
    workdir: Option<PathBuf>,

    #[command(subcommand)]
    command: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Open the interactive TUI session manager (default when no subcommand is given).
    Tui,
    /// List stored canonical sessions.
    List {
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Start a new session in the chosen harness (and optional subscription/account).
    New {
        /// Harness ID (claude, codex, gemini, opencode, agy).
        harness: String,
        /// Optional subscription / account profile name.
        #[arg(short = 'a', long)]
        account: Option<String>,
        /// Optional session title.
        #[arg(short, long)]
        title: Option<String>,
    },
    /// Resume an existing session in its last harness/subscription or switch harness/subscription.
    Resume {
        /// Session UUID or unique prefix.
        session: String,
        /// Target harness ID (defaults to the session's last harness).
        #[arg(long)]
        harness: Option<String>,
        /// Target subscription / account profile name (defaults to the session's last account
        /// when staying on the same harness, or the target harness's default account).
        #[arg(short = 'a', long)]
        account: Option<String>,
    },
    /// Rename an existing session.
    Rename {
        /// Session UUID or unique prefix.
        session: String,
        /// New title.
        title: String,
    },
    /// Delete a session and its raw snapshots.
    Delete {
        /// Session UUID or unique prefix.
        session: String,
    },
    /// Import a native harness session file/directory into the canonical relay store.
    Import {
        /// Source harness ID (claude, codex, gemini, opencode, agy).
        harness: String,
        /// Path to the native session file or directory.
        path: PathBuf,
        /// Tag the imported session with a subscription / account profile name.
        #[arg(short = 'a', long)]
        account: Option<String>,
    },
    /// Compile a stored session into a target harness (and optional subscription) without launching.
    Export {
        /// Session UUID or unique prefix.
        session: String,
        /// Target harness ID (claude, codex, gemini, opencode, agy).
        target: String,
        /// Optional target subscription / account profile name.
        #[arg(short = 'a', long)]
        account: Option<String>,
    },
    /// Inspect a session's canonical IR or rendered handoff Markdown.
    Inspect {
        /// Session UUID or unique prefix.
        session: String,
        /// Render the Markdown handoff document instead of JSON IR.
        #[arg(long)]
        handoff: bool,
    },
    /// Manage harness subscriptions / accounts (isolated config dirs & env overrides).
    Accounts {
        #[command(subcommand)]
        action: AccountCmd,
    },
    /// List discovered harnesses and whether their binaries are installed.
    Harnesses,
    /// Materialize canonical memories, instructions, skills, and MCP servers for a harness.
    Sync {
        /// Target harness ID.
        harness: String,
        /// Optional subscription / account profile name.
        #[arg(short = 'a', long)]
        account: Option<String>,
    },
}

#[derive(Subcommand)]
enum AccountCmd {
    /// List configured subscriptions/accounts.
    List {
        /// Filter by harness ID.
        #[arg(long)]
        harness: Option<String>,
        /// Output machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Add or update a subscription/account profile (creates an isolated config dir).
    Add {
        /// Harness ID (claude, codex, gemini, opencode, agy).
        harness: String,
        /// Short subscription name (e.g. `personal`, `work`, `max-2`).
        name: String,
        /// Optional human-readable description.
        #[arg(short, long, default_value = "")]
        label: String,
        /// Override isolated config dir (default: $RELAY_ACCOUNTS_HOME/<harness>/<name>, else $RELAY_HOME/accounts/<harness>/<name>).
        #[arg(long)]
        config_dir: Option<PathBuf>,
        /// Extra environment variables (`KEY=VALUE`, repeatable).
        #[arg(short = 'e', long = "env")]
        env: Vec<String>,
        /// Mark as the default subscription for this harness.
        #[arg(long)]
        default: bool,
    },
    /// Remove a subscription profile.
    Remove {
        /// Harness ID.
        harness: String,
        /// Subscription name.
        name: String,
        /// Also delete its isolated on-disk config directory.
        #[arg(long)]
        purge_dir: bool,
    },
    /// Mark a subscription as the default for its harness.
    SetDefault {
        /// Harness ID.
        harness: String,
        /// Subscription name.
        name: String,
    },
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => ExitCode::from(u8::try_from(code.clamp(0, 255)).unwrap_or(1)),
        Err(e) => {
            eprintln!("relay: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<i32, Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    let store_root = cli.store.unwrap_or_else(RelayStore::default_root);
    let store = RelayStore::open(store_root)?;
    let workdir = cli
        .workdir
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

    match cli.command.unwrap_or(Cmd::Tui) {
        Cmd::Tui => {
            tui::run_tui(store, workdir)?;
            Ok(0)
        }
        Cmd::List { json } => {
            let sessions = store.list_sessions()?;
            if json {
                println!("{}", serde_json::to_string_pretty(&sessions)?);
            } else if sessions.is_empty() {
                println!("No sessions stored in {}", store.root().display());
            } else {
                println!(
                    "{:<10} {:<18} {:<6} {:<18} TITLE",
                    "ID", "HARNESS", "TURNS", "UPDATED"
                );
                for s in sessions {
                    let short = &s.id[..s.id.len().min(8)];
                    let target = match &s.last_account {
                        Some(acc) => format!("{}:{acc}", s.last_harness),
                        None => s.last_harness.clone(),
                    };
                    println!(
                        "{:<10} {:<18} {:<6} {:<18} {}",
                        short,
                        target,
                        s.message_count(),
                        s.updated_at.format("%Y-%m-%d %H:%M"),
                        s.title
                    );
                }
            }
            Ok(0)
        }
        Cmd::New {
            harness,
            account,
            title,
        } => {
            let discovered = discover_harnesses(None);
            let h = discovered
                .into_iter()
                .find(|d| d.manifest.id == harness)
                .ok_or_else(|| format!("unknown harness {harness:?}"))?;
            let env = runner::resolve_env(&store, &harness, account.as_deref())?;
            let (sess, code) = runner::run_new_session(
                &store,
                &h.manifest,
                &workdir,
                title.as_deref(),
                env.account,
            )?;
            eprintln!("relay: saved session {} ({})", sess.id, sess.title);
            Ok(code)
        }
        Cmd::Resume {
            session,
            harness,
            account,
        } => {
            let loaded = store.load_session(&session)?;
            let target_id = harness.unwrap_or_else(|| loaded.last_harness.clone());
            let discovered = discover_harnesses(None);
            let h = discovered
                .into_iter()
                .find(|d| d.manifest.id == target_id)
                .ok_or_else(|| format!("unknown harness {target_id:?}"))?;

            let effective_acc_name = account.as_deref().or_else(|| {
                (target_id == loaded.last_harness)
                    .then_some(loaded.last_account.as_deref())
                    .flatten()
            });
            let env = runner::resolve_env(&store, &target_id, effective_acc_name)?;
            let acc_display = env
                .account_name()
                .map(|a| format!(":{a}"))
                .unwrap_or_default();
            let (sess, code, lossless) =
                runner::run_resume_session(&store, &loaded.id, &h.manifest, env.account)?;
            eprintln!(
                "relay: session {} finished (target={target_id}{acc_display}, lossless={lossless})",
                sess.id
            );
            Ok(code)
        }
        Cmd::Rename { session, title } => {
            let updated = store.rename_session(&session, title)?;
            println!("{} -> {}", updated.id, updated.title);
            Ok(0)
        }
        Cmd::Delete { session } => {
            store.delete_session(&session)?;
            println!("deleted {session}");
            Ok(0)
        }
        Cmd::Import {
            harness,
            path,
            account,
        } => {
            let wd = workdir.to_string_lossy().into_owned();
            let sess = ingest_native(&store, &harness, account.as_deref(), &path, None, Some(&wd))?;
            println!(
                "imported {} ({} turns) as {}",
                sess.title,
                sess.turns.len(),
                sess.id
            );
            Ok(0)
        }
        Cmd::Export {
            session,
            target,
            account,
        } => {
            let mut loaded = store.load_session(&session)?;
            let discovered = discover_harnesses(None);
            let manifest = discovered
                .iter()
                .find(|d| d.manifest.id == target)
                .map(|d| &d.manifest);
            let bin = manifest
                .map(|m| m.binary.clone())
                .unwrap_or_else(|| target.clone());
            let env = runner::resolve_env(&store, &target, account.as_deref())?;
            let mut spec = prepare_resume(&store, &mut loaded, &target, &bin, &env)?;
            if let Some(m) = manifest {
                m.apply_defaults(&mut spec);
            }
            println!("harness:   {}", spec.harness);
            if let Some(acc) = &spec.account {
                println!("account:   {acc}");
            }
            println!("lossless:  {}", spec.lossless_native);
            if let Some(id) = &spec.native_session_id {
                println!("native_id: {id}");
            }
            if let Some(p) = &spec.native_path {
                println!("path:      {}", p.display());
            }
            if let Some(h) = &spec.handoff_file {
                println!("handoff:   {}", h.display());
            }
            for (k, v) in &spec.env {
                println!("env:       {k}={v}");
            }
            println!("command:   {} {}", spec.binary, spec.args.join(" "));
            Ok(0)
        }
        Cmd::Inspect { session, handoff } => {
            let loaded = store.load_session(&session)?;
            if handoff {
                let mems = store.list_memories(Some(&loaded.workdir))?;
                print!("{}", render_handoff_prompt(&loaded, &mems));
            } else {
                println!("{}", serde_json::to_string_pretty(&loaded)?);
            }
            Ok(0)
        }
        Cmd::Accounts { action } => match action {
            AccountCmd::List { harness, json } => {
                let list = store.list_accounts(harness.as_deref())?;
                if json {
                    println!("{}", serde_json::to_string_pretty(&list)?);
                } else if list.is_empty() {
                    println!(
                        "No subscriptions configured (use: relay accounts add <harness> <name>)"
                    );
                } else {
                    println!(
                        "{:<4} {:<10} {:<16} {:<24} CONFIG DIR",
                        "DEF", "HARNESS", "NAME", "LABEL"
                    );
                    for a in list {
                        let def = if a.is_default { "*" } else { "" };
                        let dir = a
                            .config_dir
                            .unwrap_or_else(|| store.account_config_dir(&a.harness, &a.name));
                        println!(
                            "{:<4} {:<10} {:<16} {:<24} {}",
                            def,
                            a.harness,
                            a.name,
                            a.label,
                            dir.display()
                        );
                    }
                }
                Ok(0)
            }
            AccountCmd::Add {
                harness,
                name,
                label,
                config_dir,
                env,
                default,
            } => {
                let mut env_map = BTreeMap::new();
                for kv in env {
                    let (k, v) = kv
                        .split_once('=')
                        .ok_or_else(|| format!("--env {kv:?}: expected KEY=VALUE"))?;
                    env_map.insert(k.to_owned(), v.to_owned());
                }
                let saved = store.save_account(AccountProfile {
                    name,
                    harness,
                    label,
                    config_dir,
                    env: env_map,
                    is_default: default,
                })?;
                println!(
                    "saved {}:{} (config_dir={})",
                    saved.harness,
                    saved.name,
                    saved
                        .config_dir
                        .as_ref()
                        .map(|p| p.display().to_string())
                        .unwrap_or_default()
                );
                Ok(0)
            }
            AccountCmd::Remove {
                harness,
                name,
                purge_dir,
            } => {
                if store.delete_account(&harness, &name, purge_dir)? {
                    println!("removed {harness}:{name}");
                    Ok(0)
                } else {
                    Err(format!("subscription {harness}:{name} not found").into())
                }
            }
            AccountCmd::SetDefault { harness, name } => {
                store.set_default_account(&harness, &name)?;
                println!("default {harness} subscription -> {name}");
                Ok(0)
            }
        },
        Cmd::Harnesses => {
            println!("{:<10} {:<12} {:<16} BINARY", "ID", "STATUS", "EXPORT MODE");
            for h in discover_harnesses(None) {
                let status = if h.is_installed() {
                    "installed"
                } else {
                    "missing"
                };
                let mode = if h.manifest.native_export {
                    "native"
                } else {
                    "handoff-seed"
                };
                let bin = h
                    .resolved_binary
                    .as_ref()
                    .map(|p| p.display().to_string())
                    .unwrap_or_else(|| h.manifest.binary.clone());
                println!("{:<10} {:<12} {:<16} {bin}", h.manifest.id, status, mode);
            }
            Ok(0)
        }
        Cmd::Sync { harness, account } => {
            let env = runner::resolve_env(&store, &harness, account.as_deref())?;
            let report = sync_before_launch(&store, &harness, &env, &workdir)?;
            println!(
                "synced {} file(s) for {harness}",
                report.written_files.len()
            );
            for p in report.written_files {
                println!("  {}", p.display());
            }
            Ok(0)
        }
    }
}
