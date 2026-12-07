//! Memory: durable knowledge about the project, kept apart from the
//! conversation. It outlives the session that produced it.
//!
//! Persistence is an append-only JSONL log at `.memory/memories.jsonl`
//! (the same format the TypeScript app writes): `memory` records are
//! last-write-wins by id, `tombstone` records delete an id. Appends never
//! leave a half-written memory behind.

mod extract;

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::security::secrets::detect_secrets;
pub use extract::extract_candidates;

pub const MEMORY_DIR_NAME: &str = ".memory";
pub const MEMORY_FILE_NAME: &str = "memories.jsonl";
/// Memory is knowledge, not documents.
const MAX_MEMORY_CHARS: usize = 600;
/// Below this a "memory" is noise.
const MIN_MEMORY_CHARS: usize = 12;
const DEFAULT_IMPORTANCE: u8 = 3;
/// A whole-word hit scores 3 and a prefix hit 1: one real match or two
/// partial ones clear the bar, a lone partial does not.
const MIN_SCORE: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Category {
    Project,
    Preference,
    Decision,
    Fact,
    Debugging,
    Architecture,
}

impl Category {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Project => "project",
            Self::Preference => "preference",
            Self::Decision => "decision",
            Self::Fact => "fact",
            Self::Debugging => "debugging",
            Self::Architecture => "architecture",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Memory {
    pub id: String,
    pub content: String,
    pub category: Category,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub updated_at: String,
    /// A session id, "user", or a tool name.
    #[serde(default = "unknown_source")]
    pub source: String,
    /// 1 = nice to know, 5 = load-bearing. Breaks ranking ties.
    #[serde(
        default = "default_importance",
        deserialize_with = "lenient_importance"
    )]
    pub importance: u8,
    /// Kept so records written by other builds survive a rewrite.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Map<String, Value>>,
}

fn unknown_source() -> String {
    "unknown".into()
}

fn default_importance() -> u8 {
    DEFAULT_IMPORTANCE
}

fn lenient_importance<'de, D: Deserializer<'de>>(d: D) -> Result<u8, D::Error> {
    let value = Value::deserialize(d)?;
    Ok(value
        .as_u64()
        .filter(|n| (1..=5).contains(n))
        .map_or(DEFAULT_IMPORTANCE, |n| n as u8))
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Record {
    Memory { memory: Memory },
    Tombstone { id: String },
}

/// A memory worth storing, before it gets an id and timestamps.
#[derive(Debug, Clone, PartialEq)]
pub struct NewMemory {
    pub content: String,
    pub category: Category,
    pub importance: u8,
}

#[derive(Debug, PartialEq)]
pub enum StoreResult {
    Created,
    Updated,
    Rejected(String),
}

/// Live memories plus the log they came from. Callers talk memory, never
/// persistence.
#[derive(Debug)]
pub struct MemoryManager {
    file: PathBuf,
    /// Oldest first.
    memories: Vec<Memory>,
}

impl MemoryManager {
    /// Read the log under `cwd`. A missing or corrupt log is not an error:
    /// unreadable lines are skipped so one bad line cannot lose the store.
    pub fn load(cwd: &Path) -> Self {
        let file = cwd.join(MEMORY_DIR_NAME).join(MEMORY_FILE_NAME);
        let raw = std::fs::read_to_string(&file).unwrap_or_default();
        Self {
            file,
            memories: replay(&raw),
        }
    }

    /// Persist a memory. A repeat of an existing one (modulo case,
    /// whitespace and punctuation) updates it instead of duplicating it.
    /// Secrets and too-short or too-long content are rejected, not stored.
    pub fn store(&mut self, input: NewMemory, source: &str) -> std::io::Result<StoreResult> {
        let content = input.content.trim();
        let length = content.chars().count();
        if length < MIN_MEMORY_CHARS {
            return Ok(StoreResult::Rejected(
                "content too short to be durable knowledge".into(),
            ));
        }
        if length > MAX_MEMORY_CHARS {
            return Ok(StoreResult::Rejected(format!(
                "content exceeds {MAX_MEMORY_CHARS} characters"
            )));
        }
        let secrets = detect_secrets(content);
        if !secrets.is_empty() {
            return Ok(StoreResult::Rejected(format!(
                "refusing to persist content that looks like a secret ({})",
                secrets.join(", ")
            )));
        }

        let now = iso_now();
        let key = content_key(content);
        let (memory, result) = match self
            .memories
            .iter()
            .position(|m| content_key(&m.content) == key)
        {
            Some(index) => {
                let existing = &self.memories[index];
                let memory = Memory {
                    content: content.to_string(),
                    category: input.category,
                    importance: existing.importance.max(input.importance),
                    updated_at: now,
                    source: source.to_string(),
                    ..existing.clone()
                };
                (memory, StoreResult::Updated)
            }
            None => (
                Memory {
                    id: new_id(),
                    content: content.to_string(),
                    category: input.category,
                    created_at: now.clone(),
                    updated_at: now,
                    source: source.to_string(),
                    importance: input.importance,
                    supersedes: None,
                    metadata: None,
                },
                StoreResult::Created,
            ),
        };
        self.append(&Record::Memory {
            memory: memory.clone(),
        })?;
        match self.memories.iter_mut().find(|m| m.id == memory.id) {
            Some(slot) => *slot = memory,
            None => self.memories.push(memory),
        }
        Ok(result)
    }

    /// Ranked memories for `text`, best first: score, then importance, then
    /// id. With no usable query text, everything ranks by importance.
    pub fn retrieve(&self, text: &str, top_k: usize) -> Vec<&Memory> {
        let terms = tokenize(text);
        let mut scored: Vec<(u32, &Memory)> = self
            .memories
            .iter()
            .map(|m| (score(m, &terms), m))
            .filter(|(s, _)| terms.is_empty() || *s >= MIN_SCORE)
            .collect();
        scored.sort_by(|(sa, a), (sb, b)| {
            sb.cmp(sa)
                .then(b.importance.cmp(&a.importance))
                .then(a.id.cmp(&b.id))
        });
        scored.into_iter().take(top_k).map(|(_, m)| m).collect()
    }

    fn append(&self, record: &Record) -> std::io::Result<()> {
        if let Some(dir) = self.file.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let line = serde_json::to_string(record).map_err(std::io::Error::other)?;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.file)?;
        file.write_all(format!("{line}\n").as_bytes())
    }
}

/// Fold log records into the live set, oldest first. Tombstones delete an id
/// wherever they appear in the log.
fn replay(raw: &str) -> Vec<Memory> {
    let records: Vec<Record> = raw
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let deleted: Vec<&str> = records
        .iter()
        .filter_map(|r| match r {
            Record::Tombstone { id } => Some(id.as_str()),
            Record::Memory { .. } => None,
        })
        .collect();
    let mut out: Vec<Memory> = Vec::new();
    for record in records.iter() {
        let Record::Memory { memory } = record else {
            continue;
        };
        if deleted.contains(&memory.id.as_str()) {
            continue;
        }
        match out.iter_mut().find(|m| m.id == memory.id) {
            Some(slot) => *slot = memory.clone(),
            None => out.push(memory.clone()),
        }
    }
    out
}

static NON_WORD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[^\p{L}\p{N}]+").unwrap());

/// Normalized form for dedupe: case, whitespace and punctuation folded.
pub fn content_key(content: &str) -> String {
    NON_WORD
        .replace_all(&content.to_lowercase(), " ")
        .trim()
        .to_string()
}

const STOPWORDS: &[&str] = &[
    "a", "an", "and", "are", "as", "at", "be", "but", "by", "can", "do", "does", "for", "from",
    "how", "i", "if", "in", "into", "is", "it", "its", "me", "my", "not", "of", "on", "or", "our",
    "please", "should", "so", "that", "the", "their", "them", "then", "there", "these", "they",
    "this", "to", "use", "want", "was", "we", "what", "when", "where", "which", "why", "will",
    "with", "you", "your",
];

/// Query text → matchable terms: no stopwords, digits-only or duplicates.
fn tokenize(text: &str) -> Vec<String> {
    let lower = text.to_lowercase();
    let mut out: Vec<String> = Vec::new();
    for word in NON_WORD.split(&lower) {
        let len = word.chars().count();
        if !(2..=40).contains(&len)
            || STOPWORDS.contains(&word)
            || word.chars().all(|c| c.is_ascii_digit())
            || out.iter().any(|o| o == word)
        {
            continue;
        }
        out.push(word.to_string());
    }
    out
}

/// Whole-word hits dominate, prefix hits count for less, and naming the
/// category adds a little; importance only breaks ties.
fn score(memory: &Memory, terms: &[String]) -> u32 {
    if terms.is_empty() {
        return memory.importance.into();
    }
    let lower = memory.content.to_lowercase();
    let words: Vec<&str> = NON_WORD.split(&lower).collect();
    terms
        .iter()
        .map(|term| {
            let hit = if words.contains(&term.as_str()) {
                3
            } else if words.iter().any(|w| w.starts_with(term.as_str())) {
                1
            } else {
                0
            };
            hit + if term == memory.category.as_str() {
                2
            } else {
                0
            }
        })
        .sum()
}

/// 8 hex chars; random per process, unique within it.
pub(crate) fn new_id() -> String {
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
    hasher.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
    format!("{:08x}", hasher.finish() as u32)
}

/// Current UTC time as `YYYY-MM-DDTHH:MM:SS.mmmZ`.
pub(crate) fn iso_now() -> String {
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    iso_from_millis(since.as_millis() as i64)
}

fn iso_from_millis(ms: i64) -> String {
    let (days, rem) = (ms.div_euclid(86_400_000), ms.rem_euclid(86_400_000));
    // Civil-from-days (Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    let (h, m, s, milli) = (
        rem / 3_600_000,
        rem / 60_000 % 60,
        rem / 1_000 % 60,
        rem % 1_000,
    );
    format!("{year:04}-{month:02}-{day:02}T{h:02}:{m:02}:{s:02}.{milli:03}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn new(content: &str, category: Category, importance: u8) -> NewMemory {
        NewMemory {
            content: content.into(),
            category,
            importance,
        }
    }

    #[test]
    fn stores_dedupes_rejects_and_survives_a_reload() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = MemoryManager::load(dir.path());
        assert!(m.retrieve("", 8).is_empty(), "never written");

        let store = |m: &mut MemoryManager, n| m.store(n, "session:s1").unwrap();
        assert_eq!(
            store(&mut m, new("We use pnpm, not npm.", Category::Project, 3)),
            StoreResult::Created
        );
        assert_eq!(
            store(&mut m, new("we use PNPM not npm", Category::Project, 5)),
            StoreResult::Updated
        );
        assert!(matches!(
            store(&mut m, new("too short", Category::Fact, 3)),
            StoreResult::Rejected(_)
        ));
        assert!(matches!(
            store(&mut m, new(&"x".repeat(601), Category::Fact, 3)),
            StoreResult::Rejected(_)
        ));
        let StoreResult::Rejected(reason) = store(
            &mut m,
            new("the key is sk-abcdefghijklmnopqrstuvwx", Category::Fact, 3),
        ) else {
            panic!()
        };
        assert!(reason.contains("openai-key"));

        let reloaded = MemoryManager::load(dir.path());
        let all = reloaded.retrieve("", 8);
        assert_eq!(all.len(), 1);
        assert_eq!(all[0].content, "we use PNPM not npm");
        assert_eq!(all[0].importance, 5);
        assert_eq!(all[0].source, "session:s1");
    }

    #[test]
    fn replays_logs_written_by_the_typescript_app() {
        let raw = [
            r#"{"type":"tombstone","id":"gone","at":"x"}"#,
            r#"{"type":"memory","memory":{"id":"a","content":"first version","category":"fact","importance":9}}"#,
            r#"not json"#,
            r#"{"type":"memory","memory":{"id":"b","content":"bad","category":"nope"}}"#,
            r#"{"type":"memory","memory":{"id":"gone","content":"deleted","category":"fact"}}"#,
            r#"{"type":"memory","memory":{"id":"a","content":"second version","category":"fact","metadata":{"k":1}}}"#,
        ]
        .join("\n");
        let live = replay(&raw);
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].content, "second version");
        assert_eq!(live[0].importance, 3, "invalid importance falls back");
        assert_eq!(live[0].source, "unknown");
        let line = serde_json::to_string(&Record::Memory {
            memory: live[0].clone(),
        })
        .unwrap();
        assert!(
            line.starts_with(r#"{"type":"memory","memory":{"id":"a""#),
            "{line}"
        );
        assert!(line.contains(r#""createdAt":"#) && line.contains(r#""metadata":{"k":1}"#));
    }

    #[test]
    fn ranks_by_relevance_then_importance_then_id() {
        let mem = |id: &str, content: &str, importance| Memory {
            id: id.into(),
            content: content.into(),
            category: Category::Project,
            created_at: String::new(),
            updated_at: String::new(),
            source: "t".into(),
            importance,
            supersedes: None,
            metadata: None,
        };
        let m = MemoryManager {
            file: PathBuf::new(),
            memories: vec![
                mem("c", "Tests run with vitest in watch mode", 2),
                mem("b", "Deploys go through the staging pipeline", 4),
                mem("a", "Deploys need a changelog entry", 4),
                mem("d", "Testing helpers live in testutils", 5),
            ],
        };
        let ids = |q: &str, k| {
            m.retrieve(q, k)
                .iter()
                .map(|x| x.id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(ids("how do deploys work?", 8), vec!["a", "b"]);
        assert_eq!(ids("vitest", 8), vec!["c"]);
        assert_eq!(
            ids("test", 8),
            Vec::<String>::new(),
            "a lone prefix hit is not enough"
        );
        assert_eq!(
            ids("project test", 8),
            vec!["d", "c", "a", "b"],
            "category match alone clears the bar"
        );
        assert_eq!(ids("", 2), vec!["d", "a"], "no query: importance, then id");
        assert!(ids("kubernetes", 8).is_empty());
    }

    #[test]
    fn tokenize_and_content_key_fold_noise() {
        assert_eq!(tokenize("How do we use the API? api 2024 x"), vec!["api"]);
        assert_eq!(
            content_key("  We use PNPM, not npm! "),
            "we use pnpm not npm"
        );
    }

    #[test]
    fn formats_timestamps_and_ids() {
        assert_eq!(iso_from_millis(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            iso_from_millis(1_709_251_199_123),
            "2024-02-29T23:59:59.123Z"
        );
        let (a, b) = (new_id(), new_id());
        assert_eq!(a.len(), 8);
        assert_ne!(a, b);
    }
}
