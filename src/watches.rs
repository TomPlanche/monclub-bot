//! Pending background watches of the Discord bot (`/notify`, `/notifyspot` and
//! `/watchbook`), saved to a JSON file so the bot can restart them after a
//! restart.
//!
//! Each running watch has one record. The bot adds the record when the watch
//! starts and removes it when the watch ends, whatever the outcome. At startup,
//! the bot reads the file and starts each record again.

use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use anyhow::Context as _;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

/// What a watch does, with the data that only this kind of watch needs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum WatchKind {
    /// `/notify`: ping when the booking window opens.
    Notify { open_at: DateTime<Utc> },
    /// `/notifyspot`: ping when a spot frees up in a full session.
    NotifySpot,
    /// `/watchbook`: book for one account as soon as the session can be booked.
    WatchBook {
        /// Label of the account to book for. Only the label is saved, never the
        /// credentials: the account is found again in the config at restore.
        account: String,
        open_at: DateTime<Utc>,
    },
}

/// One saved watch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Watch {
    /// Set by [`WatchStore::add`]. The value given to `add` is ignored.
    pub id: u64,
    pub kind: WatchKind,
    /// Discord channel that gets the updates.
    pub channel_id: u64,
    /// Discord user to ping.
    pub user_id: u64,
    pub session_id: String,
    /// The session's display name, for readable messages.
    pub label: String,
    /// The session's start. A watch is useless after this instant.
    pub start: DateTime<Utc>,
}

/// The content of the JSON file.
#[derive(Debug, Default, Serialize, Deserialize)]
struct WatchFile {
    next_id: u64,
    watches: Vec<Watch>,
}

/// The saved watches, kept in memory and written to disk after each change.
#[derive(Debug)]
pub struct WatchStore {
    path: PathBuf,
    state: Mutex<WatchFile>,
}

impl WatchStore {
    /// Load the watches from `path`. A missing file gives an empty store.
    ///
    /// A file that exists but cannot be read or parsed is an error, so that a
    /// later save does not overwrite (and lose) the watches it contains.
    pub fn open(path: impl Into<PathBuf>) -> anyhow::Result<Self> {
        let path = path.into();

        let state = match std::fs::read_to_string(&path) {
            Ok(text) => serde_json::from_str(&text)
                .with_context(|| format!("Invalid watches file {}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => WatchFile::default(),
            Err(e) => {
                return Err(e).with_context(|| format!("Cannot read {}", path.display()));
            }
        };

        Ok(Self {
            path,
            state: Mutex::new(state),
        })
    }

    /// A copy of all the saved watches.
    pub fn watches(&self) -> Vec<Watch> {
        self.lock().watches.clone()
    }

    /// Save a new watch and return its id. A failed write is logged, not
    /// returned: the watch still runs, it only will not survive a restart.
    pub fn add(&self, mut watch: Watch) -> u64 {
        let mut state = self.lock();

        let id = state.next_id;
        state.next_id += 1;
        watch.id = id;
        state.watches.push(watch);

        self.save(&state);
        id
    }

    /// Remove the watch with this `id`. An unknown id does nothing.
    pub fn remove(&self, id: u64) {
        let mut state = self.lock();

        let before = state.watches.len();
        state.watches.retain(|w| w.id != id);

        if state.watches.len() != before {
            self.save(&state);
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, WatchFile> {
        // A panic while the lock is held cannot leave the list half-changed in
        // a way that matters here, so keep going with the data.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn save(&self, state: &WatchFile) {
        if let Err(e) = write_atomically(&self.path, state) {
            tracing::warn!("Failed to save watches to {}: {e:#}", self.path.display());
        }
    }
}

/// Write `state` to a temporary file, then rename it over `path`, so a crash
/// during the write never leaves a half-written file.
fn write_atomically(path: &Path, state: &WatchFile) -> anyhow::Result<()> {
    let text = serde_json::to_string_pretty(state)?;

    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);

    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("monclub-watches-{}-{name}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let path = dir.join("watches.json");
        let _ = std::fs::remove_file(&path);
        path
    }

    fn watch(kind: WatchKind) -> Watch {
        Watch {
            id: 0,
            kind,
            channel_id: 10,
            user_id: 20,
            session_id: "s1".to_string(),
            label: "Session 1".to_string(),
            start: "2026-03-22T08:00:00Z".parse().expect("valid date"),
        }
    }

    #[test]
    fn missing_file_gives_empty_store() {
        let store = WatchStore::open(temp_path("missing")).expect("opens");
        assert_eq!(store.watches(), Vec::new());
    }

    #[test]
    fn saved_watches_survive_a_reopen() {
        let path = temp_path("reopen");
        let open_at: DateTime<Utc> = "2026-03-16T08:00:00Z".parse().expect("valid date");

        let store = WatchStore::open(&path).expect("opens");
        let a = store.add(watch(WatchKind::Notify { open_at }));
        let b = store.add(watch(WatchKind::NotifySpot));
        let c = store.add(watch(WatchKind::WatchBook {
            account: "tom".to_string(),
            open_at,
        }));
        assert_eq!((a, b, c), (0, 1, 2));
        store.remove(b);

        let reopened = WatchStore::open(&path).expect("reopens");
        let kinds: Vec<WatchKind> = reopened.watches().into_iter().map(|w| w.kind).collect();
        assert_eq!(
            kinds,
            vec![
                WatchKind::Notify { open_at },
                WatchKind::WatchBook {
                    account: "tom".to_string(),
                    open_at,
                },
            ]
        );

        // Ids keep counting up after a reopen, so they never collide.
        assert_eq!(reopened.add(watch(WatchKind::NotifySpot)), 3);
    }

    #[test]
    fn removing_an_unknown_id_does_nothing() {
        let store = WatchStore::open(temp_path("unknown")).expect("opens");
        store.add(watch(WatchKind::NotifySpot));
        store.remove(42);
        assert_eq!(store.watches().len(), 1);
    }

    #[test]
    fn corrupt_file_is_an_error() {
        let path = temp_path("corrupt");
        std::fs::write(&path, "not json").expect("write");
        assert!(WatchStore::open(&path).is_err());
    }
}
