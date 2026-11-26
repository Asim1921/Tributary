//! Watching a video while it downloads. The download is fetched in order (its end first,
//! where a video's index often is, then from the start), and a small web server on this
//! computer alone hands a player what's on disk so far, waiting for what isn't yet.
//!
//! VLC is used if it's installed, as it plays anything; otherwise the default browser,
//! which plays MP4 and WebM. Each file is reached by a random address, and the server
//! answers this computer only.

use std::collections::HashMap;
use std::convert::Infallible;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use engine::DownloadId;
use http_body_util::Full;
use hyper::body::{Bytes, Incoming};
use hyper::header::{
    ACCEPT_RANGES, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, RANGE,
};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tauri::{AppHandle, Manager, State as Managed};
use tauri_plugin_opener::OpenerExt;
use tokio::net::TcpListener;

use crate::commands::AppState;

/// The most sent in one answer. A player asks again for more.
const MAX_ANSWER: u64 = 8 << 20;

/// How long an answer waits for bytes that aren't downloaded yet.
const WAIT_FOR_DATA: Duration = Duration::from_secs(60);

/// Set by the tests, so nothing opens on the screen.
const NO_PLAYER_VARIABLE: &str = "TRIBUTARY_NO_PLAYER";

/// What an address plays.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    Download(DownloadId),
    /// A torrent's row in the list.
    Torrent(i64),
}

/// The server and the files it offers.
#[derive(Default)]
pub struct Previews {
    port: tokio::sync::Mutex<Option<u16>>,
    files: Mutex<HashMap<String, Target>>,
}

impl Previews {
    fn files(&self) -> MutexGuard<'_, HashMap<String, Target>> {
        self.files.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The address for a file, the same each time it's asked for.
    fn token_for(&self, target: Target) -> String {
        let mut files = self.files();
        if let Some((token, _)) = files.iter().find(|(_, known)| **known == target) {
            return token.clone();
        }
        let mut bytes = [0u8; 16];
        let _ = getrandom::fill(&mut bytes);
        let token: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        files.insert(token.clone(), target);
        token
    }
}

/// A requested range, `start..=end`, `end` left open as `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Wanted {
    pub start: u64,
    pub end: Option<u64>,
}

/// Reads a `Range: bytes=…` header. Only one range is served; with none, it's all of it.
pub fn parse_range(header: Option<&str>) -> Option<Wanted> {
    let Some(header) = header else {
        return Some(Wanted {
            start: 0,
            end: None,
        });
    };
    let spec = header.trim().strip_prefix("bytes=")?;
    if spec.contains(',') {
        return None;
    }
    let (start, end) = spec.split_once('-')?;
    let start = start.trim();
    let end = end.trim();
    if start.is_empty() {
        // The last N bytes aren't asked for by players; not served.
        return None;
    }
    let start = start.parse().ok()?;
    let end = if end.is_empty() {
        None
    } else {
        Some(end.parse().ok()?)
    };
    if end.is_some_and(|end| end < start) {
        return None;
    }
    Some(Wanted { start, end })
}

/// The stretch to send now: from `start` up to what's ready, what was asked for, and the
/// most one answer holds. `None` while nothing at `start` is ready.
pub fn answerable(wanted: Wanted, ready: &[(u64, u64)]) -> Option<(u64, u64)> {
    let (_, ready_end) = ready
        .iter()
        .find(|(from, to)| *from <= wanted.start && wanted.start < *to)?;
    let mut end = (*ready_end).min(wanted.start + MAX_ANSWER);
    if let Some(asked) = wanted.end {
        end = end.min(asked + 1);
    }
    Some((wanted.start, end))
}

/// The content type a player expects, by the file's name.
pub fn content_type(name: &str) -> &'static str {
    match name
        .rsplit('.')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "mp4" | "m4v" => "video/mp4",
        "webm" => "video/webm",
        "mkv" => "video/x-matroska",
        "mov" => "video/quicktime",
        "avi" => "video/x-msvideo",
        "ts" | "mts" | "m2ts" => "video/mp2t",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "ogg" | "opus" => "audio/ogg",
        "flac" => "audio/flac",
        "wav" => "audio/wav",
        _ => "application/octet-stream",
    }
}

fn reply(status: StatusCode) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::new()));
    *response.status_mut() = status;
    response
}

/// Bytes ready to send, with where they sit in the whole.
struct Piece {
    bytes: Vec<u8>,
    start: u64,
    total: Option<u64>,
}

async fn handle(app: AppHandle, request: Request<Incoming>) -> Response<Full<Bytes>> {
    if request.method() != Method::GET && request.method() != Method::HEAD {
        return reply(StatusCode::METHOD_NOT_ALLOWED);
    }
    let token = request
        .uri()
        .path()
        .trim_start_matches('/')
        .split('/')
        .next()
        .unwrap_or_default()
        .to_owned();
    let name = request
        .uri()
        .path()
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_owned();
    let target = app.state::<Previews>().files().get(&token).copied();
    let Some(target) = target else {
        return reply(StatusCode::NOT_FOUND);
    };
    let range = request
        .headers()
        .get(RANGE)
        .and_then(|value| value.to_str().ok());
    let Some(wanted) = parse_range(range) else {
        return reply(StatusCode::RANGE_NOT_SATISFIABLE);
    };

    let piece = match target {
        Target::Download(id) => download_piece(&app, id, wanted).await,
        Target::Torrent(row) => torrent_piece(&app, row, wanted).await,
    };
    let piece = match piece {
        Ok(piece) => piece,
        Err(status) => return reply(status),
    };

    let end = piece.start + piece.bytes.len() as u64;
    let total = piece
        .total
        .map_or_else(|| "*".to_owned(), |total| total.to_string());
    let length = piece.bytes.len();
    let body = if request.method() == Method::HEAD {
        Bytes::new()
    } else {
        Bytes::from(piece.bytes)
    };
    let mut response = Response::new(Full::new(body));
    *response.status_mut() = StatusCode::PARTIAL_CONTENT;
    let headers = response.headers_mut();
    let set = |headers: &mut hyper::HeaderMap, name, value: String| {
        if let Ok(value) = value.parse() {
            headers.insert(name, value);
        }
    };
    set(headers, CONTENT_TYPE, content_type(&name).to_owned());
    set(headers, ACCEPT_RANGES, "bytes".to_owned());
    set(headers, CACHE_CONTROL, "no-store".to_owned());
    set(headers, CONTENT_LENGTH, length.to_string());
    set(
        headers,
        CONTENT_RANGE,
        format!("bytes {}-{}/{total}", piece.start, end.saturating_sub(1)),
    );
    response
}

/// Waits until the bytes asked for are on disk, then reads them.
async fn download_piece(
    app: &AppHandle,
    id: DownloadId,
    wanted: Wanted,
) -> Result<Piece, StatusCode> {
    let state = app.state::<AppState>();
    let deadline = Instant::now() + WAIT_FOR_DATA;
    loop {
        let file = state
            .engine
            .preview_file(id)
            .map_err(|_| StatusCode::NOT_FOUND)?;
        if file.size.is_some_and(|size| wanted.start >= size) {
            return Err(StatusCode::RANGE_NOT_SATISFIABLE);
        }
        if let (Some(path), Some((start, end))) = (&file.path, answerable(wanted, &file.ready)) {
            let path = path.clone();
            let bytes = tokio::task::spawn_blocking(move || read_at(&path, start, end))
                .await
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
                .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
            return Ok(Piece {
                bytes,
                start,
                total: file.size,
            });
        }
        if file.complete || !file.running || Instant::now() > deadline {
            return Err(StatusCode::SERVICE_UNAVAILABLE);
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
}

fn read_at(path: &PathBuf, start: u64, end: u64) -> std::io::Result<Vec<u8>> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = vec![0u8; (end - start) as usize];
    file.read_exact(&mut bytes)?;
    Ok(bytes)
}

/// Reads from a torrent's file, which fetches the pieces asked for first.
async fn torrent_piece(app: &AppHandle, row: i64, wanted: Wanted) -> Result<Piece, StatusCode> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};

    let (mut stream, length) = crate::torrents::media_stream(app, row)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;
    if wanted.start >= length {
        return Err(StatusCode::RANGE_NOT_SATISFIABLE);
    }
    let end = (wanted.start + MAX_ANSWER)
        .min(length)
        .min(wanted.end.map_or(u64::MAX, |end| end + 1));
    stream
        .seek(SeekFrom::Start(wanted.start))
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    let mut bytes = vec![0u8; (end - wanted.start) as usize];
    tokio::time::timeout(WAIT_FOR_DATA, stream.read_exact(&mut bytes))
        .await
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?
        .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
    Ok(Piece {
        bytes,
        start: wanted.start,
        total: Some(length),
    })
}

/// Starts the server the first time it's needed. Returns its port.
async fn ensure_server(app: &AppHandle) -> Result<u16, String> {
    let previews = app.state::<Previews>();
    let mut port = previews.port.lock().await;
    if let Some(port) = *port {
        return Ok(port);
    }
    let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .await
        .map_err(|error| text!("couldn't start the player's server: {error}"))?;
    let bound = listener
        .local_addr()
        .map_err(|error| error.to_string())?
        .port();
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        loop {
            let Ok((stream, peer)) = listener.accept().await else {
                continue;
            };
            if !peer.ip().is_loopback() {
                continue;
            }
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                let service = service_fn(move |request| {
                    let app = app.clone();
                    async move { Ok::<_, Infallible>(handle(app, request).await) }
                });
                let _ = http1::Builder::new()
                    .serve_connection(TokioIo::new(stream), service)
                    .await;
            });
        }
    });
    *port = Some(bound);
    Ok(bound)
}

/// VLC, where it's usually installed.
fn find_vlc() -> Option<PathBuf> {
    ["ProgramFiles", "ProgramFiles(x86)"]
        .iter()
        .filter_map(std::env::var_os)
        .map(|folder| {
            PathBuf::from(folder)
                .join("VideoLAN")
                .join("VLC")
                .join("vlc.exe")
        })
        .find(|path| path.is_file())
}

/// Starts playing a download, or a torrent's video, as it comes. Returns the address the
/// player was given.
#[tauri::command]
pub async fn preview_download(
    app: AppHandle,
    state: Managed<'_, AppState>,
    id: i64,
) -> Result<String, String> {
    let (target, name) = if crate::torrents::torrent_of(id).is_some() {
        let name = crate::torrents::media_name(&app, id).await?;
        (Target::Torrent(id), name)
    } else {
        let download = state
            .engine
            .get(DownloadId(id))
            .map_err(|error| error.to_string())?;
        if download.is_stream {
            return Err(text!(
                "a stream can be watched once it's joined, not while it downloads"
            ));
        }
        state
            .engine
            .play_in_order(DownloadId(id))
            .await
            .map_err(|error| error.to_string())?;
        let name = download.file_name.unwrap_or_else(|| "video".to_owned());
        (Target::Download(DownloadId(id)), name)
    };
    let port = ensure_server(&app).await?;
    let token = app.state::<Previews>().token_for(target);
    let encoded: String = url::form_urlencoded::byte_serialize(name.as_bytes())
        .collect::<String>()
        .replace('+', "%20");
    let address = format!("http://127.0.0.1:{port}/{token}/{encoded}");

    if std::env::var_os(NO_PLAYER_VARIABLE).is_none() {
        match find_vlc() {
            Some(vlc) => {
                std::process::Command::new(vlc)
                    .arg(&address)
                    .spawn()
                    .map_err(|error| text!("couldn't start VLC: {error}"))?;
            }
            None => app
                .opener()
                .open_url(&address, None::<&str>)
                .map_err(|error| error.to_string())?,
        }
    }
    Ok(address)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ranges_are_read_as_players_send_them() {
        assert_eq!(
            parse_range(None),
            Some(Wanted {
                start: 0,
                end: None
            })
        );
        assert_eq!(
            parse_range(Some("bytes=0-")),
            Some(Wanted {
                start: 0,
                end: None
            })
        );
        assert_eq!(
            parse_range(Some("bytes=100-199")),
            Some(Wanted {
                start: 100,
                end: Some(199)
            })
        );
        assert_eq!(parse_range(Some("bytes=-500")), None);
        assert_eq!(parse_range(Some("bytes=0-1,5-9")), None);
        assert_eq!(parse_range(Some("bytes=9-1")), None);
        assert_eq!(parse_range(Some("items=0-1")), None);
    }

    #[test]
    fn only_what_is_on_disk_is_sent() {
        let ready = [(0, 1000), (5000, 6000)];
        assert_eq!(
            answerable(
                Wanted {
                    start: 0,
                    end: None
                },
                &ready
            ),
            Some((0, 1000))
        );
        assert_eq!(
            answerable(
                Wanted {
                    start: 100,
                    end: Some(199)
                },
                &ready
            ),
            Some((100, 200))
        );
        assert_eq!(
            answerable(
                Wanted {
                    start: 5500,
                    end: None
                },
                &ready
            ),
            Some((5500, 6000))
        );
        assert_eq!(
            answerable(
                Wanted {
                    start: 2000,
                    end: None
                },
                &ready
            ),
            None
        );
        assert_eq!(
            answerable(
                Wanted {
                    start: 1000,
                    end: None
                },
                &ready
            ),
            None
        );
        let big = [(0, 100 << 20)];
        assert_eq!(
            answerable(
                Wanted {
                    start: 0,
                    end: None
                },
                &big
            ),
            Some((0, MAX_ANSWER))
        );
    }

    #[test]
    fn players_are_told_what_they_are_playing() {
        assert_eq!(content_type("Film.MP4"), "video/mp4");
        assert_eq!(content_type("a.webm"), "video/webm");
        assert_eq!(content_type("song.mp3"), "audio/mpeg");
        assert_eq!(content_type("thing.bin"), "application/octet-stream");
    }
}
