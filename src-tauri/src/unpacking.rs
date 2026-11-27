//! Unpacks archives once they've downloaded: on its own when a download finishes, or
//! when asked from the list. See `crates/archive` for how it's kept safe.
//!
//! A split archive waits until every part in the list has finished. A file with a
//! checksum waits for its check, and isn't unpacked if it doesn't match. Passwords are
//! kept in Credential Manager, with which one opened an archive from each site, so it's
//! tried first next time. What happened to each download is kept in `unpacked.json`.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use engine::{Download, DownloadId, State};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State as Managed};
use tauri_plugin_opener::OpenerExt;

use crate::commands::AppState;
use crate::secrets;

/// Where the password list is kept in Credential Manager.
const PASSWORDS_KEY: &str = "archive-passwords";

/// The password list's key. A copy run with a data folder of its own, as the tests run,
/// keeps a list of its own too, so it never touches the real one.
fn passwords_key() -> String {
    use sha2::{Digest, Sha256};
    match std::env::var_os("TRIBUTARY_DATA_DIR") {
        Some(folder) => {
            let hash = Sha256::digest(folder.to_string_lossy().as_bytes());
            let short: String = hash
                .iter()
                .take(6)
                .map(|byte| format!("{byte:02x}"))
                .collect();
            format!("{PASSWORDS_KEY}/{short}")
        }
        None => PASSWORDS_KEY.to_owned(),
    }
}

/// How deep archives inside archives are unpacked.
const MAX_NESTING: u32 = 2;

/// What unpacking a download came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Outcome {
    Done,
    Failed,
    /// No saved password fitted, or there were none.
    NeedsPassword,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Record {
    pub outcome: Outcome,
    /// Where it was unpacked to.
    pub folder: Option<PathBuf>,
    /// Why it couldn't be, in the app's words.
    pub problem: Option<String>,
    pub files: usize,
    /// Entries left out because they weren't safe.
    pub left_out: usize,
}

/// How a download's unpacking looks in the list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnpackView {
    /// `unpacking`, `done`, `failed` or `needsPassword`.
    pub state: &'static str,
    pub folder: Option<PathBuf>,
    pub problem: Option<String>,
    pub files: usize,
    pub left_out: usize,
}

/// The passwords, and which one opened an archive from each site.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Passwords {
    list: Vec<String>,
    #[serde(default)]
    sites: HashMap<String, String>,
}

impl Passwords {
    fn load() -> Self {
        secrets::read(&passwords_key())
            .and_then(|(_, text)| serde_json::from_str(&text).ok())
            .unwrap_or_default()
    }

    fn save(&self) -> Result<(), String> {
        if self.list.is_empty() && self.sites.is_empty() {
            secrets::delete(&passwords_key());
            return Ok(());
        }
        let text = serde_json::to_string(self).map_err(|error| error.to_string())?;
        secrets::store(&passwords_key(), "Tributary", &text)
            .map_err(|_| text!("the password list is too long to keep; take some out"))
    }

    /// The passwords to try for a site: the one that worked there before first.
    fn for_site(&self, site: Option<&str>) -> Vec<String> {
        let mut order = Vec::new();
        if let Some(known) = site.and_then(|site| self.sites.get(site)) {
            order.push(known.clone());
        }
        for password in &self.list {
            if !order.contains(password) {
                order.push(password.clone());
            }
        }
        order
    }
}

/// The unpacking going on, and what's been unpacked.
pub struct Unpacking {
    path: PathBuf,
    records: Mutex<HashMap<i64, Record>>,
    /// The first parts being unpacked now.
    running: Mutex<HashSet<PathBuf>>,
    /// Set when the app closes, which stops unpacking cleanly.
    stop: Arc<AtomicBool>,
}

impl Unpacking {
    pub fn open(path: PathBuf) -> Self {
        let records = fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        Self {
            path,
            records: Mutex::new(records),
            running: Mutex::default(),
            stop: Arc::default(),
        }
    }

    fn records(&self) -> MutexGuard<'_, HashMap<i64, Record>> {
        self.records.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn running(&self) -> MutexGuard<'_, HashSet<PathBuf>> {
        self.running.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn save(&self, records: &HashMap<i64, Record>) {
        let saved = serde_json::to_string(records)
            .map_err(std::io::Error::other)
            .and_then(|text| {
                let temporary = self.path.with_extension("json.new");
                fs::write(&temporary, text)?;
                fs::rename(&temporary, &self.path)
            });
        if let Err(error) = saved {
            eprintln!("could not save what was unpacked: {error}");
        }
    }

    fn record(&self, ids: &[i64], record: &Record) {
        let mut records = self.records();
        for id in ids {
            records.insert(*id, record.clone());
        }
        self.save(&records);
    }

    /// Forgets a download that's gone from the list.
    pub fn forget(&self, id: i64) {
        let mut records = self.records();
        if records.remove(&id).is_some() {
            self.save(&records);
        }
    }

    /// Stops any unpacking, as the app closes.
    pub fn stop_all(&self) {
        self.stop.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// How a download's unpacking looks in the list.
    pub fn view(&self, id: i64, unpacking_now: bool) -> Option<UnpackView> {
        if unpacking_now {
            return Some(UnpackView {
                state: "unpacking",
                folder: None,
                problem: None,
                files: 0,
                left_out: 0,
            });
        }
        let records = self.records();
        let record = records.get(&id)?;
        Some(UnpackView {
            state: match record.outcome {
                Outcome::Done => "done",
                Outcome::Failed => "failed",
                Outcome::NeedsPassword => "needsPassword",
            },
            folder: record.folder.clone(),
            problem: record.problem.clone(),
            files: record.files,
            left_out: record.left_out,
        })
    }
}

/// What the window hears when unpacking ends.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct FinishedPayload {
    id: i64,
    outcome: Outcome,
    name: String,
    problem: Option<String>,
    /// Asked for from the list, rather than done on its own, so a failure is said aloud.
    asked: bool,
}

/// The list says this while an archive is being unpacked.
pub const UNPACKING_LABEL: &str = en!("Unpacking…");

/// Where a download's file is, or will be once it's finished.
fn file_of(download: &Download) -> Option<PathBuf> {
    download.final_path.clone().or_else(|| {
        download
            .file_name
            .as_ref()
            .map(|name| download.dest_dir.join(name))
    })
}

fn name_of(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The downloads in the list that make up the same archive as `path`, itself included.
fn members<'a>(downloads: &'a [Download], path: &Path) -> Vec<&'a Download> {
    let folder = path.parent();
    let name = name_of(path);
    downloads
        .iter()
        .filter(|download| {
            let Some(other) = file_of(download) else {
                return false;
            };
            let other_name = name_of(&other);
            other.parent() == folder
                && (other_name == name || archive::same_set(&name, &other_name))
        })
        .collect()
}

/// The first part of the archive `path` belongs to, on disk.
fn first_part(path: &Path) -> Option<PathBuf> {
    let name = name_of(path);
    if archive::is_first_part(&name) {
        return Some(path.to_path_buf());
    }
    let folder = path.parent()?;
    fs::read_dir(folder)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .find(|candidate| {
            let other = name_of(candidate);
            archive::is_first_part(&other) && archive::same_set(&other, &name)
        })
}

/// Called when a download has finished, and after its checksum check. Unpacks it if
/// it's an archive and everything it needs is ready.
pub fn after_download(app: &AppHandle, id: DownloadId) {
    let state = app.state::<AppState>();
    if !state.settings_snapshot().unpack_enabled {
        return;
    }
    let Ok(downloads) = state.engine.list() else {
        return;
    };
    let Some(download) = downloads.iter().find(|download| download.id == id) else {
        return;
    };
    let Some(path) = download.final_path.clone() else {
        return;
    };
    if !archive::is_archive(&name_of(&path)) {
        return;
    }

    let parts = members(&downloads, &path);
    let ready = parts.iter().all(|part| {
        part.state == State::Completed
            && part.checksum_matches != Some(false)
            && !state.is_checking(part.id.0)
    });
    if !ready {
        return;
    }
    let ids: Vec<i64> = parts.iter().map(|part| part.id.0).collect();
    // Unpacked once is enough; Unpack in the list does it again on purpose.
    if ids
        .iter()
        .any(|id| state.unpacking.records().contains_key(id))
    {
        return;
    }
    let Some(first) = first_part(&path) else {
        return;
    };
    let site = url::Url::parse(&download.url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned));
    start(app, first, ids, None, false, site, false);
}

/// Unpacks an archive in the background, then lets the rules that wait for it run.
fn start(
    app: &AppHandle,
    first: PathBuf,
    ids: Vec<i64>,
    password: Option<String>,
    remember: bool,
    site: Option<String>,
    asked: bool,
) {
    let state = app.state::<AppState>();
    if !state.unpacking.running().insert(first.clone()) {
        return;
    }
    for id in &ids {
        state.start_joining(*id, UNPACKING_LABEL);
    }
    let _ = app.emit("queues-changed", ());

    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<AppState>();
        let record = run(&app, &first, &ids, password, remember, site, asked);
        state.unpacking.running().remove(&first);
        for id in &ids {
            state.finish_joining(*id);
        }
        if let Some(record) = &record {
            let _ = app.emit(
                "unpack-finished",
                FinishedPayload {
                    id: ids.first().copied().unwrap_or_default(),
                    outcome: record.outcome,
                    name: name_of(&first),
                    problem: record.problem.clone(),
                    asked,
                },
            );
            for id in &ids {
                crate::rules_after::settled(&app, DownloadId(*id));
            }
        }
        let _ = app.emit("queues-changed", ());
    });
}

/// Unpacks an archive here and now, and records how it went. `None` when it's to be
/// tried again later: unpacking on its own, a part not there yet only means it hasn't
/// been added yet, and the part finishing later starts it again. Asked for, it's said.
fn run(
    app: &AppHandle,
    first: &Path,
    ids: &[i64],
    password: Option<String>,
    remember: bool,
    site: Option<String>,
    asked: bool,
) -> Option<Record> {
    let state = app.state::<AppState>();
    let settings = state.settings_snapshot();
    let mut saved = Passwords::load();
    let passwords = match &password {
        Some(given) => vec![given.clone()],
        None => saved.for_site(site.as_deref()),
    };

    let result = unpack_with_nested(first, &settings, &passwords, &state.unpacking.stop, 0);
    if !asked && matches!(result, Err(archive::Error::MissingPart(_))) {
        return None;
    }
    let record = match result {
        Ok(done) => {
            if let Some(opened) = &done.password {
                let mut changed = false;
                if remember && !saved.list.contains(opened) {
                    saved.list.push(opened.clone());
                    changed = true;
                }
                if let Some(site) = &site
                    && saved.sites.get(site) != Some(opened)
                {
                    saved.sites.insert(site.clone(), opened.clone());
                    changed = true;
                }
                if changed {
                    let _ = saved.save();
                }
            }
            Record {
                outcome: Outcome::Done,
                folder: Some(done.folder),
                problem: None,
                files: done.files,
                left_out: done.left_out,
            }
        }
        Err(archive::Error::NeedsPassword | archive::Error::WrongPassword) => Record {
            outcome: Outcome::NeedsPassword,
            folder: None,
            problem: Some(if password.is_some() {
                text!("that password doesn't open it")
            } else {
                text!("the archive needs a password")
            }),
            files: 0,
            left_out: 0,
        },
        Err(error) => Record {
            outcome: Outcome::Failed,
            folder: None,
            problem: Some(describe(&error)),
            files: 0,
            left_out: 0,
        },
    };

    // A stop as the app closes isn't an outcome to remember.
    if record.problem.as_deref() != Some(STOPPED) {
        state.unpacking.record(ids, &record);
    }
    Some(record)
}

/// Unpacks a download here and now, for a rule. Returns what came out, or why not.
pub fn unpack_now(app: &AppHandle, id: DownloadId) -> Result<Record, String> {
    let state = app.state::<AppState>();
    if let Some(record) = state
        .unpacking
        .records()
        .get(&id.0)
        .filter(|record| record.outcome == Outcome::Done)
    {
        return Ok(record.clone());
    }
    let downloads = state.engine.list().map_err(|error| error.to_string())?;
    let download = downloads
        .iter()
        .find(|download| download.id == id)
        .ok_or(en!("the download no longer exists"))?;
    let path = download
        .final_path
        .clone()
        .filter(|path| path.exists())
        .ok_or(en!("the file isn't there any more"))?;
    if !archive::is_archive(&name_of(&path)) {
        return Err(text!("this file isn't an archive Tributary can unpack"));
    }
    let first = first_part(&path)
        .ok_or_else(|| text!("the first part of this archive isn't in its folder"))?;
    let ids: Vec<i64> = members(&downloads, &path)
        .iter()
        .map(|part| part.id.0)
        .collect();
    let site = url::Url::parse(&download.url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned));
    if !state.unpacking.running().insert(first.clone()) {
        return Err(text!("this archive is being unpacked already"));
    }
    let record = run(app, &first, &ids, None, false, site, true);
    state.unpacking.running().remove(&first);
    let _ = app.emit("queues-changed", ());
    match record {
        Some(record) if record.outcome == Outcome::Done => Ok(record),
        Some(record) => Err(record
            .problem
            .unwrap_or_else(|| text!("the archive is damaged or incomplete"))),
        None => Err(text!("the archive is damaged or incomplete")),
    }
}

/// Whether a download has been unpacked, or tried and given up on, so rules can follow.
pub fn has_outcome(app: &AppHandle, id: i64) -> bool {
    app.state::<AppState>()
        .unpacking
        .records()
        .contains_key(&id)
}

const STOPPED: &str = en!("unpacking was stopped");

/// The archive's failure in the user's words.
fn describe(error: &archive::Error) -> String {
    match error {
        archive::Error::NeedsPassword | archive::Error::WrongPassword => {
            text!("the archive needs a password")
        }
        archive::Error::MissingPart(name) => {
            text!("a part of the archive is missing: {name}")
        }
        archive::Error::Damaged(_) => text!("the archive is damaged or incomplete"),
        archive::Error::TooLarge(_) => text!(
            "the archive would unpack to far more than its size, as a harmful archive does, so it was stopped"
        ),
        archive::Error::TooManyEntries(_) => {
            text!("the archive holds too many files to unpack")
        }
        archive::Error::Unsupported(_) => text!("this kind of archive can't be unpacked"),
        archive::Error::Stopped => STOPPED.to_owned(),
        archive::Error::Io(error) => text!("couldn't write what was unpacked: {error}"),
    }
}

/// What came out, counted across archives inside archives.
struct Done {
    folder: PathBuf,
    files: usize,
    left_out: usize,
    password: Option<String>,
}

/// Unpacks an archive, then any archives it held, a level or two deep.
fn unpack_with_nested(
    first: &Path,
    settings: &crate::settings::Settings,
    passwords: &[String],
    stop: &AtomicBool,
    depth: u32,
) -> Result<Done, archive::Error> {
    let folder = first.parent().unwrap_or(Path::new("")).to_path_buf();
    let name = name_of(first);
    let base = archive::set_name(&name).unwrap_or_else(|| strip_archive_extension(&name));
    let dest = if settings.unpack_into_folder {
        archive::free_name(&folder.join(engine::name::sanitize(&base)))
    } else {
        folder.clone()
    };
    let made_folder = !dest.exists();

    let parts = archive::parts_of(first);
    let size: u64 = parts
        .iter()
        .filter_map(|part| fs::metadata(part).ok().map(|meta| meta.len()))
        .sum();
    let options = archive::Options {
        passwords: passwords.to_vec(),
        max_bytes: archive::Options::limit_for(size),
        ..archive::Options::default()
    };

    let unpacked = match crate::rar_helper::unpack(first, &dest, &options, stop) {
        Ok(unpacked) => unpacked,
        Err(error) => {
            if made_folder {
                let _ = fs::remove_dir(&dest);
            }
            return Err(error);
        }
    };

    // An archive holding one folder needn't sit in another of the same kind.
    let (final_folder, mut files) = lift_single_folder(&dest, made_folder, &unpacked);

    if settings.mark_downloads {
        for file in &files {
            engine::copy_mark(first, file);
        }
    }
    if settings.unpack_delete_archives {
        for part in &parts {
            let _ = fs::remove_file(part);
        }
    }

    let mut left_out = unpacked.left_out.len();
    if settings.unpack_nested && depth < MAX_NESTING {
        let inner: Vec<PathBuf> = files
            .iter()
            .filter(|file| archive::is_first_part(&name_of(file)))
            .cloned()
            .collect();
        for archive_inside in inner {
            match unpack_with_nested(&archive_inside, settings, passwords, stop, depth + 1) {
                Ok(done) => {
                    left_out += done.left_out;
                    if settings.unpack_delete_archives {
                        files.retain(|file| file != &archive_inside);
                    }
                    files.push(done.folder);
                }
                // An inner archive that won't open is left as it is.
                Err(archive::Error::Stopped) => return Err(archive::Error::Stopped),
                Err(_) => {}
            }
        }
    }

    Ok(Done {
        folder: final_folder,
        files: files.len(),
        left_out,
        password: unpacked.password,
    })
}

/// When an archive unpacked into a folder of its own holds a single folder and nothing
/// else, that folder takes the place of the one made for it. Returns where the files
/// are now, and the files.
fn lift_single_folder(
    dest: &Path,
    made_folder: bool,
    unpacked: &archive::Unpacked,
) -> (PathBuf, Vec<PathBuf>) {
    let single = match unpacked.top_level.as_slice() {
        [only] if only.is_dir() => only.clone(),
        _ => return (dest.to_path_buf(), unpacked.files.clone()),
    };
    if !made_folder {
        return (dest.to_path_buf(), unpacked.files.clone());
    }
    let Some(parent) = dest.parent() else {
        return (dest.to_path_buf(), unpacked.files.clone());
    };
    // Moved aside first, as it may have the same name as the folder it's in.
    let aside =
        archive::free_name(&parent.join(format!(".tributary-lifting-{}", std::process::id())));
    if fs::rename(&single, &aside).is_err() {
        return (dest.to_path_buf(), unpacked.files.clone());
    }
    let _ = fs::remove_dir(dest);
    let target = archive::free_name(&parent.join(single.file_name().unwrap_or_default()));
    if fs::rename(&aside, &target).is_err() {
        let _ = fs::rename(&aside, &single);
        return (dest.to_path_buf(), unpacked.files.clone());
    }
    let files = unpacked
        .files
        .iter()
        .filter_map(|file| {
            file.strip_prefix(&single)
                .ok()
                .map(|rest| target.join(rest))
        })
        .collect();
    (target, files)
}

/// `film.tar.gz` → `film`, `film.zip` → `film`.
fn strip_archive_extension(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    for ending in [".tar.gz", ".tgz", ".zip", ".7z", ".rar", ".tar"] {
        if lower.ends_with(ending) && name.len() > ending.len() {
            return name[..name.len() - ending.len()].to_owned();
        }
    }
    name.to_owned()
}

// ---------------------------------------------------------------------------------------
// Commands

/// Unpacks a finished download now, with a password if one's given.
#[tauri::command]
pub async fn unpack_download(
    app: AppHandle,
    state: Managed<'_, AppState>,
    id: i64,
    password: Option<String>,
    remember: Option<bool>,
) -> Result<(), String> {
    let downloads = state.engine.list().map_err(|error| error.to_string())?;
    let download = downloads
        .iter()
        .find(|download| download.id.0 == id)
        .ok_or(en!("the download no longer exists"))?;
    let path = download
        .final_path
        .clone()
        .filter(|path| path.exists())
        .ok_or(en!("the file isn't there any more"))?;
    if !archive::is_archive(&name_of(&path)) {
        return Err(text!("this file isn't an archive Tributary can unpack"));
    }
    let first = first_part(&path)
        .ok_or_else(|| text!("the first part of this archive isn't in its folder"))?;
    let ids: Vec<i64> = members(&downloads, &path)
        .iter()
        .map(|part| part.id.0)
        .collect();
    let site = url::Url::parse(&download.url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned));
    let password = password
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty());
    start(
        &app,
        first,
        ids,
        password,
        remember.unwrap_or(false),
        site,
        true,
    );
    Ok(())
}

/// Opens the folder a download was unpacked into.
#[tauri::command]
pub async fn open_unpacked(
    app: AppHandle,
    state: Managed<'_, AppState>,
    id: i64,
) -> Result<(), String> {
    let folder = state
        .unpacking
        .records()
        .get(&id)
        .and_then(|record| record.folder.clone())
        .filter(|folder| folder.exists())
        .ok_or(en!("the unpacked files aren't there any more"))?;
    app.opener()
        .open_path(folder.to_string_lossy(), None::<&str>)
        .map_err(|error| error.to_string())
}

/// The saved archive passwords, one per entry.
#[tauri::command]
pub async fn archive_passwords() -> Result<Vec<String>, String> {
    Ok(Passwords::load().list)
}

/// Replaces the saved archive passwords. Blank lines and repeats are dropped, and sites
/// whose password is gone forget it.
#[tauri::command]
pub async fn set_archive_passwords(passwords: Vec<String>) -> Result<(), String> {
    let mut saved = Passwords::load();
    let mut list: Vec<String> = Vec::new();
    for password in passwords {
        let password = password.trim().to_owned();
        if !password.is_empty() && !list.contains(&password) {
            list.push(password);
        }
    }
    saved.sites.retain(|_, password| list.contains(password));
    saved.list = list;
    saved.save()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_password_that_worked_on_a_site_is_tried_first() {
        let passwords = Passwords {
            list: vec!["a".into(), "b".into(), "c".into()],
            sites: HashMap::from([("files.example".to_owned(), "c".to_owned())]),
        };
        assert_eq!(passwords.for_site(Some("files.example")), ["c", "a", "b"]);
        assert_eq!(passwords.for_site(Some("other.example")), ["a", "b", "c"]);
        assert_eq!(passwords.for_site(None), ["a", "b", "c"]);
    }

    #[test]
    fn archive_names_lose_their_extension_for_a_folder() {
        assert_eq!(strip_archive_extension("Holiday.tar.gz"), "Holiday");
        assert_eq!(strip_archive_extension("Photos.ZIP"), "Photos");
        assert_eq!(strip_archive_extension("notes.txt"), "notes.txt");
    }

    fn download(id: i64, folder: &Path, name: &str, state: State) -> Download {
        Download {
            id: DownloadId(id),
            url: String::new(),
            dest_dir: folder.to_path_buf(),
            file_name: Some(name.to_owned()),
            headers: Vec::new(),
            size: None,
            etag: None,
            last_modified: None,
            ranged: true,
            state,
            error: None,
            final_path: (state == State::Completed).then(|| folder.join(name)),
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
            companion: None,
            checksum: None,
            checksum_matches: None,
            finish_plan: None,
            mirrors: Vec::new(),
        }
    }

    #[test]
    fn the_parts_of_a_split_archive_are_found_in_the_list() {
        let folder = Path::new("D:/Downloads");
        let list = vec![
            download(1, folder, "Film.part1.rar", State::Completed),
            download(2, folder, "Film.part2.rar", State::Running),
            download(3, folder, "Other.part1.rar", State::Completed),
            download(
                4,
                Path::new("D:/Elsewhere"),
                "Film.part2.rar",
                State::Completed,
            ),
            download(5, folder, "Film.part3.rar", State::Completed),
        ];
        let found: Vec<i64> = members(&list, &folder.join("Film.part1.rar"))
            .iter()
            .map(|download| download.id.0)
            .collect();
        assert_eq!(found, [1, 2, 5]);

        let single: Vec<i64> = members(&list, &folder.join("Other.part1.rar"))
            .iter()
            .map(|download| download.id.0)
            .collect();
        assert_eq!(single, [3]);
    }

    #[test]
    fn an_archive_holding_one_folder_is_not_put_inside_another() {
        let root = tempfile::tempdir().unwrap();
        let dest = root.path().join("Film");
        fs::create_dir_all(dest.join("Film").join("extras")).unwrap();
        fs::write(dest.join("Film").join("extras").join("a.txt"), "a").unwrap();
        let unpacked = archive::Unpacked {
            top_level: vec![dest.join("Film")],
            files: vec![dest.join("Film").join("extras").join("a.txt")],
            ..archive::Unpacked::default()
        };
        let (folder, files) = lift_single_folder(&dest, true, &unpacked);
        assert_eq!(folder, dest);
        assert_eq!(files, [dest.join("extras").join("a.txt")]);
        assert!(files[0].exists());
        assert!(!dest.join("Film").exists());
        let left: Vec<_> = fs::read_dir(root.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, ["Film"]);
    }
}
