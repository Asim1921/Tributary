//! What's been downloaded before, so Tributary can say so before a file is fetched
//! again: by its address, or by its name and size when it comes from another one.
//!
//! Kept in `history.json`, including downloads since removed from the list, which is
//! the point. The first time, it starts from what's finished in the list.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use serde::{Deserialize, Serialize};
use tauri::State as Managed;
use url::Url;

use crate::commands::AppState;

/// The most entries kept. The oldest go first.
const MAX_ENTRIES: usize = 20_000;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub url: String,
    pub name: String,
    pub size: Option<u64>,
    /// Where it ended up, after any rules moved or renamed it.
    pub path: PathBuf,
    /// Seconds since 1970.
    pub finished_at: i64,
}

/// What the window is told about a file downloaded before.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Previous {
    pub finished_at: i64,
    pub path: PathBuf,
    /// The file is still where it was put.
    pub exists: bool,
    /// From the same address, rather than the same name and size from another.
    pub same_address: bool,
}

/// An address as compared: without its `#fragment`, with its host in lower case.
pub fn normalize(address: &str) -> String {
    match Url::parse(address.trim()) {
        Ok(mut url) => {
            url.set_fragment(None);
            url.to_string()
        }
        Err(_) => address.trim().to_owned(),
    }
}

pub struct History {
    path: PathBuf,
    entries: Mutex<Option<Vec<Entry>>>,
}

impl History {
    pub fn open(path: PathBuf) -> Self {
        let entries = fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok());
        Self {
            path,
            entries: Mutex::new(entries),
        }
    }

    fn entries(&self) -> MutexGuard<'_, Option<Vec<Entry>>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Starts the history from what's finished in the list, if it hasn't one yet.
    pub fn seed(&self, finished: impl FnOnce() -> Vec<Entry>) {
        let mut entries = self.entries();
        if entries.is_none() {
            let mut first = finished();
            first.sort_by_key(|entry| entry.finished_at);
            *entries = Some(first);
            save(&self.path, entries.as_deref().unwrap_or_default());
        }
    }

    pub fn record(&self, entry: Entry) {
        let mut guard = self.entries();
        let entries = guard.get_or_insert_with(Vec::new);
        add(entries, entry);
        save(&self.path, entries);
    }

    pub fn find(&self, url: &str, name: &str, size: Option<u64>) -> Option<Previous> {
        find(
            self.entries().as_deref().unwrap_or_default(),
            url,
            name,
            size,
        )
    }

    pub fn clear(&self) {
        let mut entries = self.entries();
        *entries = Some(Vec::new());
        save(&self.path, &[]);
    }
}

fn save(path: &Path, entries: &[Entry]) {
    let written = serde_json::to_string(entries)
        .map_err(std::io::Error::other)
        .and_then(|text| {
            let temporary = path.with_extension("json.new");
            fs::write(&temporary, text)?;
            fs::rename(&temporary, path)
        });
    if let Err(error) = written {
        eprintln!("could not save the download history: {error}");
    }
}

/// Adds an entry. The same file saved to the same place again replaces its older entry.
fn add(entries: &mut Vec<Entry>, mut entry: Entry) {
    entry.url = normalize(&entry.url);
    entries.retain(|old| !(old.url == entry.url && old.path == entry.path));
    entries.push(entry);
    if entries.len() > MAX_ENTRIES {
        let extra = entries.len() - MAX_ENTRIES;
        entries.drain(..extra);
    }
}

/// The latest time this file was downloaded: from the same address, or failing that the
/// same name and size from another.
fn find(entries: &[Entry], url: &str, name: &str, size: Option<u64>) -> Option<Previous> {
    let url = normalize(url);
    let name = name.trim();
    let previous = |entry: &Entry, same_address| Previous {
        finished_at: entry.finished_at,
        path: entry.path.clone(),
        exists: entry.path.exists(),
        same_address,
    };
    if let Some(entry) = entries.iter().rev().find(|entry| entry.url == url) {
        return Some(previous(entry, true));
    }
    let size = size.filter(|size| *size > 0)?;
    if name.is_empty() {
        return None;
    }
    entries
        .iter()
        .rev()
        .find(|entry| entry.size == Some(size) && entry.name.eq_ignore_ascii_case(name))
        .map(|entry| previous(entry, false))
}

// ---------------------------------------------------------------------------------------
// Commands

/// Whether this file has been downloaded before, if the user wants to be told.
#[tauri::command]
pub async fn downloaded_before(
    state: Managed<'_, AppState>,
    url: String,
    name: Option<String>,
    size: Option<u64>,
) -> Result<Option<Previous>, String> {
    if !state.settings_snapshot().warn_downloaded_before {
        return Ok(None);
    }
    Ok(state
        .history
        .find(&url, name.as_deref().unwrap_or_default(), size))
}

#[tauri::command]
pub async fn forget_history(state: Managed<'_, AppState>) -> Result<(), String> {
    state.history.clear();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(url: &str, name: &str, size: u64, at: i64) -> Entry {
        Entry {
            url: url.to_owned(),
            name: name.to_owned(),
            size: Some(size),
            path: PathBuf::from(format!("Z:/nowhere/{name}")),
            finished_at: at,
        }
    }

    #[test]
    fn a_file_is_found_by_its_address_or_its_name_and_size() {
        let mut entries = Vec::new();
        add(
            &mut entries,
            entry("https://a.example/file.iso#top", "file.iso", 100, 1),
        );
        add(
            &mut entries,
            entry("https://b.example/other.zip", "other.zip", 50, 2),
        );

        let found = find(&entries, "https://a.example/file.iso", "", None).unwrap();
        assert!(found.same_address);
        assert_eq!(found.finished_at, 1);
        assert!(!found.exists);

        let mirror = find(
            &entries,
            "https://mirror.example/x?id=9",
            "FILE.iso",
            Some(100),
        )
        .unwrap();
        assert!(!mirror.same_address);

        assert!(find(&entries, "https://mirror.example/x", "file.iso", Some(101)).is_none());
        assert!(find(&entries, "https://mirror.example/x", "file.iso", None).is_none());
        assert!(find(&entries, "https://mirror.example/x", "", Some(100)).is_none());
    }

    #[test]
    fn the_latest_time_is_given_and_repeats_replace_each_other() {
        let mut entries = Vec::new();
        add(&mut entries, entry("https://a.example/f", "f", 1, 1));
        add(&mut entries, entry("https://a.example/f", "f", 1, 5));
        assert_eq!(entries.len(), 1);
        assert_eq!(
            find(&entries, "https://a.example/f", "", None)
                .unwrap()
                .finished_at,
            5
        );
    }

    #[test]
    fn the_history_keeps_to_its_limit() {
        let mut entries = Vec::new();
        for n in 0..MAX_ENTRIES + 5 {
            entries.push(entry(&format!("https://a.example/{n}"), "f", 1, n as i64));
        }
        add(&mut entries, entry("https://a.example/new", "f", 1, 0));
        assert_eq!(entries.len(), MAX_ENTRIES);
        assert_eq!(entries.last().unwrap().url, "https://a.example/new");
    }

    #[test]
    fn the_history_starts_from_the_list_once() {
        let folder = tempfile::tempdir().unwrap();
        let history = History::open(folder.path().join("history.json"));
        history.seed(|| vec![entry("https://a.example/1", "1", 1, 1)]);
        history.seed(|| vec![entry("https://a.example/2", "2", 1, 2)]);
        assert!(history.find("https://a.example/1", "", None).is_some());
        assert!(history.find("https://a.example/2", "", None).is_none());

        let again = History::open(folder.path().join("history.json"));
        assert!(again.find("https://a.example/1", "", None).is_some());
        again.clear();
        assert!(again.find("https://a.example/1", "", None).is_none());
    }
}
