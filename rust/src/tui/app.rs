//! TUI state and keyboard handling. Pure: keys in, state changes and
//! `Action`s out. The controller in `mod.rs` performs the actions.

use std::collections::VecDeque;
use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use tokio::sync::oneshot;

use std::collections::HashMap;

use super::commands::{SLASH_COMMANDS, SlashCommand, is_command_token, suggest};
use super::view::{ChatViewState, PanelRow};
use crate::config::ProviderName;
use crate::permissions::{PermissionMode, PermissionRequest, PermissionResponse};
use crate::providers::ReasoningEffort;
use crate::providers::catalog::RemoteModel;

/// Side effects the controller must perform.
#[derive(Debug, PartialEq)]
pub enum Action {
    Submit(String),
    Cancel,
    Quit,
    /// Make `provider`/`model` the selection for new runs.
    Activate(ProviderName, String),
    /// Store an API key, then continue setup with model selection.
    SaveKey(ProviderName, String),
    RemoveCredential(ProviderName),
    UseModel(String),
    NewConversation,
    OpenSessions,
    ShowStats,
    SwitchSession(String),
    DeleteSession(String),
}

pub struct PendingPermission {
    pub request: PermissionRequest,
    /// Highlighted option in the prompt.
    pub selected: usize,
    pub reply: Option<oneshot::Sender<PermissionResponse>>,
}

impl PendingPermission {
    /// `[Yes, (Yes + always)?, No]`; the middle option needs a rule key.
    pub fn options(&self) -> &'static [&'static str] {
        if self.request.rule_key.is_some() {
            &[
                "Yes",
                "Yes, and don't ask again this session",
                "No, and tell the agent what to do",
            ]
        } else {
            &["Yes", "No, and tell the agent what to do"]
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PickerKind {
    Provider,
    Model,
    Effort,
    Session,
    /// Use / change key / select model / remove, for a configured provider.
    ProviderMenu(ProviderName),
    /// The model step of setup, for a provider that may not be active yet.
    SetupModel(ProviderName),
    ConfirmRemove(ProviderName),
}

/// Masked API key entry. The key lives here only until Enter hands it to
/// the credential store; it is never shown, logged or put in the transcript.
#[derive(Debug, Clone, PartialEq)]
pub struct KeyEntry {
    pub provider: ProviderName,
    pub value: String,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PickItem {
    pub id: String,
    pub label: String,
    pub detail: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Picker {
    pub kind: PickerKind,
    pub title: String,
    pub items: Vec<PickItem>,
    pub selected: usize,
}

pub fn effort_description(effort: ReasoningEffort) -> &'static str {
    match effort {
        ReasoningEffort::Low => "fastest · minimal thinking",
        ReasoningEffort::Medium => "balanced",
        ReasoningEffort::High => "more thinking",
        ReasoningEffort::Xhigh => "heavy reasoning",
        ReasoningEffort::Max => "maximum reasoning",
    }
}

pub fn effort_glyph(effort: ReasoningEffort) -> &'static str {
    match effort {
        ReasoningEffort::Low => "○",
        ReasoningEffort::Medium => "◐",
        ReasoningEffort::High => "●",
        ReasoningEffort::Xhigh => "◉",
        ReasoningEffort::Max => "◈",
    }
}

pub struct App {
    pub view: ChatViewState,
    pub input: String,
    /// Cursor position in chars.
    pub cursor: usize,
    pub suggestion: usize,
    pub picker: Option<Picker>,
    pub key_entry: Option<KeyEntry>,
    /// Live model lists fetched this session, by provider.
    pub models: HashMap<ProviderName, Vec<RemoteModel>>,
    /// A model list the controller should fetch (set when a picker opens
    /// without one).
    pub fetch_models: Option<ProviderName>,
    /// The project's skills, offered after the built-in commands.
    pub skills: Vec<SlashCommand>,
    pub pending: VecDeque<PendingPermission>,
    pub mode: PermissionMode,
    pub effort: ReasoningEffort,
    pub verbose: bool,
    /// Transcript lines scrolled up from the bottom; 0 follows new output.
    pub scroll: usize,
    pub busy_since: Option<Instant>,
    pub provider: ProviderName,
    pub model: String,
    pub cwd: String,
    pub allowed_rules: Vec<String>,
}

impl App {
    pub fn new(provider: ProviderName, model: String, cwd: String, mode: PermissionMode) -> Self {
        Self {
            view: ChatViewState::default(),
            input: String::new(),
            cursor: 0,
            suggestion: 0,
            picker: None,
            key_entry: None,
            models: HashMap::new(),
            fetch_models: None,
            skills: Vec::new(),
            pending: VecDeque::new(),
            mode,
            effort: ReasoningEffort::High,
            verbose: false,
            scroll: 0,
            busy_since: None,
            provider,
            model,
            cwd,
            allowed_rules: Vec::new(),
        }
    }

    pub fn busy(&self) -> bool {
        self.busy_since.is_some()
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Option<Action> {
        if key.kind == KeyEventKind::Release {
            return None;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Char('c') if ctrl => return Some(Action::Quit),
            // shift+tab cycles the permission mode; plain tab completes commands.
            KeyCode::BackTab => {
                self.mode = self.mode.next();
                return None;
            }
            KeyCode::PageUp => {
                self.scroll += 10;
                return None;
            }
            KeyCode::PageDown => {
                self.scroll = self.scroll.saturating_sub(10);
                return None;
            }
            _ => {}
        }
        if self.key_entry.is_some() {
            return self.key_entry_key(key);
        }
        if self.picker.is_some() {
            return self.picker_key(key);
        }
        if !self.pending.is_empty() {
            self.permission_key(key);
            return None;
        }
        if self.busy() {
            match key.code {
                KeyCode::Esc => return Some(Action::Cancel),
                KeyCode::Char('v') => self.verbose = !self.verbose,
                _ => {}
            }
            return None;
        }

        let suggestions = suggest(&self.input, &self.skills);
        if !suggestions.is_empty() {
            let n = suggestions.len();
            match key.code {
                KeyCode::Up => {
                    self.suggestion = (self.suggestion + n - 1) % n;
                    return None;
                }
                KeyCode::Down => {
                    self.suggestion = (self.suggestion + 1) % n;
                    return None;
                }
                KeyCode::Tab => {
                    let pick = suggestions[self.suggestion.min(n - 1)];
                    self.set_input(format!("/{}", pick.name));
                    return None;
                }
                _ => {}
            }
        }
        self.edit_key(key)
    }

    /// Bracketed paste lands in the input as-is.
    pub fn on_paste(&mut self, text: &str) {
        if let Some(entry) = &mut self.key_entry {
            entry
                .value
                .extend(text.chars().filter(|c| !c.is_whitespace()));
            entry.error = None;
            return;
        }
        if self.picker.is_none() && self.pending.is_empty() && !self.busy() {
            self.insert(&text.replace("\r\n", "\n").replace('\r', "\n"));
        }
    }

    fn edit_key(&mut self, key: KeyEvent) -> Option<Action> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let len = self.input.chars().count();
        match key.code {
            KeyCode::Enter => return self.submit(),
            KeyCode::Backspace if self.cursor > 0 => {
                self.remove_chars(self.cursor - 1, self.cursor);
            }
            KeyCode::Delete if self.cursor < len => self.remove_chars(self.cursor, self.cursor + 1),
            KeyCode::Left => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Right => self.cursor = (self.cursor + 1).min(len),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = len,
            KeyCode::Char('a') if ctrl => self.cursor = 0,
            KeyCode::Char('e') if ctrl => self.cursor = len,
            KeyCode::Char('u') if ctrl => self.remove_chars(0, self.cursor),
            KeyCode::Char('w') if ctrl => {
                let chars: Vec<char> = self.input.chars().collect();
                let mut start = self.cursor;
                while start > 0 && chars[start - 1].is_whitespace() {
                    start -= 1;
                }
                while start > 0 && !chars[start - 1].is_whitespace() {
                    start -= 1;
                }
                self.remove_chars(start, self.cursor);
            }
            KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
                self.insert(&c.to_string());
            }
            _ => {}
        }
        None
    }

    fn byte_at(&self, char_index: usize) -> usize {
        self.input
            .char_indices()
            .nth(char_index)
            .map_or(self.input.len(), |(i, _)| i)
    }

    fn insert(&mut self, text: &str) {
        let at = self.byte_at(self.cursor);
        self.input.insert_str(at, text);
        self.cursor += text.chars().count();
        // Reset the highlight together with the edit, never in a later pass.
        self.suggestion = 0;
    }

    fn remove_chars(&mut self, from: usize, to: usize) {
        let (a, b) = (self.byte_at(from), self.byte_at(to));
        self.input.replace_range(a..b, "");
        self.cursor = from;
        self.suggestion = 0;
    }

    fn set_input(&mut self, text: String) {
        self.cursor = text.chars().count();
        self.input = text;
        self.suggestion = 0;
    }

    fn submit(&mut self) -> Option<Action> {
        let trimmed = self.input.trim().to_string();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(action) = self.execute_command(&trimmed) {
            self.set_input(String::new());
            return action;
        }
        // A bare token like "/" or "/mo": Enter runs the highlighted suggestion.
        if is_command_token(&trimmed) {
            let suggestions = suggest(&trimmed, &self.skills);
            let pick = suggestions
                .get(self.suggestion.min(suggestions.len().saturating_sub(1)))
                .map(|c| format!("/{}", c.name));
            self.set_input(String::new());
            return match pick {
                Some(command) => match self.execute_command(&command) {
                    Some(action) => action,
                    // A skill: sent to the agent, which activates it.
                    None => self.send(command),
                },
                None => {
                    self.view.notice(format!(
                        "unknown command \"{trimmed}\", try /help or /skills"
                    ));
                    None
                }
            };
        }
        self.set_input(String::new());
        self.send(trimmed)
    }

    fn send(&mut self, text: String) -> Option<Action> {
        self.view.error = None;
        self.scroll = 0;
        self.view.push_user(&text);
        Some(Action::Submit(text))
    }

    /// `None` when `command` is not a built-in; otherwise the action it needs.
    fn execute_command(&mut self, command: &str) -> Option<Option<Action>> {
        let mut words = command.split_whitespace();
        let head = words.next()?;
        let arg = words.next();
        let exact = arg.is_none();
        Some(match head {
            "/provider" => self.provider_command(arg, words.next()),
            "/model" => match arg {
                Some(id) => Some(Action::UseModel(id.to_string())),
                None => {
                    self.open_models();
                    None
                }
            },
            "/effort" => {
                match arg.map(|a| a.to_ascii_lowercase().parse::<ReasoningEffort>()) {
                    Some(Ok(level)) => self.set_effort(level),
                    _ => self.open_effort(),
                }
                None
            }
            "/exit" if exact => Some(Action::Quit),
            "/help" if exact => {
                self.show_help();
                None
            }
            "/new" if exact => Some(Action::NewConversation),
            "/session" if exact => Some(Action::OpenSessions),
            "/stats" if exact => Some(Action::ShowStats),
            "/skills" if exact => {
                self.show_skills();
                None
            }
            "/verbose" if exact => {
                self.verbose = !self.verbose;
                self.view.notice(format!(
                    "tool output {}",
                    if self.verbose { "shown" } else { "hidden" }
                ));
                None
            }
            _ => return None,
        })
    }

    fn provider_command(&mut self, arg: Option<&str>, target: Option<&str>) -> Option<Action> {
        let parse = |app: &mut Self, id: &str| {
            let provider = ProviderName::parse(id);
            if provider.is_none() {
                app.view
                    .notice(format!("unknown provider \"{id}\", try /provider"));
            }
            provider
        };
        match (arg, target) {
            (None, _) => self.open_providers(),
            (Some("remove"), None) => self.view.notice("usage: /provider remove <provider>"),
            (Some("remove"), Some(id)) => {
                let provider = parse(self, id)?;
                self.open_confirm_remove(provider);
            }
            (Some(id), _) => {
                let provider = parse(self, id)?;
                if provider.configured() {
                    self.open_provider_menu(provider);
                } else {
                    self.start_key_entry(provider);
                }
            }
        }
        None
    }

    pub fn start_key_entry(&mut self, provider: ProviderName) {
        self.picker = None;
        self.key_entry = Some(KeyEntry {
            provider,
            value: String::new(),
            error: None,
        });
    }

    fn key_entry_key(&mut self, key: KeyEvent) -> Option<Action> {
        let entry = self.key_entry.as_mut()?;
        match key.code {
            KeyCode::Esc => {
                self.key_entry = None;
                self.view.notice("Provider setup cancelled.");
            }
            KeyCode::Enter if entry.value.trim().is_empty() => {
                entry.error = Some("the API key cannot be empty".into());
            }
            KeyCode::Enter => {
                let entry = self.key_entry.take()?;
                return Some(Action::SaveKey(entry.provider, entry.value));
            }
            KeyCode::Backspace => {
                entry.value.pop();
                entry.error = None;
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                entry.value.push(c);
                entry.error = None;
            }
            _ => {}
        }
        None
    }

    /// The model step of setup; picking one activates `provider`.
    pub fn open_setup_models(&mut self, provider: ProviderName) {
        let def = provider.definition();
        let current = if provider == self.provider {
            self.model.clone()
        } else {
            def.default_model.to_string()
        };
        let title = format!("Select model — {}", def.name);
        self.open_model_picker(PickerKind::SetupModel(provider), provider, &current, title);
    }

    fn open_provider_menu(&mut self, provider: ProviderName) {
        let item = |id: &str, label: &str| PickItem {
            id: id.into(),
            label: label.into(),
            detail: String::new(),
        };
        self.picker = Some(Picker {
            kind: PickerKind::ProviderMenu(provider),
            title: provider.definition().name.into(),
            items: vec![
                item("use", "Use current configuration"),
                item("key", "Change API key"),
                item("model", "Select model"),
                item("remove", "Remove configuration"),
                item("cancel", "Cancel"),
            ],
            selected: 0,
        });
    }

    fn open_confirm_remove(&mut self, provider: ProviderName) {
        let name = provider.definition().name;
        self.picker = Some(Picker {
            kind: PickerKind::ConfirmRemove(provider),
            title: format!("Remove {name} configuration?"),
            items: vec![
                PickItem {
                    id: "cancel".into(),
                    label: "No, keep it".into(),
                    detail: String::new(),
                },
                PickItem {
                    id: "remove".into(),
                    label: "Yes, remove the stored API key".into(),
                    detail: String::new(),
                },
            ],
            selected: 0,
        });
    }

    fn set_effort(&mut self, level: ReasoningEffort) {
        self.effort = level;
        self.view.notice(format!("reasoning effort: {level}"));
    }

    fn show_skills(&mut self) {
        if self.skills.is_empty() {
            self.view.notice(
                "no skills found, add a directory containing SKILL.md under skills/ or .agents/skills/",
            );
            return;
        }
        let mut rows: Vec<PanelRow> = self
            .skills
            .iter()
            .map(|c| PanelRow {
                label: format!("/{}", c.name),
                detail: c.description.into(),
            })
            .collect();
        rows.sort_by(|a, b| a.label.cmp(&b.label));
        self.view.panel(&format!("Skills ({})", rows.len()), rows);
    }

    fn show_help(&mut self) {
        let commands = SLASH_COMMANDS
            .iter()
            .map(|c| PanelRow {
                label: format!("/{}", c.name),
                detail: c.description.into(),
            })
            .collect();
        let keys = [
            ("y / n", "allow once / deny a tool call"),
            ("a", "always allow that tool this session"),
            ("shift+tab", "cycle permission mode (auto · manual · plan)"),
            ("esc", "interrupt a running turn"),
            ("v", "toggle full tool output during a turn"),
            ("pgup / pgdn", "scroll the transcript"),
            ("ctrl+c", "abort and quit"),
        ]
        .iter()
        .map(|(label, detail)| PanelRow {
            label: (*label).into(),
            detail: (*detail).into(),
        })
        .collect();
        self.view.panel("Commands", commands);
        self.view.panel("Keys", keys);
    }

    fn open_providers(&mut self) {
        let items: Vec<PickItem> = ProviderName::ALL
            .iter()
            .map(|&p| PickItem {
                id: p.as_str().into(),
                label: p.definition().name.into(),
                detail: match (p.configured(), p == self.provider) {
                    (true, true) => "configured · active".into(),
                    (true, false) => "configured".into(),
                    (false, _) => "not configured".into(),
                },
            })
            .collect();
        let selected = ProviderName::ALL
            .iter()
            .position(|&p| p == self.provider)
            .unwrap_or(0);
        self.picker = Some(Picker {
            kind: PickerKind::Provider,
            title: "Select Provider".into(),
            items,
            selected,
        });
    }

    fn open_models(&mut self) {
        let provider = self.provider;
        let title = format!("Select model — {}", provider.definition().name);
        self.open_model_picker(PickerKind::Model, provider, &self.model.clone(), title);
    }

    /// Models for `provider`: the live list once fetched, else the built-in
    /// registry (and a fetch is requested). The active model always appears.
    fn model_items(&mut self, provider: ProviderName) -> Vec<PickItem> {
        let mut items: Vec<PickItem> = match self.models.get(&provider) {
            Some(models) => models
                .iter()
                .map(|m| PickItem {
                    id: m.id.clone(),
                    label: m.name.clone(),
                    detail: m.id.clone(),
                })
                .collect(),
            None => {
                self.fetch_models = Some(provider);
                provider
                    .definition()
                    .models
                    .iter()
                    .map(|m| PickItem {
                        id: m.id.into(),
                        label: m.name.into(),
                        detail: m.id.into(),
                    })
                    .collect()
            }
        };
        if provider == self.provider {
            // A model set by flag, env or /model <id> may not be listed.
            if !items.iter().any(|i| i.id == self.model) {
                items.insert(
                    0,
                    PickItem {
                        id: self.model.clone(),
                        label: self.model.clone(),
                        detail: String::new(),
                    },
                );
            }
            for item in items.iter_mut().filter(|i| i.id == self.model) {
                item.detail = "active".into();
            }
        }
        items
    }

    fn open_model_picker(
        &mut self,
        kind: PickerKind,
        provider: ProviderName,
        current: &str,
        title: String,
    ) {
        let items = self.model_items(provider);
        let selected = items.iter().position(|i| i.id == current).unwrap_or(0);
        let title = if self.models.contains_key(&provider) {
            title
        } else {
            format!("{title} (loading…)")
        };
        self.picker = Some(Picker {
            kind,
            title,
            items,
            selected,
        });
    }

    /// The provider's live model list arrived (or failed). An open picker for
    /// that provider is refreshed in place, keeping the highlighted model.
    pub fn models_fetched(
        &mut self,
        provider: ProviderName,
        result: Result<Vec<RemoteModel>, String>,
    ) {
        let name = provider.definition().name;
        match result {
            Ok(models) if !models.is_empty() => {
                self.models.insert(provider, models);
            }
            Ok(_) => self.view.notice(format!(
                "{name} returned no models — showing the built-in list"
            )),
            Err(e) => self.view.notice(format!(
                "✗ could not list {name} models: {e} — showing the built-in list"
            )),
        }
        let Some(picker) = &mut self.picker else {
            return;
        };
        let highlighted = picker
            .items
            .get(picker.selected)
            .map(|i| i.id.clone())
            .unwrap_or_default();
        match picker.kind {
            PickerKind::Model if provider == self.provider => {
                if self.models.contains_key(&provider) {
                    self.open_models();
                } else {
                    picker.title = picker.title.trim_end_matches(" (loading…)").to_string();
                }
            }
            PickerKind::SetupModel(p) if p == provider => {
                if self.models.contains_key(&provider) {
                    self.open_setup_models(provider);
                } else {
                    picker.title = picker.title.trim_end_matches(" (loading…)").to_string();
                }
            }
            _ => return,
        }
        if let Some(picker) = &mut self.picker
            && let Some(i) = picker.items.iter().position(|i| i.id == highlighted)
        {
            picker.selected = i;
        }
    }

    /// Saved sessions, newest first; no list to show means a notice instead.
    pub fn open_sessions(&mut self, items: Vec<PickItem>) {
        if items.is_empty() {
            self.picker = None;
            self.view.notice("no saved sessions yet");
            return;
        }
        let selected = self
            .picker
            .as_ref()
            .map_or(0, |p| p.selected.min(items.len() - 1));
        self.picker = Some(Picker {
            kind: PickerKind::Session,
            title: "Sessions · d delete".into(),
            items,
            selected,
        });
    }

    fn open_effort(&mut self) {
        let items = ReasoningEffort::ALL
            .iter()
            .map(|&e| PickItem {
                id: e.as_str().into(),
                label: e.as_str().into(),
                detail: if e == self.effort {
                    "active".into()
                } else {
                    effort_description(e).into()
                },
            })
            .collect();
        let selected = ReasoningEffort::ALL
            .iter()
            .position(|&e| e == self.effort)
            .unwrap_or(0);
        self.picker = Some(Picker {
            kind: PickerKind::Effort,
            title: "Select reasoning effort".into(),
            items,
            selected,
        });
    }

    fn picker_key(&mut self, key: KeyEvent) -> Option<Action> {
        let picker = self.picker.as_mut()?;
        let n = picker.items.len().max(1);
        match key.code {
            KeyCode::Up => picker.selected = (picker.selected + n - 1) % n,
            KeyCode::Down => picker.selected = (picker.selected + 1) % n,
            KeyCode::Esc => {
                if let Some(Picker {
                    kind: PickerKind::SetupModel(_),
                    ..
                }) = self.picker.take()
                {
                    self.view
                        .notice("Model selection cancelled — the provider stays configured.");
                }
            }
            // Delete keeps the picker open; the controller refreshes it.
            KeyCode::Char('d') if picker.kind == PickerKind::Session => {
                let id = picker.items.get(picker.selected)?.id.clone();
                return Some(Action::DeleteSession(id));
            }
            KeyCode::Enter => {
                let picker = self.picker.take()?;
                let id = picker.items.get(picker.selected)?.id.clone();
                return match picker.kind {
                    PickerKind::Provider => {
                        let provider = ProviderName::parse(&id)?;
                        if provider.configured() {
                            self.open_setup_models(provider);
                        } else {
                            self.start_key_entry(provider);
                        }
                        None
                    }
                    PickerKind::SetupModel(provider) => Some(Action::Activate(provider, id)),
                    PickerKind::ProviderMenu(provider) => match id.as_str() {
                        "use" => {
                            let model = if provider == self.provider {
                                self.model.clone()
                            } else {
                                provider.default_model().into()
                            };
                            Some(Action::Activate(provider, model))
                        }
                        "key" => {
                            self.start_key_entry(provider);
                            None
                        }
                        "model" => {
                            self.open_setup_models(provider);
                            None
                        }
                        "remove" => {
                            self.open_confirm_remove(provider);
                            None
                        }
                        _ => None,
                    },
                    PickerKind::ConfirmRemove(provider) => {
                        (id == "remove").then_some(Action::RemoveCredential(provider))
                    }
                    PickerKind::Model => Some(Action::UseModel(id)),
                    PickerKind::Session => Some(Action::SwitchSession(id)),
                    PickerKind::Effort => {
                        self.set_effort(id.parse().ok()?);
                        None
                    }
                };
            }
            _ => {}
        }
        None
    }

    fn permission_key(&mut self, key: KeyEvent) {
        let Some(current) = self.pending.front_mut() else {
            return;
        };
        let n = current.options().len();
        let choice = match key.code {
            KeyCode::Up => {
                current.selected = (current.selected + n - 1) % n;
                None
            }
            KeyCode::Down => {
                current.selected = (current.selected + 1) % n;
                None
            }
            KeyCode::Enter => Some(current.selected),
            KeyCode::Esc | KeyCode::Char('n') => Some(n - 1),
            KeyCode::Char('y') => Some(0),
            KeyCode::Char('a') if current.request.rule_key.is_some() => Some(1),
            _ => None,
        };
        if let Some(index) = choice {
            self.choose_permission(index);
        }
    }

    fn choose_permission(&mut self, index: usize) {
        let Some(mut current) = self.pending.pop_front() else {
            return;
        };
        let with_always = current.request.rule_key.is_some();
        let response = match index {
            0 => PermissionResponse::Once,
            1 if with_always => {
                self.view.notice(format!(
                    "always allowing {} {} this session",
                    current.request.tool_name,
                    current.request.rule_key.as_deref().unwrap_or_default()
                ));
                PermissionResponse::Always
            }
            _ => PermissionResponse::Deny,
        };
        if let Some(reply) = current.reply.take() {
            // The run may have been cancelled meanwhile; nothing to tell then.
            let _ = reply.send(response);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::view::ViewEntry;

    fn app() -> App {
        App::new(
            ProviderName::OpenAI,
            "gpt-4o-mini".into(),
            "/tmp".into(),
            PermissionMode::Manual,
        )
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn type_text(app: &mut App, text: &str) {
        for c in text.chars() {
            app.on_key(key(KeyCode::Char(c)));
        }
    }

    fn last_notice(app: &App) -> &str {
        match app.view.entries.last() {
            Some(ViewEntry::Notice(t)) => t,
            other => panic!("expected notice, got {other:?}"),
        }
    }

    #[test]
    fn skills_are_suggested_listed_and_sent_to_the_agent() {
        let mut a = app();
        a.execute_command("/skills");
        assert!(last_notice(&a).starts_with("no skills found"));
        a.skills = vec![SlashCommand {
            name: "grill-me",
            description: "Grill the plan",
        }];
        a.execute_command("/skills");
        assert!(
            matches!(a.view.entries.last(), Some(ViewEntry::Panel { title, rows }) if title == "Skills (1)" && rows[0].label == "/grill-me")
        );

        type_text(&mut a, "/gri");
        assert_eq!(
            a.on_key(key(KeyCode::Enter)),
            Some(Action::Submit("/grill-me".into()))
        );
        type_text(&mut a, "/grill-me my plan");
        assert_eq!(
            a.on_key(key(KeyCode::Enter)),
            Some(Action::Submit("/grill-me my plan".into()))
        );
    }

    #[test]
    fn model_picker_swaps_in_the_live_list_and_caches_it() {
        let mut a = app();
        a.execute_command("/model");
        assert_eq!(
            a.fetch_models,
            Some(ProviderName::OpenAI),
            "asks for the live list"
        );
        assert!(a.picker.as_ref().unwrap().title.ends_with("(loading…)"));
        a.picker.as_mut().unwrap().selected = 1;
        let highlighted = a.picker.as_ref().unwrap().items[1].id.clone();

        let live = |id: &str| RemoteModel {
            id: id.into(),
            name: id.into(),
        };
        a.models_fetched(
            ProviderName::OpenAI,
            Ok(vec![live("gpt-4o-mini"), live(&highlighted), live("o3")]),
        );
        let picker = a.picker.as_ref().unwrap();
        assert_eq!(picker.title, "Select model — OpenAI");
        let ids: Vec<&str> = picker.items.iter().map(|i| i.id.as_str()).collect();
        assert!(ids.contains(&"o3"), "{ids:?}");
        assert_eq!(
            picker.items[picker.selected].id, highlighted,
            "keeps the highlight"
        );
        assert_eq!(
            picker
                .items
                .iter()
                .find(|i| i.id == "gpt-4o-mini")
                .unwrap()
                .detail,
            "active"
        );

        a.picker = None;
        a.fetch_models = None;
        a.execute_command("/model");
        assert_eq!(a.fetch_models, None, "cached for the session");
        assert!(!a.picker.as_ref().unwrap().title.contains("loading"));

        a.open_setup_models(ProviderName::Glm);
        a.models_fetched(ProviderName::Glm, Err("HTTP 401: bad key".into()));
        assert_eq!(
            a.picker.as_ref().unwrap().title,
            "Select model — GLM",
            "falls back to the built-in list"
        );
        assert!(last_notice(&a).starts_with("✗ could not list GLM models: HTTP 401: bad key"));
    }

    #[test]
    fn key_entry_rejects_empty_masks_paste_and_cancels() {
        let mut a = app();
        a.start_key_entry(ProviderName::Glm);
        assert_eq!(a.on_key(key(KeyCode::Enter)), None);
        assert_eq!(
            a.key_entry.as_ref().unwrap().error.as_deref(),
            Some("the API key cannot be empty")
        );
        a.on_paste(" ab\n");
        type_text(&mut a, "cd");
        a.on_key(key(KeyCode::Backspace));
        assert_eq!(
            a.on_key(key(KeyCode::Enter)),
            Some(Action::SaveKey(ProviderName::Glm, "abc".into()))
        );
        assert!(a.key_entry.is_none());
        assert!(a.input.is_empty(), "typed key never reached the composer");

        a.start_key_entry(ProviderName::Glm);
        a.on_key(key(KeyCode::Esc));
        assert!(a.key_entry.is_none());
        assert!(
            matches!(a.view.entries.last(), Some(ViewEntry::Notice(n)) if n == "Provider setup cancelled.")
        );
    }

    #[test]
    fn setup_model_picker_activates_and_menus_route() {
        let mut a = app();
        a.open_setup_models(ProviderName::Glm);
        let first = ProviderName::Glm.definition().models[0].id;
        a.picker.as_mut().unwrap().selected = 0;
        assert_eq!(
            a.on_key(key(KeyCode::Enter)),
            Some(Action::Activate(ProviderName::Glm, first.into()))
        );

        a.open_setup_models(ProviderName::Glm);
        a.on_key(key(KeyCode::Esc));
        assert!(
            matches!(a.view.entries.last(), Some(ViewEntry::Notice(n)) if n.starts_with("Model selection cancelled"))
        );

        a.open_provider_menu(ProviderName::OpenAI);
        assert_eq!(
            a.on_key(key(KeyCode::Enter)),
            Some(Action::Activate(ProviderName::OpenAI, "gpt-4o-mini".into())),
            "use keeps the active model"
        );
        a.open_provider_menu(ProviderName::Glm);
        a.on_key(key(KeyCode::Down));
        assert_eq!(a.on_key(key(KeyCode::Enter)), None);
        assert!(a.key_entry.is_some(), "change key opens entry");
        a.key_entry = None;

        assert_eq!(a.execute_command("/provider remove glm"), Some(None));
        assert_eq!(
            a.on_key(key(KeyCode::Enter)),
            None,
            "default answer keeps it"
        );
        a.execute_command("/provider remove glm");
        a.on_key(key(KeyCode::Down));
        assert_eq!(
            a.on_key(key(KeyCode::Enter)),
            Some(Action::RemoveCredential(ProviderName::Glm))
        );
        a.execute_command("/provider remove");
        assert!(
            matches!(a.view.entries.last(), Some(ViewEntry::Notice(n)) if n.starts_with("usage"))
        );
    }

    #[test]
    fn session_picker_switches_deletes_and_handles_an_empty_list() {
        let mut a = app();
        assert_eq!(
            a.execute_command("/session"),
            Some(Some(Action::OpenSessions))
        );
        a.open_sessions(vec![]);
        assert!(a.picker.is_none());
        assert!(
            matches!(a.view.entries.last(), Some(ViewEntry::Notice(n)) if n == "no saved sessions yet")
        );

        let item = |id: &str| PickItem {
            id: id.into(),
            label: id.into(),
            detail: String::new(),
        };
        a.open_sessions(vec![item("s1"), item("s2")]);
        a.on_key(key(KeyCode::Down));
        assert_eq!(
            a.on_key(key(KeyCode::Char('d'))),
            Some(Action::DeleteSession("s2".into()))
        );
        a.open_sessions(vec![item("s1")]); // refreshed after the delete
        assert_eq!(a.picker.as_ref().unwrap().selected, 0, "selection clamped");
        assert_eq!(
            a.on_key(key(KeyCode::Enter)),
            Some(Action::SwitchSession("s1".into()))
        );
        assert!(a.picker.is_none());
    }

    #[test]
    fn submitting_text_records_the_user_turn() {
        let mut a = app();
        type_text(&mut a, "  fix the bug ");
        assert_eq!(
            a.on_key(key(KeyCode::Enter)),
            Some(Action::Submit("fix the bug".into()))
        );
        assert!(a.input.is_empty());
        assert_eq!(a.view.entries.len(), 1);
    }

    #[test]
    fn editing_keys_move_the_cursor_over_chars() {
        let mut a = app();
        type_text(&mut a, "héllo wörld");
        a.on_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert_eq!(a.input, "héllo ");
        a.on_key(key(KeyCode::Home));
        a.on_key(key(KeyCode::Delete));
        a.on_key(key(KeyCode::Right));
        type_text(&mut a, "X");
        assert_eq!(a.input, "éXllo ");
        a.on_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert_eq!(a.input, "llo ");
    }

    #[test]
    fn enter_on_a_bare_token_runs_the_highlighted_suggestion() {
        let mut a = app();
        type_text(&mut a, "/e");
        a.on_key(key(KeyCode::Down)); // effort -> exit
        assert_eq!(a.on_key(key(KeyCode::Enter)), Some(Action::Quit));

        let mut a = app();
        type_text(&mut a, "/zz");
        assert_eq!(a.on_key(key(KeyCode::Enter)), None);
        assert_eq!(
            last_notice(&a),
            "unknown command \"/zz\", try /help or /skills"
        );
    }

    #[test]
    fn tab_completes_the_suggestion() {
        let mut a = app();
        type_text(&mut a, "/mo");
        a.on_key(key(KeyCode::Tab));
        assert_eq!(a.input, "/model");
        assert_eq!(a.cursor, 6);
    }

    #[test]
    fn effort_command_sets_directly_or_opens_the_picker() {
        let mut a = app();
        type_text(&mut a, "/effort LOW");
        a.on_key(key(KeyCode::Enter));
        assert_eq!(a.effort, ReasoningEffort::Low);
        assert_eq!(last_notice(&a), "reasoning effort: low");

        type_text(&mut a, "/effort");
        a.on_key(key(KeyCode::Enter));
        let picker = a.picker.as_ref().unwrap();
        assert_eq!(picker.kind, PickerKind::Effort);
        assert_eq!(picker.selected, 0, "highlight starts on the active level");
        a.on_key(key(KeyCode::Up)); // wraps to max
        a.on_key(key(KeyCode::Enter));
        assert_eq!(a.effort, ReasoningEffort::Max);
        assert!(a.picker.is_none());
    }

    #[test]
    fn model_picker_lists_the_registry_and_keeps_an_unlisted_current_model() {
        let mut a = app();
        a.model = "custom-model".into();
        type_text(&mut a, "/model");
        a.on_key(key(KeyCode::Enter));
        let picker = a.picker.clone().unwrap();
        assert_eq!(picker.items[0].id, "custom-model");
        assert_eq!(
            picker.items.len(),
            1 + ProviderName::OpenAI.definition().models.len()
        );
        a.on_key(key(KeyCode::Down));
        assert_eq!(
            a.on_key(key(KeyCode::Enter)),
            Some(Action::UseModel("gpt-4o".into()))
        );
        type_text(&mut a, "/model x-1");
        assert_eq!(
            a.on_key(key(KeyCode::Enter)),
            Some(Action::UseModel("x-1".into()))
        );
    }

    #[test]
    fn esc_closes_a_picker_and_shift_tab_cycles_modes() {
        let mut a = app();
        type_text(&mut a, "/provider");
        a.on_key(key(KeyCode::Enter));
        assert!(a.picker.is_some());
        a.on_key(key(KeyCode::Esc));
        assert!(a.picker.is_none());
        a.on_key(key(KeyCode::BackTab));
        assert_eq!(a.mode, PermissionMode::Plan);
    }

    #[test]
    fn commands_with_unexpected_args_go_to_the_model() {
        let mut a = app();
        type_text(&mut a, "/help me please");
        assert_eq!(
            a.on_key(key(KeyCode::Enter)),
            Some(Action::Submit("/help me please".into()))
        );
    }

    #[test]
    fn help_shows_command_and_key_panels() {
        let mut a = app();
        type_text(&mut a, "/help");
        a.on_key(key(KeyCode::Enter));
        assert!(
            matches!(&a.view.entries[0], ViewEntry::Panel { title, .. } if title == "Commands")
        );
        assert!(matches!(&a.view.entries[1], ViewEntry::Panel { title, .. } if title == "Keys"));
    }

    fn pending(a: &mut App, rule_key: Option<&str>) -> oneshot::Receiver<PermissionResponse> {
        let (tx, rx) = oneshot::channel();
        a.pending.push_back(PendingPermission {
            request: PermissionRequest {
                tool_name: "run_bash".into(),
                summary: "run `npm test`".into(),
                rule_key: rule_key.map(Into::into),
            },
            selected: 0,
            reply: Some(tx),
        });
        rx
    }

    #[test]
    fn permission_prompt_answers_by_letter_and_by_arrows() {
        let mut a = app();
        let mut rx = pending(&mut a, Some("npm"));
        a.on_key(key(KeyCode::Char('a')));
        assert_eq!(rx.try_recv(), Ok(PermissionResponse::Always));
        assert_eq!(last_notice(&a), "always allowing run_bash npm this session");

        let mut rx = pending(&mut a, None);
        a.on_key(key(KeyCode::Char('a'))); // no rule key: 'a' does nothing
        assert!(rx.try_recv().is_err());
        a.on_key(key(KeyCode::Down));
        a.on_key(key(KeyCode::Enter)); // second of two options = No
        assert_eq!(rx.try_recv(), Ok(PermissionResponse::Deny));

        let mut rx = pending(&mut a, Some("npm"));
        a.on_key(key(KeyCode::Esc));
        assert_eq!(rx.try_recv(), Ok(PermissionResponse::Deny));
        assert!(a.pending.is_empty());
    }

    #[test]
    fn while_busy_esc_cancels_and_typing_is_ignored() {
        let mut a = app();
        a.busy_since = Some(Instant::now());
        type_text(&mut a, "x");
        assert!(a.input.is_empty());
        a.on_key(key(KeyCode::Char('v')));
        assert!(a.verbose);
        assert_eq!(a.on_key(key(KeyCode::Esc)), Some(Action::Cancel));
    }
}
