//! What the window can ask the app to do, and the shapes it sends and receives.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use engine::{
    Checksum, Download, DownloadEdit, DownloadId, Engine, Login, ManualProxy, Moment,
    NetworkOptions, NewDownload, ProxyMode, Queue, QueueId, QueueInfo, QueueKind, Quota,
    ServerLimit, State,
};
use media::{Part, Quality};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State as Managed, Window};
use tauri_plugin_autostart::ManagerExt as _;
use tauri_plugin_opener::OpenerExt as _;
use tokio::sync::oneshot;

use crate::after_queue::{self, AfterAction, WakeTimer, seconds_until_start};
use crate::capture::{CaptureEvent, Captured, Pending};
use crate::rules::{match_category, site_matches};
use crate::settings::{MAX_CONNECTIONS, MIN_CONNECTIONS, ProxyChoice, Settings, SiteLogin};
use crate::site_grabber::Grabber;
use crate::{data, scanner, secrets, system};

const SECONDS_PER_HOUR: u64 = 3600;
const PROXY_KEY: &str = "proxy";

fn site_key(pattern: &str) -> String {
    format!("site/{pattern}")
}

/// Everything the commands share.
pub struct AppState {
    pub engine: Engine,
    pub settings: Mutex<Settings>,
    pub settings_path: PathBuf,
    pub wake_timer: Option<WakeTimer>,
    pub pending: Mutex<Pending>,
    /// Downloads a command line asked the app to close after.
    pub quit_after: Mutex<HashSet<i64>>,
    /// What the video dialog is offering.
    pub video_choices: Mutex<Vec<Quality>>,
    /// Videos being finished, and what the list says meanwhile.
    pub joining: Mutex<HashMap<i64, &'static str>>,
    /// What the video dialog offers beyond the qualities.
    pub video_extras: Mutex<crate::video::VideoExtras>,
    /// The videos of the list being chosen from: each one's address and title.
    pub video_list: Mutex<Vec<(String, String)>>,
    /// Downloads waiting for the browser to hand over a fresh link.
    pub awaiting_link: Mutex<crate::refresh::Awaiting>,
    /// Finished files being checked against their checksums.
    pub checking: Mutex<HashSet<i64>>,
    /// Downloads waiting to be told of in a Windows notification.
    pub notices: Mutex<crate::notices::Notices>,
    pub grabber: Grabber,
    pub collector: crate::collector::Collector,
    pub unpacking: crate::unpacking::Unpacking,
    pub rules: crate::rules_after::Rules,
    pub history: crate::history::History,
    pub conversions: crate::convert::Conversions,
}

impl AppState {
    pub fn video_choices(&self) -> MutexGuard<'_, Vec<Quality>> {
        self.video_choices
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub fn awaiting_link(&self) -> MutexGuard<'_, crate::refresh::Awaiting> {
        self.awaiting_link
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub fn video_list(&self) -> MutexGuard<'_, Vec<(String, String)>> {
        self.video_list
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub fn video_extras(&self) -> MutexGuard<'_, crate::video::VideoExtras> {
        self.video_extras
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn joining(&self) -> MutexGuard<'_, HashMap<i64, &'static str>> {
        self.joining.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Notes that a video's finishing has begun, and what the list should say meanwhile.
    /// False if it already had.
    pub fn start_joining(&self, id: i64, label: &'static str) -> bool {
        let mut joining = self.joining();
        if joining.contains_key(&id) {
            return false;
        }
        joining.insert(id, label);
        true
    }

    /// What the list says about a video while it's being finished.
    pub fn finishing_label(&self, id: i64) -> Option<&'static str> {
        self.joining().get(&id).copied()
    }

    pub fn finish_joining(&self, id: i64) {
        self.joining().remove(&id);
    }

    pub fn is_joining(&self) -> bool {
        !self.joining().is_empty()
    }

    fn checking(&self) -> MutexGuard<'_, HashSet<i64>> {
        self.checking.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Notes that a file's checksum is being checked. False if it already was.
    pub fn start_checking(&self, id: i64) -> bool {
        self.checking().insert(id)
    }

    pub fn finish_checking(&self, id: i64) {
        self.checking().remove(&id);
    }

    pub fn is_checking(&self, id: i64) -> bool {
        self.checking().contains(&id)
    }

    pub fn notices(&self) -> MutexGuard<'_, crate::notices::Notices> {
        self.notices.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn quit_after(&self, id: i64) {
        self.quit_after
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(id);
    }

    /// Notes that a download finished. True if it was the last one being waited for.
    pub fn finished_waiting_for(&self, id: i64) -> bool {
        let mut waiting = self
            .quit_after
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        waiting.remove(&id) && waiting.is_empty()
    }

    fn settings(&self) -> MutexGuard<'_, Settings> {
        self.settings.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn settings_snapshot(&self) -> Settings {
        self.settings().clone()
    }

    /// Saves settings changed by the app itself, rather than by Options.
    pub fn replace_settings(&self, settings: Settings) -> Result<(), String> {
        settings.save(&self.settings_path).map_err(text)?;
        *self.settings() = settings;
        Ok(())
    }

    pub fn pending(&self) -> MutexGuard<'_, Pending> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The saved login for a URL, if a site rule covers it.
    pub fn site_login_for(&self, url: &str) -> Option<Login> {
        let settings = self.settings();
        let site = settings
            .site_logins
            .iter()
            .find(|site| site_matches(&site.pattern, url))?;
        let (username, password) = secrets::read(&site_key(&site.pattern))?;
        Some(Login { username, password })
    }

    /// Gives every unfinished download its saved login, so queues can use them too.
    pub fn attach_site_logins(&self) {
        let Ok(downloads) = self.engine.list() else {
            return;
        };
        for download in downloads {
            if download.state != State::Completed
                && let Some(login) = self.site_login_for(&download.url)
            {
                self.engine.set_login(download.id, login);
            }
        }
    }

    /// Points the wake timer at the earliest start that asked for it.
    pub fn update_wake_timer(&self) {
        let Some(timer) = &self.wake_timer else {
            return;
        };
        let now = Moment::now();
        let next = self.engine.queues().ok().and_then(|queues| {
            queues
                .iter()
                .filter(|info| AfterAction::parse(&info.queue.after_action).wake)
                .filter_map(|info| seconds_until_start(&info.queue, now))
                .min()
        });

        match next {
            Some(seconds) => {
                timer.set(seconds);
            }
            None => timer.cancel(),
        }
    }

    /// Stops every running download, saving progress. Used by Stop All and on exit.
    pub async fn stop_all(&self) -> Result<(), engine::Error> {
        // A gallery still reading its pages stops there too.
        STOPS.fetch_add(1, Ordering::SeqCst);
        for download in self.engine.list()? {
            if download.state == State::Running {
                self.engine.pause(download.id).await?;
            }
        }
        Ok(())
    }
}

/// Passes settings the engine needs through to it.
pub fn apply_to_engine(engine: &Engine, settings: &Settings) -> Result<(), engine::Error> {
    engine.set_network(&network_options(settings))?;
    engine.set_server_limits(
        settings
            .server_rules
            .iter()
            .map(|rule| ServerLimit {
                pattern: rule.pattern.clone(),
                connections: rule.connections,
            })
            .collect(),
    );
    engine.set_connections(settings.connections);
    engine.set_temp_dir(settings.temp_dir.clone());
    engine.set_mark_from_internet(settings.mark_downloads);
    engine.set_speed_limit(
        settings
            .speed_limit_enabled
            .then_some(settings.speed_limit_kb * 1024),
    );
    engine.set_quota(settings.quota_enabled.then_some(Quota {
        bytes: settings.quota_mb * 1024 * 1024,
        period: Duration::from_secs(settings.quota_hours.max(1) * SECONDS_PER_HOUR),
    }));
    Ok(())
}

fn network_options(settings: &Settings) -> NetworkOptions {
    let proxy = match settings.proxy_choice {
        ProxyChoice::System => ProxyMode::System,
        ProxyChoice::Direct => ProxyMode::Direct,
        ProxyChoice::Manual => ProxyMode::Manual(ManualProxy {
            url: settings.proxy_url.trim().to_owned(),
            login: (!settings.proxy_username.is_empty()).then(|| Login {
                username: settings.proxy_username.clone(),
                password: secrets::read(PROXY_KEY)
                    .map(|(_, password)| password)
                    .unwrap_or_default(),
            }),
            exceptions: settings.proxy_exceptions.clone(),
        }),
    };

    NetworkOptions {
        user_agent: Some(settings.user_agent.trim().to_owned()).filter(|text| !text.is_empty()),
        proxy,
        ftp_passive: settings.ftp_passive,
    }
}

pub fn state_name(state: State) -> &'static str {
    match state {
        State::Running => "running",
        State::Paused => "paused",
        State::Completed => "completed",
        State::Failed => "failed",
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadView {
    id: i64,
    url: String,
    file_name: Option<String>,
    dest_dir: PathBuf,
    final_path: Option<PathBuf>,
    size: Option<u64>,
    downloaded: u64,
    state: &'static str,
    error: Option<String>,
    description: Option<String>,
    resumable: bool,
    added_at: i64,
    completed_at: Option<i64>,
    queue_id: Option<i64>,
    category: Option<String>,
    /// For the sound of a video saved as two parts, that video. The list doesn't show it.
    part_of: Option<i64>,
    /// Whether this video's sound is still to be joined in.
    adding_sound: bool,
    /// What the finished file's checksum should be.
    checksum: Option<ChecksumView>,
    /// Whether the finished file matched it, once checked.
    checksum_matches: Option<bool>,
    /// Whether the finished file is being checked right now.
    checking: bool,
    /// What's being done to a finished video right now, such as `Converting to MP3…`.
    finishing: Option<&'static str>,
    /// How unpacking this archive went, if it's one.
    unpack: Option<crate::unpacking::UnpackView>,
    /// Whether a rule that ran on it failed, if any ran.
    rules_failed: Option<bool>,
    /// How far converting it has got, while it's being converted.
    converting: Option<u8>,
    /// The download failed because its link no longer works, which a fresh one would fix.
    link_expired: bool,
    /// Waiting for the browser to hand over a fresh link.
    awaiting_link: bool,
    /// Other servers with the same file.
    mirrors: Vec<String>,
    /// `download`, or `torrent` for a torrent, whose id is below zero.
    kind: &'static str,
}

impl DownloadView {
    /// A torrent's row, beside the engine's downloads.
    fn torrent(row: crate::torrents::TorrentRow) -> Self {
        Self {
            id: row.id,
            url: row.address,
            file_name: Some(row.name),
            dest_dir: row.folder,
            final_path: None,
            size: Some(row.size).filter(|size| *size > 0),
            downloaded: row.done,
            state: row.state,
            error: row.error,
            description: None,
            resumable: true,
            added_at: row.added_at,
            completed_at: None,
            queue_id: None,
            category: None,
            part_of: None,
            adding_sound: false,
            checksum: None,
            checksum_matches: None,
            checking: false,
            finishing: None,
            unpack: None,
            rules_failed: None,
            converting: None,
            link_expired: false,
            awaiting_link: false,
            mirrors: Vec::new(),
            kind: "torrent",
        }
    }
}

/// A checksum as the window shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ChecksumView {
    /// Such as `SHA-256`.
    algorithm: &'static str,
    hex: String,
}

impl From<Checksum> for ChecksumView {
    fn from(checksum: Checksum) -> Self {
        Self {
            algorithm: checksum.algorithm.label(),
            hex: checksum.hex,
        }
    }
}

/// What someone typed in a checksum box isn't a checksum.
const NOT_A_CHECKSUM: &str = "That isn't a checksum Tributary can check. Paste the MD5, SHA-1, \
     SHA-256 or SHA-512 code the site gives for the file.";

/// Reads a checksum someone typed or pasted. Blank means none.
pub fn parse_checksum(text: Option<String>) -> Result<Option<Checksum>, String> {
    match blank_to_none(text) {
        None => Ok(None),
        Some(text) => Checksum::parse(&text)
            .map(Some)
            .ok_or_else(|| NOT_A_CHECKSUM.to_owned()),
    }
}

impl DownloadView {
    /// A video saved as two parts shows as one item: once its picture is done, the item
    /// says how its sound is getting on, so it can still be stopped, resumed or explained.
    fn with_sound(mut self, sound: Option<&Download>) -> Self {
        if let Some(sound) = sound
            && self.state == state_name(State::Completed)
            && sound.state != State::Completed
        {
            self.state = state_name(sound.state);
            self.error = sound
                .error
                .as_ref()
                .map(|problem| text!("the sound couldn't be saved: {problem}"));
        }
        self
    }
}

/// The sound of a video saved as two parts, while it's still apart from the picture.
fn sound_of(state: &AppState, id: DownloadId) -> Option<Download> {
    let companion = state.engine.get(id).ok()?.companion?;
    if companion.0 < id.0 {
        return None;
    }
    state.engine.get(companion).ok()
}

impl From<Download> for DownloadView {
    fn from(download: Download) -> Self {
        let link_expired = download.state == State::Failed
            && download
                .error
                .as_deref()
                .is_some_and(crate::refresh::link_expired);
        Self {
            id: download.id.0,
            url: download.url,
            file_name: download.file_name,
            dest_dir: download.dest_dir,
            final_path: download.final_path,
            size: download.size,
            downloaded: download.downloaded,
            state: state_name(download.state),
            error: download.error,
            description: download.description,
            resumable: download.ranged || download.is_stream,
            added_at: download.added_at,
            completed_at: download.completed_at,
            queue_id: download.queue.map(|queue| queue.0),
            category: download.category,
            // The picture is added first, so the sound is the later of the two.
            part_of: download
                .companion
                .filter(|companion| companion.0 < download.id.0)
                .map(|companion| companion.0),
            adding_sound: download
                .companion
                .is_some_and(|companion| companion.0 > download.id.0),
            checksum: download.checksum.map(ChecksumView::from),
            checksum_matches: download.checksum_matches,
            checking: false,
            finishing: None,
            unpack: None,
            rules_failed: None,
            converting: None,
            link_expired,
            awaiting_link: false,
            mirrors: download.mirrors,
            kind: "download",
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FileInfoView {
    file_name: String,
    size: Option<u64>,
    resumable: bool,
    is_web_page: bool,
    is_stream: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddRequest {
    url: String,
    pub(crate) dest_dir: Option<PathBuf>,
    file_name: Option<String>,
    description: Option<String>,
    #[serde(default)]
    pub(crate) paused: bool,
    pub(crate) queue_id: Option<i64>,
    category: Option<String>,
    username: Option<String>,
    password: Option<String>,
    #[serde(default)]
    remember_login: bool,
    /// Stands for a file captured from the browser, with its cookies.
    capture_token: Option<u64>,
    /// What the finished file's checksum should be, as typed or pasted.
    #[serde(default)]
    checksum: Option<String>,
    /// The parts of a stream. Only the app sets these, never the window.
    #[serde(skip)]
    parts: Option<Vec<Part>>,
    /// One of a page's gallery. Only the app sets this.
    #[serde(skip)]
    gallery: bool,
    /// What to do to a video once it's in. Only the app sets this.
    #[serde(skip)]
    finish_plan: Option<String>,
}

impl AddRequest {
    /// A download that goes straight into the list.
    pub fn from_captured(file: Captured) -> Self {
        let gallery = file.gallery;
        Self {
            url: file.url,
            dest_dir: file.folder,
            file_name: file.file_name,
            description: None,
            paused: false,
            queue_id: None,
            category: None,
            username: None,
            password: None,
            remember_login: false,
            capture_token: None,
            checksum: file.checksum,
            parts: None,
            gallery,
            finish_plan: None,
        }
    }

    /// One track of a video.
    pub fn for_track(
        url: String,
        folder: Option<PathBuf>,
        file_name: String,
        parts: Option<Vec<Part>>,
    ) -> Self {
        let file = Captured {
            url,
            file_name: Some(file_name),
            folder,
            ..Captured::default()
        };
        Self {
            parts,
            ..Self::from_captured(file)
        }
    }

    /// Saved to this queue rather than the main one, if one is given. For after `later`.
    pub fn in_queue(mut self, queue: Option<i64>) -> Self {
        self.queue_id = queue.or(self.queue_id);
        self
    }

    /// A video to finish in some way once it's in.
    pub fn with_finish_plan(mut self, plan: Option<String>) -> Self {
        self.finish_plan = plan;
        self
    }

    /// One of a page's gallery, whose folder isn't remembered as the last one used.
    pub fn in_gallery(mut self, gallery: bool) -> Self {
        self.gallery = gallery;
        self
    }

    /// The same, but saved to the main queue instead of starting.
    pub fn later(mut self) -> Self {
        self.paused = true;
        self.queue_id = Some(QueueId::MAIN.0);
        self
    }
}

/// A queue as the window sees it. Zero as an id means a new queue.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueView {
    id: i64,
    name: String,
    sync: bool,
    concurrency: u32,
    retries: u32,
    start_minute: Option<u16>,
    stop_minute: Option<u16>,
    days: u8,
    sync_minutes: u32,
    after: AfterAction,
    #[serde(default)]
    active: bool,
    #[serde(default)]
    files: Vec<i64>,
}

impl From<QueueInfo> for QueueView {
    fn from(info: QueueInfo) -> Self {
        let queue = info.queue;
        Self {
            id: queue.id.0,
            sync: queue.kind == QueueKind::Sync,
            concurrency: queue.concurrency,
            retries: queue.retries,
            start_minute: queue.start_minute,
            stop_minute: queue.stop_minute,
            days: queue.days,
            sync_minutes: queue.sync_minutes,
            after: AfterAction::parse(&queue.after_action),
            name: queue.name,
            active: info.active,
            files: info.files.iter().map(|id| id.0).collect(),
        }
    }
}

impl From<QueueView> for Queue {
    fn from(view: QueueView) -> Self {
        Self {
            id: QueueId(view.id),
            name: view.name,
            kind: if view.sync {
                QueueKind::Sync
            } else {
                QueueKind::Download
            },
            concurrency: view.concurrency.max(1),
            retries: view.retries,
            start_minute: view.start_minute,
            stop_minute: view.stop_minute,
            days: view.days,
            sync_minutes: view.sync_minutes.max(1),
            after_action: view.after.to_text(),
        }
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CategoryChoice {
    name: Option<String>,
    folder: PathBuf,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EditRequest {
    url: Option<String>,
    dest_dir: Option<PathBuf>,
    description: Option<String>,
}

fn text(error: impl ToString) -> String {
    error.to_string()
}

fn blank_to_none(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

#[tauri::command]
pub async fn list_downloads(
    app: AppHandle,
    state: Managed<'_, AppState>,
) -> Result<Vec<DownloadView>, String> {
    let downloads = state.engine.list().map_err(text)?;
    let sounds: Vec<Option<Download>> = downloads
        .iter()
        .map(|download| {
            let sound = download
                .companion
                .filter(|companion| companion.0 > download.id.0)?;
            downloads.iter().find(|other| other.id == sound).cloned()
        })
        .collect();
    let views = downloads
        .into_iter()
        .zip(sounds)
        .map(|(download, sound)| {
            let checking = state.is_checking(download.id.0);
            let finishing = state.finishing_label(download.id.0);
            let awaiting_link = state.awaiting_link().contains(download.id.0);
            let unpack = state.unpacking.view(
                download.id.0,
                finishing == Some(crate::unpacking::UNPACKING_LABEL),
            );
            let rules_failed = state.rules.failed(download.id.0);
            let converting = state.conversions.percent_for(download.id.0);
            DownloadView {
                converting,
                checking,
                finishing,
                unpack,
                rules_failed,
                awaiting_link,
                ..DownloadView::from(download).with_sound(sound.as_ref())
            }
        })
        .collect::<Vec<_>>();
    let mut views = views;
    views.extend(
        crate::torrents::rows(&app)
            .await
            .into_iter()
            .map(DownloadView::torrent),
    );
    Ok(views)
}

#[tauri::command]
pub async fn inspect_url(
    state: Managed<'_, AppState>,
    url: String,
    username: Option<String>,
    password: Option<String>,
    capture_token: Option<u64>,
) -> Result<FileInfoView, String> {
    let url = url.trim();
    let login = login_from(username, password).or_else(|| state.site_login_for(url));
    let headers = capture_token.map_or_else(Vec::new, |token| state.pending().headers(token));
    let info = state
        .engine
        .inspect(url, &headers, login)
        .await
        .map_err(text)?;
    Ok(FileInfoView {
        file_name: info.file_name,
        size: info.size,
        resumable: info.resumable,
        is_web_page: info.is_web_page,
        is_stream: media::is_stream(url, info.content_type.as_deref()),
    })
}

fn login_from(username: Option<String>, password: Option<String>) -> Option<Login> {
    let username = blank_to_none(username)?;
    Some(Login {
        username,
        password: password.unwrap_or_default(),
    })
}

/// The host of a URL, which is what a remembered login applies to.
fn host_of(url: &str) -> Option<String> {
    url::Url::parse(url).ok()?.host_str().map(str::to_owned)
}

/// Saves a login: the password in Credential Manager, the rest in the settings.
fn remember_site(state: &AppState, pattern: &str, login: &Login) -> Result<(), String> {
    secrets::store(&site_key(pattern), &login.username, &login.password).map_err(text)?;

    let mut settings = state.settings();
    settings.site_logins.retain(|site| site.pattern != pattern);
    settings.site_logins.push(SiteLogin {
        pattern: pattern.to_owned(),
        username: login.username.clone(),
    });
    settings.save(&state.settings_path).map_err(text)
}

/// Picks a category and folder for a file, from the category rules and settings.
fn choose_category(settings: &Settings, file_name: &str, url: &str) -> CategoryChoice {
    let found = match_category(&settings.categories, file_name, url);
    CategoryChoice {
        name: found.map(|category| category.name.clone()),
        folder: found
            .and_then(|category| category.folder.clone())
            .unwrap_or_else(|| settings.default_folder().to_owned()),
    }
}

#[tauri::command]
pub async fn suggest_category(
    state: Managed<'_, AppState>,
    file_name: String,
    url: String,
) -> Result<CategoryChoice, String> {
    Ok(choose_category(&state.settings(), &file_name, &url))
}

#[tauri::command]
pub async fn add_download(
    state: Managed<'_, AppState>,
    request: AddRequest,
) -> Result<i64, String> {
    // Checked first, so a mistake doesn't use up a capture and the cookies it came with.
    parse_checksum(request.checksum.clone())?;
    let headers = request
        .capture_token
        .and_then(|token| state.pending().take(token))
        .and_then(|files| files.into_iter().next())
        .map(|file| file.headers())
        .unwrap_or_default();
    add_download_now(&state, request, headers)
}

/// Looks for a checksum the site publishes beside a file.
#[tauri::command]
pub async fn find_checksum(
    state: Managed<'_, AppState>,
    url: String,
    file_name: Option<String>,
) -> Result<Option<ChecksumView>, String> {
    let url = url.trim();
    let from_address = url_file_name(url);
    let names = [
        file_name.as_deref().unwrap_or_default(),
        from_address.as_str(),
    ];
    Ok(state
        .engine
        .find_checksum(url, &names)
        .await
        .map(ChecksumView::from))
}

/// Sets the other servers a download's file can come from, one address a line. Only web
/// addresses are kept. A running download uses them the next time it starts.
#[tauri::command]
pub async fn set_mirrors(
    app: AppHandle,
    state: Managed<'_, AppState>,
    id: i64,
    mirrors: Vec<String>,
) -> Result<(), String> {
    state
        .engine
        .set_mirrors(DownloadId(id), &mirrors)
        .map_err(text)?;
    let _ = app.emit("queues-changed", ());
    Ok(())
}

/// Sets what a download's checksum should be, or none, and checks a finished file at once.
#[tauri::command]
pub async fn set_checksum(
    app: AppHandle,
    state: Managed<'_, AppState>,
    id: i64,
    checksum: Option<String>,
) -> Result<(), String> {
    let checksum = parse_checksum(checksum)?;
    state
        .engine
        .set_checksum(DownloadId(id), checksum.as_ref())
        .map_err(text)?;
    crate::check_checksum(&app, DownloadId(id));
    let _ = app.emit("queues-changed", ());
    Ok(())
}

/// Forgets a captured file the user decided against.
#[tauri::command]
pub async fn discard_capture(state: Managed<'_, AppState>, token: u64) -> Result<(), String> {
    state.pending().take(token);
    Ok(())
}

/// Adds the chosen files from a capture of several.
#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn add_batch(
    app: AppHandle,
    state: Managed<'_, AppState>,
    token: u64,
    urls: Vec<String>,
    dest_dir: Option<PathBuf>,
    queue_id: Option<i64>,
    paused: bool,
    gallery: Option<bool>,
) -> Result<usize, String> {
    let files = state
        .pending()
        .take(token)
        .ok_or(en!("these links have already been handled"))?;
    let (pages, files): (Vec<Captured>, Vec<Captured>) = files
        .into_iter()
        .filter(|file| urls.contains(&file.url))
        .partition(|file| file.page);

    // A page's pictures go through a queue of their own, a few at a time, rather than
    // hundreds starting at once.
    let together = gallery == Some(true) && !paused && !files.is_empty();
    let queue = if together {
        Some(page_media_queue(&state)?.0)
    } else {
        queue_id
    };

    let gallery = gallery == Some(true);
    let mut added = 0;
    let mut failed = None;
    for file in files {
        let headers = file.headers();
        let mut request = AddRequest::from_captured(file);
        request.dest_dir.clone_from(&dest_dir);
        request.queue_id = queue;
        request.paused = paused || together;
        request.gallery = gallery;
        match add_download_now(&state, request, headers) {
            Ok(_) => added += 1,
            Err(problem) => {
                failed = Some(problem);
                break;
            }
        }
    }
    // What was added waits paused, so it has to be started even if a later file failed.
    if let Some(queue) = queue.filter(|_| together && added > 0) {
        state.engine.start_queue(QueueId(queue)).map_err(text)?;
    }
    if let Some(problem) = failed {
        return Err(problem);
    }

    // Videos read from their pages are asked about one at a time, a little apart, so a
    // site isn't asked many times at once.
    added += pages.len();
    if !pages.is_empty() {
        let pages = pages
            .into_iter()
            .map(|mut page| {
                page.queue = queue_id;
                page.gallery = gallery;
                page
            })
            .collect();
        tauri::async_runtime::spawn(read_pages_in_turn(app, pages, dest_dir, paused));
    }
    Ok(added)
}

/// The queue a page's pictures go through. Made the first time it's needed.
pub const PAGE_MEDIA_QUEUE: &str = "Page media";
const PAGE_MEDIA_AT_ONCE: u32 = 4;

fn page_media_queue(state: &AppState) -> Result<QueueId, String> {
    if let Some(found) = state
        .engine
        .queues()
        .map_err(text)?
        .into_iter()
        .find(|info| info.queue.name == PAGE_MEDIA_QUEUE)
    {
        return Ok(found.queue.id);
    }
    let mut queue = Queue::new(PAGE_MEDIA_QUEUE);
    queue.concurrency = PAGE_MEDIA_AT_ONCE;
    state.engine.save_queue(&queue).map_err(text)
}

/// The pause between videos read from their pages.
const PAGE_PAUSE: std::time::Duration = std::time::Duration::from_secs(3);

/// Only one page is read at a time, however many galleries are being saved.
static PAGE_READING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Counts Stop All, so a gallery can tell it was asked to stop while it waited.
static STOPS: AtomicU64 = AtomicU64::new(0);

/// Why some pages were left unread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unread {
    /// Nothing was left.
    Nothing,
    /// yt-dlp isn't installed, so no page could be read.
    NoYtDlp(usize),
    /// Stop All was pressed.
    Stopped(usize),
}

/// Reads each video's page in turn and saves its best quality. Whatever couldn't be saved,
/// such as a video that needs a login, is told in one message at the end.
pub(crate) async fn read_pages_in_turn(
    app: AppHandle,
    pages: Vec<Captured>,
    folder: Option<PathBuf>,
    later: bool,
) {
    let total = pages.len();
    let stops = STOPS.load(Ordering::SeqCst);
    let mut refused = Vec::new();
    let mut unread = Unread::Nothing;
    for (index, mut file) in pages.into_iter().enumerate() {
        let left = total - index;
        let _turn = PAGE_READING.lock().await;
        if STOPS.load(Ordering::SeqCst) != stops {
            unread = Unread::Stopped(left);
            break;
        }
        file.folder.clone_from(&folder);
        let address = file.url.clone();
        match crate::video::save_best(&app, file, later).await {
            Err(problem) if problem == crate::ytdlp::MISSING => {
                unread = Unread::NoYtDlp(left);
                break;
            }
            Err(problem) => refused.push(format!("{address}: {problem}")),
            Ok(_) => {}
        }
        let _ = app.emit("queues-changed", ());
        // The pause is part of the turn, so another gallery waits for it too.
        if left > 1 {
            tokio::time::sleep(PAGE_PAUSE).await;
        }
    }
    let _ = app.emit("queues-changed", ());
    if let Some(message) = refused_summary(total, &refused, unread) {
        let _ = app.emit("video-problem", message);
    }
}

/// One message for the videos that couldn't be saved, naming a few, and for any left unread.
fn refused_summary(total: usize, refused: &[String], unread: Unread) -> Option<String> {
    let mut parts = Vec::new();
    if !refused.is_empty() {
        const NAMED: usize = 5;
        let mut message = format!(
            "{} of {total} videos couldn't be saved:\n{}",
            refused.len(),
            refused
                .iter()
                .take(NAMED)
                .cloned()
                .collect::<Vec<_>>()
                .join("\n")
        );
        if refused.len() > NAMED {
            message.push_str(&format!("\nand {} more", refused.len() - NAMED));
        }
        parts.push(message);
    }
    match unread {
        Unread::Nothing => {}
        Unread::NoYtDlp(1) => parts.push(text!(
            "yt-dlp is needed to read videos from their pages (Options > Video can install it). 1 video was not read."
        )),
        Unread::NoYtDlp(count) => parts.push(text!(
            "yt-dlp is needed to read videos from their pages (Options > Video can install it). {count} videos were not read."
        )),
        Unread::Stopped(1) => parts.push(text!("Stopped before reading 1 video.")),
        Unread::Stopped(count) => parts.push(text!("Stopped before reading {count} videos.")),
    }
    (!parts.is_empty()).then(|| parts.join("\n\n"))
}

/// Where the browser extension is installed, for the setup instructions.
#[tauri::command]
pub async fn extension_folder(app: AppHandle) -> Result<PathBuf, String> {
    let folder = app.path().resource_dir().map_err(text)?;
    Ok(system::plain_path(&folder.join("extension")))
}

/// A link dropped on the drop target.
#[tauri::command]
pub async fn add_dropped_link(app: AppHandle, url: String) -> Result<(), String> {
    let file = Captured {
        url: url.trim().to_owned(),
        ..Captured::default()
    };
    crate::capture::receive(&app, vec![file], false)
}

/// Adds a download from any source, using the saved rules and logins.
pub fn add_download_now(
    state: &AppState,
    request: AddRequest,
    headers: Vec<(String, String)>,
) -> Result<i64, String> {
    let url = request.url.trim().to_owned();
    let file_name = blank_to_none(request.file_name);
    let checksum = parse_checksum(request.checksum)?;

    // A download added without a dialog is sorted by its address alone.
    let name_for_rules = file_name.clone().unwrap_or_else(|| url_file_name(&url));
    let chosen = choose_category(&state.settings(), &name_for_rules, &url);
    let category = blank_to_none(request.category).or(chosen.name);
    let dest_dir = request
        .dest_dir
        .filter(|folder| !folder.as_os_str().is_empty())
        .unwrap_or(chosen.folder);

    let typed_login = login_from(request.username, request.password);
    if let (true, Some(login), Some(host)) = (request.remember_login, &typed_login, host_of(&url)) {
        remember_site(state, &host, login)?;
    }
    let login = typed_login.or_else(|| state.site_login_for(&url));

    let id = state
        .engine
        .add(NewDownload {
            url: url.clone(),
            dest_dir: dest_dir.clone(),
            file_name,
            description: blank_to_none(request.description),
            headers,
            paused: request.paused,
            queue: request.queue_id.map(QueueId),
            category,
            login,
            parts: request.parts,
            checksum,
            finish_plan: request.finish_plan,
            mirrors: Vec::new(),
        })
        .map_err(text)?;

    let mut settings = state.settings();
    settings.remember_url(&url);
    if remembers_folder(
        &dest_dir,
        &crate::video::sound_folder(&state.settings_path),
        request.gallery,
    ) {
        settings.last_folder = Some(dest_dir);
    }
    settings.save(&state.settings_path).map_err(text)?;
    Ok(id.0)
}

/// Whether a download's folder becomes the one offered next time. A video's hidden sound
/// folder never does, and a gallery's folder, named after its page, doesn't either.
fn remembers_folder(dest_dir: &Path, sound_folder: &Path, gallery: bool) -> bool {
    !gallery && dest_dir != sound_folder
}

/// The part of a URL's path after the last slash, ignoring any query.
fn url_file_name(url: &str) -> String {
    url.split(['?', '#'])
        .next()
        .and_then(|path| path.rsplit('/').next())
        .unwrap_or_default()
        .to_owned()
}

#[tauri::command]
pub async fn list_queues(state: Managed<'_, AppState>) -> Result<Vec<QueueView>, String> {
    let queues = state.engine.queues().map_err(text)?;
    Ok(queues.into_iter().map(QueueView::from).collect())
}

#[tauri::command]
pub async fn save_queue(state: Managed<'_, AppState>, queue: QueueView) -> Result<i64, String> {
    let id = state.engine.save_queue(&queue.into()).map_err(text)?;
    state.update_wake_timer();
    Ok(id.0)
}

#[tauri::command]
pub async fn delete_queue(state: Managed<'_, AppState>, id: i64) -> Result<(), String> {
    state.engine.delete_queue(QueueId(id)).await.map_err(text)?;
    state.update_wake_timer();
    Ok(())
}

#[tauri::command]
pub async fn start_queue(state: Managed<'_, AppState>, id: i64) -> Result<(), String> {
    state.engine.start_queue(QueueId(id)).map_err(text)
}

#[tauri::command]
pub async fn stop_queue(state: Managed<'_, AppState>, id: i64) -> Result<(), String> {
    state.engine.stop_queue(QueueId(id)).await.map_err(text)
}

#[tauri::command]
pub async fn set_download_queue(
    state: Managed<'_, AppState>,
    id: i64,
    queue_id: Option<i64>,
) -> Result<(), String> {
    // A video's sound goes wherever its picture goes.
    if let Some(sound) = sound_of(&state, DownloadId(id)) {
        state
            .engine
            .set_queue(sound.id, queue_id.map(QueueId))
            .map_err(text)?;
    }
    state
        .engine
        .set_queue(DownloadId(id), queue_id.map(QueueId))
        .map_err(text)
}

#[tauri::command]
pub async fn reorder_queue(state: Managed<'_, AppState>, ids: Vec<i64>) -> Result<(), String> {
    let ids: Vec<DownloadId> = ids.into_iter().map(DownloadId).collect();
    state.engine.reorder_queue(&ids).map_err(text)
}

#[tauri::command]
pub async fn cancel_shutdown() -> Result<(), String> {
    after_queue::cancel_shutdown().map_err(text)
}

#[tauri::command]
pub async fn pause_download(
    app: AppHandle,
    state: Managed<'_, AppState>,
    id: i64,
) -> Result<(), String> {
    if crate::torrents::torrent_of(id).is_some() {
        return crate::torrents::pause(&app, id).await;
    }
    if let Some(sound) = sound_of(&state, DownloadId(id))
        && sound.state == State::Running
    {
        state.engine.pause(sound.id).await.map_err(text)?;
    }
    let picture = state.engine.get(DownloadId(id)).map_err(text)?;
    if picture.state == State::Running {
        state.engine.pause(DownloadId(id)).await.map_err(text)?;
    }
    Ok(())
}

#[tauri::command]
pub async fn resume_download(
    app: AppHandle,
    state: Managed<'_, AppState>,
    id: i64,
) -> Result<(), String> {
    if crate::torrents::torrent_of(id).is_some() {
        return crate::torrents::resume(&app, id).await;
    }
    state.attach_site_logins();
    // A video saved as two parts carries on with whichever part isn't finished.
    let picture = state.engine.get(DownloadId(id)).map_err(text)?;
    if let Some(sound) = sound_of(&state, picture.id)
        && sound.state != State::Completed
    {
        state.engine.resume(sound.id, &[]).map_err(text)?;
        if picture.state == State::Completed {
            return Ok(());
        }
    }
    state.engine.resume(picture.id, &[]).map_err(text)
}

/// Gives a download a login and tries it again.
#[tauri::command]
pub async fn login_and_resume(
    state: Managed<'_, AppState>,
    id: i64,
    username: String,
    password: String,
    remember: bool,
) -> Result<(), String> {
    let download = state.engine.get(DownloadId(id)).map_err(text)?;
    let login = Login { username, password };

    if remember && let Some(host) = host_of(&download.url) {
        remember_site(&state, &host, &login)?;
    }
    state.engine.set_login(DownloadId(id), login);
    state.engine.resume(DownloadId(id), &[]).map_err(text)
}

#[tauri::command]
pub async fn save_site_login(
    state: Managed<'_, AppState>,
    pattern: String,
    username: String,
    password: String,
) -> Result<(), String> {
    remember_site(&state, pattern.trim(), &Login { username, password })?;
    state.attach_site_logins();
    Ok(())
}

#[tauri::command]
pub async fn delete_site_login(
    state: Managed<'_, AppState>,
    pattern: String,
) -> Result<(), String> {
    secrets::delete(&site_key(&pattern));
    let mut settings = state.settings();
    settings.site_logins.retain(|site| site.pattern != pattern);
    settings.save(&state.settings_path).map_err(text)
}

#[tauri::command]
pub async fn set_proxy_password(
    state: Managed<'_, AppState>,
    password: String,
) -> Result<(), String> {
    let username = state.settings().proxy_username.clone();
    secrets::store(PROXY_KEY, &username, &password).map_err(text)?;
    let settings = state.settings().clone();
    apply_to_engine(&state.engine, &settings).map_err(text)
}

#[tauri::command]
pub async fn play_sound(path: String) -> Result<bool, String> {
    Ok(scanner::play_sound(&path))
}

#[tauri::command]
pub async fn export_data(state: Managed<'_, AppState>, path: PathBuf) -> Result<usize, String> {
    let settings = state.settings().clone();
    data::export_to(&path, &state.engine, &settings)
}

#[tauri::command]
pub async fn import_data(state: Managed<'_, AppState>, path: PathBuf) -> Result<usize, String> {
    let (imported, added) = data::import_from(&path, &state.engine)?;
    apply_to_engine(&state.engine, &imported).map_err(text)?;
    imported.save(&state.settings_path).map_err(text)?;
    *state.settings() = imported;
    Ok(added)
}

#[tauri::command]
pub async fn stop_all(state: Managed<'_, AppState>) -> Result<(), String> {
    state.stop_all().await.map_err(text)
}

#[tauri::command]
pub async fn remove_download(
    app: AppHandle,
    state: Managed<'_, AppState>,
    id: i64,
    delete_file: bool,
) -> Result<(), String> {
    if crate::torrents::torrent_of(id).is_some() {
        return crate::torrents::remove(&app, id, delete_file).await;
    }
    // A video's sound goes with it. While it waits in Tributary's own folder, its file is
    // only a working file, so it goes too.
    if let Some(sound) = sound_of(&state, DownloadId(id)) {
        let working = sound.dest_dir == crate::video::sound_folder(&state.settings_path);
        state
            .engine
            .remove(sound.id, delete_file || working)
            .await
            .map_err(text)?;
    }
    state
        .engine
        .remove(DownloadId(id), delete_file)
        .await
        .map_err(text)?;
    state.unpacking.forget(id);
    state.rules.forget(id);
    Ok(())
}

#[tauri::command]
pub async fn edit_download(
    state: Managed<'_, AppState>,
    id: i64,
    edit: EditRequest,
) -> Result<(), String> {
    state
        .engine
        .edit(
            DownloadId(id),
            DownloadEdit {
                url: blank_to_none(edit.url),
                dest_dir: edit
                    .dest_dir
                    .filter(|folder| !folder.as_os_str().is_empty()),
                description: edit.description,
            },
        )
        .map_err(text)
}

/// The finished file of a download, confirming it still exists.
fn finished_file(state: &AppState, id: i64) -> Result<PathBuf, String> {
    let download = state.engine.get(DownloadId(id)).map_err(text)?;
    download
        .final_path
        .filter(|path| Path::new(path).exists())
        .ok_or_else(|| text!("the file is no longer there"))
}

#[tauri::command]
pub async fn open_file(
    app: AppHandle,
    state: Managed<'_, AppState>,
    id: i64,
) -> Result<(), String> {
    // A torrent can hold many files, so its folder is what's opened.
    let path = match crate::torrents::torrent_of(id) {
        Some(_) => crate::torrents::folder_of(&app, id).await?,
        None => finished_file(&state, id)?,
    };
    app.opener()
        .open_path(path.to_string_lossy(), None::<&str>)
        .map_err(text)
}

#[tauri::command]
pub async fn show_in_folder(
    app: AppHandle,
    state: Managed<'_, AppState>,
    id: i64,
) -> Result<(), String> {
    if crate::torrents::torrent_of(id).is_some() {
        let folder = crate::torrents::folder_of(&app, id).await?;
        return app
            .opener()
            .open_path(folder.to_string_lossy(), None::<&str>)
            .map_err(text);
    }
    let download = state.engine.get(DownloadId(id)).map_err(text)?;
    match finished_file(&state, id) {
        Ok(path) => app.opener().reveal_item_in_dir(path).map_err(text),
        Err(_) => app
            .opener()
            .open_path(download.dest_dir.to_string_lossy(), None::<&str>)
            .map_err(text),
    }
}

/// The window has started listening, so it's given whatever arrived while it loaded.
#[tauri::command]
pub async fn window_ready(state: Managed<'_, AppState>) -> Result<Vec<CaptureEvent>, String> {
    Ok(state.pending().window_ready())
}

/// Starts dragging finished files to another app. This takes ids rather than paths, so
/// the window can only ever offer files that this app downloaded.
#[tauri::command]
pub async fn drag_files(
    app: AppHandle,
    window: Window,
    state: Managed<'_, AppState>,
    ids: Vec<i64>,
) -> Result<(), String> {
    let files: Vec<PathBuf> = ids
        .into_iter()
        .filter_map(|id| finished_file(&state, id).ok())
        .collect();
    if files.is_empty() {
        return Err(text!("the file is no longer there"));
    }

    let (finished, result) = oneshot::channel();
    app.run_on_main_thread(move || {
        let _ = finished.send(system::drag_out(&window, files));
    })
    .map_err(text)?;
    result.await.map_err(text)?
}

/// The language the app speaks: with `chosen`, the one it would speak if that were chosen in
/// Options (empty for Windows' own), or else the one it speaks now.
#[tauri::command]
pub fn app_language(chosen: Option<String>) -> String {
    match chosen {
        Some(chosen) => {
            crate::messages::pick_language(&chosen, &crate::messages::windows_languages())
        }
        None => crate::messages::language(),
    }
}

#[tauri::command]
pub async fn get_settings(state: Managed<'_, AppState>) -> Result<Settings, String> {
    Ok(state.settings().clone())
}

#[tauri::command]
pub async fn save_settings(
    app: AppHandle,
    state: Managed<'_, AppState>,
    mut settings: Settings,
) -> Result<(), String> {
    settings.connections = settings.connections.clamp(MIN_CONNECTIONS, MAX_CONNECTIONS);
    // Only the phone's own switch changes these, so Options open meanwhile can't undo it.
    {
        let current = state.settings_snapshot();
        settings.phone_enabled = current.phone_enabled;
        settings.phone_token = current.phone_token;
        settings.phone_port = current.phone_port;
        settings.rpc_enabled = current.rpc_enabled;
        settings.rpc_port = current.rpc_port;
        settings.rpc_secret = current.rpc_secret;
        settings.rpc_home_network = current.rpc_home_network;
    }

    let autolaunch = app.autolaunch();
    if autolaunch.is_enabled().unwrap_or(false) != settings.start_with_windows {
        let changed = if settings.start_with_windows {
            autolaunch.enable()
        } else {
            autolaunch.disable()
        };
        changed.map_err(text)?;
    }

    // Applied first, so a bad proxy address is refused before anything is saved.
    apply_to_engine(&state.engine, &settings).map_err(text)?;
    settings.save(&state.settings_path).map_err(text)?;
    crate::apply_language(&app, &settings.language);
    let show_drop_target = settings.show_drop_target;
    *state.settings() = settings;
    crate::sync_drop_target(&app, show_drop_target);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn download(id: i64, state: State, companion: Option<i64>) -> Download {
        Download {
            id: DownloadId(id),
            url: String::new(),
            dest_dir: PathBuf::new(),
            file_name: None,
            headers: Vec::new(),
            size: None,
            etag: None,
            last_modified: None,
            ranged: true,
            state,
            error: None,
            final_path: None,
            downloaded: 0,
            description: None,
            added_at: 0,
            completed_at: None,
            part_dir: None,
            queue: None,
            category: None,
            replace_on_finish: false,
            is_stream: false,
            parts_done: 0,
            companion: companion.map(DownloadId),
            checksum: None,
            checksum_matches: None,
            finish_plan: None,
            mirrors: Vec::new(),
        }
    }

    #[test]
    fn a_videos_sound_is_marked_as_part_of_it() {
        let picture = DownloadView::from(download(7, State::Running, Some(8)));
        let sound = DownloadView::from(download(8, State::Running, Some(7)));
        let alone = DownloadView::from(download(9, State::Running, None));

        assert_eq!((picture.part_of, picture.adding_sound), (None, true));
        assert_eq!((sound.part_of, sound.adding_sound), (Some(7), false));
        assert_eq!((alone.part_of, alone.adding_sound), (None, false));
    }

    #[test]
    fn a_finished_picture_says_how_its_sound_is_getting_on() {
        let picture = || DownloadView::from(download(7, State::Completed, Some(8)));

        let running = picture().with_sound(Some(&download(8, State::Running, Some(7))));
        assert_eq!(running.state, "running");

        let stopped = picture().with_sound(Some(&download(8, State::Paused, Some(7))));
        assert_eq!(stopped.state, "paused", "so it can be resumed");

        let mut broken = download(8, State::Failed, Some(7));
        broken.error = Some("the server answered 403 Forbidden".to_owned());
        let failed = picture().with_sound(Some(&broken));
        assert_eq!(failed.state, "failed");
        assert_eq!(
            failed.error.as_deref(),
            Some("the sound couldn't be saved: the server answered 403 Forbidden")
        );

        let both = picture().with_sound(Some(&download(8, State::Completed, Some(7))));
        assert_eq!(
            (both.state, both.adding_sound),
            ("completed", true),
            "waiting to be joined"
        );
    }

    #[test]
    fn a_picture_still_downloading_shows_itself() {
        let picture = DownloadView::from(download(7, State::Running, Some(8)));
        let shown = picture.with_sound(Some(&download(8, State::Failed, Some(7))));
        assert_eq!(shown.state, "running");
    }

    #[test]
    fn videos_that_could_not_be_saved_are_told_in_one_message() {
        assert_eq!(refused_summary(4, &[], Unread::Nothing), None);

        let two = [
            "https://x.test/reel/1/: needs a login".to_owned(),
            "https://x.test/reel/2/: protected".to_owned(),
        ];
        assert_eq!(
            refused_summary(4, &two, Unread::Nothing).as_deref(),
            Some(
                "2 of 4 videos couldn't be saved:\nhttps://x.test/reel/1/: needs a login\nhttps://x.test/reel/2/: protected"
            )
        );

        let many: Vec<String> = (1..=8)
            .map(|index| format!("https://x.test/reel/{index}/: needs a login"))
            .collect();
        let message = refused_summary(10, &many, Unread::Nothing).unwrap();
        assert!(message.starts_with("8 of 10 videos couldn't be saved:"));
        assert!(
            message.contains("reel/5/") && !message.contains("reel/6/"),
            "only a few are named"
        );
        assert!(message.ends_with("and 3 more"));
    }

    #[test]
    fn a_missing_yt_dlp_is_told_once_with_the_videos_left_unread() {
        let message = refused_summary(5, &[], Unread::NoYtDlp(5)).unwrap();
        assert!(message.contains("yt-dlp is needed") && message.contains("Options > Video"));
        assert!(message.contains("5 videos were not read"));
        let one = refused_summary(5, &[], Unread::NoYtDlp(1)).unwrap();
        assert!(one.contains("1 video was not read"));
    }

    #[test]
    fn a_stopped_gallery_says_what_was_left_unread() {
        let failed = ["https://x.test/reel/1/: needs a login".to_owned()];
        let message = refused_summary(4, &failed, Unread::Stopped(2)).unwrap();
        assert!(message.starts_with("1 of 4 videos couldn't be saved:"));
        assert!(message.ends_with("Stopped before reading 2 videos."));
    }

    #[test]
    fn the_sound_folder_and_galleries_are_not_remembered_as_the_last_folder() {
        let sound = Path::new("C:/data/sound");
        assert!(remembers_folder(Path::new("D:/Downloads"), sound, false));
        assert!(!remembers_folder(sound, sound, false));
        assert!(!remembers_folder(
            Path::new("D:/Downloads/Page"),
            sound,
            true
        ));
    }

    #[test]
    fn blank_text_counts_as_nothing() {
        assert_eq!(blank_to_none(None), None);
        assert_eq!(blank_to_none(Some("   ".to_owned())), None);
        assert_eq!(blank_to_none(Some(" a ".to_owned())).as_deref(), Some("a"));
    }

    #[test]
    fn file_names_come_from_the_url_path() {
        assert_eq!(url_file_name("https://x.test/a/song.mp3?t=1#x"), "song.mp3");
        assert_eq!(url_file_name("https://x.test/"), "");
    }

    #[test]
    fn a_category_folder_wins_over_the_default() {
        let mut settings = Settings {
            download_dir: PathBuf::from(r"C:\Downloads"),
            ..Settings::default()
        };
        if let Some(music) = settings.categories.iter_mut().find(|c| c.name == "Music") {
            music.folder = Some(PathBuf::from(r"D:\Music"));
        }

        let song = choose_category(&settings, "a.mp3", "https://x.test/a.mp3");
        assert_eq!(song.name.as_deref(), Some("Music"));
        assert_eq!(song.folder, PathBuf::from(r"D:\Music"));

        let other = choose_category(&settings, "a.xyz", "https://x.test/a.xyz");
        assert_eq!(other.name, None);
        assert_eq!(other.folder, PathBuf::from(r"C:\Downloads"));
    }

    #[test]
    fn queues_keep_their_settings_through_the_window() {
        let json = r#"{ "id": 3, "name": "Night", "sync": true, "concurrency": 0, "retries": 2,
            "startMinute": 60, "stopMinute": null, "days": 31, "syncMinutes": 0,
            "after": { "shutdown": true } }"#;
        let view: QueueView = serde_json::from_str(json).unwrap();
        let queue = Queue::from(view);

        assert_eq!(queue.id, QueueId(3));
        assert_eq!(queue.kind, QueueKind::Sync);
        assert_eq!(
            queue.concurrency, 1,
            "a queue must be able to run something"
        );
        assert_eq!(queue.sync_minutes, 1);
        assert!(AfterAction::parse(&queue.after_action).shutdown);
    }

    #[test]
    fn a_requests_optional_fields_can_be_left_out() {
        let request: AddRequest = serde_json::from_str(r#"{ "url": "http://x.test/a" }"#).unwrap();
        assert_eq!(request.url, "http://x.test/a");
        assert!(!request.paused);
    }
}
