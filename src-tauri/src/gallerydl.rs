//! gallery-dl, for galleries on sites where the page itself only shows previews: it finds
//! each picture and video at full size, which Tributary then downloads itself, through the
//! "Page media" queue, as it does a page's pictures.
//!
//! Like yt-dlp it's installed from its own releases (on Codeberg) and checked against the
//! checksum published beside it. It's run with its settings files ignored and is never given
//! cookies or logins, so it only sees what anyone can.

use std::env;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use serde_json::Value;
use tauri::{AppHandle, State as Managed};
use tokio::process::Command;
use url::Url;

use crate::capture::{self, BatchFrom, Captured};
use crate::commands::AppState;

pub const MISSING: &str = en!("gallery-dl is needed to look for pictures on this page");

const PROGRAM: &str = "gallery-dl.exe";
/// Where the latest release is described.
const LATEST: &str = "https://codeberg.org/api/v1/repos/mikf/gallery-dl/releases/latest";
const DOWNLOADS: &str = "https://codeberg.org/mikf/gallery-dl/releases/download";

/// The most files taken from one page.
const MAX_FILES: usize = 500;
const TIME_LIMIT: Duration = Duration::from_secs(120);
const MAX_ANSWER_BYTES: u64 = 64 << 20;

/// Where gallery-dl is: the one chosen in Options, or Tributary's own, or one on the PATH.
pub fn find_program(
    chosen: &str,
    tools: &Path,
    search_path: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    let chosen = chosen.trim();
    if !chosen.is_empty() {
        return Some(PathBuf::from(chosen)).filter(|path| path.is_file());
    }
    let own = tools.join(PROGRAM);
    if own.is_file() {
        return Some(own);
    }
    env::split_paths(search_path?)
        .map(|folder| folder.join(PROGRAM))
        .find(|path| path.is_file())
}

fn program_for(state: &AppState) -> Option<PathBuf> {
    let chosen = state.settings_snapshot().gallery_dl_path;
    find_program(
        &chosen,
        &crate::ytdlp::tools_folder(&state.settings_path),
        env::var_os("PATH").as_deref(),
    )
}

/// gallery-dl's command line for a page. The page comes last, after `--`, so nothing in
/// its address can be taken for an option.
pub fn arguments(page: &Url) -> Vec<String> {
    vec![
        "--config-ignore".to_owned(),
        "--no-input".to_owned(),
        // Follows a gallery's own sub-pages, such as an album's, as -j alone doesn't.
        "--resolve-json".to_owned(),
        "--range".to_owned(),
        format!("1-{MAX_FILES}"),
        "--".to_owned(),
        page.to_string(),
    ]
}

/// A file gallery-dl found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    pub url: String,
    pub name: Option<String>,
    /// `image` or `video`, as a page's own pictures are named.
    pub kind: &'static str,
}

/// Reads what `--resolve-json` prints: a list of messages, where `[3, url, details]` is a
/// file and `[-1, {"error", "message"}]` a failure. Only web addresses are kept; a video
/// gallery-dl hands to yt-dlp (`ytdl:…`) is left out.
pub fn parse(text: &str) -> Result<Vec<Found>, String> {
    let messages: Value = serde_json::from_str(text.trim())
        .map_err(|_| text!("gallery-dl's answer couldn't be read"))?;
    let mut found = Vec::new();
    let mut failure = None;
    for message in messages.as_array().into_iter().flatten() {
        let Some(parts) = message.as_array() else {
            continue;
        };
        match parts.first().and_then(Value::as_i64) {
            Some(3) => {
                let Some(address) = parts.get(1).and_then(Value::as_str) else {
                    continue;
                };
                let Ok(url) = Url::parse(address) else {
                    continue;
                };
                if !matches!(url.scheme(), "http" | "https")
                    || found.iter().any(|item: &Found| item.url == address)
                {
                    continue;
                }
                let details = parts.get(2);
                let field = |key: &str| {
                    details
                        .and_then(|details| details.get(key))
                        .and_then(Value::as_str)
                };
                let extension = field("extension").unwrap_or_default().to_ascii_lowercase();
                let name = field("filename")
                    .filter(|name| !name.is_empty())
                    .map(|name| {
                        if extension.is_empty() {
                            name.to_owned()
                        } else {
                            format!("{name}.{extension}")
                        }
                    })
                    .map(|name| engine::name::sanitize(&name));
                let kind = if matches!(extension.as_str(), "mp4" | "webm" | "mov" | "m4v" | "mkv") {
                    "video"
                } else {
                    "image"
                };
                found.push(Found {
                    url: address.to_owned(),
                    name,
                    kind,
                });
                if found.len() >= MAX_FILES {
                    break;
                }
            }
            Some(-1) => {
                let details = parts.get(1);
                let message = details
                    .and_then(|details| details.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                failure = Some(message);
            }
            _ => {}
        }
    }
    if found.is_empty() {
        return Err(match failure {
            Some(message) if !message.is_empty() => {
                text!("gallery-dl couldn't read this page: {message}")
            }
            _ => text!("gallery-dl found no pictures on this page"),
        });
    }
    Ok(found)
}

/// Asks gallery-dl what's in a gallery, without downloading any of it.
pub async fn list(program: &Path, page: &Url) -> Result<Vec<Found>, String> {
    let mut command = Command::new(program);
    command
        .args(arguments(page))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x0800_0000);
    let mut child = command
        .spawn()
        .map_err(|error| text!("gallery-dl couldn't start: {error}"))?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let run = async {
        let (answer, complaint, status) = tokio::join!(
            crate::ytdlp::read_limited(stdout, MAX_ANSWER_BYTES),
            crate::ytdlp::read_limited(stderr, 1 << 20),
            child.wait()
        );
        (answer, complaint, status)
    };
    let (answer, complaint, _status) = tokio::time::timeout(TIME_LIMIT, run)
        .await
        .map_err(|_| text!("gallery-dl took too long to read this page"))?;
    // It reports a page it can't read inside its answer, so the answer counts, not how it
    // ended. With no answer, what it complained of says why.
    let answer = String::from_utf8_lossy(&answer);
    if answer.trim().is_empty() {
        let complaint = String::from_utf8_lossy(&complaint);
        let message = complaint
            .lines()
            .map(str::trim)
            .rfind(|line| !line.is_empty())
            .unwrap_or_default()
            .to_owned();
        if !message.is_empty() {
            return Err(text!("gallery-dl couldn't read this page: {message}"));
        }
    }
    parse(&answer)
}

/// Finds a page's pictures and videos through gallery-dl and offers them, as all the
/// pictures on a page are offered, to be saved through the "Page media" queue.
#[tauri::command]
pub async fn gallery_list(
    app: AppHandle,
    state: Managed<'_, AppState>,
    url: String,
) -> Result<usize, String> {
    let page = Url::parse(url.trim())
        .ok()
        .filter(|page| matches!(page.scheme(), "http" | "https"))
        .ok_or(en!("that isn't a web page's address"))?;
    let program = program_for(&state).ok_or(MISSING)?;
    let found = list(&program, &page).await?;
    let count = found.len();
    let files = found
        .into_iter()
        .map(|item| Captured {
            url: item.url,
            file_name: item.name,
            // Sites hand out their full-size files to their own pages.
            referrer: Some(page.to_string()),
            kind: Some(item.kind.to_owned()),
            gallery: true,
            ..Captured::default()
        })
        .collect();
    let title = page.host_str().map(str::to_owned);
    capture::receive_from(
        &app,
        files,
        Some(BatchFrom {
            title,
            gallery: true,
        }),
    )?;
    Ok(count)
}

/// Installs or updates gallery-dl from its latest release, checked against its SHA-256.
#[tauri::command]
pub async fn install_gallery_dl(state: Managed<'_, AppState>) -> Result<String, String> {
    let tools = crate::ytdlp::tools_folder(&state.settings_path);
    let latest = state
        .engine
        .fetch_text(LATEST, &[], None)
        .await
        .map_err(|error| text!("couldn't find gallery-dl's latest release: {error}"))?;
    let tag = serde_json::from_str::<Value>(&latest)
        .ok()
        .and_then(|release| release.get("tag_name")?.as_str().map(str::to_owned))
        .filter(|tag| {
            tag.chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
        })
        .ok_or(en!("couldn't find gallery-dl's latest release"))?;
    crate::ytdlp::install_checked(
        &state.engine,
        &tools,
        &format!("{DOWNLOADS}/{tag}/SHA256SUMS"),
        &format!("{DOWNLOADS}/{tag}/{PROGRAM}"),
        PROGRAM,
    )
    .await
    .map(|path| path.to_string_lossy().into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_pages_address_can_never_become_an_option() {
        let page = Url::parse("https://x.test/a?b=--exec=calc").unwrap();
        let all = arguments(&page);
        let separator = all.iter().position(|item| item == "--").unwrap();
        assert_eq!(all.len(), separator + 2);
        assert_eq!(all.last().unwrap(), page.as_str());
        assert!(all.contains(&"--config-ignore".to_owned()));
        assert!(!all.iter().any(|item| item.contains("cookie")));
    }

    /// As gallery-dl 1.32's DataJob prints it, cut down.
    const ANSWER: &str = r#"[
  [2, {"category": "test", "title": "Holiday"}],
  [3, "https://img.example/full/one.jpg", {"filename": "one", "extension": "jpg", "num": 1}],
  [3, "https://img.example/full/clip.mp4", {"filename": "clip", "extension": "mp4"}],
  [3, "ytdl:https://video.example/watch?v=1", {"filename": "x", "extension": "mp4"}],
  [3, "https://img.example/full/one.jpg", {"filename": "one", "extension": "jpg"}],
  [3, "https://img.example/full/CON.png", {"filename": "CON", "extension": "PNG"}],
  [6, "https://gallery.example/next", {}]
]"#;

    #[test]
    fn what_gallery_dl_finds_is_read() {
        let found = parse(ANSWER).unwrap();
        let summary: Vec<(&str, Option<&str>, &str)> = found
            .iter()
            .map(|item| (item.url.as_str(), item.name.as_deref(), item.kind))
            .collect();
        assert_eq!(
            summary,
            [
                ("https://img.example/full/one.jpg", Some("one.jpg"), "image"),
                (
                    "https://img.example/full/clip.mp4",
                    Some("clip.mp4"),
                    "video"
                ),
                (
                    "https://img.example/full/CON.png",
                    Some("_CON.png"),
                    "image"
                ),
            ]
        );
    }

    #[test]
    fn a_failure_or_nothing_found_is_said() {
        let failed = r#"[[-1, {"error": "NotFoundError", "message": "Requested gallery could not be found"}]]"#;
        assert_eq!(
            parse(failed).unwrap_err(),
            "gallery-dl couldn't read this page: Requested gallery could not be found"
        );
        assert_eq!(
            parse("[]").unwrap_err(),
            "gallery-dl found no pictures on this page"
        );
        assert!(parse("not json").is_err());
    }
}
