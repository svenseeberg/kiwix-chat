use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::app::DisplayMessage;
use crate::llm::ChatMessage;

/// A saved chat: the rendered transcript plus the LLM conversation needed to
/// continue it. The system prompt is not stored; it is rebuilt on load.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Chat {
    pub id: String,
    pub title: String,
    /// Unix timestamps (seconds).
    pub created: u64,
    pub updated: u64,
    #[serde(default)]
    pub model: String,
    #[serde(default)]
    pub lang: String,
    /// Number of user messages, so the chat list can show it without parsing the
    /// transcript.
    #[serde(default)]
    pub turns: usize,
    #[serde(default)]
    pub messages: Vec<DisplayMessage>,
    #[serde(default)]
    pub conversation: Vec<ChatMessage>,
}

/// The fields of a saved chat needed for the chat list.
#[derive(Debug, Clone, Deserialize)]
pub struct ChatSummary {
    pub id: String,
    pub title: String,
    pub updated: u64,
    #[serde(default)]
    pub turns: usize,
}

/// One JSON file per chat in a directory.
#[derive(Debug, Clone)]
pub struct Store {
    dir: PathBuf,
}

impl Store {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// `$XDG_DATA_HOME/kiwix-chat/chats` (or the platform equivalent).
    pub fn default_dir() -> Option<PathBuf> {
        dirs::data_dir().map(|d| d.join("kiwix-chat").join("chats"))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    fn path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    /// Write the chat atomically (temp file + rename), so a crash mid-write never
    /// leaves a truncated file behind.
    pub fn save(&self, chat: &Chat) -> Result<()> {
        fs::create_dir_all(&self.dir)
            .with_context(|| format!("creating {}", self.dir.display()))?;
        let tmp = self.dir.join(format!(".{}.json.tmp", chat.id));
        let data = serde_json::to_vec(chat)?;
        {
            let mut f =
                fs::File::create(&tmp).with_context(|| format!("writing {}", tmp.display()))?;
            f.write_all(&data)?;
            f.sync_all()?;
        }
        let dest = self.path(&chat.id);
        fs::rename(&tmp, &dest).with_context(|| format!("writing {}", dest.display()))?;
        Ok(())
    }

    pub fn load(&self, id: &str) -> Result<Chat> {
        let path = self.path(id);
        let data = fs::read(&path).with_context(|| format!("reading {}", path.display()))?;
        serde_json::from_slice(&data).with_context(|| format!("parsing {}", path.display()))
    }

    pub fn delete(&self, id: &str) -> Result<()> {
        match fs::remove_file(self.path(id)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
            _ => Ok(()),
        }
    }

    /// All saved chats, most recently updated first. Unreadable files are skipped.
    pub fn list(&self) -> Result<Vec<ChatSummary>> {
        if !self.dir.exists() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for entry in fs::read_dir(&self.dir)? {
            let path = entry?.path();
            let is_chat = path.extension().is_some_and(|e| e == "json")
                && !path
                    .file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with('.'));
            if !is_chat {
                continue;
            }
            match fs::read(&path)
                .map_err(anyhow::Error::from)
                .and_then(|d| Ok(serde_json::from_slice::<ChatSummary>(&d)?))
            {
                Ok(s) => out.push(s),
                Err(e) => tracing::warn!("skipping {}: {e}", path.display()),
            }
        }
        out.sort_by(|a, b| b.updated.cmp(&a.updated));
        Ok(out)
    }
}

/// Current Unix time in seconds.
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// A new, time-ordered chat id (milliseconds since the epoch).
pub fn new_id() -> String {
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    ms.to_string()
}

/// Human-friendly age of `ts` relative to `now`: "just now", "5m ago", "3h ago",
/// "2d ago", or a `YYYY-MM-DD` date (UTC) for anything older than a week.
pub fn relative_time(ts: u64, now: u64) -> String {
    let d = now.saturating_sub(ts);
    match d {
        0..60 => "just now".to_string(),
        60..3600 => format!("{}m ago", d / 60),
        3600..86_400 => format!("{}h ago", d / 3600),
        86_400..604_800 => format!("{}d ago", d / 86_400),
        _ => {
            let (y, m, day) = civil_from_days((ts / 86_400) as i64);
            format!("{y:04}-{m:02}-{day:02}")
        }
    }
}

/// Convert days since 1970-01-01 to a (year, month, day) civil date.
/// Howard Hinnant's `civil_from_days` algorithm.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::app::DisplayKind;

    fn temp_store() -> Store {
        let dir = std::env::temp_dir().join(format!("kiwix-chat-test-{}", new_id()));
        Store::new(dir)
    }

    fn chat(id: &str, title: &str, updated: u64) -> Chat {
        Chat {
            id: id.to_string(),
            title: title.to_string(),
            created: updated,
            updated,
            model: "m".to_string(),
            lang: "eng".to_string(),
            turns: 1,
            messages: vec![DisplayMessage::new(DisplayKind::User, "hi\nthere")],
            conversation: vec![ChatMessage::user("hi\nthere")],
        }
    }

    #[test]
    fn save_load_list_delete_roundtrip() {
        let store = temp_store();
        assert!(store.list().unwrap().is_empty());
        store.save(&chat("1", "older", 100)).unwrap();
        store.save(&chat("2", "newer", 200)).unwrap();

        let list = store.list().unwrap();
        assert_eq!(
            list.iter().map(|s| s.title.as_str()).collect::<Vec<_>>(),
            vec!["newer", "older"]
        );

        let loaded = store.load("1").unwrap();
        assert_eq!(loaded.messages[0].text, "hi\nthere");
        assert_eq!(loaded.messages[0].kind, DisplayKind::User);
        assert_eq!(loaded.conversation[0].content.as_deref(), Some("hi\nthere"));

        store.delete("1").unwrap();
        store.delete("1").unwrap(); // deleting a missing chat is not an error
        assert_eq!(store.list().unwrap().len(), 1);
        fs::remove_dir_all(store.dir()).unwrap();
    }

    #[test]
    fn formats_relative_times() {
        assert_eq!(relative_time(1000, 1030), "just now");
        assert_eq!(relative_time(1000, 1000 + 300), "5m ago");
        assert_eq!(relative_time(0, 7200), "2h ago");
        assert_eq!(relative_time(0, 3 * 86_400), "3d ago");
        // 2026-12-23 00:00:00 UTC
        assert_eq!(relative_time(1_797_984_000, 1_799_000_000), "2026-12-23");
    }
}
