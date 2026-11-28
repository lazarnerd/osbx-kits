//! Interactive Ratatui TUI for `relay`: start, rename, delete, inspect, switch subscriptions,
//! and resume coding sessions across any installed harness.

use crate::runner::{run_new_session, run_resume_session};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, ListState, Paragraph, Wrap};
use relay_core::ir::{
    AccountProfile, CanonicalSession, Turn, harness_account_key, render_handoff_prompt,
    truncate_str,
};
use relay_core::manifest::{DiscoveredHarness, discover_harnesses};
use relay_core::store::RelayStore;
use std::collections::{BTreeMap, VecDeque};
use std::io;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Clone)]
enum AccountPickIntent {
    New {
        harness_idx: usize,
        title: Option<String>,
    },
    Resume {
        session_id: String,
        harness_idx: usize,
    },
}

enum Modal {
    None,
    NewSession {
        picker: ListState,
        title_input: String,
        editing_title: bool,
    },
    ResumeOther {
        picker: ListState,
    },
    SelectAccount {
        intent: AccountPickIntent,
        harness_id: String,
        /// Configured subscriptions for `harness_id`; an extra trailing row represents
        /// `(system default)`.
        accounts: Vec<AccountProfile>,
        picker: ListState,
    },
    ManageAccounts {
        accounts: Vec<AccountProfile>,
        picker: ListState,
    },
    AddAccount {
        harness_idx: usize,
        name_input: String,
        label_input: String,
        /// 0 = harness, 1 = name, 2 = label
        field: u8,
    },
    Rename {
        input: String,
    },
    ConfirmDelete,
    Inspect {
        scroll: u16,
    },
    Filter {
        input: String,
    },
}

enum Action {
    Continue,
    Quit,
    LaunchNew {
        harness_idx: usize,
        title: Option<String>,
        account: Option<AccountProfile>,
    },
    LaunchResume {
        session_id: String,
        harness_idx: usize,
        account: Option<AccountProfile>,
    },
}

const MAX_LOG_ENTRIES: usize = 50;

struct App {
    store: RelayStore,
    workdir: PathBuf,
    harnesses: Vec<DiscoveredHarness>,
    sessions: Vec<CanonicalSession>,
    list_state: ListState,
    filter: String,
    modal: Modal,
    logs: VecDeque<String>,
}

impl App {
    fn new(store: RelayStore, workdir: PathBuf) -> io::Result<Self> {
        let harnesses = discover_harnesses(None);
        let sessions = store.list_sessions().map_err(io::Error::other)?;
        let mut list_state = ListState::default();
        if !sessions.is_empty() {
            list_state.select(Some(0));
        }
        Ok(Self {
            store,
            workdir,
            harnesses,
            sessions,
            list_state,
            filter: String::new(),
            modal: Modal::None,
            logs: VecDeque::new(),
        })
    }

    fn push_log(&mut self, msg: impl Into<String>) {
        if self.logs.len() >= MAX_LOG_ENTRIES {
            self.logs.pop_front();
        }
        self.logs.push_back(msg.into());
    }

    fn reload(&mut self) {
        self.harnesses = discover_harnesses(None);
        if let Ok(list) = self.store.list_sessions() {
            self.sessions = list;
        }
        let count = self.filtered_sessions().len();
        if count == 0 {
            self.list_state.select(None);
        } else {
            let cur = self.list_state.selected().unwrap_or(0).min(count - 1);
            self.list_state.select(Some(cur));
        }
    }

    fn filtered_sessions(&self) -> Vec<&CanonicalSession> {
        if self.filter.trim().is_empty() {
            return self.sessions.iter().collect();
        }
        let q = self.filter.to_ascii_lowercase();
        self.sessions
            .iter()
            .filter(|s| {
                s.title.to_ascii_lowercase().contains(&q)
                    || s.last_harness.to_ascii_lowercase().contains(&q)
                    || s.last_account
                        .as_deref()
                        .unwrap_or("")
                        .to_ascii_lowercase()
                        .contains(&q)
                    || s.origin_harness.to_ascii_lowercase().contains(&q)
                    || s.git_branch
                        .as_deref()
                        .unwrap_or("")
                        .to_ascii_lowercase()
                        .contains(&q)
                    || s.id.starts_with(&q)
            })
            .collect()
    }

    fn selected_session(&self) -> Option<&CanonicalSession> {
        let idx = self.list_state.selected()?;
        self.filtered_sessions().get(idx).copied()
    }

    fn harness_index(&self, id: &str) -> Option<usize> {
        self.harnesses.iter().position(|h| h.manifest.id == id)
    }

    fn move_selection(&mut self, delta: isize) {
        let len = self.filtered_sessions().len();
        if len == 0 {
            self.list_state.select(None);
            return;
        }
        let cur = self.list_state.selected().unwrap_or(0) as isize;
        let next = (cur + delta).rem_euclid(len as isize) as usize;
        self.list_state.select(Some(next));
    }

    /// Either open the subscription picker for `harness_idx` (if accounts exist or `force_picker`),
    /// or proceed directly to launch with system default.
    fn proceed_or_pick_account(&mut self, intent: AccountPickIntent, force_picker: bool) -> Action {
        let harness_idx = match &intent {
            AccountPickIntent::New { harness_idx, .. }
            | AccountPickIntent::Resume { harness_idx, .. } => *harness_idx,
        };
        let harness_id = self.harnesses[harness_idx].manifest.id.clone();
        let accounts = self
            .store
            .list_accounts(Some(&harness_id))
            .unwrap_or_default();

        if accounts.is_empty() && !force_picker {
            return match intent {
                AccountPickIntent::New { harness_idx, title } => Action::LaunchNew {
                    harness_idx,
                    title,
                    account: None,
                },
                AccountPickIntent::Resume {
                    session_id,
                    harness_idx,
                } => Action::LaunchResume {
                    session_id,
                    harness_idx,
                    account: None,
                },
            };
        }

        let mut picker = ListState::default();
        // Pre-select the session's current account if matching, else the default account, else 0.
        let preferred = match &intent {
            AccountPickIntent::Resume { session_id, .. } => self
                .sessions
                .iter()
                .find(|s| s.id == *session_id && s.last_harness == harness_id)
                .and_then(|s| s.last_account.as_deref())
                .and_then(|acc| accounts.iter().position(|a| a.name == acc)),
            AccountPickIntent::New { .. } => None,
        }
        .or_else(|| accounts.iter().position(|a| a.is_default))
        .unwrap_or(0);
        picker.select(Some(preferred));

        self.modal = Modal::SelectAccount {
            intent,
            harness_id,
            accounts,
            picker,
        };
        Action::Continue
    }

    fn open_accounts_manager(&mut self) {
        let accounts = self.store.list_accounts(None).unwrap_or_default();
        let mut picker = ListState::default();
        if !accounts.is_empty() {
            picker.select(Some(0));
        }
        self.modal = Modal::ManageAccounts { accounts, picker };
    }

    fn handle_key(&mut self, key: KeyEvent) -> Action {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Action::Quit;
        }
        match &mut self.modal {
            Modal::None => self.handle_main_key(key),
            Modal::NewSession { .. } => self.handle_new_modal(key),
            Modal::ResumeOther { .. } => self.handle_resume_other_modal(key),
            Modal::SelectAccount { .. } => self.handle_select_account_modal(key),
            Modal::ManageAccounts { .. } => self.handle_manage_accounts_modal(key),
            Modal::AddAccount { .. } => self.handle_add_account_modal(key),
            Modal::Rename { .. } => self.handle_rename_modal(key),
            Modal::ConfirmDelete => self.handle_delete_modal(key),
            Modal::Inspect { .. } => self.handle_inspect_modal(key),
            Modal::Filter { .. } => self.handle_filter_modal(key),
        }
    }

    fn handle_main_key(&mut self, key: KeyEvent) -> Action {
        match key.code {
            KeyCode::Char('q') => Action::Quit,
            KeyCode::Down | KeyCode::Char('j') => {
                self.move_selection(1);
                Action::Continue
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.move_selection(-1);
                Action::Continue
            }
            KeyCode::Char('n') => {
                let mut picker = ListState::default();
                let first_installed = self
                    .harnesses
                    .iter()
                    .position(DiscoveredHarness::is_installed)
                    .unwrap_or(0);
                if !self.harnesses.is_empty() {
                    picker.select(Some(first_installed));
                }
                self.modal = Modal::NewSession {
                    picker,
                    title_input: String::new(),
                    editing_title: false,
                };
                Action::Continue
            }
            KeyCode::Enter => {
                if let Some(s) = self.selected_session() {
                    let sid = s.id.clone();
                    let last = s.last_harness.clone();
                    let last_acc = s.last_account.clone();
                    if let Some(idx) = self.harness_index(&last) {
                        let account = match last_acc {
                            Some(name) => self.store.get_account(&last, &name).ok().flatten(),
                            None => self.store.default_account(&last).ok().flatten(),
                        };
                        return Action::LaunchResume {
                            session_id: sid,
                            harness_idx: idx,
                            account,
                        };
                    }
                    self.push_log(format!(
                        "Harness {last:?} is not configured; press `r` to pick another"
                    ));
                }
                Action::Continue
            }
            KeyCode::Char('r') => {
                if self.selected_session().is_some() {
                    let mut picker = ListState::default();
                    let first_installed = self
                        .harnesses
                        .iter()
                        .position(DiscoveredHarness::is_installed)
                        .unwrap_or(0);
                    if !self.harnesses.is_empty() {
                        picker.select(Some(first_installed));
                    }
                    self.modal = Modal::ResumeOther { picker };
                }
                Action::Continue
            }
            KeyCode::Char('s') => {
                if let Some(s) = self.selected_session() {
                    let sid = s.id.clone();
                    let last = s.last_harness.clone();
                    if let Some(idx) = self.harness_index(&last) {
                        return self.proceed_or_pick_account(
                            AccountPickIntent::Resume {
                                session_id: sid,
                                harness_idx: idx,
                            },
                            true,
                        );
                    }
                }
                Action::Continue
            }
            KeyCode::Char('a') => {
                self.open_accounts_manager();
                Action::Continue
            }
            KeyCode::Char('e') => {
                if let Some(s) = self.selected_session() {
                    self.modal = Modal::Rename {
                        input: s.title.clone(),
                    };
                }
                Action::Continue
            }
            KeyCode::Char('d') => {
                if self.selected_session().is_some() {
                    self.modal = Modal::ConfirmDelete;
                }
                Action::Continue
            }
            KeyCode::Char('i') => {
                if self.selected_session().is_some() {
                    self.modal = Modal::Inspect { scroll: 0 };
                }
                Action::Continue
            }
            KeyCode::Char('/') => {
                self.modal = Modal::Filter {
                    input: self.filter.clone(),
                };
                Action::Continue
            }
            KeyCode::Esc => {
                if !self.filter.is_empty() {
                    self.filter.clear();
                    self.reload();
                }
                Action::Continue
            }
            _ => Action::Continue,
        }
    }

    fn handle_new_modal(&mut self, key: KeyEvent) -> Action {
        let len = self.harnesses.len();
        let Modal::NewSession {
            picker,
            title_input,
            editing_title,
        } = &mut self.modal
        else {
            return Action::Continue;
        };
        match key.code {
            KeyCode::Esc => {
                self.modal = Modal::None;
                Action::Continue
            }
            KeyCode::Tab => {
                *editing_title = !*editing_title;
                Action::Continue
            }
            KeyCode::Enter => {
                let idx = picker.selected().unwrap_or(0);
                let title = (!title_input.trim().is_empty()).then(|| title_input.trim().to_owned());
                self.modal = Modal::None;
                if idx < len {
                    self.proceed_or_pick_account(
                        AccountPickIntent::New {
                            harness_idx: idx,
                            title,
                        },
                        false,
                    )
                } else {
                    Action::Continue
                }
            }
            KeyCode::Down | KeyCode::Char('j') if !*editing_title => {
                if len > 0 {
                    let next = (picker.selected().unwrap_or(0) + 1) % len;
                    picker.select(Some(next));
                }
                Action::Continue
            }
            KeyCode::Up | KeyCode::Char('k') if !*editing_title => {
                if len > 0 {
                    let cur = picker.selected().unwrap_or(0);
                    picker.select(Some(if cur == 0 { len - 1 } else { cur - 1 }));
                }
                Action::Continue
            }
            KeyCode::Backspace if *editing_title => {
                title_input.pop();
                Action::Continue
            }
            KeyCode::Char(c) if *editing_title => {
                title_input.push(c);
                Action::Continue
            }
            _ => Action::Continue,
        }
    }

    fn handle_resume_other_modal(&mut self, key: KeyEvent) -> Action {
        let len = self.harnesses.len();
        let selected_id = self.selected_session().map(|s| s.id.clone());
        let Modal::ResumeOther { picker } = &mut self.modal else {
            return Action::Continue;
        };
        match key.code {
            KeyCode::Esc => {
                self.modal = Modal::None;
                Action::Continue
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if len > 0 {
                    picker.select(Some((picker.selected().unwrap_or(0) + 1) % len));
                }
                Action::Continue
            }
            KeyCode::Up | KeyCode::Char('k') => {
                if len > 0 {
                    let cur = picker.selected().unwrap_or(0);
                    picker.select(Some(if cur == 0 { len - 1 } else { cur - 1 }));
                }
                Action::Continue
            }
            KeyCode::Enter => {
                let idx = picker.selected().unwrap_or(0);
                self.modal = Modal::None;
                if let Some(session_id) = selected_id
                    && idx < len
                {
                    return self.proceed_or_pick_account(
                        AccountPickIntent::Resume {
                            session_id,
                            harness_idx: idx,
                        },
                        false,
                    );
                }
                Action::Continue
            }
            _ => Action::Continue,
        }
    }

    fn handle_select_account_modal(&mut self, key: KeyEvent) -> Action {
        let Modal::SelectAccount {
            intent,
            harness_id,
            accounts,
            picker,
        } = &mut self.modal
        else {
            return Action::Continue;
        };
        // Last row is always `(system default)`.
        let total = accounts.len() + 1;
        match key.code {
            KeyCode::Esc => {
                self.modal = Modal::None;
                Action::Continue
            }
            KeyCode::Down | KeyCode::Char('j') => {
                picker.select(Some((picker.selected().unwrap_or(0) + 1) % total));
                Action::Continue
            }
            KeyCode::Up | KeyCode::Char('k') => {
                let cur = picker.selected().unwrap_or(0);
                picker.select(Some(if cur == 0 { total - 1 } else { cur - 1 }));
                Action::Continue
            }
            KeyCode::Char('a') | KeyCode::Char('+') => {
                let h_id = harness_id.clone();
                let h_idx = self.harness_index(&h_id).unwrap_or(0);
                self.modal = Modal::AddAccount {
                    harness_idx: h_idx,
                    name_input: String::new(),
                    label_input: String::new(),
                    field: 1,
                };
                Action::Continue
            }
            KeyCode::Enter => {
                let sel = picker.selected().unwrap_or(0);
                let chosen = accounts.get(sel).cloned();
                let intent = intent.clone();
                self.modal = Modal::None;
                match intent {
                    AccountPickIntent::New { harness_idx, title } => Action::LaunchNew {
                        harness_idx,
                        title,
                        account: chosen,
                    },
                    AccountPickIntent::Resume {
                        session_id,
                        harness_idx,
                    } => Action::LaunchResume {
                        session_id,
                        harness_idx,
                        account: chosen,
                    },
                }
            }
            _ => Action::Continue,
        }
    }

    fn handle_manage_accounts_modal(&mut self, key: KeyEvent) -> Action {
        let Modal::ManageAccounts { accounts, picker } = &mut self.modal else {
            return Action::Continue;
        };
        let len = accounts.len();
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => {
                self.modal = Modal::None;
            }
            KeyCode::Down | KeyCode::Char('j') if len > 0 => {
                picker.select(Some((picker.selected().unwrap_or(0) + 1) % len));
            }
            KeyCode::Up | KeyCode::Char('k') if len > 0 => {
                let cur = picker.selected().unwrap_or(0);
                picker.select(Some(if cur == 0 { len - 1 } else { cur - 1 }));
            }
            KeyCode::Char('a') | KeyCode::Char('n') | KeyCode::Char('+') => {
                self.modal = Modal::AddAccount {
                    harness_idx: 0,
                    name_input: String::new(),
                    label_input: String::new(),
                    field: 0,
                };
            }
            KeyCode::Char('*') | KeyCode::Enter if len > 0 => {
                if let Some(acc) = picker.selected().and_then(|i| accounts.get(i)).cloned() {
                    match self.store.set_default_account(&acc.harness, &acc.name) {
                        Ok(_) => {
                            self.push_log(format!(
                                "Set default {} subscription to {:?}",
                                acc.harness, acc.name
                            ));
                            self.open_accounts_manager();
                        }
                        Err(e) => self.push_log(format!("Failed: {e}")),
                    }
                }
            }
            KeyCode::Char('d') if len > 0 => {
                if let Some(acc) = picker.selected().and_then(|i| accounts.get(i)).cloned() {
                    match self.store.delete_account(&acc.harness, &acc.name, false) {
                        Ok(_) => {
                            self.push_log(format!(
                                "Removed subscription {}:{}",
                                acc.harness, acc.name
                            ));
                            self.open_accounts_manager();
                        }
                        Err(e) => self.push_log(format!("Delete failed: {e}")),
                    }
                }
            }
            _ => {}
        }
        Action::Continue
    }

    fn handle_add_account_modal(&mut self, key: KeyEvent) -> Action {
        let h_len = self.harnesses.len();
        let Modal::AddAccount {
            harness_idx,
            name_input,
            label_input,
            field,
        } = &mut self.modal
        else {
            return Action::Continue;
        };
        match key.code {
            KeyCode::Esc => {
                self.open_accounts_manager();
            }
            KeyCode::Tab => {
                *field = (*field + 1) % 3;
            }
            KeyCode::Left if *field == 0 && h_len > 0 => {
                *harness_idx = if *harness_idx == 0 {
                    h_len - 1
                } else {
                    *harness_idx - 1
                };
            }
            KeyCode::Right if *field == 0 && h_len > 0 => {
                *harness_idx = (*harness_idx + 1) % h_len;
            }
            KeyCode::Backspace => {
                if *field == 1 {
                    name_input.pop();
                } else if *field == 2 {
                    label_input.pop();
                }
            }
            KeyCode::Char(c) => {
                if *field == 1 {
                    name_input.push(c);
                } else if *field == 2 {
                    label_input.push(c);
                }
            }
            KeyCode::Enter => {
                let name = name_input.trim().to_owned();
                let label = label_input.trim().to_owned();
                let h_idx = *harness_idx;
                if name.is_empty() {
                    *field = 1;
                    return Action::Continue;
                }
                let harness = self.harnesses[h_idx].manifest.id.clone();
                let is_first = self
                    .store
                    .list_accounts(Some(&harness))
                    .map(|v| v.is_empty())
                    .unwrap_or(false);
                let profile = AccountProfile {
                    name,
                    harness: harness.clone(),
                    label,
                    config_dir: None,
                    env: BTreeMap::new(),
                    is_default: is_first,
                };
                match self.store.save_account(profile) {
                    Ok(saved) => {
                        self.push_log(format!(
                            "Added subscription {}:{} (dir: {})",
                            saved.harness,
                            saved.name,
                            saved
                                .config_dir
                                .as_ref()
                                .map(|p| p.display().to_string())
                                .unwrap_or_default()
                        ));
                        self.open_accounts_manager();
                    }
                    Err(e) => {
                        self.push_log(format!("Failed to save subscription: {e}"));
                        self.modal = Modal::None;
                    }
                }
            }
            _ => {}
        }
        Action::Continue
    }

    fn handle_rename_modal(&mut self, key: KeyEvent) -> Action {
        let selected_id = self.selected_session().map(|s| s.id.clone());
        let Modal::Rename { input } = &mut self.modal else {
            return Action::Continue;
        };
        match key.code {
            KeyCode::Esc => {
                self.modal = Modal::None;
            }
            KeyCode::Backspace => {
                input.pop();
            }
            KeyCode::Char(c) => {
                input.push(c);
            }
            KeyCode::Enter => {
                let new_title = input.trim().to_owned();
                self.modal = Modal::None;
                if let Some(id) = selected_id
                    && !new_title.is_empty()
                {
                    match self.store.rename_session(&id, &new_title) {
                        Ok(_) => {
                            self.push_log(format!("Renamed session to {new_title:?}"));
                            self.reload();
                        }
                        Err(e) => self.push_log(format!("Rename failed: {e}")),
                    }
                }
            }
            _ => {}
        }
        Action::Continue
    }

    fn handle_delete_modal(&mut self, key: KeyEvent) -> Action {
        match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => {
                if let Some(s) = self.selected_session() {
                    let id = s.id.clone();
                    let title = s.title.clone();
                    match self.store.delete_session(&id) {
                        Ok(()) => {
                            self.push_log(format!("Deleted session {title:?}"));
                            self.reload();
                        }
                        Err(e) => self.push_log(format!("Delete failed: {e}")),
                    }
                }
                self.modal = Modal::None;
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => {
                self.modal = Modal::None;
            }
            _ => {}
        }
        Action::Continue
    }

    fn handle_inspect_modal(&mut self, key: KeyEvent) -> Action {
        let Modal::Inspect { scroll } = &mut self.modal else {
            return Action::Continue;
        };
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('i') => {
                self.modal = Modal::None;
            }
            KeyCode::Down | KeyCode::Char('j') => *scroll = scroll.saturating_add(1),
            KeyCode::Up | KeyCode::Char('k') => *scroll = scroll.saturating_sub(1),
            KeyCode::PageDown => *scroll = scroll.saturating_add(12),
            KeyCode::PageUp => *scroll = scroll.saturating_sub(12),
            _ => {}
        }
        Action::Continue
    }

    fn handle_filter_modal(&mut self, key: KeyEvent) -> Action {
        let Modal::Filter { input } = &mut self.modal else {
            return Action::Continue;
        };
        match key.code {
            KeyCode::Esc => {
                self.modal = Modal::None;
            }
            KeyCode::Backspace => {
                input.pop();
            }
            KeyCode::Char(c) => {
                input.push(c);
            }
            KeyCode::Enter => {
                self.filter = input.clone();
                self.modal = Modal::None;
                self.reload();
            }
            _ => {}
        }
        Action::Continue
    }
}

/// Run the interactive `relay` TUI until the user exits.
pub fn run_tui(store: RelayStore, workdir: PathBuf) -> io::Result<()> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    execute!(stdout, EnterAlternateScreen)?;
    let backend = CrosstermBackend::new(stdout);
    let mut terminal = Terminal::new(backend)?;

    let mut app = App::new(store, workdir)?;
    let res = event_loop(&mut terminal, &mut app);

    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    res
}

fn event_loop(
    terminal: &mut Terminal<CrosstermBackend<io::Stdout>>,
    app: &mut App,
) -> io::Result<()> {
    loop {
        terminal.draw(|f| draw(f, app))?;

        if !event::poll(Duration::from_millis(200))? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        match app.handle_key(key) {
            Action::Continue => {}
            Action::Quit => return Ok(()),
            Action::LaunchNew {
                harness_idx,
                title,
                account,
            } => {
                let h = app.harnesses[harness_idx].clone();
                if !h.is_installed() {
                    app.push_log(format!(
                        "Harness {:?} (`{}`) is not installed on PATH",
                        h.manifest.display_name, h.manifest.binary
                    ));
                    continue;
                }
                let acc_label = account
                    .as_ref()
                    .map(|a| format!(":{}", a.name))
                    .unwrap_or_default();
                suspend_tui(terminal)?;
                let outcome = run_new_session(
                    &app.store,
                    &h.manifest,
                    &app.workdir,
                    title.as_deref(),
                    account,
                );
                resume_tui(terminal)?;
                match outcome {
                    Ok((sess, code)) => {
                        app.push_log(format!(
                            "Session {:?} ({}{acc_label}) finished (exit {code}) · {} turns",
                            sess.title,
                            h.manifest.id,
                            sess.turns.len()
                        ));
                    }
                    Err(e) => app.push_log(format!("Launch error: {e}")),
                }
                app.reload();
            }
            Action::LaunchResume {
                session_id,
                harness_idx,
                account,
            } => {
                let h = app.harnesses[harness_idx].clone();
                if !h.is_installed() {
                    app.push_log(format!(
                        "Harness {:?} (`{}`) is not installed on PATH",
                        h.manifest.display_name, h.manifest.binary
                    ));
                    continue;
                }
                let acc_label = account
                    .as_ref()
                    .map(|a| format!(":{}", a.name))
                    .unwrap_or_default();
                suspend_tui(terminal)?;
                let outcome = run_resume_session(&app.store, &session_id, &h.manifest, account);
                resume_tui(terminal)?;
                match outcome {
                    Ok((sess, code, lossless)) => {
                        let mode = if lossless {
                            "lossless native"
                        } else if h.manifest.native_export {
                            "compiled IR"
                        } else {
                            "handoff-seed"
                        };
                        app.push_log(format!(
                            "Resumed {:?} in {}{acc_label} ({mode}, exit {code})",
                            sess.title, h.manifest.id
                        ));
                    }
                    Err(e) => app.push_log(format!("Resume error: {e}")),
                }
                app.reload();
            }
        }
    }
}

fn suspend_tui(terminal: &mut Terminal<CrosstermBackend<io::Stdout>>) -> io::Result<()> {
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    Ok(())
}

fn resume_tui(terminal: &mut Terminal<CrosstermBackend<io::Stdout>>) -> io::Result<()> {
    enable_raw_mode()?;
    execute!(terminal.backend_mut(), EnterAlternateScreen)?;
    terminal.clear()?;
    Ok(())
}

fn draw(f: &mut ratatui::Frame<'_>, app: &mut App) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3),
            Constraint::Min(8),
            Constraint::Length(2),
        ])
        .split(f.area());

    let installed_list: Vec<String> = app
        .harnesses
        .iter()
        .filter(|h| h.is_installed())
        .map(|h| h.manifest.id.clone())
        .collect();
    let acc_count = app.store.list_accounts(None).map(|v| v.len()).unwrap_or(0);
    let header_text = format!(
        " relay · workspace: {} · harnesses: [{}] · subscriptions: {acc_count}{}",
        app.workdir.display(),
        if installed_list.is_empty() {
            "none on PATH".to_owned()
        } else {
            installed_list.join(", ")
        },
        if app.filter.is_empty() {
            String::new()
        } else {
            format!(" · filter: {:?}", app.filter)
        }
    );
    let header = Paragraph::new(header_text)
        .style(
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title("Relay Session Manager"),
        );
    f.render_widget(header, chunks[0]);

    let body = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(48), Constraint::Percentage(52)])
        .split(chunks[1]);

    let filtered = app.filtered_sessions();
    let items: Vec<ListItem<'_>> = filtered
        .iter()
        .map(|s| {
            let key = harness_account_key(&s.last_harness, s.last_account.as_deref());
            let raw_tag = if app.store.has_raw_snapshot(&s.id, &key) {
                "●"
            } else {
                "○"
            };
            let badge = match &s.last_account {
                Some(acc) => format!("[{}:{acc}] ", s.last_harness),
                None => format!("[{}] ", s.last_harness),
            };
            let line = Line::from(vec![
                Span::styled(
                    format!("{raw_tag} "),
                    Style::default().fg(if raw_tag == "●" {
                        Color::Green
                    } else {
                        Color::Yellow
                    }),
                ),
                Span::styled(badge, Style::default().fg(Color::Magenta)),
                Span::raw(truncate_str(&s.title, 38)),
                Span::styled(
                    format!("  ({}m)", s.message_count()),
                    Style::default().fg(Color::DarkGray),
                ),
            ]);
            ListItem::new(line)
        })
        .collect();

    let list_title = format!("Sessions ({})", filtered.len());
    let list = List::new(items)
        .block(Block::default().borders(Borders::ALL).title(list_title))
        .highlight_style(
            Style::default()
                .bg(Color::DarkGray)
                .add_modifier(Modifier::BOLD),
        )
        .highlight_symbol("▶ ");
    f.render_stateful_widget(list, body[0], &mut app.list_state);

    let detail_text = match app.selected_session() {
        Some(s) => {
            let mut out = String::new();
            out.push_str(&format!("Title:    {}\n", s.title));
            out.push_str(&format!("ID:       {}\n", s.id));
            out.push_str(&format!(
                "Harness:  {} (origin: {})\n",
                s.last_harness, s.origin_harness
            ));
            out.push_str(&format!(
                "Account:  {}\n",
                s.last_account.as_deref().unwrap_or("(system default)")
            ));
            out.push_str(&format!("Workdir:  {}\n", s.workdir));
            if let Some(br) = &s.git_branch {
                out.push_str(&format!("Branch:   {br}\n"));
            }
            out.push_str(&format!(
                "Updated:  {}\n",
                s.updated_at.format("%Y-%m-%d %H:%M UTC")
            ));
            out.push_str(&format!(
                "Activity: {} messages · {} tool calls\n",
                s.message_count(),
                s.tool_call_count()
            ));
            let key = harness_account_key(&s.last_harness, s.last_account.as_deref());
            let lossless = app.store.has_raw_snapshot(&s.id, &key);
            out.push_str(&format!(
                "Resume:   {}\n\n",
                if lossless {
                    "Enter = lossless same-account · s = switch subscription · r = pick harness"
                } else {
                    "Enter/s/r = compile canonical IR to target harness + subscription"
                }
            ));
            out.push_str("Recent turns:\n");
            for turn in s.turns.iter().rev().take(6).rev() {
                match turn {
                    Turn::User { text, .. } => {
                        out.push_str(&format!("  User: {}\n", truncate_str(text.trim(), 90)));
                    }
                    Turn::Assistant { text, .. } => {
                        out.push_str(&format!("  Asst: {}\n", truncate_str(text.trim(), 90)));
                    }
                    Turn::ToolCall { raw_name, .. } => {
                        out.push_str(&format!("  Tool: {raw_name}\n"));
                    }
                    _ => {}
                }
            }
            out
        }
        None => "No sessions yet.\n\nPress `n` to start a new session, `a` to manage subscriptions,\nor run `relay import <harness> <file>` to bring existing sessions into relay.".into(),
    };
    let right_panes = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(6), Constraint::Length(6)])
        .split(body[1]);

    let inspector = Paragraph::new(detail_text)
        .wrap(Wrap { trim: false })
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title("Session Details"),
        );
    f.render_widget(inspector, right_panes[0]);

    let log_inner_height = right_panes[1].height.saturating_sub(2) as usize;
    let log_inner_width = right_panes[1].width.saturating_sub(2).max(1) as usize;
    let log_widget = if app.logs.is_empty() {
        Paragraph::new("No activity yet.")
            .style(Style::default().fg(Color::DarkGray))
            .block(Block::default().borders(Borders::ALL).title("Log"))
    } else {
        let total_wrapped_lines: usize = app
            .logs
            .iter()
            .map(|entry| entry.chars().count().max(1).div_ceil(log_inner_width))
            .sum();
        let scroll = total_wrapped_lines.saturating_sub(log_inner_height) as u16;
        let log_lines: Vec<Line<'_>> = app.logs.iter().map(|s| Line::raw(s.as_str())).collect();
        Paragraph::new(log_lines)
            .wrap(Wrap { trim: false })
            .scroll((scroll, 0))
            .style(Style::default().fg(Color::Gray))
            .block(Block::default().borders(Borders::ALL).title("Log"))
    };
    f.render_widget(log_widget, right_panes[1]);

    let installed_count = installed_list.len();
    let total_harnesses = app.harnesses.len();
    let help_text = format!(
        "{installed_count}/{total_harnesses} harnesses · n:new Enter:resume r:resume-in s:sub a:accounts e:rename d:delete i:inspect /:filter q:quit"
    );
    let footer = Paragraph::new(help_text)
        .style(Style::default().fg(Color::Gray))
        .block(Block::default().borders(Borders::TOP));
    f.render_widget(footer, chunks[2]);

    let selected_pair = app
        .selected_session()
        .map(|s| (s.last_harness.clone(), s.last_account.clone()));

    // Modals
    match &mut app.modal {
        Modal::None => {}
        Modal::NewSession {
            picker,
            title_input,
            editing_title,
        } => {
            let area = centered_rect(64, 55, f.area());
            f.render_widget(Clear, area);
            let inner = Layout::default()
                .direction(Direction::Vertical)
                .constraints([Constraint::Min(5), Constraint::Length(3)])
                .split(area);
            let items: Vec<ListItem<'_>> = app
                .harnesses
                .iter()
                .map(|h| {
                    let badge = if h.is_installed() {
                        "[installed]"
                    } else {
                        "[missing]"
                    };
                    let color = if h.is_installed() {
                        Color::Green
                    } else {
                        Color::DarkGray
                    };
                    ListItem::new(Line::from(vec![
                        Span::styled(format!("{badge:<12} "), Style::default().fg(color)),
                        Span::styled(
                            format!("{:<10} ", h.manifest.id),
                            Style::default().add_modifier(Modifier::BOLD),
                        ),
                        Span::raw(&h.manifest.display_name),
                    ]))
                })
                .collect();
            let list =
                List::new(items)
                    .block(Block::default().borders(Borders::ALL).title(
                        "New Session — Select Harness (Tab: title · Enter: next · Esc: cancel)",
                    ))
                    .highlight_style(Style::default().bg(Color::DarkGray));
            f.render_stateful_widget(list, inner[0], picker);

            let title_box = Paragraph::new(if title_input.is_empty() {
                "(optional title — press Tab to edit)"
            } else {
                title_input.as_str()
            })
            .style(Style::default().fg(if *editing_title {
                Color::Yellow
            } else {
                Color::Gray
            }))
            .block(Block::default().borders(Borders::ALL).title("Title"));
            f.render_widget(title_box, inner[1]);
        }
        Modal::ResumeOther { picker } => {
            let area = centered_rect(64, 50, f.area());
            f.render_widget(Clear, area);
            let items: Vec<ListItem<'_>> = app
                .harnesses
                .iter()
                .map(|h| {
                    let badge = if h.is_installed() {
                        "[installed]"
                    } else {
                        "[missing]"
                    };
                    let mode = if h.manifest.native_export {
                        "native compile"
                    } else {
                        "handoff-seed"
                    };
                    ListItem::new(Line::from(vec![
                        Span::styled(
                            format!("{badge:<12} "),
                            Style::default().fg(if h.is_installed() {
                                Color::Green
                            } else {
                                Color::DarkGray
                            }),
                        ),
                        Span::styled(
                            format!("{:<10} ", h.manifest.id),
                            Style::default().add_modifier(Modifier::BOLD),
                        ),
                        Span::raw(format!("{} ({mode})", h.manifest.display_name)),
                    ]))
                })
                .collect();
            let list = List::new(items)
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .title("Resume Session — Pick Target Harness (Enter: next · Esc: cancel)"),
                )
                .highlight_style(Style::default().bg(Color::DarkGray));
            f.render_stateful_widget(list, area, picker);
        }
        Modal::SelectAccount {
            harness_id,
            accounts,
            picker,
            ..
        } => {
            let area = centered_rect(64, 50, f.area());
            f.render_widget(Clear, area);
            let current_acc = selected_pair
                .as_ref()
                .filter(|(h, _)| h == harness_id)
                .and_then(|(_, acc)| acc.clone());
            let mut items: Vec<ListItem<'_>> = accounts
                .iter()
                .map(|a| {
                    let mut tags = Vec::new();
                    if a.is_default {
                        tags.push("default");
                    }
                    if current_acc.as_deref() == Some(a.name.as_str()) {
                        tags.push("current");
                    }
                    let tag_str = if tags.is_empty() {
                        String::new()
                    } else {
                        format!(" [{}]", tags.join(", "))
                    };
                    let label = if a.label.is_empty() {
                        String::new()
                    } else {
                        format!(" — {}", a.label)
                    };
                    ListItem::new(Line::from(vec![
                        Span::styled(
                            format!("{:<14}", a.name),
                            Style::default()
                                .fg(Color::Cyan)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::raw(label),
                        Span::styled(tag_str, Style::default().fg(Color::Green)),
                    ]))
                })
                .collect();
            items.push(ListItem::new(Line::from(vec![Span::styled(
                "(system default — no isolated config dir)",
                Style::default().fg(Color::DarkGray),
            )])));
            let title = format!(
                "Select `{harness_id}` Subscription (Enter: launch · +: add new · Esc: cancel)"
            );
            let list = List::new(items)
                .block(Block::default().borders(Borders::ALL).title(title))
                .highlight_style(Style::default().bg(Color::DarkGray));
            f.render_stateful_widget(list, area, picker);
        }
        Modal::ManageAccounts { accounts, picker } => {
            let area = centered_rect(70, 58, f.area());
            f.render_widget(Clear, area);
            let items: Vec<ListItem<'_>> = if accounts.is_empty() {
                vec![ListItem::new(Line::from(vec![Span::styled(
                    "No subscriptions configured yet. Press `+` to add one (e.g. claude:personal, claude:work).",
                    Style::default().fg(Color::DarkGray),
                )]))]
            } else {
                accounts
                    .iter()
                    .map(|a| {
                        let star = if a.is_default { "★ " } else { "  " };
                        let label = if a.label.is_empty() {
                            String::new()
                        } else {
                            format!(" — {}", a.label)
                        };
                        ListItem::new(Line::from(vec![
                            Span::styled(star, Style::default().fg(Color::Yellow)),
                            Span::styled(
                                format!("[{}] ", a.harness),
                                Style::default().fg(Color::Magenta),
                            ),
                            Span::styled(
                                format!("{:<14}", a.name),
                                Style::default().add_modifier(Modifier::BOLD),
                            ),
                            Span::raw(label),
                        ]))
                    })
                    .collect()
            };
            let list = List::new(items)
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .title("Subscriptions (+: add · *: set default · d: delete · Esc: close)"),
                )
                .highlight_style(Style::default().bg(Color::DarkGray));
            f.render_stateful_widget(list, area, picker);
        }
        Modal::AddAccount {
            harness_idx,
            name_input,
            label_input,
            field,
        } => {
            let area = centered_rect(60, 42, f.area());
            f.render_widget(Clear, area);
            let rows = Layout::default()
                .direction(Direction::Vertical)
                .constraints([
                    Constraint::Length(3),
                    Constraint::Length(3),
                    Constraint::Length(3),
                    Constraint::Min(1),
                ])
                .split(area);
            let h_name = app
                .harnesses
                .get(*harness_idx)
                .map(|h| format!("◀ {} ({}) ▶", h.manifest.id, h.manifest.display_name))
                .unwrap_or_default();
            let style_for = |idx: u8| {
                if *field == idx {
                    Style::default().fg(Color::Yellow)
                } else {
                    Style::default().fg(Color::Gray)
                }
            };
            f.render_widget(
                Paragraph::new(h_name).style(style_for(0)).block(
                    Block::default()
                        .borders(Borders::ALL)
                        .title("Harness (←/→ change · Tab next)"),
                ),
                rows[0],
            );
            f.render_widget(
                Paragraph::new(if name_input.is_empty() {
                    "(e.g. personal, work, max-2)"
                } else {
                    name_input.as_str()
                })
                .style(style_for(1))
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .title("Subscription Name"),
                ),
                rows[1],
            );
            f.render_widget(
                Paragraph::new(if label_input.is_empty() {
                    "(optional description)"
                } else {
                    label_input.as_str()
                })
                .style(style_for(2))
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .title("Label (Enter: save · Esc: cancel)"),
                ),
                rows[2],
            );
        }
        Modal::Rename { input } => {
            let area = centered_rect(55, 20, f.area());
            f.render_widget(Clear, area);
            let p = Paragraph::new(input.as_str())
                .style(Style::default().fg(Color::Yellow))
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .title("Rename Session (Enter: save · Esc: cancel)"),
                );
            f.render_widget(p, area);
        }
        Modal::ConfirmDelete => {
            let area = centered_rect(50, 20, f.area());
            f.render_widget(Clear, area);
            let title = app
                .selected_session()
                .map(|s| s.title.as_str())
                .unwrap_or("?");
            let p = Paragraph::new(format!(
                "Permanently delete session {title:?} and its raw snapshots?\n\nPress `y` to delete, `n` or `Esc` to cancel."
            ))
            .style(Style::default().fg(Color::Red))
            .wrap(Wrap { trim: false })
            .block(Block::default().borders(Borders::ALL).title("Confirm Delete"));
            f.render_widget(p, area);
        }
        Modal::Inspect { scroll } => {
            let scroll = *scroll;
            let area = centered_rect(85, 80, f.area());
            f.render_widget(Clear, area);
            let body = app
                .selected_session()
                .map(|s| {
                    let mems = app
                        .store
                        .list_memories(Some(&s.workdir))
                        .unwrap_or_default();
                    render_handoff_prompt(s, &mems)
                })
                .unwrap_or_default();
            let p = Paragraph::new(body)
                .scroll((scroll, 0))
                .wrap(Wrap { trim: false })
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .title("Canonical Session Preview (j/k scroll · Esc close)"),
                );
            f.render_widget(p, area);
        }
        Modal::Filter { input } => {
            let area = centered_rect(55, 20, f.area());
            f.render_widget(Clear, area);
            let p = Paragraph::new(input.as_str())
                .style(Style::default().fg(Color::Yellow))
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .title("Filter Sessions (Enter: apply · Esc: cancel)"),
                );
            f.render_widget(p, area);
        }
    }
}

fn centered_rect(percent_x: u16, percent_y: u16, r: Rect) -> Rect {
    let v = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage((100 - percent_y) / 2),
            Constraint::Percentage(percent_y),
            Constraint::Percentage((100 - percent_y) / 2),
        ])
        .split(r);
    Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage((100 - percent_x) / 2),
            Constraint::Percentage(percent_x),
            Constraint::Percentage((100 - percent_x) / 2),
        ])
        .split(v[1])[1]
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::backend::TestBackend;

    #[test]
    fn draw_places_log_under_session_details_without_overwriting_help_line() {
        let tmp = tempfile::tempdir().unwrap();
        let store = RelayStore::open(tmp.path().join("relay")).unwrap();
        let mut app = App::new(store, tmp.path().to_path_buf()).unwrap();
        app.push_log(
            "Resumed \"Workspace contents overview\" in agy:personal (handoff-seed, exit 0)",
        );

        let backend = TestBackend::new(120, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();

        let buf = terminal.backend().buffer();
        let row_text =
            |y: u16| -> String { (0..120).map(|x| buf[(x, y)].symbol()).collect::<String>() };
        let all_rows: Vec<String> = (0..30).map(row_text).collect();

        // Bottom row always keeps the keybindings help line intact.
        let footer_row = &all_rows[29];
        assert!(
            footer_row.contains("n:new") && footer_row.contains("q:quit"),
            "help line missing from footer row: {footer_row:?}"
        );
        assert!(
            !footer_row.contains("Resumed"),
            "log message leaked onto footer row: {footer_row:?}"
        );

        // Log box appears below Session Details and above the footer, containing the log entry.
        let details_y = all_rows
            .iter()
            .position(|r| r.contains("Session Details"))
            .expect("Session Details title");
        let log_y = all_rows
            .iter()
            .position(|r| r.contains("Log"))
            .expect("Log title");
        assert!(log_y > details_y && log_y < 28);
        let log_section = all_rows[log_y..28].join("\n");
        assert!(
            log_section.contains("Resumed \"Workspace contents overview\""),
            "expected log message inside Log pane, got:\n{log_section}"
        );
    }
}
