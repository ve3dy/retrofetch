//! Per-console JSON download state persistence with v1 migration and corrupt-file recovery.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::fs_util::atomic_write_text;

static STATE_WRITE_LOCKS: LazyLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn state_write_lock(path: &Path) -> Arc<Mutex<()>> {
    let key = std::path::absolute(path).unwrap_or_else(|_| path.to_path_buf());
    let mut map = STATE_WRITE_LOCKS.lock().unwrap_or_else(|e| e.into_inner());
    map.entry(key)
        .or_insert_with(|| Arc::new(Mutex::new(())))
        .clone()
}

/// Current on-disk state schema version.
pub const STATE_VERSION: u32 = 2;

/// Lifecycle status of a tracked game entry.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GameStatus {
    #[default]
    Pending,
    Acquired,
    Unverified,
    Failed,
    Skipped,
    Cancelled,
}

/// Terminal outcome recorded once a game stops transitioning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalOutcome {
    Acquired,
    Failed,
    Skipped,
    Cancelled,
}

/// Transfer phase for active/resumable downloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransferPhase {
    Planned,
    Attached,
    Downloading,
    Finalizing,
    Terminal,
}

/// Verification result for an acquired file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationStatus {
    Verified,
    Unverified,
    NotApplicable,
}

/// A single provider attempt record.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameAttempt {
    pub source: String,
    pub result: String,
    pub ts: String,
}

/// Persistent download state for one game entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GameEntry {
    pub title: String,
    #[serde(default)]
    pub status: GameStatus,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub filename: Option<String>,
    #[serde(default)]
    pub sha1: Option<String>,
    #[serde(default)]
    pub crc32: Option<String>,
    #[serde(default)]
    pub size_bytes: Option<u64>,
    #[serde(default)]
    pub attempts: Vec<GameAttempt>,
    #[serde(default)]
    pub item_id: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub infohash: Option<String>,
    #[serde(default)]
    pub tag: Option<String>,
    #[serde(default)]
    pub selected_file_ids: Vec<i64>,
    #[serde(default)]
    pub selected_paths: Vec<String>,
    #[serde(default)]
    pub staging_path: Option<String>,
    #[serde(default)]
    pub final_path: Option<String>,
    #[serde(default)]
    pub selected_bytes: Option<u64>,
    #[serde(default)]
    pub completed_bytes: u64,
    #[serde(default)]
    pub phase: Option<TransferPhase>,
    #[serde(default)]
    pub outcome: Option<TerminalOutcome>,
    #[serde(default)]
    pub verification: Option<VerificationStatus>,
}

impl GameEntry {
    /// Construct a new pending entry with only `title` populated.
    pub fn new(title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            status: GameStatus::Pending,
            source: None,
            filename: None,
            sha1: None,
            crc32: None,
            size_bytes: None,
            attempts: Vec::new(),
            item_id: None,
            provider: None,
            infohash: None,
            tag: None,
            selected_file_ids: Vec::new(),
            selected_paths: Vec::new(),
            staging_path: None,
            final_path: None,
            selected_bytes: None,
            completed_bytes: 0,
            phase: None,
            outcome: None,
            verification: None,
        }
    }
}

/// Per-console persistent state (`<roms_root>/<console>/.retrofetch-state.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    pub version: u32,
    pub console: String,
    pub last_run: Option<String>,
    pub games: Vec<GameEntry>,
}

impl State {
    /// Create a fresh empty state for `console`.
    pub fn new(console: impl Into<String>) -> Self {
        Self {
            version: STATE_VERSION,
            console: console.into(),
            last_run: None,
            games: Vec::new(),
        }
    }

    /// Look up a game by `item_id` (falling back to unkeyed `title`) or by `title`.
    pub fn find_game(&self, title: &str, item_id: Option<&str>) -> Option<&GameEntry> {
        if let Some(id) = item_id {
            if let Some(entry) = self.games.iter().find(|g| g.item_id.as_deref() == Some(id)) {
                return Some(entry);
            }
            return self
                .games
                .iter()
                .find(|g| g.item_id.is_none() && g.title == title);
        }
        self.games.iter().find(|g| g.title == title)
    }

    /// Mutable lookup matching [`State::find_game`].
    pub fn find_game_mut(&mut self, title: &str, item_id: Option<&str>) -> Option<&mut GameEntry> {
        let idx = if let Some(id) = item_id {
            self.games
                .iter()
                .position(|g| g.item_id.as_deref() == Some(id))
                .or_else(|| {
                    self.games
                        .iter()
                        .position(|g| g.item_id.is_none() && g.title == title)
                })
        } else {
            self.games.iter().position(|g| g.title == title)
        };
        idx.map(|i| &mut self.games[i])
    }
}

/// Return `<roms_root>/<console>/.retrofetch-state.json`.
pub fn state_path(console: &str, roms_root: &Path) -> PathBuf {
    roms_root.join(console).join(".retrofetch-state.json")
}

#[derive(Debug, Deserialize)]
struct RawGameEntry {
    title: String,
    #[serde(default)]
    status: GameStatus,
    #[serde(default)]
    source: Option<String>,
    #[serde(default)]
    filename: Option<String>,
    #[serde(default)]
    sha1: Option<String>,
    #[serde(default)]
    crc32: Option<String>,
    #[serde(default)]
    size_bytes: Option<u64>,
    #[serde(default)]
    attempts: Option<Vec<GameAttempt>>,
    #[serde(default)]
    item_id: Option<String>,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    infohash: Option<String>,
    #[serde(default)]
    tag: Option<String>,
    #[serde(default)]
    selected_file_ids: Option<Vec<i64>>,
    #[serde(default)]
    selected_paths: Option<Vec<String>>,
    #[serde(default)]
    staging_path: Option<String>,
    #[serde(default)]
    final_path: Option<String>,
    #[serde(default)]
    selected_bytes: Option<u64>,
    #[serde(default)]
    completed_bytes: Option<u64>,
    #[serde(default)]
    phase: Option<TransferPhase>,
    #[serde(default)]
    outcome: Option<TerminalOutcome>,
    #[serde(default)]
    verification: Option<VerificationStatus>,
}

fn coerce_game(raw: RawGameEntry) -> GameEntry {
    let outcome = raw.outcome.or(match raw.status {
        GameStatus::Acquired | GameStatus::Unverified => Some(TerminalOutcome::Acquired),
        GameStatus::Failed => Some(TerminalOutcome::Failed),
        GameStatus::Skipped => Some(TerminalOutcome::Skipped),
        GameStatus::Cancelled => Some(TerminalOutcome::Cancelled),
        GameStatus::Pending => None,
    });
    let verification = raw.verification.or(match raw.status {
        GameStatus::Acquired => Some(VerificationStatus::Verified),
        GameStatus::Unverified => Some(VerificationStatus::Unverified),
        _ if outcome.is_some() => Some(VerificationStatus::NotApplicable),
        _ => None,
    });
    let completed_bytes = raw.completed_bytes.unwrap_or_else(|| {
        if outcome == Some(TerminalOutcome::Acquired) {
            raw.size_bytes.unwrap_or(0)
        } else {
            0
        }
    });
    let phase = raw.phase.or_else(|| {
        if outcome.is_some() {
            Some(TransferPhase::Terminal)
        } else {
            None
        }
    });

    GameEntry {
        title: raw.title,
        status: raw.status,
        provider: raw.provider.or_else(|| raw.source.clone()),
        source: raw.source,
        filename: raw.filename,
        sha1: raw.sha1,
        crc32: raw.crc32,
        selected_bytes: raw.selected_bytes.or(raw.size_bytes),
        size_bytes: raw.size_bytes,
        attempts: raw.attempts.unwrap_or_default(),
        item_id: raw.item_id,
        infohash: raw.infohash,
        tag: raw.tag,
        selected_file_ids: raw.selected_file_ids.unwrap_or_default(),
        selected_paths: raw.selected_paths.unwrap_or_default(),
        staging_path: raw.staging_path,
        final_path: raw.final_path,
        completed_bytes,
        phase,
        outcome,
        verification,
    }
}

fn move_corrupt_state(path: &Path, console: &str, reason: &str) {
    let ts = Utc::now().timestamp_nanos_opt().unwrap_or(0) as u64;
    let hex_suffix = format!("{ts:016x}");
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(".retrofetch-state.json");
    let backup = path.with_file_name(format!("{fname}.corrupt.{hex_suffix}.bak"));
    if let Err(err) = fs::rename(path, &backup) {
        warn!(
            "Failed to move corrupt state for {console} ({}): {err}",
            path.display()
        );
    } else {
        warn!(
            "Corrupt state for {console} moved to {}: {reason}",
            backup.display()
        );
    }
}

/// Load console state from disk, migrating v1 entries and backing up corrupt JSON files.
pub fn load_state(console: &str, roms_root: &Path) -> State {
    let path = state_path(console, roms_root);
    if !path.exists() {
        return State::new(console);
    }

    let text = match fs::read_to_string(&path) {
        Ok(t) => t,
        Err(err) => {
            move_corrupt_state(&path, console, &err.to_string());
            return State::new(console);
        }
    };

    let root_val: serde_json::Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(err) => {
            move_corrupt_state(&path, console, &err.to_string());
            return State::new(console);
        }
    };

    let Some(obj) = root_val.as_object() else {
        move_corrupt_state(&path, console, "state root is not a JSON object");
        return State::new(console);
    };

    let raw_games_val = obj
        .get("games")
        .cloned()
        .unwrap_or_else(|| serde_json::Value::Array(Vec::new()));
    let Some(raw_games_arr) = raw_games_val.as_array() else {
        move_corrupt_state(&path, console, "games field is not an array");
        return State::new(console);
    };

    let mut games: Vec<GameEntry> = Vec::with_capacity(raw_games_arr.len());
    for item in raw_games_arr {
        if !item.is_object() {
            move_corrupt_state(&path, console, "game entry is not a JSON object");
            return State::new(console);
        }
        match serde_json::from_value::<RawGameEntry>(item.clone()) {
            Ok(raw) => games.push(coerce_game(raw)),
            Err(err) => {
                move_corrupt_state(&path, console, &err.to_string());
                return State::new(console);
            }
        }
    }

    let version = match obj.get("version") {
        Some(v) => match v.as_u64().and_then(|n| u32::try_from(n).ok()) {
            Some(ver) => ver,
            None => {
                move_corrupt_state(&path, console, "invalid version field");
                return State::new(console);
            }
        },
        None => 1,
    };

    let loaded_console = obj
        .get("console")
        .and_then(|v| v.as_str())
        .unwrap_or(console)
        .to_owned();
    let last_run = obj
        .get("last_run")
        .and_then(|v| v.as_str())
        .map(str::to_owned);

    State {
        version,
        console: loaded_console,
        last_run,
        games,
    }
}

/// Atomically persist `state` to `<roms_root>/<console>/.retrofetch-state.json`.
///
/// Serializes in-process writers with a per-path mutex and commits via atomic temp-file
/// rename without leaving lock sidecar files inside user ROM directories.
pub fn save_state(state: &mut State, roms_root: &Path) -> io::Result<PathBuf> {
    let path = state_path(&state.console, roms_root);
    let lock = state_write_lock(&path);
    let _guard = lock.lock().unwrap_or_else(|e| e.into_inner());
    state.version = STATE_VERSION;
    state.last_run = Some(Utc::now().to_rfc3339());
    let json =
        serde_json::to_string(state).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    atomic_write_text(&path, &json, true)?;
    Ok(path)
}

/// Insert or update a [`GameEntry`] in `state`, matching by `item_id` (or unkeyed `title`) first.
pub fn update_game(state: &mut State, entry: GameEntry) -> &mut GameEntry {
    let idx = if let Some(id) = &entry.item_id {
        state
            .games
            .iter()
            .position(|g| g.item_id.as_deref() == Some(id.as_str()))
            .or_else(|| {
                state
                    .games
                    .iter()
                    .position(|g| g.item_id.is_none() && g.title == entry.title)
            })
    } else {
        state.games.iter().position(|g| g.title == entry.title)
    };

    match idx {
        Some(i) => {
            state.games[i] = entry;
            &mut state.games[i]
        }
        None => {
            state.games.push(entry);
            let last = state.games.len() - 1;
            &mut state.games[last]
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn legacy_v1_state_migrates_derived_fields() {
        let dir = TempDir::new().unwrap();
        let path = state_path("nes", dir.path());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{
                "version": 1,
                "console": "nes",
                "games": [
                    {"title": "Mario", "status": "acquired", "source": "archive_org", "size_bytes": 40960},
                    {"title": "Zelda", "status": "unverified", "source": "romsfun", "size_bytes": 131072},
                    {"title": "Broken", "status": "failed"}
                ]
            }"#,
        )
        .unwrap();

        let mut st = load_state("nes", dir.path());
        assert_eq!(st.version, 1);
        assert_eq!(st.games.len(), 3);

        let mario = &st.games[0];
        assert_eq!(mario.outcome, Some(TerminalOutcome::Acquired));
        assert_eq!(mario.verification, Some(VerificationStatus::Verified));
        assert_eq!(mario.provider.as_deref(), Some("archive_org"));
        assert_eq!(mario.completed_bytes, 40960);
        assert_eq!(mario.phase, Some(TransferPhase::Terminal));

        let zelda = &st.games[1];
        assert_eq!(zelda.outcome, Some(TerminalOutcome::Acquired));
        assert_eq!(zelda.verification, Some(VerificationStatus::Unverified));

        let broken = &st.games[2];
        assert_eq!(broken.outcome, Some(TerminalOutcome::Failed));
        assert_eq!(broken.verification, Some(VerificationStatus::NotApplicable));

        save_state(&mut st, dir.path()).unwrap();
        let reloaded = load_state("nes", dir.path());
        assert_eq!(reloaded.version, STATE_VERSION);
        assert!(reloaded.last_run.is_some());
    }

    #[test]
    fn corrupt_state_is_backed_up_and_reset() {
        let dir = TempDir::new().unwrap();
        let path = state_path("snes", dir.path());
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "{not valid json").unwrap();

        let st = load_state("snes", dir.path());
        assert_eq!(st.console, "snes");
        assert!(st.games.is_empty());
        assert!(!path.exists());

        let backups: Vec<_> = fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                name.starts_with(".retrofetch-state.json.corrupt.") && name.ends_with(".bak")
            })
            .collect();
        assert_eq!(backups.len(), 1);
    }

    #[test]
    fn item_id_distinguishes_same_title_entries() {
        let mut st = State::new("ps1");
        let mut d1 = GameEntry::new("Final Fantasy VII");
        d1.item_id = Some("ff7-disc1".into());
        d1.status = GameStatus::Acquired;
        update_game(&mut st, d1);

        let mut d2 = GameEntry::new("Final Fantasy VII");
        d2.item_id = Some("ff7-disc2".into());
        d2.status = GameStatus::Pending;
        update_game(&mut st, d2);

        assert_eq!(st.games.len(), 2);
        assert_eq!(
            st.find_game("Final Fantasy VII", Some("ff7-disc1"))
                .unwrap()
                .status,
            GameStatus::Acquired
        );
        assert_eq!(
            st.find_game("Final Fantasy VII", Some("ff7-disc2"))
                .unwrap()
                .status,
            GameStatus::Pending
        );
    }
}
