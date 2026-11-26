//! The Link Collector: links gathered from anywhere (pasted, copied, sent from a page),
//! grouped into packages and checked before anything is downloaded, so the user sees
//! what each one is, how large, and whether it's still there.
//!
//! The collected links are kept in `collector.json` and survive a restart. Cookies sent
//! with links from the browser are kept in memory only, as for any capture.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State as Managed};
use url::Url;

use crate::capture::Captured;
use crate::commands::{AddRequest, AppState, add_download_now};

/// How many links are checked at once.
const CHECKS_AT_ONCE: usize = 4;

/// How long one link's check may take before it's given up on.
const CHECK_TIME: Duration = Duration::from_secs(30);

/// The most links the collector holds, so a huge paste can't swamp it.
pub const MAX_LINKS: usize = 5000;

/// Where a link is in being checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Status {
    /// Not checked yet.
    Waiting,
    Checking,
    /// The server offers it as a file.
    Online,
    /// It leads to a web page rather than a file.
    Page,
    /// The server refused it, or the site says it's gone.
    Offline,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Link {
    pub id: u64,
    pub url: String,
    /// The file's name, once it's known.
    pub name: Option<String>,
    pub size: Option<u64>,
    pub resumable: bool,
    pub status: Status,
    /// Why it's offline, in the app's words.
    pub problem: Option<String>,
    /// The cloud storage site it's shared from, such as Google Drive.
    pub site: Option<String>,
    /// The same address is already in the download list.
    #[serde(default)]
    pub in_list: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Package {
    pub id: u64,
    pub name: String,
    /// The name was chosen by the app, so it may still change as names become known.
    #[serde(default)]
    pub named_by_app: bool,
    pub links: Vec<Link>,
}

/// Everything collected.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Collection {
    next_id: u64,
    pub packages: Vec<Package>,
}

/// What adding links did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Added {
    pub added: usize,
    /// Already in the collector, so left out.
    pub repeated: usize,
    /// Over the collector's limit, so left out.
    pub over_limit: usize,
}

impl Collection {
    pub fn load(path: &Path) -> Self {
        let mut collection: Self = fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        // A check cut short by closing the app is done again.
        for link in collection.links_mut() {
            if link.status == Status::Checking {
                link.status = Status::Waiting;
            }
        }
        collection
    }

    /// Writes the collection. It goes to a new file first, so a crash can't leave half.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let text = serde_json::to_string(self).map_err(io::Error::other)?;
        let temporary = path.with_extension("json.new");
        fs::write(&temporary, text)?;
        fs::rename(&temporary, path)
    }

    fn new_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    pub fn links(&self) -> impl Iterator<Item = &Link> {
        self.packages
            .iter()
            .flat_map(|package| package.links.iter())
    }

    fn links_mut(&mut self) -> impl Iterator<Item = &mut Link> {
        self.packages
            .iter_mut()
            .flat_map(|package| package.links.iter_mut())
    }

    pub fn len(&self) -> usize {
        self.links().count()
    }

    pub fn find(&self, id: u64) -> Option<&Link> {
        self.links().find(|link| link.id == id)
    }

    fn find_mut(&mut self, id: u64) -> Option<&mut Link> {
        self.links_mut().find(|link| link.id == id)
    }

    /// Adds addresses as one new package, leaving out any already collected. Returns the
    /// new links' ids and what happened.
    pub fn add(&mut self, urls: &[String], in_list: &HashSet<String>) -> (Vec<u64>, Added) {
        let known: HashSet<String> = self.links().map(|link| link.url.clone()).collect();
        let mut seen = HashSet::new();
        let mut result = Added::default();
        let mut fresh = Vec::new();
        for url in urls {
            if known.contains(url) || !seen.insert(url.clone()) {
                result.repeated += 1;
            } else if self.len() + fresh.len() >= MAX_LINKS {
                result.over_limit += 1;
            } else {
                fresh.push(url.clone());
            }
        }
        if fresh.is_empty() {
            return (Vec::new(), result);
        }

        let name = package_name_for(&fresh);
        let mut links = Vec::new();
        for url in fresh {
            let id = self.new_id();
            links.push(Link {
                id,
                site: engine::share::site_of(&url).map(|site| site.name().to_owned()),
                in_list: in_list.contains(&url),
                url,
                name: None,
                size: None,
                resumable: false,
                status: Status::Waiting,
                problem: None,
            });
        }
        let ids: Vec<u64> = links.iter().map(|link| link.id).collect();
        result.added = ids.len();
        let package = Package {
            id: self.new_id(),
            name,
            named_by_app: true,
            links,
        };
        self.packages.push(package);
        (ids, result)
    }

    /// Records what a check found, and moves a part of a split archive in with its other
    /// parts.
    pub fn checked(&mut self, id: u64, outcome: Checked) {
        let Some(link) = self.find_mut(id) else {
            return;
        };
        match outcome {
            Checked::File {
                name,
                size,
                resumable,
                page,
            } => {
                link.name = Some(name).filter(|name| !name.is_empty());
                link.size = size;
                link.resumable = resumable;
                link.status = if page { Status::Page } else { Status::Online };
                link.problem = None;
            }
            Checked::Failed(problem) => {
                link.status = Status::Offline;
                link.problem = Some(problem);
            }
        }
        self.group_archive_part(id);
    }

    /// Moves a link whose name shows it's part of a split archive into the package of
    /// that archive, which is made if need be. Packages the user named stay as they are.
    fn group_archive_part(&mut self, id: u64) {
        let Some((from, name)) = self
            .packages
            .iter()
            .enumerate()
            .find_map(|(index, package)| {
                let link = package.links.iter().find(|link| link.id == id)?;
                package.named_by_app.then_some(())?;
                Some((index, link.name.clone()?))
            })
        else {
            return;
        };
        let Some(set) = archive_set(&name) else {
            return;
        };
        if self.packages[from].name == set {
            return;
        }

        let position = self.packages[from]
            .links
            .iter()
            .position(|link| link.id == id);
        let Some(position) = position else {
            return;
        };
        let link = self.packages[from].links.remove(position);
        match self
            .packages
            .iter_mut()
            .find(|package| package.named_by_app && package.name == set)
        {
            Some(package) => package.links.push(link),
            None => {
                let package = Package {
                    id: self.new_id(),
                    name: set,
                    named_by_app: true,
                    links: vec![link],
                };
                // Next to where its parts came from.
                self.packages.insert(from + 1, package);
            }
        }
        self.packages.retain(|package| !package.links.is_empty());
    }

    /// The next link waiting to be checked, marked as being checked.
    pub fn next_to_check(&mut self) -> Option<(u64, String)> {
        let link = self
            .links_mut()
            .find(|link| link.status == Status::Waiting)?;
        link.status = Status::Checking;
        Some((link.id, link.url.clone()))
    }

    /// Checks these links again.
    pub fn recheck(&mut self, ids: &[u64]) {
        for link in self.links_mut() {
            if ids.contains(&link.id) && link.status != Status::Checking {
                link.status = Status::Waiting;
                link.problem = None;
            }
        }
    }

    pub fn remove(&mut self, ids: &[u64]) {
        for package in &mut self.packages {
            package.links.retain(|link| !ids.contains(&link.id));
        }
        self.packages.retain(|package| !package.links.is_empty());
    }

    pub fn rename(&mut self, package: u64, name: &str) -> bool {
        let name = name.trim();
        if name.is_empty() {
            return false;
        }
        match self.packages.iter_mut().find(|found| found.id == package) {
            Some(found) => {
                found.name = name.chars().take(200).collect();
                found.named_by_app = false;
                true
            }
            None => false,
        }
    }

    /// Moves links into another package, or into a new one named `new_name`.
    pub fn move_links(&mut self, ids: &[u64], to: Option<u64>, new_name: Option<&str>) {
        let mut moving = Vec::new();
        for package in &mut self.packages {
            let (taken, kept) = package
                .links
                .drain(..)
                .partition(|link| ids.contains(&link.id));
            package.links = kept;
            moving.extend::<Vec<Link>>(taken);
        }
        if moving.is_empty() {
            return;
        }
        let target = to.and_then(|id| self.packages.iter().position(|package| package.id == id));
        match target {
            Some(index) => self.packages[index].links.extend(moving),
            None => {
                let name = new_name
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map_or_else(|| package_name_for_links(&moving), str::to_owned);
                let id = self.new_id();
                self.packages.push(Package {
                    id,
                    name,
                    named_by_app: new_name.is_none(),
                    links: moving,
                });
            }
        }
        self.packages.retain(|package| !package.links.is_empty());
    }

    /// Takes links out to be downloaded, each with its package's name.
    pub fn take(&mut self, ids: &[u64]) -> Vec<(Link, String)> {
        let mut taken = Vec::new();
        for package in &mut self.packages {
            let name = package.name.clone();
            let (out, kept): (Vec<Link>, Vec<Link>) = package
                .links
                .drain(..)
                .partition(|link| ids.contains(&link.id));
            package.links = kept;
            taken.extend(out.into_iter().map(|link| (link, name.clone())));
        }
        self.packages.retain(|package| !package.links.is_empty());
        taken
    }
}

/// What checking a link found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Checked {
    File {
        name: String,
        size: Option<u64>,
        resumable: bool,
        page: bool,
    },
    Failed(String),
}

/// Every web or FTP address in some text, each once, in the order they appear. Addresses
/// in HTML attributes, between angle brackets or followed by punctuation are found too.
pub fn find_links(text: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut seen = HashSet::new();
    let separators = |c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '`');
    for piece in text.split(separators) {
        for start in ["https://", "http://", "ftp://"] {
            let Some(at) = piece.to_ascii_lowercase().find(start) else {
                continue;
            };
            let candidate =
                piece[at..].trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '}']);
            // A closing bracket the address opened is part of it, as on Wikipedia.
            let candidate = restore_bracket(&piece[at..], candidate);
            if let Ok(url) = Url::parse(candidate)
                && url.host_str().is_some_and(|host| !host.is_empty())
            {
                let text = url.to_string();
                if seen.insert(text.clone()) {
                    found.push(text);
                }
            }
            break;
        }
    }
    found
}

fn restore_bracket<'a>(whole: &'a str, trimmed: &'a str) -> &'a str {
    let opened = trimmed.matches('(').count();
    let closed = trimmed.matches(')').count();
    if opened > closed && whole[trimmed.len()..].starts_with(')') {
        &whole[..=trimmed.len()]
    } else {
        trimmed
    }
}

/// The name of the archive a file is part of, when its name shows it's one part of
/// several: `film.part2.rar`, `film.r01`, `film.7z.003`, `film.zip.001`, `film.z01`, or
/// `film.rar` itself, whose other parts are `.r00` onwards.
pub fn archive_set(name: &str) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    let (stem, extension) = lower.rsplit_once('.')?;
    let digits = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    let keep = |length: usize| name[..length].to_owned();

    // film.part01.rar
    if extension == "rar" {
        if let Some((base, part)) = stem.rsplit_once('.')
            && let Some(number) = part.strip_prefix("part")
            && digits(number)
        {
            return Some(keep(base.len()));
        }
        return Some(keep(stem.len()));
    }
    // film.r00, film.z01
    if extension.len() == 3
        && (extension.starts_with('r') || extension.starts_with('z'))
        && digits(&extension[1..])
    {
        return Some(keep(stem.len()));
    }
    // film.7z.001, film.zip.001, film.001
    if digits(extension) && extension.len() == 3 {
        let base = stem
            .strip_suffix(".7z")
            .or_else(|| stem.strip_suffix(".zip"))
            .or_else(|| stem.strip_suffix(".rar"))
            .unwrap_or(stem);
        return Some(keep(base.len()));
    }
    None
}

/// A first name for a package of new addresses: their site, when they share one, or
/// the date and time they were added, such as `2026-11-26 22:30`.
fn package_name_for(urls: &[String]) -> String {
    let hosts: HashSet<String> = urls
        .iter()
        .filter_map(|url| Url::parse(url).ok()?.host_str().map(str::to_owned))
        .map(|host| host.trim_start_matches("www.").to_owned())
        .collect();
    if hosts.len() == 1
        && let Some(host) = hosts.into_iter().next()
    {
        return host;
    }
    chrono::Local::now().format("%Y-%m-%d %H:%M").to_string()
}

fn package_name_for_links(links: &[Link]) -> String {
    let urls: Vec<String> = links.iter().map(|link| link.url.clone()).collect();
    package_name_for(&urls)
}

// ---------------------------------------------------------------------------------------
// In the app

/// The collection and the cookies of the links in it.
pub struct Collector {
    path: PathBuf,
    collection: Mutex<Collection>,
    /// Request headers sent with links from the browser, by link id. Never saved.
    headers: Mutex<HashMap<u64, Vec<(String, String)>>>,
    checking: Mutex<usize>,
    /// Held while the collection is copied, sent to the window and saved, so the window
    /// never gets an older copy after a newer one.
    publishing: Mutex<()>,
}

impl Collector {
    pub fn open(path: PathBuf) -> Self {
        Self {
            collection: Mutex::new(Collection::load(&path)),
            path,
            headers: Mutex::default(),
            checking: Mutex::new(0),
            publishing: Mutex::default(),
        }
    }

    pub fn collection(&self) -> MutexGuard<'_, Collection> {
        self.collection
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn headers(&self) -> MutexGuard<'_, HashMap<u64, Vec<(String, String)>>> {
        self.headers.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn save(&self, collection: &Collection) {
        if let Err(error) = collection.save(&self.path) {
            eprintln!("could not save the Link Collector: {error}");
        }
    }
}

/// Tells the window what's collected now. Checks finish at once on several threads, so
/// the copy and the sending happen together, in order.
fn publish(app: &AppHandle) {
    let state = app.state::<AppState>();
    let _in_order = state
        .collector
        .publishing
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let collection = state.collector.collection().clone();
    state.collector.save(&collection);
    let _ = app.emit("collector", collection.packages);
}

/// Adds links, with the headers their browser sent, and starts checking them.
pub fn collect(app: &AppHandle, files: Vec<Captured>) -> Added {
    let state = app.state::<AppState>();
    let in_list: HashSet<String> = state
        .engine
        .list()
        .map(|downloads| downloads.into_iter().map(|download| download.url).collect())
        .unwrap_or_default();

    let urls: Vec<String> = files.iter().map(|file| file.url.clone()).collect();
    let (ids, added) = state.collector.collection().add(&urls, &in_list);
    {
        let collection = state.collector.collection();
        let mut headers = state.collector.headers();
        for id in &ids {
            if let Some(link) = collection.find(*id)
                && let Some(file) = files.iter().find(|file| file.url == link.url)
            {
                let sent = file.headers();
                if !sent.is_empty() {
                    headers.insert(*id, sent);
                }
            }
        }
    }
    publish(app);
    check_waiting(app);
    added
}

/// Starts checking whatever is waiting, a few links at a time.
pub fn check_waiting(app: &AppHandle) {
    let state = app.state::<AppState>();
    let mut checking = state
        .collector
        .checking
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    while *checking < CHECKS_AT_ONCE {
        let Some((id, url)) = state.collector.collection().next_to_check() else {
            break;
        };
        *checking += 1;
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            let outcome = check(&app, id, &url).await;
            let state = app.state::<AppState>();
            state.collector.collection().checked(id, outcome);
            *state
                .collector
                .checking
                .lock()
                .unwrap_or_else(PoisonError::into_inner) -= 1;
            publish(&app);
            check_waiting(&app);
        });
    }
}

async fn check(app: &AppHandle, id: u64, url: &str) -> Checked {
    let state = app.state::<AppState>();
    let headers = state
        .collector
        .headers()
        .get(&id)
        .cloned()
        .unwrap_or_default();
    let login = state.site_login_for(url);
    let inspected = tokio::time::timeout(CHECK_TIME, state.engine.inspect(url, &headers, login));
    match inspected.await {
        Ok(Ok(info)) => Checked::File {
            name: info.file_name,
            size: info.size,
            resumable: info.resumable,
            page: info.is_web_page,
        },
        Ok(Err(error)) => Checked::Failed(error.to_string()),
        Err(_) => Checked::Failed(text!("the server took too long to answer")),
    }
}

// ---------------------------------------------------------------------------------------
// Commands

#[tauri::command]
pub async fn collector_list(state: Managed<'_, AppState>) -> Result<Vec<Package>, String> {
    Ok(state.collector.collection().packages.clone())
}

/// Adds every link found in some text.
#[tauri::command]
pub async fn collector_add_text(app: AppHandle, text: String) -> Result<Added, String> {
    let links = find_links(&text);
    if links.is_empty() {
        return Err(text!("there are no links in that text"));
    }
    let files = links
        .into_iter()
        .map(|url| Captured {
            url,
            ..Captured::default()
        })
        .collect();
    Ok(collect(&app, files))
}

/// Adds the links on the clipboard.
#[tauri::command]
pub async fn collector_add_clipboard(app: AppHandle) -> Result<Added, String> {
    let text = crate::system::clipboard_text().unwrap_or_default();
    collector_add_text(app, text).await
}

/// Moves the chosen links of a capture from the browser into the collector, with the
/// cookies the browser sent.
#[tauri::command]
pub async fn collector_add_capture(
    app: AppHandle,
    state: Managed<'_, AppState>,
    token: u64,
    urls: Vec<String>,
) -> Result<Added, String> {
    let files = state
        .pending()
        .take(token)
        .ok_or(en!("these links have already been handled"))?;
    let files = files
        .into_iter()
        .filter(|file| urls.contains(&file.url) && !file.page)
        .collect();
    Ok(collect(&app, files))
}

#[tauri::command]
pub async fn collector_remove(app: AppHandle, ids: Vec<u64>) -> Result<(), String> {
    let state = app.state::<AppState>();
    state.collector.collection().remove(&ids);
    state.collector.headers().retain(|id, _| !ids.contains(id));
    publish(&app);
    Ok(())
}

#[tauri::command]
pub async fn collector_recheck(app: AppHandle, ids: Vec<u64>) -> Result<(), String> {
    app.state::<AppState>().collector.collection().recheck(&ids);
    publish(&app);
    check_waiting(&app);
    Ok(())
}

#[tauri::command]
pub async fn collector_rename(app: AppHandle, package: u64, name: String) -> Result<(), String> {
    if !app
        .state::<AppState>()
        .collector
        .collection()
        .rename(package, &name)
    {
        return Err(text!("a package needs a name"));
    }
    publish(&app);
    Ok(())
}

#[tauri::command]
pub async fn collector_move(
    app: AppHandle,
    ids: Vec<u64>,
    package: Option<u64>,
    name: Option<String>,
) -> Result<(), String> {
    app.state::<AppState>()
        .collector
        .collection()
        .move_links(&ids, package, name.as_deref());
    publish(&app);
    Ok(())
}

/// Downloads the chosen links. With `package_folders`, each package goes in a folder of
/// its own name inside `dest_dir`. Returns how many were added.
#[tauri::command]
pub async fn collector_start(
    app: AppHandle,
    ids: Vec<u64>,
    dest_dir: Option<PathBuf>,
    package_folders: bool,
    queue_id: Option<i64>,
    paused: bool,
) -> Result<usize, String> {
    let state = app.state::<AppState>();
    let taken = state.collector.collection().take(&ids);
    let mut added = 0;
    let mut failed = None;
    let mut left = Vec::new();
    for (link, package) in taken {
        if failed.is_some() {
            left.push(link);
            continue;
        }
        let headers = state
            .collector
            .headers()
            .remove(&link.id)
            .unwrap_or_default();
        let folder = match (&dest_dir, package_folders) {
            (Some(base), true) => Some(base.join(engine::name::sanitize(&package))),
            (base, _) => base.clone(),
        };
        let mut request = AddRequest::from_captured(Captured {
            url: link.url.clone(),
            file_name: link.name.clone().filter(|_| link.status == Status::Online),
            ..Captured::default()
        });
        request.dest_dir = folder;
        request.queue_id = queue_id;
        request.paused = paused;
        match add_download_now(&state, request, headers) {
            Ok(_) => added += 1,
            Err(problem) => {
                failed = Some(problem);
                left.push(link);
            }
        }
    }
    // What couldn't be added stays collected, in a package of its own.
    if !left.is_empty() {
        let urls: Vec<String> = left.iter().map(|link| link.url.clone()).collect();
        state.collector.collection().add(&urls, &HashSet::new());
    }
    publish(&app);
    match failed {
        Some(problem) if added == 0 => Err(problem),
        _ => Ok(added),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn urls(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    fn online(name: &str) -> Checked {
        Checked::File {
            name: name.to_owned(),
            size: Some(100),
            resumable: true,
            page: false,
        }
    }

    #[test]
    fn links_are_found_in_any_text() {
        let text = r#"Parts: https://example.com/a.part1.rar, https://example.com/a.part2.rar.
<a href="https://www.dropbox.com/s/x/y.zip?dl=0">mirror</a> (see https://en.wikipedia.org/wiki/Rust_(programming_language))
ftp://ftp.example.org/pub/file.iso and again https://example.com/a.part1.rar; not a link: example.com"#;
        assert_eq!(
            find_links(text),
            urls(&[
                "https://example.com/a.part1.rar",
                "https://example.com/a.part2.rar",
                "https://www.dropbox.com/s/x/y.zip?dl=0",
                "https://en.wikipedia.org/wiki/Rust_(programming_language)",
                "ftp://ftp.example.org/pub/file.iso",
            ])
        );
        assert!(find_links("nothing here, just words").is_empty());
    }

    #[test]
    fn split_archives_are_named_by_their_set() {
        let cases = [
            ("Film.part01.rar", Some("Film")),
            ("Film.part2.rar", Some("Film")),
            ("Film.rar", Some("Film")),
            ("Film.r00", Some("Film")),
            ("Film.z01", Some("Film")),
            ("Film.7z.001", Some("Film")),
            ("Film.zip.002", Some("Film")),
            ("Film.001", Some("Film")),
            ("Film.zip", None),
            ("Film.mkv", None),
            ("setup.exe", None),
            ("photo.raw", None),
        ];
        for (name, set) in cases {
            assert_eq!(archive_set(name).as_deref(), set, "{name}");
        }
    }

    #[test]
    fn links_already_collected_are_not_added_twice() {
        let mut collection = Collection::default();
        let (first, added) = collection.add(
            &urls(&[
                "https://a.example/1.bin",
                "https://a.example/2.bin",
                "https://a.example/1.bin",
            ]),
            &HashSet::new(),
        );
        assert_eq!(first.len(), 2);
        assert_eq!(added.repeated, 1);
        assert_eq!(collection.packages[0].name, "a.example");

        let (second, added) = collection.add(
            &urls(&["https://a.example/2.bin", "https://b.example/3.bin"]),
            &HashSet::new(),
        );
        assert_eq!(second.len(), 1);
        assert_eq!(added.repeated, 1);
        assert_eq!(collection.packages.len(), 2);
    }

    #[test]
    fn a_link_already_downloading_is_marked() {
        let mut collection = Collection::default();
        let in_list = HashSet::from(["https://a.example/1.bin".to_owned()]);
        collection.add(
            &urls(&["https://a.example/1.bin", "https://a.example/2.bin"]),
            &in_list,
        );
        let marks: Vec<bool> = collection.links().map(|link| link.in_list).collect();
        assert_eq!(marks, [true, false]);
    }

    #[test]
    fn parts_of_a_split_archive_gather_in_one_package() {
        let mut collection = Collection::default();
        let (ids, _) = collection.add(
            &urls(&[
                "https://host.example/x/1",
                "https://host.example/x/2",
                "https://host.example/x/3",
                "https://host.example/x/4",
            ]),
            &HashSet::new(),
        );
        collection.checked(ids[0], online("Holiday.part1.rar"));
        collection.checked(ids[1], online("readme.txt"));
        collection.checked(ids[2], online("Holiday.part2.rar"));
        collection.checked(ids[3], Checked::Failed("gone".to_owned()));

        let names: Vec<(&str, usize)> = collection
            .packages
            .iter()
            .map(|package| (package.name.as_str(), package.links.len()))
            .collect();
        assert_eq!(names, [("host.example", 2), ("Holiday", 2)]);
        let offline = collection.find(ids[3]).unwrap();
        assert_eq!(offline.status, Status::Offline);
        assert_eq!(offline.problem.as_deref(), Some("gone"));
    }

    #[test]
    fn a_package_the_user_named_keeps_its_links() {
        let mut collection = Collection::default();
        let (ids, _) = collection.add(&urls(&["https://h.example/1"]), &HashSet::new());
        let package = collection.packages[0].id;
        assert!(collection.rename(package, "Mine"));
        collection.checked(ids[0], online("Big.part1.rar"));
        assert_eq!(collection.packages.len(), 1);
        assert_eq!(collection.packages[0].name, "Mine");
        assert!(!collection.rename(package, "  "));
    }

    #[test]
    fn checking_goes_through_the_waiting_links_once() {
        let mut collection = Collection::default();
        let (ids, _) = collection.add(
            &urls(&["https://h.example/1", "https://h.example/2"]),
            &HashSet::new(),
        );
        assert_eq!(collection.next_to_check().map(|(id, _)| id), Some(ids[0]));
        assert_eq!(collection.next_to_check().map(|(id, _)| id), Some(ids[1]));
        assert_eq!(collection.next_to_check(), None);

        collection.checked(ids[0], Checked::Failed("x".to_owned()));
        collection.recheck(&[ids[0], ids[1]]);
        // The one still being checked isn't asked for twice.
        assert_eq!(collection.next_to_check().map(|(id, _)| id), Some(ids[0]));
        assert_eq!(collection.next_to_check(), None);
    }

    #[test]
    fn links_move_between_packages_and_empty_ones_go() {
        let mut collection = Collection::default();
        let (first, _) = collection.add(
            &urls(&["https://a.example/1", "https://a.example/2"]),
            &HashSet::new(),
        );
        let (second, _) = collection.add(&urls(&["https://b.example/3"]), &HashSet::new());
        let target = collection.packages[1].id;
        collection.move_links(&[first[0], first[1]], Some(target), None);
        assert_eq!(collection.packages.len(), 1);
        assert_eq!(collection.packages[0].links.len(), 3);

        collection.move_links(&[second[0]], None, Some("Picked"));
        assert_eq!(collection.packages.len(), 2);
        assert_eq!(collection.packages[1].name, "Picked");
    }

    #[test]
    fn taking_links_leaves_the_rest() {
        let mut collection = Collection::default();
        let (ids, _) = collection.add(
            &urls(&["https://a.example/1", "https://a.example/2"]),
            &HashSet::new(),
        );
        let taken = collection.take(&[ids[0]]);
        assert_eq!(taken.len(), 1);
        assert_eq!(taken[0].1, "a.example");
        assert_eq!(collection.len(), 1);
        collection.take(&[ids[1]]);
        assert!(collection.packages.is_empty());
    }

    #[test]
    fn a_check_cut_short_is_done_again_after_a_restart() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("collector.json");
        let mut collection = Collection::default();
        let (ids, _) = collection.add(&urls(&["https://a.example/1"]), &HashSet::new());
        collection.next_to_check();
        collection.save(&path).unwrap();

        let loaded = Collection::load(&path);
        assert_eq!(loaded.find(ids[0]).unwrap().status, Status::Waiting);
    }

    #[test]
    fn the_collector_has_a_limit() {
        let mut collection = Collection::default();
        let many: Vec<String> = (0..MAX_LINKS + 3)
            .map(|n| format!("https://a.example/{n}"))
            .collect();
        let (ids, added) = collection.add(&many, &HashSet::new());
        assert_eq!(ids.len(), MAX_LINKS);
        assert_eq!(added.over_limit, 3);
    }
}
