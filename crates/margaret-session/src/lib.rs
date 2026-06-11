//! Per-workspace session persistence.
//!
//! A *session* is one conversation — a `Vec<margaret_protocol::llm::Message>`
//! plus a little metadata — saved as JSON under
//! `~/.margaret/sessions/<workspace-key>/<id>.json`, where `<workspace-key>` is
//! the workspace's absolute path with separators flattened to `-` (so sessions
//! are scoped to, and listed per, the workspace they belong to).
//!
//! The agent owns the live conversation and drives save/load; this crate is the
//! synchronous storage layer (no runtime), unit-tested with a temp directory via
//! [`SessionStore::at`].

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use margaret_protocol::llm::Message;
use serde::{Deserialize, Serialize};

/// Subdirectory of `$HOME` holding all sessions: `~/.margaret/sessions`.
const SESSIONS_SUBDIR: &str = ".margaret/sessions";
/// Cap on a session title's length (the first user line, truncated).
const MAX_TITLE: usize = 80;

/// A persisted conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Session {
    /// Stable id (creation epoch-millis as a string) and file stem.
    pub id: String,
    /// Human label for listings — the first user line, truncated.
    pub title: String,
    /// Unix seconds when the session was created / last saved.
    pub created: u64,
    pub updated: u64,
    /// The full conversation (system seed + turns), as sent to the model.
    pub messages: Vec<Message>,
}

impl Session {
    /// A brand-new, empty session with a fresh id.
    pub fn new() -> Self {
        let now = now_secs();
        Session {
            id: new_id(),
            title: String::new(),
            created: now,
            updated: now,
            messages: Vec::new(),
        }
    }
}

impl Default for Session {
    fn default() -> Self {
        Self::new()
    }
}

/// A session's listing metadata (without loading its messages).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionMeta {
    pub id: String,
    pub title: String,
    pub updated: u64,
}

/// Reads and writes sessions for one workspace directory.
pub struct SessionStore {
    dir: PathBuf,
}

impl SessionStore {
    /// The store for `workspace` under `~/.margaret/sessions/<key>/`. `None` if
    /// the home directory can't be resolved.
    pub fn for_workspace(workspace: &Path) -> Option<Self> {
        let home = dirs::home_dir()?;
        let dir = home.join(SESSIONS_SUBDIR).join(encode_workspace(workspace));
        Some(Self { dir })
    }

    /// A store rooted at an explicit directory (used by tests).
    pub fn at(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// Write `session` to `<dir>/<id>.json`, creating the directory as needed.
    pub fn save(&self, session: &Session) -> std::io::Result<()> {
        std::fs::create_dir_all(&self.dir)?;
        let json = serde_json::to_string_pretty(session)?;
        std::fs::write(self.path(&session.id), json)
    }

    /// Load the session with `id`, or `None` if it's absent/unreadable.
    pub fn load(&self, id: &str) -> Option<Session> {
        let text = std::fs::read_to_string(self.path(id)).ok()?;
        serde_json::from_str(&text).ok()
    }

    /// Every session in this workspace's store, newest-updated first.
    pub fn list(&self) -> Vec<SessionMeta> {
        let Ok(entries) = std::fs::read_dir(&self.dir) else {
            return Vec::new();
        };
        let mut metas: Vec<SessionMeta> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|e| e == "json"))
            .filter_map(|p| {
                let text = std::fs::read_to_string(&p).ok()?;
                let s: Session = serde_json::from_str(&text).ok()?;
                Some(SessionMeta {
                    id: s.id,
                    title: s.title,
                    updated: s.updated,
                })
            })
            .collect();
        metas.sort_by_key(|m| std::cmp::Reverse(m.updated));
        metas
    }

    fn path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }
}

/// Flatten a workspace's absolute path into a single directory-name key, e.g.
/// `/Users/x/Dev/margaret` → `-Users-x-Dev-margaret`. Path separators, `:` and
/// whitespace become `-`, matching the convention used by other agent tools.
pub fn encode_workspace(path: &Path) -> String {
    let s = path.to_string_lossy();
    s.chars()
        .map(|c| {
            if matches!(c, '/' | '\\' | ':' | ' ') {
                '-'
            } else {
                c
            }
        })
        .collect()
}

/// A fresh session id, unique within a process: creation epoch-milliseconds plus
/// a monotonic per-process counter (`<millis>-<n>`). The counter disambiguates
/// ids minted in the same millisecond — e.g. rapid `/new` — so they never share
/// a filename and silently overwrite one another. (Across separate processes the
/// store is still last-write-wins; that's an accepted v1 trade-off.)
pub fn new_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{millis}-{n}")
}

/// Current unix time in seconds.
pub fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// A session title from the first non-empty user line, trimmed and truncated.
pub fn title_from(text: &str) -> String {
    let line = text
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    let mut title: String = line.chars().take(MAX_TITLE).collect();
    if line.chars().count() > MAX_TITLE {
        title.push('…');
    }
    title
}

#[cfg(test)]
mod tests {
    use super::*;
    use margaret_protocol::llm::Role;

    fn msg(role: Role, content: &str) -> Message {
        Message {
            role,
            content: content.to_string(),
            tool_calls: vec![],
            tool_call_id: None,
        }
    }

    fn tmp(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("margaret-session-test-{name}"))
    }

    #[test]
    fn save_then_load_round_trips() {
        let dir = tmp("round-trip");
        let _ = std::fs::remove_dir_all(&dir);
        let store = SessionStore::at(dir.clone());

        let mut s = Session::new();
        s.title = title_from("hello there");
        s.messages = vec![msg(Role::User, "hello there"), msg(Role::Assistant, "hi")];
        store.save(&s).unwrap();

        let back = store.load(&s.id).expect("loads");
        assert_eq!(back, s);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_is_newest_first_and_skips_non_sessions() {
        let dir = tmp("list");
        let _ = std::fs::remove_dir_all(&dir);
        let store = SessionStore::at(dir.clone());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("notes.txt"), "ignore me").unwrap();

        let older = Session {
            id: "1".into(),
            title: "older".into(),
            created: 100,
            updated: 100,
            messages: vec![],
        };
        let newer = Session {
            id: "2".into(),
            title: "newer".into(),
            created: 200,
            updated: 200,
            messages: vec![],
        };
        store.save(&older).unwrap();
        store.save(&newer).unwrap();

        let list = store.list();
        assert_eq!(list.len(), 2, "the .txt file is skipped");
        assert_eq!(list[0].id, "2", "newest updated first");
        assert_eq!(list[1].id, "1");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn encode_workspace_flattens_separators() {
        assert_eq!(
            encode_workspace(Path::new("/Users/x/Dev/margaret")),
            "-Users-x-Dev-margaret"
        );
    }

    #[test]
    fn new_id_is_unique_within_a_process() {
        // Minted back-to-back (same millisecond), the counter keeps them distinct.
        let ids: Vec<String> = (0..1000).map(|_| new_id()).collect();
        let unique: std::collections::HashSet<&String> = ids.iter().collect();
        assert_eq!(unique.len(), ids.len(), "no two ids collide");
    }

    #[test]
    fn title_is_trimmed_and_truncated() {
        assert_eq!(title_from("  do the thing\nmore"), "do the thing");
        let long = "x".repeat(100);
        let title = title_from(&long);
        assert_eq!(title.chars().count(), MAX_TITLE + 1); // 80 chars + ellipsis
        assert!(title.ends_with('…'));
    }
}
