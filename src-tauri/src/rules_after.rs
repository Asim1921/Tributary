//! Rules that run once a download has settled: finished, checked against its checksum,
//! joined with its sound, unpacked. Each rule says *when* (category, site, file type,
//! size, queue) and *then* what, in order: unpack, rename, move, look for a published
//! checksum, run a program.
//!
//! A step that fails stops the rest, so the file stays where the last good step left it.
//! What each step did is kept in `rules-log.json`, shown in the download's properties.
//! Each download is handled once, and also goes into the download history then, under
//! the name and folder the rules gave it.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use chrono::{Local, TimeZone};
use engine::{Download, DownloadId, State};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State as Managed};
use url::Url;

use crate::commands::AppState;
use crate::rules::site_matches;

/// How long a program a rule runs is waited for before the next step goes ahead anyway.
const PROGRAM_WAIT: Duration = Duration::from_secs(600);

/// The list says this while a download's rules run.
pub const APPLYING_LABEL: &str = en!("Applying rules…");

/// When a rule applies. Each part left empty matches anything; all the parts given must
/// match.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Conditions {
    /// Category names, any of which.
    pub categories: Vec<String>,
    /// Site patterns such as `*.example.com`, any of which.
    pub sites: Vec<String>,
    /// File extensions without the dot, any of which.
    pub extensions: Vec<String>,
    pub min_mb: Option<u64>,
    pub max_mb: Option<u64>,
    /// The queue it was downloaded in.
    pub queue: Option<i64>,
}

/// One step of a rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Action {
    Unpack,
    /// A new name from a pattern such as `{date} {name}`.
    Rename {
        pattern: String,
    },
    /// Into a folder, which may use the same placeholders, such as `D:\Sorted\{category}`.
    Move {
        folder: String,
    },
    /// Looks for a checksum published beside the file, and checks the file against it.
    FindChecksum,
    /// Runs a program, waiting for it, with `{file}` and the like in its arguments.
    Run {
        program: String,
        arguments: String,
    },
    /// Converts with an ffmpeg preset. With `replace`, the original goes and the download
    /// becomes the new file, which the steps after work on.
    Convert {
        preset: crate::convert::Preset,
        #[serde(default)]
        replace: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Rule {
    pub name: String,
    pub enabled: bool,
    pub when: Conditions,
    pub then: Vec<Action>,
}

impl Default for Rule {
    fn default() -> Self {
        Self {
            name: String::new(),
            enabled: true,
            when: Conditions::default(),
            then: Vec::new(),
        }
    }
}

/// What's known about a finished download, for matching rules and filling in patterns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Facts {
    pub name: String,
    pub url: String,
    pub category: Option<String>,
    pub size: Option<u64>,
    pub queue: Option<i64>,
    /// Seconds since 1970.
    pub finished_at: i64,
}

impl Facts {
    fn of(download: &Download, name: &str) -> Self {
        Self {
            name: name.to_owned(),
            url: download.url.clone(),
            category: download.category.clone(),
            size: download.size,
            queue: download.queue.map(|queue| queue.0),
            finished_at: download
                .completed_at
                .unwrap_or_else(|| Local::now().timestamp()),
        }
    }

    fn extension(&self) -> &str {
        self.name
            .rsplit_once('.')
            .map_or("", |(_, extension)| extension)
    }

    fn stem(&self) -> &str {
        self.name
            .rsplit_once('.')
            .map_or(self.name.as_str(), |(stem, _)| stem)
    }

    fn site(&self) -> String {
        Url::parse(&self.url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned))
            .map(|host| host.trim_start_matches("www.").to_owned())
            .unwrap_or_default()
    }
}

impl Conditions {
    pub fn matches(&self, facts: &Facts) -> bool {
        let wanted = |list: &[String]| list.iter().any(|item| !item.trim().is_empty());
        if wanted(&self.categories)
            && !facts.category.as_ref().is_some_and(|category| {
                self.categories
                    .iter()
                    .any(|wanted| wanted.trim().eq_ignore_ascii_case(category))
            })
        {
            return false;
        }
        if wanted(&self.sites) && !self.sites.iter().any(|site| site_matches(site, &facts.url)) {
            return false;
        }
        if wanted(&self.extensions) {
            let extension = facts.extension();
            let known = self.extensions.iter().any(|wanted| {
                wanted
                    .trim()
                    .trim_start_matches('.')
                    .eq_ignore_ascii_case(extension)
            });
            if !known {
                return false;
            }
        }
        let megabytes = facts.size.map(|size| size / (1 << 20));
        if let Some(min) = self.min_mb
            && megabytes.is_none_or(|size| size < min)
        {
            return false;
        }
        if let Some(max) = self.max_mb
            && megabytes.is_none_or(|size| size > max)
        {
            return false;
        }
        if self.queue.is_some() && self.queue != facts.queue {
            return false;
        }
        true
    }
}

/// Fills in a pattern's placeholders. Each value is made safe for a file name first, so
/// a site or category can't add folders of its own.
pub fn fill(pattern: &str, facts: &Facts) -> String {
    let when = Local
        .timestamp_opt(facts.finished_at, 0)
        .single()
        .unwrap_or_else(Local::now);
    let safe = |text: &str| {
        if text.is_empty() {
            String::new()
        } else {
            engine::name::sanitize(text)
        }
    };
    let values = [
        ("{name}", safe(facts.stem())),
        ("{ext}", safe(facts.extension())),
        ("{original}", safe(&facts.name)),
        ("{date}", when.format("%Y-%m-%d").to_string()),
        ("{time}", when.format("%H-%M").to_string()),
        ("{year}", when.format("%Y").to_string()),
        ("{month}", when.format("%m").to_string()),
        ("{site}", safe(&facts.site())),
        (
            "{category}",
            safe(facts.category.as_deref().unwrap_or_default()),
        ),
    ];
    let mut filled = pattern.to_owned();
    for (placeholder, value) in values {
        filled = filled.replace(placeholder, &value);
    }
    filled
}

/// The file's new name from a rename pattern. The extension stays unless the pattern
/// places it itself, with `{ext}` or `{original}`.
pub fn new_name(pattern: &str, facts: &Facts) -> Result<String, String> {
    let mut filled = fill(pattern, facts).trim().to_owned();
    let places_extension = pattern.contains("{ext}") || pattern.contains("{original}");
    if !places_extension && !facts.extension().is_empty() {
        filled = format!("{filled}.{}", facts.extension());
    }
    let name = engine::name::sanitize(&filled);
    let stem_empty = name
        .rsplit_once('.')
        .is_some_and(|(stem, _)| stem.trim().is_empty());
    if filled.trim_matches('.').trim().is_empty() || stem_empty {
        return Err(text!("the new name came out empty"));
    }
    Ok(name)
}

/// The folder a move pattern names. A relative one is inside the file's own folder.
pub fn new_folder(pattern: &str, facts: &Facts, current: &Path) -> Result<PathBuf, String> {
    let filled = fill(pattern.trim(), facts);
    if filled.trim().is_empty() {
        return Err(text!("no folder is given to move to"));
    }
    let folder = PathBuf::from(filled.trim());
    Ok(if folder.is_absolute() {
        folder
    } else {
        current.join(folder)
    })
}

/// What one step did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LogEntry {
    pub rule: String,
    /// The action's kind, as in `Action`.
    pub action: String,
    pub ok: bool,
    /// What happened, in the app's words.
    pub detail: Option<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Saved {
    #[serde(default)]
    handled: HashSet<i64>,
    #[serde(default)]
    logs: HashMap<i64, Vec<LogEntry>>,
}

/// Which downloads have been handled, and what their rules did.
pub struct Rules {
    path: PathBuf,
    saved: Mutex<Saved>,
}

impl Rules {
    pub fn open(path: PathBuf) -> Self {
        let saved = fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        Self {
            path,
            saved: Mutex::new(saved),
        }
    }

    fn saved(&self) -> MutexGuard<'_, Saved> {
        self.saved.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn save(&self, saved: &Saved) {
        let written = serde_json::to_string(saved)
            .map_err(std::io::Error::other)
            .and_then(|text| {
                let temporary = self.path.with_extension("json.new");
                fs::write(&temporary, text)?;
                fs::rename(&temporary, &self.path)
            });
        if let Err(error) = written {
            eprintln!("could not save the rules' log: {error}");
        }
    }

    /// Notes a download as handled. False if it already was.
    fn claim(&self, id: i64) -> bool {
        let mut saved = self.saved();
        let fresh = saved.handled.insert(id);
        if fresh {
            self.save(&saved);
        }
        fresh
    }

    fn log(&self, id: i64, entries: Vec<LogEntry>) {
        let mut saved = self.saved();
        saved.logs.insert(id, entries);
        self.save(&saved);
    }

    pub fn log_of(&self, id: i64) -> Vec<LogEntry> {
        self.saved().logs.get(&id).cloned().unwrap_or_default()
    }

    /// How a download's rules went, for the list: `None` if none ran.
    pub fn failed(&self, id: i64) -> Option<bool> {
        self.saved()
            .logs
            .get(&id)
            .filter(|entries| !entries.is_empty())
            .map(|entries| entries.iter().any(|entry| !entry.ok))
    }

    /// Forgets a download that's gone from the list.
    pub fn forget(&self, id: i64) {
        let mut saved = self.saved();
        let removed = saved.handled.remove(&id) | saved.logs.remove(&id).is_some();
        if removed {
            self.save(&saved);
        }
    }
}

/// Whether a download is done with everything else, so its rules can run.
fn has_settled(app: &AppHandle, download: &Download) -> bool {
    let state = app.state::<AppState>();
    let id = download.id.0;
    if download.state != State::Completed {
        return false;
    }
    let Some(path) = &download.final_path else {
        return false;
    };
    if state.is_checking(id) || state.finishing_label(id).is_some() {
        return false;
    }
    // A video's sound is part of the video, and the video waits for it.
    if let Some(companion) = download.companion {
        if companion.0 < id {
            return false;
        }
        if state
            .engine
            .get(companion)
            .is_ok_and(|sound| sound.state != State::Completed)
        {
            return false;
        }
    }
    // An archive unpacked on its own is unpacked first.
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    if state.settings_snapshot().unpack_enabled
        && archive::is_archive(&name)
        && download.checksum_matches != Some(false)
        && !crate::unpacking::has_outcome(app, id)
    {
        return false;
    }
    true
}

/// Called whenever something a download waits for ends: it finishing, its checksum, its
/// sound, its unpacking. Runs its rules once it's settled, and once only.
pub fn settled(app: &AppHandle, id: DownloadId) {
    let state = app.state::<AppState>();
    let Ok(download) = state.engine.get(id) else {
        return;
    };
    if !has_settled(app, &download) || !state.rules.claim(id.0) {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || apply(&app, &download));
}

/// Runs the rules that match a download, then notes it in the history.
fn apply(app: &AppHandle, download: &Download) {
    let state = app.state::<AppState>();
    let id = download.id;
    let Some(mut path) = download.final_path.clone() else {
        return;
    };
    let settings = state.settings_snapshot();
    let first_name = name_of(&path);
    let matching: Vec<_> = settings
        .after_rules
        .iter()
        .filter(|rule| rule.enabled && !rule.then.is_empty())
        .filter(|rule| rule.when.matches(&Facts::of(download, &first_name)))
        .cloned()
        .collect();

    if !matching.is_empty() {
        state.start_joining(id.0, APPLYING_LABEL);
        let _ = app.emit("queues-changed", ());
        let mut entries = Vec::new();
        'rules: for rule in &matching {
            for action in &rule.then {
                let facts = Facts::of(download, &name_of(&path));
                let result = step(app, id, &mut path, &facts, action);
                let failed = result.is_err();
                entries.push(LogEntry {
                    rule: rule.name.clone(),
                    action: kind_of(action).to_owned(),
                    ok: !failed,
                    detail: match result {
                        Ok(detail) => detail,
                        Err(problem) => Some(problem),
                    },
                });
                if failed {
                    break 'rules;
                }
            }
        }
        let failed = entries.iter().any(|entry| !entry.ok);
        state.rules.log(id.0, entries);
        state.finish_joining(id.0);
        let _ = app.emit(
            "rules-finished",
            serde_json::json!({ "id": id.0, "name": first_name, "failed": failed }),
        );
        let _ = app.emit("queues-changed", ());
    }

    state.history.record(crate::history::Entry {
        url: download.url.clone(),
        name: download.file_name.clone().unwrap_or_else(|| name_of(&path)),
        size: download.size,
        path,
        finished_at: download
            .completed_at
            .unwrap_or_else(|| Local::now().timestamp()),
    });
}

fn name_of(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn kind_of(action: &Action) -> &'static str {
    match action {
        Action::Unpack => "unpack",
        Action::Rename { .. } => "rename",
        Action::Move { .. } => "move",
        Action::FindChecksum => "findChecksum",
        Action::Run { .. } => "run",
        Action::Convert { .. } => "convert",
    }
}

/// Carries out one step. `path` follows the file as it's renamed or moved.
fn step(
    app: &AppHandle,
    id: DownloadId,
    path: &mut PathBuf,
    facts: &Facts,
    action: &Action,
) -> Result<Option<String>, String> {
    let state = app.state::<AppState>();
    if !path.exists() {
        return Err(text!("the file isn't there any more"));
    }
    match action {
        Action::Unpack => {
            let record = crate::unpacking::unpack_now(app, id)?;
            let folder = record
                .folder
                .map(|folder| folder.to_string_lossy().into_owned())
                .unwrap_or_default();
            Ok(Some(text!(
                "unpacked {count} files into {folder}",
                count = record.files
            )))
        }
        Action::Rename { pattern } => {
            let name = new_name(pattern, facts)?;
            let folder = path.parent().unwrap_or(Path::new("")).to_path_buf();
            if name == name_of(path) {
                return Ok(Some(text!("the name is already {name}")));
            }
            let target = archive::free_name(&folder.join(&name));
            fs::rename(&*path, &target).map_err(|error| text!("couldn't rename it: {error}"))?;
            moved(app, id, path, target);
            Ok(Some(text!("renamed to {name}", name = name_of(path))))
        }
        Action::Move { folder } => {
            let current = path.parent().unwrap_or(Path::new("")).to_path_buf();
            let folder = new_folder(folder, facts, &current)?;
            if folder == current {
                return Ok(None);
            }
            fs::create_dir_all(&folder)
                .map_err(|error| text!("couldn't make the folder: {error}"))?;
            let target = archive::free_name(&folder.join(name_of(path)));
            crate::finishing::move_file(path, &target)
                .map_err(|error| text!("couldn't move it: {error}"))?;
            moved(app, id, path, target);
            Ok(Some(text!(
                "moved to {folder}",
                folder = folder.to_string_lossy()
            )))
        }
        Action::FindChecksum => {
            let download = state.engine.get(id).map_err(|error| error.to_string())?;
            if download.checksum_matches == Some(true) {
                return Ok(Some(text!("its checksum was checked already")));
            }
            let own = name_of(path);
            let names = [own.as_str(), facts.name.as_str()];
            let found =
                tauri::async_runtime::block_on(state.engine.find_checksum(&download.url, &names));
            let Some(checksum) = found else {
                return Ok(Some(text!("no checksum is published beside it")));
            };
            state
                .engine
                .set_checksum(id, Some(&checksum))
                .map_err(|error| error.to_string())?;
            match tauri::async_runtime::block_on(state.engine.verify_checksum(id)) {
                Ok(Some(true)) => Ok(Some(text!("matches its published checksum"))),
                Ok(Some(false)) => Err(text!("doesn't match its published checksum")),
                Ok(None) => Ok(Some(text!("no checksum is published beside it"))),
                Err(error) => Err(error.to_string()),
            }
        }
        Action::Convert { preset, replace } => {
            let output = crate::convert::run(app, Some(id), path, *preset, None, *replace)?;
            let name = name_of(&output);
            if *replace {
                *path = output;
            }
            Ok(Some(text!("converted to {name}")))
        }
        Action::Run { program, arguments } => {
            let program = program.trim();
            if program.is_empty() {
                return Err(text!("no program is given to run"));
            }
            let arguments = program_arguments(arguments, path, &facts.url);
            let mut child = crate::scanner::program_with(program, &arguments)
                .spawn()
                .map_err(|error| text!("couldn't start the program: {error}"))?;
            let started = Instant::now();
            loop {
                match child.try_wait() {
                    Ok(Some(status)) if status.success() => {
                        return Ok(Some(text!("the program finished")));
                    }
                    Ok(Some(status)) => {
                        let code = status.code().unwrap_or(-1);
                        return Err(text!("the program ended with code {code}"));
                    }
                    Ok(None) if started.elapsed() > PROGRAM_WAIT => {
                        return Ok(Some(text!(
                            "the program is still running; the next steps went ahead"
                        )));
                    }
                    Ok(None) => std::thread::sleep(Duration::from_millis(200)),
                    Err(error) => return Err(error.to_string()),
                }
            }
        }
    }
}

/// A program's arguments with the file's details filled in. With no `{file}` in them,
/// the file is added at the end, quoted.
pub fn program_arguments(arguments: &str, path: &Path, url: &str) -> String {
    let file = path.to_string_lossy();
    let arguments = if arguments.contains("{file}")
        || arguments.contains("{folder}")
        || arguments.contains("{name}")
    {
        arguments.to_owned()
    } else {
        format!("{} \"{{file}}\"", arguments.trim())
            .trim()
            .to_owned()
    };
    arguments
        .replace("{file}", &file)
        .replace(
            "{folder}",
            &path
                .parent()
                .map(|folder| folder.to_string_lossy().into_owned())
                .unwrap_or_default(),
        )
        .replace("{name}", &name_of(path))
        .replace("{url}", url)
}

/// Records where a file went, in the list and in `path`.
fn moved(app: &AppHandle, id: DownloadId, path: &mut PathBuf, target: PathBuf) {
    let size = fs::metadata(&target).map(|meta| meta.len()).unwrap_or(0);
    let _ = app.state::<AppState>().engine.file_moved(id, &target, size);
    *path = target;
    let _ = app.emit("queues-changed", ());
}

// ---------------------------------------------------------------------------------------
// Commands

/// What a download's rules did.
#[tauri::command]
pub async fn rule_log(state: Managed<'_, AppState>, id: i64) -> Result<Vec<LogEntry>, String> {
    Ok(state.rules.log_of(id))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(name: &str) -> Facts {
        Facts {
            name: name.to_owned(),
            url: "https://www.files.example/pub/Report.pdf?x=1".to_owned(),
            category: Some("Documents".to_owned()),
            size: Some(5 << 20),
            queue: Some(1),
            // 2026-11-26 21:30 UTC.
            finished_at: 1_795_725_000,
        }
    }

    #[test]
    fn conditions_left_empty_match_anything_and_the_rest_must_all_match() {
        let document = facts("Report.pdf");
        assert!(Conditions::default().matches(&document));

        let mut when = Conditions {
            categories: vec!["documents".to_owned()],
            sites: vec!["*.files.example".to_owned()],
            extensions: vec![".PDF".to_owned(), "docx".to_owned()],
            min_mb: Some(5),
            max_mb: Some(5),
            queue: Some(1),
        };
        assert!(when.matches(&document));

        when.extensions = vec!["zip".to_owned()];
        assert!(!when.matches(&document));
        when.extensions.clear();
        when.min_mb = Some(6);
        assert!(!when.matches(&document));
        when.min_mb = None;
        when.queue = Some(2);
        assert!(!when.matches(&document));
        when.queue = None;
        when.sites = vec!["other.example".to_owned()];
        assert!(!when.matches(&document));
        when.sites = vec!["  ".to_owned()];
        assert!(when.matches(&document));

        let unknown_size = Facts {
            size: None,
            ..facts("Report.pdf")
        };
        let at_least = Conditions {
            min_mb: Some(1),
            ..Conditions::default()
        };
        assert!(!at_least.matches(&unknown_size));
    }

    #[test]
    fn rename_patterns_fill_in_and_keep_the_extension() {
        let document = facts("Report.pdf");
        let date = Local
            .timestamp_opt(1_795_725_000, 0)
            .single()
            .unwrap()
            .format("%Y-%m-%d")
            .to_string();
        assert_eq!(
            new_name("{date} {name}", &document).unwrap(),
            format!("{date} Report.pdf")
        );
        assert_eq!(
            new_name("{name} from {site}", &document).unwrap(),
            "Report from files.example.pdf"
        );
        assert_eq!(
            new_name("{name}.{ext}.bak", &document).unwrap(),
            "Report.pdf.bak"
        );
        assert_eq!(
            new_name("{category}-{original}", &facts("a.zip")).unwrap(),
            "Documents-a.zip"
        );
        // Nothing in a value can reach another folder.
        let sly = Facts {
            category: Some("..\\..\\Windows".to_owned()),
            ..facts("a.txt")
        };
        assert!(!new_name("{category}", &sly).unwrap().contains('\\'));
        assert!(new_name("   ", &document).is_err());
        assert!(new_name("{nothing}", &facts("")).is_ok());
    }

    #[test]
    fn move_folders_fill_in_and_relative_ones_stay_inside() {
        let document = facts("Report.pdf");
        let here = Path::new("D:/Downloads");
        assert_eq!(
            new_folder("E:/Sorted/{category}", &document, here).unwrap(),
            PathBuf::from("E:/Sorted/Documents")
        );
        assert_eq!(
            new_folder("{site}", &document, here).unwrap(),
            PathBuf::from("D:/Downloads/files.example")
        );
        assert!(new_folder("  ", &document, here).is_err());
        let sly = Facts {
            category: Some("../../escape".to_owned()),
            ..facts("a.txt")
        };
        let folder = new_folder("{category}", &sly, here).unwrap();
        assert!(
            folder.starts_with(here) && !folder.to_string_lossy().contains(".."),
            "{folder:?}"
        );
    }

    #[test]
    fn program_arguments_take_the_file_and_add_it_when_not_placed() {
        let file = Path::new(r"D:\Downloads\My Report.pdf");
        assert_eq!(
            program_arguments(r#"/c copy "{file}" "{folder}\copy of {name}""#, file, "u"),
            r#"/c copy "D:\Downloads\My Report.pdf" "D:\Downloads\copy of My Report.pdf""#
        );
        assert_eq!(
            program_arguments("--open", file, "u"),
            r#"--open "D:\Downloads\My Report.pdf""#
        );
        assert_eq!(
            program_arguments("", file, "u"),
            r#""D:\Downloads\My Report.pdf""#
        );
        assert_eq!(
            program_arguments("{url} {file}", file, "https://x"),
            r"https://x D:\Downloads\My Report.pdf"
        );
    }

    #[test]
    fn rules_saved_by_name_read_back_the_same() {
        let rule = Rule {
            name: "Sort documents".to_owned(),
            enabled: true,
            when: Conditions {
                extensions: vec!["pdf".to_owned()],
                ..Conditions::default()
            },
            then: vec![
                Action::Rename {
                    pattern: "{date} {name}".to_owned(),
                },
                Action::Move {
                    folder: "Documents".to_owned(),
                },
                Action::Unpack,
                Action::FindChecksum,
                Action::Run {
                    program: "cmd".to_owned(),
                    arguments: "/c echo".to_owned(),
                },
                Action::Convert {
                    preset: crate::convert::Preset::Mp3,
                    replace: true,
                },
            ],
        };
        let text = serde_json::to_string(&rule).unwrap();
        assert!(text.contains(r#""kind":"findChecksum""#), "{text}");
        let back: Rule = serde_json::from_str(&text).unwrap();
        assert_eq!(back, rule);
        // Missing parts take their defaults.
        let bare: Rule = serde_json::from_str(r#"{"then":[{"kind":"unpack"}]}"#).unwrap();
        assert!(bare.enabled);
    }

    #[test]
    fn the_log_remembers_each_download_once() {
        let folder = tempfile::tempdir().unwrap();
        let rules = Rules::open(folder.path().join("rules-log.json"));
        assert!(rules.claim(7));
        assert!(!rules.claim(7));
        rules.log(
            7,
            vec![LogEntry {
                rule: "r".into(),
                action: "move".into(),
                ok: false,
                detail: None,
            }],
        );
        assert_eq!(rules.failed(7), Some(true));
        assert_eq!(rules.failed(8), None);

        let again = Rules::open(folder.path().join("rules-log.json"));
        assert!(!again.claim(7));
        assert_eq!(again.log_of(7).len(), 1);
        again.forget(7);
        assert!(again.claim(7));
    }
}
