//! Full-screen terminal UI (ratatui + crossterm): a scrollable transcript
//! above a bottom panel holding the composer, pickers and permission prompts.

mod app;
mod commands;
mod render;
mod theme;
mod view;

use std::sync::Arc;

use crate::credentials::{Credentials, SelectionStore};
use crate::observability::Observability;
use crate::session::{self, Session, SessionLog, SessionStore};
use commands::SlashCommand;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use crossterm::event::{DisableBracketedPaste, EnableBracketedPaste, Event, EventStream};
use futures::StreamExt;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::agent::ChatMessage;
use crate::config::{AgentConfig, CliFlags, ProviderName};
use crate::permissions::{Asker, ModeGate, PermissionMode, PermissionRequest, PermissionResponse};
use crate::providers::catalog::RemoteModel;
use crate::providers::{catalog, create_provider};
use crate::runtime::{AgentEvent, RunOutcome, RunStatus, Runtime};
use app::{Action, App, PendingPermission, PickItem};

enum UiMsg {
    Agent(AgentEvent),
    Permission(PermissionRequest, oneshot::Sender<PermissionResponse>),
    Finished(Vec<ChatMessage>, RunOutcome),
    Models(ProviderName, Result<Vec<RemoteModel>, String>),
}

/// Hands permission requests to the UI loop and waits for the answer.
struct ChannelAsker(mpsc::UnboundedSender<UiMsg>);

#[async_trait]
impl Asker for ChannelAsker {
    async fn ask(&self, request: &PermissionRequest) -> Option<PermissionResponse> {
        let (tx, rx) = oneshot::channel();
        self.0.send(UiMsg::Permission(request.clone(), tx)).ok()?;
        rx.await.ok()
    }
}

/// A turn running on its own task, and the history length to roll back to.
struct Turn {
    task: JoinHandle<()>,
    rollback_to: usize,
}

struct Controller {
    app: App,
    runtime: Runtime,
    gate: Arc<ModeGate<ChannelAsker>>,
    history: Vec<ChatMessage>,
    turn: Option<Turn>,
    tx: mpsc::UnboundedSender<UiMsg>,
    quit: bool,
}

impl Controller {
    fn perform(&mut self, action: Action) {
        match action {
            Action::Quit => self.quit = true,
            Action::Submit(text) => self.start_turn(text),
            Action::Cancel => {
                if let Some(turn) = self.turn.take() {
                    turn.task.abort();
                    self.history.truncate(turn.rollback_to);
                }
                self.app.pending.clear();
                self.app.busy_since = None;
                self.app.view.live_text.clear();
                self.app.view.notice("interrupted — esc stopped this turn");
            }
            Action::NewConversation
            | Action::OpenSessions
            | Action::SwitchSession(_)
            | Action::DeleteSession(_)
                if self.turn.is_some() =>
            {
                self.app
                    .view
                    .notice("finish or cancel the current turn first");
            }
            Action::NewConversation => {
                self.new_session();
                let id = self.runtime.session.lock().unwrap().id().to_string();
                self.app.view.notice(format!("started new session {id}"));
            }
            Action::OpenSessions => self.open_sessions(),
            Action::ShowStats => {
                let rows = self
                    .runtime
                    .obs
                    .summary()
                    .into_iter()
                    .map(|(label, detail)| view::PanelRow { label, detail })
                    .collect();
                self.app.view.panel("Stats", rows);
            }
            Action::SwitchSession(id) => match self.store().load(&id) {
                Some(session) => {
                    self.app.picker = None;
                    self.resume(session, "switched to");
                }
                None => self
                    .app
                    .view
                    .notice(format!("session {id} no longer exists")),
            },
            Action::DeleteSession(id) => {
                if let Err(e) = self.store().delete(&id) {
                    self.app.view.error = Some(format!("could not delete session {id}: {e}"));
                    return;
                }
                if self.runtime.session.lock().unwrap().id() == id {
                    self.new_session();
                    let new = self.runtime.session.lock().unwrap().id().to_string();
                    self.app.view.notice(format!("deleted {id}, started {new}"));
                } else {
                    self.app.view.notice(format!("deleted session {id}"));
                }
                self.open_sessions();
            }
            Action::Activate(provider, model) => {
                self.switch(provider, model);
                self.app.view.notice(format!(
                    "✓ Active: {} / {}",
                    provider.definition().name,
                    self.app.model
                ));
            }
            Action::SaveKey(provider, key) => match Credentials::default().set(provider, &key) {
                Ok(()) => {
                    // A new key may see different models than a cached list.
                    self.app.models.remove(&provider);
                    self.app.open_setup_models(provider);
                }
                Err(e) => self.app.view.notice(format!("✗ {e}")),
            },
            Action::RemoveCredential(provider) => self.remove_credential(provider),
            Action::UseModel(model) => {
                self.switch(self.app.provider, model);
                self.app.view.notice(format!("✓ Model: {}", self.app.model));
            }
        }
    }

    /// Point later turns at another provider/model and remember the choice.
    fn switch(&mut self, provider: ProviderName, model: String) {
        SelectionStore::default().save(provider, &model);
        let config = AgentConfig {
            provider,
            model: model.clone(),
            api_key: Credentials::default()
                .resolve(provider)
                .map(|(key, _)| key)
                .unwrap_or_default(),
            security_mode: self.runtime.security.mode(),
        };
        self.runtime.provider = Arc::from(create_provider(&config));
        self.app.provider = provider;
        self.app.model = model;
    }

    /// Delete the stored key; if that leaves the active provider without
    /// one, move to another configured provider rather than keep running on
    /// a credential that no longer exists.
    fn remove_credential(&mut self, provider: ProviderName) {
        if let Err(e) = Credentials::default().delete(provider) {
            self.app.view.notice(format!("✗ {e}"));
            return;
        }
        if provider.configured() {
            self.app.view.notice(format!(
                "credential removed — {} still provides a key",
                provider.api_key_env()
            ));
            return;
        }
        self.app.view.notice("credential removed");
        if provider != self.app.provider {
            return;
        }
        match ProviderName::ALL.into_iter().find(|p| p.configured()) {
            Some(fallback) => {
                self.perform(Action::Activate(fallback, fallback.default_model().into()))
            }
            None => self
                .app
                .view
                .notice("no provider is configured — run /provider to add an API key"),
        }
    }

    fn store(&self) -> SessionStore {
        self.runtime.session.lock().unwrap().store().clone()
    }

    /// A clean conversation in a new (not yet written) session.
    fn new_session(&mut self) {
        let store = self.store();
        *self.runtime.session.lock().unwrap() = SessionLog::fresh(store);
        self.runtime.context.lock().unwrap().restore(None);
        self.history = crate::initial_history(&self.runtime.cwd, &self.runtime.skills);
        self.app.view = Default::default();
        self.app.scroll = 0;
    }

    /// Continue `session`: its transcript, its summary, its log file.
    fn resume(&mut self, session: Session, verb: &str) {
        let store = self.store();
        *self.runtime.session.lock().unwrap() = SessionLog::resumed(store, &session.meta);
        self.runtime
            .context
            .lock()
            .unwrap()
            .restore(session.summary);
        self.history = crate::initial_history(&self.runtime.cwd, &self.runtime.skills);
        self.history.extend(session.messages.iter().cloned());
        self.app.view = Default::default();
        self.app.scroll = 0;
        self.app.view.replay(&session.messages);
        self.app.view.notice(format!(
            "{verb} session {}, {} messages",
            session.meta.id,
            session.messages.len()
        ));
    }

    fn open_sessions(&mut self) {
        let current = self.runtime.session.lock().unwrap().id().to_string();
        let items = self
            .store()
            .list()
            .into_iter()
            .map(|s| PickItem {
                label: if s.meta.id == current {
                    format!("{} (current)", s.meta.id)
                } else {
                    s.meta.id.clone()
                },
                detail: format!(
                    "{}/{} · {} msgs · {}",
                    s.meta.provider,
                    s.meta.model,
                    s.messages.len(),
                    s.meta
                        .created_at
                        .get(..16)
                        .unwrap_or(&s.meta.created_at)
                        .replace('T', " ")
                ),
                id: s.meta.id,
            })
            .collect();
        self.app.open_sessions(items);
    }

    fn start_turn(&mut self, text: String) {
        let rollback_to = self.history.len();
        self.history.push(ChatMessage::user(text));
        let mut runtime = self.runtime.clone();
        runtime.reasoning_effort = Some(self.app.effort);
        let mut history = self.history.clone();
        let tx = self.tx.clone();
        let task = tokio::spawn(async move {
            let events = tx.clone();
            let mut on_event = move |e| {
                let _ = events.send(UiMsg::Agent(e));
            };
            let outcome = runtime.run(&mut history, &mut on_event).await;
            let _ = tx.send(UiMsg::Finished(history, outcome));
        });
        self.turn = Some(Turn { task, rollback_to });
        self.app.busy_since = Some(Instant::now());
    }

    fn on_message(&mut self, msg: UiMsg) {
        match msg {
            UiMsg::Agent(event) => self.app.view.reduce(&event),
            UiMsg::Permission(request, reply) => self.app.pending.push_back(PendingPermission {
                request,
                selected: 0,
                reply: Some(reply),
            }),
            UiMsg::Finished(history, outcome) => {
                let Some(turn) = self.turn.take() else { return }; // cancelled meanwhile
                self.history = history;
                // A failed turn may end on unanswered tool calls; drop it so the
                // next request is valid for every provider.
                if outcome.status == RunStatus::Failed {
                    self.history.truncate(turn.rollback_to);
                }
                self.app.busy_since = None;
                self.app.view.live_text.clear();
            }
            UiMsg::Models(provider, result) => self.app.models_fetched(provider, result),
        }
    }

    /// Fetch a live model list the app asked for, off the UI loop.
    fn fetch_models(&mut self) {
        let Some(provider) = self.app.fetch_models.take() else {
            return;
        };
        let Some((key, _)) = Credentials::default().resolve(provider) else {
            return; // not configured: the built-in list is all there is
        };
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let result = catalog::list_models(provider, &key)
                .await
                .map_err(|e| format!("{e:#}"));
            let _ = tx.send(UiMsg::Models(provider, result));
        });
    }
}

pub async fn run(flags: CliFlags, cfg: AgentConfig) -> anyhow::Result<()> {
    let cwd = std::env::current_dir()?;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let mode = if flags.yolo {
        PermissionMode::Auto
    } else {
        PermissionMode::Manual
    };
    let gate = Arc::new(ModeGate::new(mode, ChannelAsker(tx.clone())));
    let (log, resumed) = session::open(
        SessionStore::default(),
        flags.session_id.as_deref(),
        flags.continue_last,
    )
    .map_err(anyhow::Error::msg)?;
    let mut ctl = Controller {
        app: App::new(
            cfg.provider,
            cfg.model.clone(),
            cwd.display().to_string(),
            mode,
        ),
        runtime: Runtime::new(&cfg, gate.clone(), cwd.clone(), log, None),
        history: Vec::new(),
        gate,
        turn: None,
        tx,
        quit: false,
    };
    ctl.runtime.obs = Arc::new(Observability::to_log_dir(flags.debug));
    for line in ctl.runtime.attach_mcp().await {
        ctl.app.view.notice(line);
    }
    ctl.history = crate::initial_history(&cwd, &ctl.runtime.skills);
    ctl.app.skills = SlashCommand::from_skills(ctl.runtime.skills.list());
    for warning in &ctl.runtime.skills.warnings {
        ctl.app.view.notice(format!("✗ {warning}"));
    }
    if let Some(session) = resumed {
        ctl.resume(session, "resumed");
    }
    if cfg.api_key.is_empty() {
        ctl.app.view.notice(format!(
            "{} is not configured — run /provider to add an API key",
            cfg.provider.definition().name
        ));
    }

    let mut terminal = ratatui::init();
    crossterm::execute!(std::io::stdout(), EnableBracketedPaste)?;
    let result = event_loop(&mut terminal, &mut ctl, &mut rx).await;
    let _ = crossterm::execute!(std::io::stdout(), DisableBracketedPaste);
    ratatui::restore();
    if let Some(turn) = ctl.turn.take() {
        turn.task.abort();
    }
    result
}

async fn event_loop(
    terminal: &mut ratatui::DefaultTerminal,
    ctl: &mut Controller,
    rx: &mut mpsc::UnboundedReceiver<UiMsg>,
) -> anyhow::Result<()> {
    let mut events = EventStream::new();
    // Drives the thinking animation; only matters while a turn runs.
    let mut tick = tokio::time::interval(Duration::from_millis(110));
    while !ctl.quit {
        ctl.app.allowed_rules = ctl.gate.allowed_rules();
        terminal.draw(|frame| render::draw(frame, &mut ctl.app))?;
        tokio::select! {
            event = events.next() => match event {
                Some(Ok(Event::Key(key))) => {
                    if let Some(action) = ctl.app.on_key(key) {
                        ctl.perform(action);
                    }
                    ctl.fetch_models();
                    ctl.gate.set_mode(ctl.app.mode);
                }
                Some(Ok(Event::Paste(text))) => ctl.app.on_paste(&text),
                Some(Ok(_)) => {} // resize etc.: the next draw adapts
                Some(Err(e)) => return Err(e.into()),
                None => ctl.quit = true,
            },
            Some(msg) = rx.recv() => ctl.on_message(msg),
            _ = tick.tick(), if ctl.app.busy() => {}
        }
    }
    Ok(())
}
