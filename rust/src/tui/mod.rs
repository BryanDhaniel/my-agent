//! Full-screen terminal UI (ratatui + crossterm): a scrollable transcript
//! above a bottom panel holding the composer, pickers and permission prompts.

mod app;
mod commands;
mod render;
mod theme;
mod view;

use std::sync::Arc;

use crate::memory::MemoryManager;
use crate::security::{SecurityManager, SecurityPolicy};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use crossterm::event::{DisableBracketedPaste, EnableBracketedPaste, Event, EventStream};
use futures::StreamExt;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;

use crate::agent::ChatMessage;
use crate::agent::tools::default_registry;
use crate::config::{AgentConfig, CliFlags, ProviderName};
use crate::permissions::{Asker, ModeGate, PermissionMode, PermissionRequest, PermissionResponse};
use crate::providers::create_provider;
use crate::runtime::{AgentEvent, MAX_TURNS, RunOutcome, RunStatus, Runtime};
use app::{Action, App, PendingPermission};

enum UiMsg {
    Agent(AgentEvent),
    Permission(PermissionRequest, oneshot::Sender<PermissionResponse>),
    Finished(Vec<ChatMessage>, RunOutcome),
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
            Action::NewConversation => {
                self.history = crate::initial_history(&self.runtime.cwd);
                self.runtime.context.lock().unwrap().reset();
                self.app.view = Default::default();
                self.app.scroll = 0;
                self.app.view.notice("started a new conversation");
            }
            Action::UseProvider(provider) => {
                self.switch(provider, provider.default_model().to_string());
                self.app.view.notice(format!(
                    "✓ Active: {} / {}",
                    provider.definition().name,
                    self.app.model
                ));
            }
            Action::UseModel(model) => {
                self.switch(self.app.provider, model);
                self.app.view.notice(format!("✓ Model: {}", self.app.model));
            }
        }
    }

    /// Point later turns at another provider/model. The key comes from the
    /// environment, which `use_provider` already checked.
    fn switch(&mut self, provider: ProviderName, model: String) {
        let config = AgentConfig {
            provider,
            model: model.clone(),
            api_key: std::env::var(provider.api_key_env()).unwrap_or_default(),
            security_mode: self.runtime.security.mode(),
        };
        self.runtime.provider = Arc::from(create_provider(&config));
        self.app.provider = provider;
        self.app.model = model;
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
        }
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
    let mut ctl = Controller {
        app: App::new(
            cfg.provider,
            cfg.model.clone(),
            cwd.display().to_string(),
            mode,
        ),
        runtime: Runtime {
            provider: Arc::from(create_provider(&cfg)),
            registry: Arc::new(default_registry()),
            gate: gate.clone(),
            security: Arc::new(SecurityManager::new(SecurityPolicy::default_for(
                &cwd,
                cfg.security_mode,
            ))),
            context: Default::default(),
            memory: Arc::new(std::sync::Mutex::new(MemoryManager::load(&cwd))),
            cwd: cwd.clone(),
            max_turns: MAX_TURNS,
            reasoning_effort: None,
        },
        history: crate::initial_history(&cwd),
        gate,
        turn: None,
        tx,
        quit: false,
    };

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
