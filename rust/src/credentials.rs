//! Credentials and the active provider selection, each in its own file
//! under `~/.my-agent/` (the same files the TypeScript app uses).
//!
//! `credentials.json` is the only place an API key is persisted: never the
//! session, memory or context. It is written owner-only (0600 in a 0700
//! directory) by atomic replace, and a corrupt file fails closed rather
//! than being overwritten: it may hold real keys. `config.json` holds ids
//! only and is safe to show anywhere.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::config::ProviderName;

/// Where a resolved key came from, so the UI can say so without printing it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Source {
    Store,
    Environment,
}

#[derive(Debug, Clone)]
pub struct Credentials {
    file: PathBuf,
}

impl Default for Credentials {
    fn default() -> Self {
        Self::new(agent_dir().join("credentials.json"))
    }
}

fn agent_dir() -> PathBuf {
    std::env::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".my-agent")
}

fn invalid(message: String) -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, message)
}

impl Credentials {
    pub fn new(file: PathBuf) -> Self {
        Self { file }
    }

    fn read(&self) -> std::io::Result<BTreeMap<String, String>> {
        let raw = match std::fs::read_to_string(&self.file) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
            other => other?,
        };
        let data: Value = serde_json::from_str(&raw).map_err(|_| {
            invalid(format!(
                "credentials file is not valid JSON — refusing to overwrite it ({})",
                self.file.display()
            ))
        })?;
        match &data["credentials"] {
            Value::Null => Ok(BTreeMap::new()),
            Value::Object(map) => Ok(map
                .iter()
                .filter_map(|(k, v)| {
                    Some((k.clone(), v.as_str().filter(|s| !s.is_empty())?.to_string()))
                })
                .collect()),
            _ => Err(invalid("credentials file has an unexpected shape".into())),
        }
    }

    fn write(&self, credentials: &BTreeMap<String, String>) -> std::io::Result<()> {
        let dir = self.file.parent().unwrap_or(Path::new("."));
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(dir)?;
        let body = serde_json::to_string_pretty(&serde_json::json!({
            "version": 1,
            "credentials": credentials,
        }))
        .map_err(std::io::Error::other)?;
        let temp = self
            .file
            .with_extension(format!("json.{}.tmp", std::process::id()));
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temp)?;
        file.write_all(format!("{body}\n").as_bytes())?;
        drop(file);
        std::fs::rename(&temp, &self.file)
    }

    pub fn set(&self, provider: ProviderName, key: &str) -> std::io::Result<()> {
        let key = key.trim();
        if key.is_empty() {
            return Err(invalid("the API key cannot be empty".into()));
        }
        let mut credentials = self.read()?;
        credentials.insert(provider.as_str().into(), key.into());
        self.write(&credentials)
    }

    pub fn delete(&self, provider: ProviderName) -> std::io::Result<()> {
        let mut credentials = self.read()?;
        if credentials.remove(provider.as_str()).is_some() {
            self.write(&credentials)?;
        }
        Ok(())
    }

    /// The stored key wins; the provider's environment variable is a legacy
    /// bootstrap source. An unreadable store falls through to it.
    pub fn resolve(&self, provider: ProviderName) -> Option<(String, Source)> {
        if let Some(key) = self
            .read()
            .ok()
            .and_then(|mut c| c.remove(provider.as_str()))
        {
            return Some((key, Source::Store));
        }
        std::env::var(provider.api_key_env())
            .ok()
            .filter(|v| !v.is_empty())
            .map(|v| (v, Source::Environment))
    }
}

/// Which provider and model new runs start with.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Selection {
    pub provider: String,
    pub model: String,
}

#[derive(Debug, Clone)]
pub struct SelectionStore {
    file: PathBuf,
}

impl Default for SelectionStore {
    fn default() -> Self {
        Self::new(agent_dir().join("config.json"))
    }
}

impl SelectionStore {
    pub fn new(file: PathBuf) -> Self {
        Self { file }
    }

    /// Missing, corrupt, or naming an unknown provider: `None`. Any model id
    /// is kept (the provider's live list goes beyond the registry); an empty
    /// one falls back to the provider's default.
    pub fn load(&self) -> Option<(ProviderName, String)> {
        let raw = std::fs::read_to_string(&self.file).ok()?;
        let saved: Selection = serde_json::from_str(&raw).ok()?;
        let provider = ProviderName::parse(&saved.provider)?;
        let model = Some(saved.model.trim())
            .filter(|m| !m.is_empty())
            .unwrap_or(provider.default_model());
        Some((provider, model.to_string()))
    }

    /// Best effort: a read-only home must not break the running session.
    pub fn save(&self, provider: ProviderName, model: &str) {
        let body =
            serde_json::json!({ "version": 1, "provider": provider.as_str(), "model": model });
        let temp = self.file.with_extension("json.tmp");
        let _ = self
            .file
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|_| std::fs::write(&temp, format!("{body:#}\n")))
            .and_then(|_| std::fs::rename(&temp, &self.file));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn stores_keys_owner_only_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        let store = Credentials::new(dir.path().join("agent/credentials.json"));
        assert!(store.read().unwrap().is_empty(), "missing file is empty");
        assert!(store.set(ProviderName::Glm, "   ").is_err());

        store.set(ProviderName::Glm, " k-123 ").unwrap();
        store.set(ProviderName::Gemini, "g-456").unwrap();
        assert_eq!(
            store.resolve(ProviderName::Glm),
            Some(("k-123".into(), Source::Store))
        );
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir.path().join("agent/credentials.json")), 0o600);
        assert_eq!(mode(&dir.path().join("agent")), 0o700);

        store.delete(ProviderName::Glm).unwrap();
        store.delete(ProviderName::Glm).unwrap();
        assert_eq!(
            store.read().unwrap().keys().collect::<Vec<_>>(),
            vec!["gemini"]
        );
        let raw = std::fs::read_to_string(dir.path().join("agent/credentials.json")).unwrap();
        assert!(raw.contains(r#""version": 1"#), "{raw}");
    }

    #[test]
    fn a_corrupt_file_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("credentials.json");
        std::fs::write(&file, "{ truncated").unwrap();
        let store = Credentials::new(file.clone());
        let err = store.set(ProviderName::OpenAI, "k").unwrap_err();
        assert!(err.to_string().contains("refusing to overwrite"));
        assert_eq!(
            std::fs::read_to_string(&file).unwrap(),
            "{ truncated",
            "left untouched"
        );

        std::fs::write(
            &file,
            r#"{"version":1,"credentials":{"openai":"","glm":7,"gemini":"ok"}}"#,
        )
        .unwrap();
        assert_eq!(
            store.read().unwrap().len(),
            1,
            "empty and non-string values are ignored"
        );
    }

    #[test]
    fn selection_round_trips_and_rejects_unknown_ids() {
        let dir = tempfile::tempdir().unwrap();
        let store = SelectionStore::new(dir.path().join("x/config.json"));
        assert_eq!(store.load(), None);
        let listed = ProviderName::Gemini.definition().models[0].id;
        store.save(ProviderName::Gemini, listed);
        assert_eq!(
            store.load(),
            Some((ProviderName::Gemini, listed.to_string()))
        );
        std::fs::write(
            dir.path().join("x/config.json"),
            r#"{"provider":"openai","model":"gpt-5-unlisted"}"#,
        )
        .unwrap();
        assert_eq!(
            store.load(),
            Some((ProviderName::OpenAI, "gpt-5-unlisted".into())),
            "models from the live list survive a restart"
        );
        std::fs::write(
            dir.path().join("x/config.json"),
            r#"{"provider":"openai","model":" "}"#,
        )
        .unwrap();
        assert_eq!(
            store.load(),
            Some((ProviderName::OpenAI, "gpt-4o-mini".into()))
        );
        std::fs::write(
            dir.path().join("x/config.json"),
            r#"{"provider":"nope","model":"m"}"#,
        )
        .unwrap();
        assert_eq!(store.load(), None);
    }
}
