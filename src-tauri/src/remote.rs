//! What can be done to downloads from outside the window: by the phone page, and by other
//! programs speaking aria2's JSON-RPC. Both come here, so they can't drift apart, and both
//! do what the window's own buttons do.
//!
//! Removing takes a download off the list and never deletes its file: that's only done from
//! the window.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};

use engine::{DownloadId, QueueId, State};
use tauri::{AppHandle, Emitter, Manager};

use crate::capture::Captured;
use crate::commands::{AddRequest, AppState, add_download_now};

/// How fast each running download is going, from the engine's progress reports.
#[derive(Default)]
pub struct Speeds {
    by_download: Mutex<HashMap<i64, u64>>,
}

impl Speeds {
    fn map(&self) -> MutexGuard<'_, HashMap<i64, u64>> {
        self.by_download
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub fn set(&self, id: i64, bytes_per_second: u64) {
        self.map().insert(id, bytes_per_second);
    }

    pub fn clear(&self, id: i64) {
        self.map().remove(&id);
    }

    pub fn of(&self, id: i64) -> u64 {
        self.map().get(&id).copied().unwrap_or(0)
    }
}

/// A download as seen from outside.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Item {
    pub id: i64,
    pub name: Option<String>,
    pub url: String,
    pub state: State,
    pub size: Option<u64>,
    pub downloaded: u64,
    pub speed: u64,
    pub queue: Option<i64>,
    /// Stopped, but in a queue that's running, so it'll start of itself.
    pub waiting: bool,
    pub folder: PathBuf,
    pub path: Option<PathBuf>,
    pub error: Option<String>,
    pub mirrors: Vec<String>,
}

impl Item {
    pub fn percent(&self) -> Option<u8> {
        self.size
            .filter(|size| *size > 0)
            .map(|size| ((self.downloaded.min(size) * 100) / size) as u8)
    }
}

/// Every download, newest first, leaving out a video's separate sound, which is part of
/// its video.
pub fn items(app: &AppHandle) -> Vec<Item> {
    let state = app.state::<AppState>();
    let active_queues: Vec<i64> = state
        .engine
        .queues()
        .unwrap_or_default()
        .into_iter()
        .filter(|info| info.active)
        .map(|info| info.queue.id.0)
        .collect();
    let mut downloads = state.engine.list().unwrap_or_default();
    downloads.sort_by_key(|download| std::cmp::Reverse(download.added_at));
    downloads
        .into_iter()
        .filter(|download| download.companion.is_none_or(|other| other > download.id))
        .map(|download| {
            let id = download.id.0;
            let queue = download.queue.map(|queue| queue.0);
            Item {
                id,
                name: download.file_name,
                url: download.url,
                state: download.state,
                size: download.size,
                downloaded: download.downloaded,
                speed: if download.state == State::Running {
                    app.state::<Speeds>().of(id)
                } else {
                    0
                },
                waiting: download.state == State::Paused
                    && queue.is_some_and(|queue| active_queues.contains(&queue)),
                queue,
                folder: download.dest_dir,
                path: download.final_path,
                error: download.error,
                mirrors: download.mirrors,
            }
        })
        .collect()
}

fn changed(app: &AppHandle) {
    let _ = app.emit("queues-changed", ());
}

pub async fn pause(app: &AppHandle, id: i64) -> Result<(), String> {
    let state = app.state::<AppState>();
    // The engine stops whatever it's given; one that doesn't exist is said here.
    state
        .engine
        .get(DownloadId(id))
        .map_err(|error| error.to_string())?;
    state
        .engine
        .pause(DownloadId(id))
        .await
        .map_err(|error| error.to_string())?;
    changed(app);
    Ok(())
}

pub fn resume(app: &AppHandle, id: i64) -> Result<(), String> {
    let state = app.state::<AppState>();
    let download = state
        .engine
        .get(DownloadId(id))
        .map_err(|error| error.to_string())?;
    if download.state == State::Completed || download.state == State::Running {
        return Ok(());
    }
    state
        .engine
        .resume(DownloadId(id), &[])
        .map_err(|error| error.to_string())?;
    changed(app);
    Ok(())
}

/// Takes a download off the list, with a video's separate sound. Its file stays.
pub async fn remove(app: &AppHandle, id: i64) -> Result<(), String> {
    let state = app.state::<AppState>();
    let download = state
        .engine
        .get(DownloadId(id))
        .map_err(|error| error.to_string())?;
    if let Some(sound) = download.companion.filter(|sound| sound.0 > id) {
        let working = state
            .engine
            .get(sound)
            .is_ok_and(|sound| sound.dest_dir == crate::video::sound_folder(&state.settings_path));
        let _ = state.engine.remove(sound, working).await;
    }
    state
        .engine
        .remove(DownloadId(id), false)
        .await
        .map_err(|error| error.to_string())?;
    state.unpacking.forget(id);
    state.rules.forget(id);
    changed(app);
    Ok(())
}

/// Adds a download that starts straight away, with no question on the computer, as a
/// program asking through the API expects. Further addresses are mirrors of the first.
pub fn add_now(
    app: &AppHandle,
    addresses: &[String],
    folder: Option<PathBuf>,
    name: Option<String>,
    paused: bool,
) -> Result<i64, String> {
    let state = app.state::<AppState>();
    let first = addresses
        .first()
        .ok_or(en!("send a link"))?
        .trim()
        .to_owned();
    let file = Captured {
        url: first,
        file_name: name.filter(|name| !name.trim().is_empty()),
        ..Captured::default()
    };
    if !file.is_valid() {
        return Err(en!("that isn't a web or FTP address").to_owned());
    }
    let mut request = AddRequest::from_captured(file);
    request.dest_dir = folder.filter(|folder| folder.is_absolute());
    request.paused = paused;
    let id = add_download_now(&state, request, Vec::new())?;
    let mirrors: Vec<String> = addresses[1..]
        .iter()
        .map(|address| address.trim().to_owned())
        .collect();
    if !mirrors.is_empty() {
        let _ = state.engine.set_mirrors(DownloadId(id), &mirrors);
    }
    changed(app);
    Ok(id)
}

/// Sets the speed limit for all downloads together, or lifts it, as Options does.
pub fn set_speed_limit(app: &AppHandle, bytes_per_second: Option<u64>) -> Result<(), String> {
    let state = app.state::<AppState>();
    let mut settings = state.settings_snapshot();
    match bytes_per_second.filter(|limit| *limit > 0) {
        Some(limit) => {
            settings.speed_limit_enabled = true;
            settings.speed_limit_kb = limit.div_ceil(1024).max(1);
        }
        None => settings.speed_limit_enabled = false,
    }
    state.replace_settings(settings.clone())?;
    state.engine.set_speed_limit(
        settings
            .speed_limit_enabled
            .then_some(settings.speed_limit_kb * 1024),
    );
    // The window has the settings open as they were: it reads them again.
    let _ = app.emit("settings-changed", ());
    Ok(())
}

/// The speed limit now, in bytes a second, if there is one.
pub fn speed_limit(app: &AppHandle) -> Option<u64> {
    let settings = app.state::<AppState>().settings_snapshot();
    settings
        .speed_limit_enabled
        .then_some(settings.speed_limit_kb * 1024)
}

/// The queues, and whether each is running.
pub fn queues(app: &AppHandle) -> Vec<(i64, String, bool)> {
    app.state::<AppState>()
        .engine
        .queues()
        .unwrap_or_default()
        .into_iter()
        .map(|info| (info.queue.id.0, info.queue.name, info.active))
        .collect()
}

pub async fn run_queue(app: &AppHandle, id: i64, start: bool) -> Result<(), String> {
    let state = app.state::<AppState>();
    if start {
        state
            .engine
            .start_queue(QueueId(id))
            .map_err(|error| error.to_string())?;
    } else {
        state
            .engine
            .stop_queue(QueueId(id))
            .await
            .map_err(|error| error.to_string())?;
    }
    changed(app);
    Ok(())
}
