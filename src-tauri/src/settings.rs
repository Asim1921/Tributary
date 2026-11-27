//! User settings, kept as a small JSON file.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::rules::{Category, default_categories};
use crate::scanner::{DEFAULT_ARGUMENTS, DEFAULT_SCANNER};
use url::Url;

pub const MIN_CONNECTIONS: usize = 1;
pub const MAX_CONNECTIONS: usize = 32;
const DEFAULT_CONNECTIONS: usize = 8;
const URL_HISTORY_LIMIT: usize = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolbarSize {
    #[default]
    Large,
    Small,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProxyChoice {
    #[default]
    System,
    Direct,
    Manual,
}

/// How many connections to use for a particular server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerRule {
    pub pattern: String,
    pub connections: usize,
}

/// A site with a saved login. The password is in Windows Credential Manager.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SiteLogin {
    pub pattern: String,
    pub username: String,
}

/// Sound files to play for each event. Blank means silent.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Sounds {
    pub complete: String,
    pub failed: String,
    pub queue: String,
}

/// How one column of the download list is shown. The list of columns itself
/// belongs to the UI, so an empty `columns` setting means "use the defaults".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Column {
    pub id: String,
    pub visible: bool,
    pub width: u32,
}

/// Every field has a default, so settings saved by an older version still load.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    pub download_dir: PathBuf,
    pub temp_dir: Option<PathBuf>,
    pub connections: usize,
    pub theme: Theme,
    pub show_start_dialog: bool,
    pub show_complete_dialog: bool,
    /// Shows a Windows notification when downloads finish while Tributary is out of sight.
    pub notify_in_background: bool,
    /// Looks for a newer release once a day.
    pub check_for_updates: bool,
    /// Lets a phone on the home network send links.
    pub phone_enabled: bool,
    /// The phone's pairing code, as hex. Empty until it's first turned on.
    pub phone_token: String,
    /// The port it last listened on, so a phone's bookmark keeps working. 0 for any.
    pub phone_port: u16,
    /// Tags finished files as coming from the internet, as browsers do, so Windows
    /// SmartScreen and Office's Protected View check them before they're opened.
    pub mark_downloads: bool,
    pub close_to_tray: bool,
    pub start_with_windows: bool,
    pub columns: Vec<Column>,
    /// Toolbar button ids in display order. Empty means the default set.
    pub toolbar: Vec<String>,
    pub toolbar_size: ToolbarSize,
    pub url_history: Vec<String>,
    pub categories: Vec<Category>,
    /// Offers the last folder used instead of the default one.
    pub remember_last_folder: bool,
    pub last_folder: Option<PathBuf>,
    pub speed_limit_enabled: bool,
    pub speed_limit_kb: u64,
    pub quota_enabled: bool,
    pub quota_mb: u64,
    pub quota_hours: u64,
    /// Blank uses the program's own name.
    pub user_agent: String,
    pub proxy_choice: ProxyChoice,
    pub proxy_url: String,
    pub proxy_username: String,
    pub proxy_exceptions: String,
    pub ftp_passive: bool,
    pub server_rules: Vec<ServerRule>,
    pub site_logins: Vec<SiteLogin>,
    pub scan_enabled: bool,
    pub scanner_path: String,
    pub scanner_arguments: String,
    pub sounds: Sounds,
    pub capture_enabled: bool,
    /// File extensions to take from the browser.
    pub capture_types: Vec<String>,
    /// Sites and addresses to leave to the browser.
    pub capture_exclusions: Vec<String>,
    /// `ctrl`, `alt`, `shift` or `none`.
    pub force_key: String,
    pub skip_key: String,
    pub watch_clipboard: bool,
    pub show_drop_target: bool,
    /// Where ffmpeg is. Empty means looking for it on the `PATH`.
    pub ffmpeg_path: String,
    /// Whether the extension shows its panel over video players.
    pub video_panel: bool,
    /// Where yt-dlp is. Empty means the copy Tributary installed, then the `PATH`.
    pub ytdlp_path: String,
    /// The language to speak, such as `ur`. Empty follows Windows.
    pub language: String,
    /// Unpacks archives once they've downloaded.
    pub unpack_enabled: bool,
    /// Into a folder named after the archive, rather than beside it.
    pub unpack_into_folder: bool,
    /// Deletes an archive's files once it's been unpacked.
    pub unpack_delete_archives: bool,
    /// Unpacks archives found inside an archive too.
    pub unpack_nested: bool,
    /// What to do with downloads once they've finished, in order.
    pub after_rules: Vec<crate::rules_after::Rule>,
    /// Says so before a file that's been downloaded before is downloaded again.
    pub warn_downloaded_before: bool,
    /// gallery-dl, when it isn't Tributary's own or on the PATH.
    pub gallery_dl_path: String,
    /// Lets other programs control Tributary as they would aria2.
    pub rpc_enabled: bool,
    pub rpc_port: u16,
    /// What a program must send as `token:…` with every call.
    pub rpc_secret: String,
    /// Answers the home network too, not just this computer.
    pub rpc_home_network: bool,
}

fn default_capture_types() -> Vec<String> {
    [
        "7z", "aac", "apk", "avi", "bin", "bz2", "deb", "dmg", "doc", "docx", "exe", "flac", "flv",
        "gz", "img", "iso", "m4a", "m4v", "mkv", "mov", "mp3", "mp4", "msi", "msix", "ogg", "pdf",
        "ppt", "pptx", "rar", "rpm", "tar", "torrent", "wav", "webm", "wma", "wmv", "xls", "xlsx",
        "xz", "zip",
    ]
    .map(str::to_owned)
    .to_vec()
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            download_dir: PathBuf::new(),
            temp_dir: None,
            connections: DEFAULT_CONNECTIONS,
            theme: Theme::default(),
            show_start_dialog: true,
            show_complete_dialog: true,
            notify_in_background: true,
            check_for_updates: true,
            phone_enabled: false,
            phone_token: String::new(),
            phone_port: 0,
            mark_downloads: true,
            close_to_tray: true,
            start_with_windows: false,
            columns: Vec::new(),
            toolbar: Vec::new(),
            toolbar_size: ToolbarSize::default(),
            url_history: Vec::new(),
            categories: default_categories(),
            remember_last_folder: false,
            last_folder: None,
            speed_limit_enabled: false,
            speed_limit_kb: 1024,
            quota_enabled: false,
            quota_mb: 1024,
            quota_hours: 1,
            user_agent: String::new(),
            proxy_choice: ProxyChoice::default(),
            proxy_url: String::new(),
            proxy_username: String::new(),
            proxy_exceptions: String::new(),
            ftp_passive: true,
            server_rules: Vec::new(),
            site_logins: Vec::new(),
            scan_enabled: false,
            scanner_path: DEFAULT_SCANNER.to_owned(),
            scanner_arguments: DEFAULT_ARGUMENTS.to_owned(),
            sounds: Sounds::default(),
            capture_enabled: true,
            capture_types: default_capture_types(),
            capture_exclusions: Vec::new(),
            force_key: "ctrl".to_owned(),
            skip_key: "alt".to_owned(),
            watch_clipboard: false,
            show_drop_target: false,
            ffmpeg_path: String::new(),
            video_panel: true,
            ytdlp_path: String::new(),
            language: String::new(),
            unpack_enabled: true,
            unpack_into_folder: true,
            unpack_delete_archives: false,
            unpack_nested: true,
            after_rules: Vec::new(),
            warn_downloaded_before: true,
            gallery_dl_path: String::new(),
            rpc_enabled: false,
            rpc_port: 6800,
            rpc_secret: String::new(),
            rpc_home_network: false,
        }
    }
}

impl Settings {
    /// Loads settings, filling gaps with defaults. A corrupt file is set aside rather
    /// than deleted, so nothing is lost and the app still starts.
    pub fn load(path: &Path, default_download_dir: &Path) -> Self {
        let mut settings = match fs::read_to_string(path) {
            Ok(text) => serde_json::from_str(&text).unwrap_or_else(|_| {
                let _ = fs::rename(path, path.with_extension("json.corrupt"));
                Self::default()
            }),
            Err(_) => Self::default(),
        };

        if settings.download_dir.as_os_str().is_empty() {
            settings.download_dir = default_download_dir.to_owned();
        }
        settings.connections = settings.connections.clamp(MIN_CONNECTIONS, MAX_CONNECTIONS);
        settings
    }

    /// Writes to a temporary file first, so a crash can't leave a half-written file.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        if let Some(folder) = path.parent() {
            fs::create_dir_all(folder)?;
        }
        let text = serde_json::to_string_pretty(self).map_err(io::Error::other)?;
        let temporary = path.with_extension("json.tmp");
        fs::write(&temporary, text)?;
        fs::rename(&temporary, path)
    }

    /// The folder a new download should use when nothing more specific applies.
    pub fn default_folder(&self) -> &Path {
        self.last_folder
            .as_deref()
            .filter(|_| self.remember_last_folder)
            .unwrap_or(&self.download_dir)
    }

    /// Puts a URL at the front of the history, without repeats.
    pub fn remember_url(&mut self, url: &str) {
        let url = without_login(url);
        self.url_history.retain(|existing| *existing != url);
        self.url_history.insert(0, url);
        self.url_history.truncate(URL_HISTORY_LIMIT);
    }
}

/// An address with any `user:password@` taken out, because this file is plain text.
fn without_login(url: &str) -> String {
    let Ok(mut parsed) = Url::parse(url) else {
        return url.to_owned();
    };
    if parsed.username().is_empty() && parsed.password().is_none() {
        return url.to_owned();
    }

    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    parsed.into()
}

#[cfg(test)]
mod tests {
    use super::*;

    const DOWNLOADS: &str = r"C:\Users\me\Downloads";

    fn load(path: &Path) -> Settings {
        Settings::load(path, Path::new(DOWNLOADS))
    }

    #[test]
    fn the_default_folder_follows_the_setting() {
        let mut settings = Settings {
            download_dir: PathBuf::from(r"C:\Downloads"),
            last_folder: Some(PathBuf::from(r"D:\Last")),
            ..Settings::default()
        };
        assert_eq!(settings.default_folder(), Path::new(r"C:\Downloads"));

        settings.remember_last_folder = true;
        assert_eq!(settings.default_folder(), Path::new(r"D:\Last"));

        settings.last_folder = None;
        assert_eq!(settings.default_folder(), Path::new(r"C:\Downloads"));
    }

    #[test]
    fn new_settings_come_with_the_standard_categories() {
        assert_eq!(Settings::default().categories.len(), 5);
    }

    #[test]
    fn a_user_can_remove_every_category() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("settings.json");
        let mut settings = load(&path);
        settings.categories.clear();
        settings.save(&path).unwrap();

        assert!(load(&path).categories.is_empty());
    }

    #[test]
    fn a_missing_file_gives_defaults() {
        let folder = tempfile::tempdir().unwrap();
        let settings = load(&folder.path().join("settings.json"));

        assert_eq!(settings.download_dir, PathBuf::from(DOWNLOADS));
        assert_eq!(settings.connections, DEFAULT_CONNECTIONS);
        assert!(settings.show_start_dialog);
    }

    #[test]
    fn settings_survive_saving_and_loading() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("nested").join("settings.json");

        let mut settings = load(&path);
        settings.connections = 16;
        settings.theme = Theme::Dark;
        settings.temp_dir = Some(PathBuf::from(r"D:\temp"));
        settings.columns = vec![Column {
            id: "size".to_owned(),
            visible: false,
            width: 90,
        }];
        settings.save(&path).unwrap();

        assert_eq!(load(&path), settings);
    }

    #[test]
    fn saving_leaves_no_temporary_file() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("settings.json");

        Settings::default().save(&path).unwrap();

        assert_eq!(fs::read_dir(folder.path()).unwrap().count(), 1);
    }

    #[test]
    fn fields_missing_from_an_older_file_get_defaults() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("settings.json");
        fs::write(&path, r#"{ "connections": 4 }"#).unwrap();

        let settings = load(&path);

        assert_eq!(settings.connections, 4);
        assert!(settings.show_complete_dialog);
        // Someone updating keeps the protection browsers give, without having to find it.
        assert!(settings.mark_downloads);
        assert!(settings.notify_in_background);
        assert!(settings.check_for_updates);
        assert!(!settings.phone_enabled, "the phone is never on until asked");
    }

    #[test]
    fn a_corrupt_file_is_kept_and_the_app_still_starts() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("settings.json");
        fs::write(&path, "{ not json").unwrap();

        let settings = load(&path);

        assert_eq!(settings.connections, DEFAULT_CONNECTIONS);
        let kept = fs::read_to_string(path.with_extension("json.corrupt")).unwrap();
        assert_eq!(kept, "{ not json");
    }

    #[test]
    fn out_of_range_connections_are_corrected() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("settings.json");

        fs::write(&path, r#"{ "connections": 0 }"#).unwrap();
        assert_eq!(load(&path).connections, MIN_CONNECTIONS);

        fs::write(&path, r#"{ "connections": 9999 }"#).unwrap();
        assert_eq!(load(&path).connections, MAX_CONNECTIONS);
    }

    #[test]
    fn a_password_in_an_address_never_reaches_the_history() {
        let mut settings = load(Path::new("no-such-file.json"));

        settings.remember_url("https://alice:hunter2@x.test/a.zip?b=1");

        assert_eq!(settings.url_history, ["https://x.test/a.zip?b=1"]);
    }

    #[test]
    fn url_history_moves_repeats_to_the_front_and_stays_bounded() {
        let mut settings = Settings::default();
        settings.remember_url("a");
        settings.remember_url("b");
        settings.remember_url("a");
        assert_eq!(settings.url_history, ["a", "b"]);

        for number in 0..100 {
            settings.remember_url(&number.to_string());
        }
        assert_eq!(settings.url_history.len(), URL_HISTORY_LIMIT);
        assert_eq!(settings.url_history[0], "99");
    }
}
