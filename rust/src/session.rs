//! Sessions: a transcript plus the compaction summary produced while writing
//! it, one JSONL file per session under `~/.my-agent/sessions/` (the same
//! format the TypeScript app writes). Memory is deliberately not part of a
//! session: it outlives it.
//!
//! The file is created on the first completed run, so starting the agent
//! and quitting leaves nothing behind.

use std::io::Write as _;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::agent::ChatMessage;
use crate::context::Summary;
use crate::memory::{iso_now, new_id};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionMeta {
    pub id: String,
    pub provider: String,
    pub model: String,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Session {
    pub meta: SessionMeta,
    /// Conversation only: system instructions are rebuilt, never stored.
    pub messages: Vec<ChatMessage>,
    /// The newest compaction, if any.
    pub summary: Option<Summary>,
}

#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Line {
    Meta { meta: SessionMeta },
    Message { message: ChatMessage },
    Summary { summary: Summary },
}

#[derive(Debug, Clone)]
pub struct SessionStore {
    dir: PathBuf,
}

impl Default for SessionStore {
    fn default() -> Self {
        let home = std::env::home_dir().unwrap_or_else(|| PathBuf::from("."));
        Self::new(home.join(".my-agent").join("sessions"))
    }
}

impl SessionStore {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    fn file(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.jsonl"))
    }

    /// `None` when the session does not exist or has no meta line.
    pub fn load(&self, id: &str) -> Option<Session> {
        parse(&std::fs::read_to_string(self.file(id)).ok()?)
    }

    /// Every readable session, newest first.
    pub fn list(&self) -> Vec<Session> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut sessions: Vec<Session> = entries
            .flatten()
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                self.load(name.strip_suffix(".jsonl")?)
            })
            .collect();
        sessions.sort_by(|a, b| b.meta.created_at.cmp(&a.meta.created_at));
        sessions
    }

    pub fn delete(&self, id: &str) -> std::io::Result<()> {
        match std::fs::remove_file(self.file(id)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

/// The session to write to at startup: `--session <id>` resumes that one
/// (an unknown id is an error), `--continue` the newest, otherwise a fresh
/// one. Returns the resumed session's contents too.
pub fn open(
    store: SessionStore,
    id: Option<&str>,
    continue_last: bool,
) -> Result<(SessionLog, Option<Session>), String> {
    let loaded = match id {
        Some(id) => Some(
            store
                .load(id)
                .ok_or_else(|| format!("Session not found: {id}"))?,
        ),
        None if continue_last => store.list().into_iter().next(),
        None => None,
    };
    Ok(match loaded {
        Some(session) => (SessionLog::resumed(store, &session.meta), Some(session)),
        None => (SessionLog::fresh(store), None),
    })
}

/// A corrupt line must not make a whole session unreadable.
fn parse(raw: &str) -> Option<Session> {
    let (mut meta, mut messages, mut summary) = (None, Vec::new(), None);
    for line in raw.lines() {
        match serde_json::from_str(line) {
            Ok(Line::Meta { meta: m }) => meta = Some(m),
            Ok(Line::Message { message }) => messages.push(message),
            Ok(Line::Summary { summary: s }) => summary = Some(s),
            Err(_) => {}
        }
    }
    Some(Session {
        meta: meta?,
        messages,
        summary,
    })
}

/// The session the agent is writing to.
#[derive(Debug)]
pub struct SessionLog {
    store: SessionStore,
    id: String,
    created_at: String,
    /// The file already exists (a resumed or already-written session).
    written: bool,
}

impl SessionLog {
    pub fn fresh(store: SessionStore) -> Self {
        let created_at = iso_now();
        let id = format!("{}-{}", &created_at[..10], new_id());
        Self {
            store,
            id,
            created_at,
            written: false,
        }
    }

    pub fn resumed(store: SessionStore, meta: &SessionMeta) -> Self {
        Self {
            store,
            id: meta.id.clone(),
            created_at: meta.created_at.clone(),
            written: true,
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn store(&self) -> &SessionStore {
        &self.store
    }

    /// Append a completed run's messages and, when compaction ran, the new
    /// summary (the newest one wins on load). The first write creates the
    /// file with a meta line naming the provider and model in use.
    pub fn record(
        &mut self,
        provider: &str,
        model: &str,
        messages: &[ChatMessage],
        summary: Option<&Summary>,
    ) -> std::io::Result<()> {
        let mut lines = Vec::new();
        if !self.written {
            let meta = SessionMeta {
                id: self.id.clone(),
                provider: provider.into(),
                model: model.into(),
                created_at: self.created_at.clone(),
            };
            lines.push(Line::Meta { meta });
        }
        lines.extend(
            messages
                .iter()
                .cloned()
                .map(|message| Line::Message { message }),
        );
        lines.extend(summary.cloned().map(|summary| Line::Summary { summary }));

        let mut out = String::new();
        for line in &lines {
            out += &serde_json::to_string(line).map_err(std::io::Error::other)?;
            out.push('\n');
        }
        std::fs::create_dir_all(&self.store.dir)?;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.store.file(&self.id))?;
        file.write_all(out.as_bytes())?;
        self.written = true;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::AssistantMessage;

    #[test]
    fn records_lazily_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().join("sessions"));
        assert!(store.list().is_empty(), "missing dir is not an error");

        let mut log = SessionLog::fresh(store.clone());
        assert!(
            log.id().len() == 19 && log.id().starts_with("20"),
            "{}",
            log.id()
        );
        assert!(
            store.load(log.id()).is_none(),
            "nothing written before the first run"
        );

        let turn = vec![
            ChatMessage::user("hi"),
            ChatMessage::Assistant(AssistantMessage {
                content: "hello".into(),
                tool_calls: vec![],
            }),
        ];
        log.record("openai", "m1", &turn, None).unwrap();
        let summary = Summary {
            task: "t".into(),
            covered_messages: 2,
            ..Default::default()
        };
        log.record("gemini", "m2", &turn[..1], Some(&summary))
            .unwrap();

        let loaded = store.load(log.id()).unwrap();
        assert_eq!(loaded.meta.provider, "openai", "meta is written once");
        assert_eq!(loaded.messages.len(), 3);
        assert_eq!(loaded.summary, Some(summary));
    }

    #[test]
    fn reads_typescript_logs_skips_corrupt_lines_and_sorts_newest_first() {
        let dir = tempfile::tempdir().unwrap();
        let store = SessionStore::new(dir.path().to_path_buf());
        let ts = [
            r#"{"type":"meta","meta":{"id":"a","provider":"openai","model":"gpt","createdAt":"2026-01-01T00:00:00.000Z"}}"#,
            r#"{"type":"message","message":{"role":"user","content":"read it"}}"#,
            "{oops",
            r#"{"type":"message","message":{"role":"assistant","content":"","toolCalls":[{"id":"c1","name":"read_file","arguments":"{}"}]}}"#,
            r#"{"type":"message","message":{"role":"tool","toolCallId":"c1","content":"ok"}}"#,
            r#"{"type":"summary","summary":{"version":1,"task":"x","decisions":[],"importantFacts":[],"completedActions":[],"pendingActions":[],"discoveredIssues":[],"relevantFiles":[],"coveredMessages":0,"createdAt":"z"}}"#,
        ];
        std::fs::write(dir.path().join("a.jsonl"), ts.join("\n")).unwrap();
        std::fs::write(
            dir.path().join("b.jsonl"),
            r#"{"type":"meta","meta":{"id":"b","provider":"glm","model":"g","createdAt":"2026-02-01T00:00:00.000Z"}}"#,
        )
        .unwrap();
        std::fs::write(dir.path().join("no-meta.jsonl"), "").unwrap();

        let a = store.load("a").unwrap();
        assert_eq!(a.messages.len(), 3);
        assert_eq!(a.summary.unwrap().task, "x");
        let ids: Vec<String> = store.list().into_iter().map(|s| s.meta.id).collect();
        assert_eq!(ids, vec!["b", "a"]);

        store.delete("b").unwrap();
        store.delete("b").unwrap();
        assert_eq!(store.list().len(), 1);
    }
}
