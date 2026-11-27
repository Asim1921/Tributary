//! An API other programs can control Tributary with, as they would aria2: its JSON-RPC,
//! at `http://127.0.0.1:6800/jsonrpc` unless another port is chosen. AriaNg, browser
//! add-ons made for aria2, and scripts then work with Tributary unchanged.
//!
//! Off until turned on in Options. Every call needs the secret, sent as aria2's
//! `token:…` first parameter. It answers this computer only, unless the home network is
//! allowed too. Notifications over WebSocket aren't offered; clients ask again instead.

use std::convert::Infallible;
use std::future::Future;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, PoisonError};

use engine::State;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde::Serialize;
use serde_json::{Value, json};
use tauri::{AppHandle, Manager, State as Managed};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

use crate::commands::AppState;
use crate::remote::{self, Item};

/// The most a request may carry.
const MAX_BODY_BYTES: usize = 1 << 20;

/// The version reported, so clients that check it treat Tributary as a current aria2.
const ARIA2_VERSION: &str = "1.37.0";

const METHODS: [&str; 33] = [
    "aria2.addUri",
    "aria2.remove",
    "aria2.forceRemove",
    "aria2.pause",
    "aria2.forcePause",
    "aria2.pauseAll",
    "aria2.forcePauseAll",
    "aria2.unpause",
    "aria2.unpauseAll",
    "aria2.tellStatus",
    "aria2.getUris",
    "aria2.getFiles",
    "aria2.getPeers",
    "aria2.getServers",
    "aria2.tellActive",
    "aria2.tellWaiting",
    "aria2.tellStopped",
    "aria2.changePosition",
    "aria2.changeUri",
    "aria2.getOption",
    "aria2.changeOption",
    "aria2.getGlobalOption",
    "aria2.changeGlobalOption",
    "aria2.getGlobalStat",
    "aria2.purgeDownloadResult",
    "aria2.removeDownloadResult",
    "aria2.getVersion",
    "aria2.getSessionInfo",
    "aria2.saveSession",
    "aria2.shutdown",
    "system.multicall",
    "system.listMethods",
    "system.listNotifications",
];

/// What the API acts on: the app, or a stand-in in the tests.
pub trait Backend: Sync {
    fn items(&self) -> Vec<Item>;
    fn add(
        &self,
        addresses: &[String],
        folder: Option<PathBuf>,
        name: Option<String>,
        paused: bool,
    ) -> Result<i64, String>;
    fn pause(&self, id: i64) -> impl Future<Output = Result<(), String>> + Send;
    fn resume(&self, id: i64) -> Result<(), String>;
    fn remove(&self, id: i64) -> impl Future<Output = Result<(), String>> + Send;
    fn speed_limit(&self) -> Option<u64>;
    fn set_speed_limit(&self, bytes_per_second: Option<u64>) -> Result<(), String>;
    fn folder(&self) -> PathBuf;
    fn connections(&self) -> usize;
}

/// The app itself, through the same actions the phone page uses.
struct App(AppHandle);

impl Backend for App {
    fn items(&self) -> Vec<Item> {
        remote::items(&self.0)
    }

    fn add(
        &self,
        addresses: &[String],
        folder: Option<PathBuf>,
        name: Option<String>,
        paused: bool,
    ) -> Result<i64, String> {
        remote::add_now(&self.0, addresses, folder, name, paused)
    }

    fn pause(&self, id: i64) -> impl Future<Output = Result<(), String>> + Send {
        let app = self.0.clone();
        async move { remote::pause(&app, id).await }
    }

    fn resume(&self, id: i64) -> Result<(), String> {
        remote::resume(&self.0, id)
    }

    fn remove(&self, id: i64) -> impl Future<Output = Result<(), String>> + Send {
        let app = self.0.clone();
        async move { remote::remove(&app, id).await }
    }

    fn speed_limit(&self) -> Option<u64> {
        remote::speed_limit(&self.0)
    }

    fn set_speed_limit(&self, bytes_per_second: Option<u64>) -> Result<(), String> {
        remote::set_speed_limit(&self.0, bytes_per_second)
    }

    fn folder(&self) -> PathBuf {
        self.0.state::<AppState>().settings_snapshot().download_dir
    }

    fn connections(&self) -> usize {
        self.0.state::<AppState>().settings_snapshot().connections
    }
}

/// aria2 names a download by 16 hex digits.
pub fn gid(id: i64) -> String {
    format!("{:016x}", id as u64)
}

pub fn id_of(gid: &str) -> Option<i64> {
    (gid.len() == 16)
        .then(|| u64::from_str_radix(gid, 16).ok())
        .flatten()
        .map(|id| id as i64)
}

/// A speed as aria2 takes it: bytes, or with `K` or `M`. `0` is no limit.
pub fn parse_speed(text: &str) -> Option<u64> {
    let text = text.trim();
    let (number, unit) = match text.chars().last()? {
        'k' | 'K' => (&text[..text.len() - 1], 1024),
        'm' | 'M' => (&text[..text.len() - 1], 1 << 20),
        _ => (text, 1),
    };
    number.trim().parse::<u64>().ok().map(|value| value * unit)
}

fn status_name(item: &Item) -> &'static str {
    match item.state {
        State::Running => "active",
        State::Paused if item.waiting => "waiting",
        State::Paused => "paused",
        State::Completed => "complete",
        State::Failed => "error",
    }
}

fn file_of(item: &Item) -> Value {
    let path = item
        .path
        .clone()
        .or_else(|| item.name.as_ref().map(|name| item.folder.join(name)))
        .unwrap_or_else(|| item.folder.clone());
    let total = item.size.unwrap_or(0);
    let done = if item.state == State::Completed {
        total.max(item.downloaded)
    } else {
        item.downloaded
    };
    let mut uris = vec![json!({ "uri": item.url, "status": "used" })];
    uris.extend(
        item.mirrors
            .iter()
            .map(|mirror| json!({ "uri": mirror, "status": "waiting" })),
    );
    json!({
        "index": "1",
        "path": path.to_string_lossy(),
        "length": total.to_string(),
        "completedLength": done.to_string(),
        "selected": "true",
        "uris": uris,
    })
}

/// A download as aria2 describes one. aria2 sends its numbers as strings.
fn status_of(item: &Item, keys: &[String]) -> Value {
    let total = item.size.unwrap_or(0);
    let done = if item.state == State::Completed {
        total.max(item.downloaded)
    } else {
        item.downloaded
    };
    let active = item.state == State::Running;
    let all = json!({
        "gid": gid(item.id),
        "status": status_name(item),
        "totalLength": total.to_string(),
        "completedLength": done.to_string(),
        "uploadLength": "0",
        "downloadSpeed": item.speed.to_string(),
        "uploadSpeed": "0",
        "connections": if active { "1" } else { "0" },
        "numPieces": "1",
        "pieceLength": total.max(1).to_string(),
        "dir": item.folder.to_string_lossy(),
        "files": [file_of(item)],
        "errorCode": if item.state == State::Failed { "1" } else { "0" },
        "errorMessage": item.error.clone().unwrap_or_default(),
    });
    if keys.is_empty() {
        return all;
    }
    let mut kept = serde_json::Map::new();
    for key in keys {
        if let Some(value) = all.get(key) {
            kept.insert(key.clone(), value.clone());
        }
    }
    Value::Object(kept)
}

type Failure = (i64, String);

fn failure(message: impl Into<String>) -> Failure {
    (1, message.into())
}

fn keys_from(value: Option<&Value>) -> Vec<String> {
    value
        .and_then(Value::as_array)
        .map(|keys| {
            keys.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn find(backend: &impl Backend, params: &[Value]) -> Result<Item, Failure> {
    let gid = params
        .first()
        .and_then(Value::as_str)
        .ok_or_else(|| failure("a GID is needed"))?;
    let id = id_of(gid).ok_or_else(|| failure(format!("GID {gid} is not valid")))?;
    backend
        .items()
        .into_iter()
        .find(|item| item.id == id)
        .ok_or_else(|| failure(format!("GID {gid} is not found")))
}

/// A page of a list, as tellWaiting and tellStopped take one. A negative offset counts
/// from the end, going backwards, as aria2's does.
fn page(items: Vec<&Item>, offset: i64, count: i64) -> Vec<&Item> {
    let count = count.max(0) as usize;
    if offset >= 0 {
        items
            .into_iter()
            .skip(offset as usize)
            .take(count)
            .collect()
    } else {
        let from_end = (-offset - 1) as usize;
        items.into_iter().rev().skip(from_end).take(count).collect()
    }
}

/// Carries out one call, with its secret checked. `system.*` calls need none, as in aria2.
async fn run(
    backend: &impl Backend,
    secret: &str,
    method: &str,
    mut params: Vec<Value>,
) -> Result<Value, Failure> {
    if !method.starts_with("system.") {
        let given = params
            .first()
            .and_then(Value::as_str)
            .and_then(|token| token.strip_prefix("token:"));
        if secret.is_empty() || !given.is_some_and(|given| crate::phone::same(given, secret)) {
            return Err(failure("Unauthorized"));
        }
        params.remove(0);
    }
    let ok = || Ok(json!("OK"));
    match method {
        "aria2.addUri" => {
            let addresses: Vec<String> = params
                .first()
                .and_then(Value::as_array)
                .map(|uris| {
                    uris.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            if addresses.is_empty() {
                return Err(failure("no URI to download"));
            }
            if addresses
                .iter()
                .any(|address| address.to_ascii_lowercase().starts_with("magnet:"))
            {
                return Err(failure("magnet links can't be added through the API yet"));
            }
            let options = params.get(1);
            let option = |name: &str| {
                options
                    .and_then(|options| options.get(name))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            };
            let folder = option("dir").map(PathBuf::from);
            let paused = option("pause").as_deref() == Some("true");
            let id = backend
                .add(&addresses, folder, option("out"), paused)
                .map_err(failure)?;
            Ok(json!(gid(id)))
        }
        "aria2.remove" | "aria2.forceRemove" | "aria2.removeDownloadResult" => {
            let item = find(backend, &params)?;
            backend.remove(item.id).await.map_err(failure)?;
            if method == "aria2.removeDownloadResult" {
                ok()
            } else {
                Ok(json!(gid(item.id)))
            }
        }
        "aria2.pause" | "aria2.forcePause" => {
            let item = find(backend, &params)?;
            backend.pause(item.id).await.map_err(failure)?;
            Ok(json!(gid(item.id)))
        }
        "aria2.unpause" => {
            let item = find(backend, &params)?;
            backend.resume(item.id).map_err(failure)?;
            Ok(json!(gid(item.id)))
        }
        "aria2.pauseAll" | "aria2.forcePauseAll" => {
            for item in backend
                .items()
                .iter()
                .filter(|item| item.state == State::Running)
            {
                backend.pause(item.id).await.map_err(failure)?;
            }
            ok()
        }
        "aria2.unpauseAll" => {
            for item in backend
                .items()
                .iter()
                .filter(|item| item.state == State::Paused)
            {
                backend.resume(item.id).map_err(failure)?;
            }
            ok()
        }
        "aria2.purgeDownloadResult" => {
            let stopped: Vec<i64> = backend
                .items()
                .iter()
                .filter(|item| matches!(item.state, State::Completed | State::Failed))
                .map(|item| item.id)
                .collect();
            for id in stopped {
                backend.remove(id).await.map_err(failure)?;
            }
            ok()
        }
        "aria2.tellStatus" => {
            let item = find(backend, &params)?;
            Ok(status_of(&item, &keys_from(params.get(1))))
        }
        "aria2.getFiles" => Ok(json!([file_of(&find(backend, &params)?)])),
        "aria2.getUris" => {
            let item = find(backend, &params)?;
            Ok(file_of(&item)["uris"].clone())
        }
        "aria2.getPeers" | "aria2.getServers" => {
            find(backend, &params)?;
            Ok(json!([]))
        }
        "aria2.tellActive" => {
            let keys = keys_from(params.first());
            let items = backend.items();
            Ok(Value::Array(
                items
                    .iter()
                    .filter(|item| item.state == State::Running)
                    .map(|item| status_of(item, &keys))
                    .collect(),
            ))
        }
        "aria2.tellWaiting" | "aria2.tellStopped" => {
            let offset = params.first().and_then(Value::as_i64).unwrap_or(0);
            let count = params.get(1).and_then(Value::as_i64).unwrap_or(1000);
            let keys = keys_from(params.get(2));
            let items = backend.items();
            let wanted: Vec<&Item> = items
                .iter()
                .filter(|item| match method {
                    "aria2.tellWaiting" => item.state == State::Paused,
                    _ => matches!(item.state, State::Completed | State::Failed),
                })
                .collect();
            Ok(Value::Array(
                page(wanted, offset, count)
                    .into_iter()
                    .map(|item| status_of(item, &keys))
                    .collect(),
            ))
        }
        "aria2.getOption" => {
            let item = find(backend, &params)?;
            Ok(json!({
                "dir": item.folder.to_string_lossy(),
                "out": item.name.unwrap_or_default(),
            }))
        }
        "aria2.changeOption" | "aria2.changePosition" | "aria2.changeUri" | "aria2.saveSession" => {
            if method != "aria2.saveSession" {
                find(backend, &params)?;
            }
            if method == "aria2.changePosition" {
                Ok(json!(0))
            } else {
                ok()
            }
        }
        "aria2.getGlobalOption" => Ok(json!({
            "dir": backend.folder().to_string_lossy(),
            "max-overall-download-limit": backend.speed_limit().unwrap_or(0).to_string(),
            "max-connection-per-server": backend.connections().to_string(),
            "split": backend.connections().to_string(),
        })),
        "aria2.changeGlobalOption" => {
            if let Some(limit) = params
                .first()
                .and_then(|options| options.get("max-overall-download-limit"))
                .and_then(Value::as_str)
            {
                let limit = parse_speed(limit)
                    .ok_or_else(|| failure("the speed isn't one aria2 would take"))?;
                backend
                    .set_speed_limit(Some(limit).filter(|limit| *limit > 0))
                    .map_err(failure)?;
            }
            ok()
        }
        "aria2.getGlobalStat" => {
            let items = backend.items();
            let count = |states: &[State]| {
                items
                    .iter()
                    .filter(|item| states.contains(&item.state))
                    .count()
                    .to_string()
            };
            let speed: u64 = items.iter().map(|item| item.speed).sum();
            Ok(json!({
                "downloadSpeed": speed.to_string(),
                "uploadSpeed": "0",
                "numActive": count(&[State::Running]),
                "numWaiting": count(&[State::Paused]),
                "numStopped": count(&[State::Completed, State::Failed]),
                "numStoppedTotal": count(&[State::Completed, State::Failed]),
            }))
        }
        "aria2.getVersion" => Ok(json!({
            "version": ARIA2_VERSION,
            "enabledFeatures": ["HTTPS", "Metalink"],
            "program": "Tributary",
        })),
        "aria2.getSessionInfo" => Ok(json!({ "sessionId": "0000000000000000" })),
        "aria2.shutdown" | "aria2.forceShutdown" => {
            Err(failure("Tributary isn't closed through the API"))
        }
        "system.listMethods" => Ok(json!(METHODS.as_slice())),
        "system.listNotifications" => Ok(json!([])),
        other => Err((-32601, format!("{other} is not a method Tributary offers"))),
    }
}

/// Answers one JSON-RPC request object, `system.multicall` included.
async fn call(backend: &impl Backend, secret: &str, request: &Value) -> Value {
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let Some(method) = request.get("method").and_then(Value::as_str) else {
        return json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32600, "message": "Invalid Request" } });
    };
    let params: Vec<Value> = request
        .get("params")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let result = if method == "system.multicall" {
        let calls = params
            .first()
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let mut results = Vec::new();
        for each in calls {
            let name = each
                .get("methodName")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let inner = each
                .get("params")
                .and_then(Value::as_array)
                .cloned()
                .unwrap_or_default();
            results.push(match Box::pin(run(backend, secret, name, inner)).await {
                Ok(value) => json!([value]),
                Err((code, message)) => json!({ "code": code, "message": message }),
            });
        }
        Ok(Value::Array(results))
    } else {
        run(backend, secret, method, params).await
    };
    match result {
        Ok(value) => json!({ "jsonrpc": "2.0", "id": id, "result": value }),
        Err((code, message)) => {
            json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
        }
    }
}

/// Answers a request body: one call, or a batch of them.
pub async fn answer(backend: &impl Backend, secret: &str, body: &str) -> Value {
    match serde_json::from_str::<Value>(body) {
        Ok(Value::Array(requests)) => {
            let mut answers = Vec::new();
            for request in &requests {
                answers.push(call(backend, secret, request).await);
            }
            Value::Array(answers)
        }
        Ok(request) => call(backend, secret, &request).await,
        Err(_) => {
            json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": "Parse error" } })
        }
    }
}

// ---------------------------------------------------------------------------------------
// The server

#[derive(Default)]
pub struct Rpc {
    running: Mutex<Option<(SocketAddr, CancellationToken)>>,
}

impl Rpc {
    fn running(&self) -> MutexGuard<'_, Option<(SocketAddr, CancellationToken)>> {
        self.running.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn with_cors(mut response: Response<Full<Bytes>>) -> Response<Full<Bytes>> {
    let headers = response.headers_mut();
    headers.insert(
        "Access-Control-Allow-Origin",
        "*".parse().unwrap_or_else(|_| unreachable!()),
    );
    headers.insert(
        "Access-Control-Allow-Methods",
        "POST, OPTIONS".parse().unwrap_or_else(|_| unreachable!()),
    );
    headers.insert(
        "Access-Control-Allow-Headers",
        "Content-Type".parse().unwrap_or_else(|_| unreachable!()),
    );
    headers.insert(
        "Cache-Control",
        "no-store".parse().unwrap_or_else(|_| unreachable!()),
    );
    response
}

fn status(code: StatusCode) -> Response<Full<Bytes>> {
    let mut response = Response::new(Full::new(Bytes::new()));
    *response.status_mut() = code;
    with_cors(response)
}

async fn handle(
    app: AppHandle,
    secret: String,
    request: Request<Incoming>,
) -> Response<Full<Bytes>> {
    if request.uri().path() != "/jsonrpc" {
        return status(StatusCode::NOT_FOUND);
    }
    match *request.method() {
        // A page's script asks first whether it may post.
        Method::OPTIONS => status(StatusCode::NO_CONTENT),
        Method::POST => {
            let Ok(body) = Limited::new(request.into_body(), MAX_BODY_BYTES)
                .collect()
                .await
            else {
                return status(StatusCode::PAYLOAD_TOO_LARGE);
            };
            let body = String::from_utf8_lossy(&body.to_bytes()).into_owned();
            let answer = answer(&App(app), &secret, &body).await;
            let mut response = Response::new(Full::new(Bytes::from(answer.to_string())));
            response.headers_mut().insert(
                "Content-Type",
                "application/json-rpc"
                    .parse()
                    .unwrap_or_else(|_| unreachable!()),
            );
            with_cors(response)
        }
        _ => status(StatusCode::METHOD_NOT_ALLOWED),
    }
}

/// Whether a program at `peer` may call: this computer always, the home network if
/// allowed.
fn peer_allowed(peer: IpAddr, home_network: bool) -> bool {
    match peer {
        IpAddr::V4(address) => {
            address.is_loopback() || (home_network && crate::phone::is_home_network(address))
        }
        IpAddr::V6(address) => address.is_loopback(),
    }
}

async fn start(app: &AppHandle) -> Result<SocketAddr, String> {
    let rpc = app.state::<Rpc>();
    if let Some((address, _)) = rpc.running().as_ref() {
        return Ok(*address);
    }
    let settings = app.state::<AppState>().settings_snapshot();
    if settings.rpc_secret.len() < 32 {
        return Err(text!("There's no secret yet."));
    }
    let home = settings.rpc_home_network;
    let bind = if home {
        Ipv4Addr::UNSPECIFIED
    } else {
        Ipv4Addr::LOCALHOST
    };
    let listener = TcpListener::bind((bind, settings.rpc_port))
        .await
        .map_err(|error| {
            text!(
                "couldn't listen on port {port}: {error}",
                port = settings.rpc_port
            )
        })?;
    let bound = listener.local_addr().map_err(|error| error.to_string())?;
    let stop = CancellationToken::new();
    *rpc.running() = Some((bound, stop.clone()));

    let app = app.clone();
    let secret = settings.rpc_secret;
    tauri::async_runtime::spawn(async move {
        loop {
            let accepted = tokio::select! {
                () = stop.cancelled() => return,
                accepted = listener.accept() => accepted,
            };
            let Ok((stream, peer)) = accepted else {
                continue;
            };
            if !peer_allowed(peer.ip(), home) {
                continue;
            }
            let app = app.clone();
            let secret = secret.clone();
            let stop = stop.clone();
            tauri::async_runtime::spawn(async move {
                let service = service_fn(move |request| {
                    let app = app.clone();
                    let secret = secret.clone();
                    async move { Ok::<_, Infallible>(handle(app, secret, request).await) }
                });
                let connection =
                    http1::Builder::new().serve_connection(TokioIo::new(stream), service);
                tokio::select! {
                    () = stop.cancelled() => {}
                    _ = connection => {}
                }
            });
        }
    });
    Ok(bound)
}

fn stop(app: &AppHandle) {
    if let Some((_, stop)) = app.state::<Rpc>().running().take() {
        stop.cancel();
    }
}

pub fn start_if_wanted(app: &AppHandle) {
    if !app.state::<AppState>().settings_snapshot().rpc_enabled {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let _ = start(&app).await;
    });
}

/// What Options shows.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RpcStatus {
    running: bool,
    address: Option<String>,
    secret: String,
    port: u16,
    home_network: bool,
    problem: Option<String>,
}

fn status_now(app: &AppHandle, problem: Option<String>) -> RpcStatus {
    let settings = app.state::<AppState>().settings_snapshot();
    let running = app
        .state::<Rpc>()
        .running()
        .as_ref()
        .map(|(address, _)| address.port());
    RpcStatus {
        running: running.is_some(),
        address: running.map(|port| format!("http://127.0.0.1:{port}/jsonrpc")),
        secret: settings.rpc_secret,
        port: settings.rpc_port,
        home_network: settings.rpc_home_network,
        problem,
    }
}

#[tauri::command]
pub async fn rpc_status(app: AppHandle) -> Result<RpcStatus, String> {
    Ok(status_now(&app, None))
}

/// Turns the API on or off, on a port, from this computer alone or the home network too.
#[tauri::command]
pub async fn set_rpc(
    app: AppHandle,
    state: Managed<'_, AppState>,
    on: bool,
    port: u16,
    home_network: bool,
) -> Result<RpcStatus, String> {
    {
        let mut settings = state.settings_snapshot();
        settings.rpc_enabled = on;
        settings.rpc_port = if port == 0 { 6800 } else { port };
        settings.rpc_home_network = home_network;
        if settings.rpc_secret.len() < 32 {
            settings.rpc_secret = crate::phone::new_token();
        }
        state.replace_settings(settings)?;
    }
    stop(&app);
    let problem = if on { start(&app).await.err() } else { None };
    Ok(status_now(&app, problem))
}

/// A new secret, so programs given the old one have to be given this.
#[tauri::command]
pub async fn new_rpc_secret(
    app: AppHandle,
    state: Managed<'_, AppState>,
) -> Result<RpcStatus, String> {
    let mut settings = state.settings_snapshot();
    settings.rpc_secret = crate::phone::new_token();
    let on = settings.rpc_enabled;
    state.replace_settings(settings)?;
    stop(&app);
    let problem = if on { start(&app).await.err() } else { None };
    Ok(status_now(&app, problem))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Downloads kept in a list, standing in for the app.
    #[derive(Default)]
    struct Fake {
        items: Mutex<Vec<Item>>,
        limit: Mutex<Option<u64>>,
    }

    fn item(id: i64, state: State) -> Item {
        Item {
            id,
            name: Some(format!("file{id}.bin")),
            url: format!("https://example.com/file{id}.bin"),
            state,
            size: Some(1000),
            downloaded: if state == State::Completed { 1000 } else { 250 },
            speed: if state == State::Running { 500 } else { 0 },
            queue: None,
            waiting: false,
            folder: PathBuf::from("D:/Downloads"),
            path: None,
            error: (state == State::Failed).then(|| "the server answered 404".to_owned()),
            mirrors: Vec::new(),
        }
    }

    impl Backend for Fake {
        fn items(&self) -> Vec<Item> {
            self.items.lock().unwrap().clone()
        }

        fn add(
            &self,
            addresses: &[String],
            folder: Option<PathBuf>,
            name: Option<String>,
            paused: bool,
        ) -> Result<i64, String> {
            let mut items = self.items.lock().unwrap();
            let id = items.len() as i64 + 100;
            let mut new = item(
                id,
                if paused {
                    State::Paused
                } else {
                    State::Running
                },
            );
            new.url = addresses[0].clone();
            new.mirrors = addresses[1..].to_vec();
            new.name = name;
            if let Some(folder) = folder {
                new.folder = folder;
            }
            items.push(new);
            Ok(id)
        }

        fn pause(&self, id: i64) -> impl Future<Output = Result<(), String>> + Send {
            for item in self
                .items
                .lock()
                .unwrap()
                .iter_mut()
                .filter(|item| item.id == id)
            {
                item.state = State::Paused;
            }
            async { Ok(()) }
        }

        fn resume(&self, id: i64) -> Result<(), String> {
            for item in self
                .items
                .lock()
                .unwrap()
                .iter_mut()
                .filter(|item| item.id == id)
            {
                item.state = State::Running;
            }
            Ok(())
        }

        fn remove(&self, id: i64) -> impl Future<Output = Result<(), String>> + Send {
            self.items.lock().unwrap().retain(|item| item.id != id);
            async { Ok(()) }
        }

        fn speed_limit(&self) -> Option<u64> {
            *self.limit.lock().unwrap()
        }

        fn set_speed_limit(&self, limit: Option<u64>) -> Result<(), String> {
            *self.limit.lock().unwrap() = limit;
            Ok(())
        }

        fn folder(&self) -> PathBuf {
            PathBuf::from("D:/Downloads")
        }

        fn connections(&self) -> usize {
            8
        }
    }

    const SECRET: &str = "0123456789abcdef0123456789abcdef";

    async fn ask(backend: &Fake, method: &str, params: Value) -> Value {
        let mut all = vec![json!(format!("token:{SECRET}"))];
        all.extend(params.as_array().cloned().unwrap_or_default());
        let body = json!({ "jsonrpc": "2.0", "id": "x", "method": method, "params": all });
        answer(backend, SECRET, &body.to_string()).await
    }

    #[test]
    fn gids_are_sixteen_hex_digits_both_ways() {
        assert_eq!(gid(42), "000000000000002a");
        assert_eq!(id_of("000000000000002a"), Some(42));
        assert_eq!(id_of("2a"), None);
        assert_eq!(id_of("zzzzzzzzzzzzzzzz"), None);
    }

    #[test]
    fn speeds_are_read_as_aria2_writes_them() {
        assert_eq!(parse_speed("0"), Some(0));
        assert_eq!(parse_speed("500K"), Some(500 * 1024));
        assert_eq!(parse_speed("2M"), Some(2 << 20));
        assert_eq!(parse_speed("1048576"), Some(1 << 20));
        assert_eq!(parse_speed("fast"), None);
    }

    #[tokio::test]
    async fn every_call_needs_the_secret() {
        let backend = Fake::default();
        let wrong = json!({ "jsonrpc": "2.0", "id": 1, "method": "aria2.getGlobalStat", "params": ["token:nope"] });
        let answer = answer(&backend, SECRET, &wrong.to_string()).await;
        assert_eq!(answer["error"]["message"], "Unauthorized");
        let missing =
            json!({ "jsonrpc": "2.0", "id": 1, "method": "aria2.tellActive", "params": [] });
        assert_eq!(
            super::answer(&backend, SECRET, &missing.to_string()).await["error"]["code"],
            1
        );
        // As in aria2, listing the methods needs none.
        let methods = json!({ "jsonrpc": "2.0", "id": 1, "method": "system.listMethods" });
        assert!(
            super::answer(&backend, SECRET, &methods.to_string()).await["result"]
                .as_array()
                .unwrap()
                .contains(&json!("aria2.addUri"))
        );
        // Nor does an empty secret open it.
        let open = json!({ "jsonrpc": "2.0", "id": 1, "method": "aria2.getGlobalStat", "params": ["token:"] });
        assert_eq!(
            super::answer(&backend, "", &open.to_string()).await["error"]["message"],
            "Unauthorized"
        );
    }

    #[tokio::test]
    async fn a_download_added_is_described_paused_and_removed() {
        let backend = Fake::default();
        let added = ask(
            &backend,
            "aria2.addUri",
            json!([["https://a.example/f.iso", "https://b.example/f.iso"], { "dir": "E:/Isos", "out": "f.iso" }]),
        )
        .await;
        let gid = added["result"].as_str().unwrap().to_owned();
        assert_eq!(gid.len(), 16);

        let status = ask(
            &backend,
            "aria2.tellStatus",
            json!([gid, ["gid", "status", "dir", "files"]]),
        )
        .await["result"]
            .clone();
        assert_eq!(status["status"], "active");
        assert_eq!(status["dir"], "E:/Isos");
        assert!(
            status.get("totalLength").is_none(),
            "only the keys asked for"
        );
        assert_eq!(
            status["files"][0]["uris"][1]["uri"],
            "https://b.example/f.iso"
        );

        assert_eq!(
            ask(&backend, "aria2.pause", json!([gid])).await["result"],
            json!(gid)
        );
        let waiting = ask(&backend, "aria2.tellWaiting", json!([0, 10])).await["result"].clone();
        assert_eq!(waiting[0]["status"], "paused");
        assert_eq!(
            ask(&backend, "aria2.unpause", json!([gid])).await["result"],
            json!(gid)
        );
        assert_eq!(
            ask(&backend, "aria2.tellActive", json!([])).await["result"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            ask(&backend, "aria2.remove", json!([gid])).await["result"],
            json!(gid)
        );
        assert_eq!(
            ask(&backend, "aria2.tellStatus", json!([gid])).await["error"]["code"],
            1
        );
    }

    #[tokio::test]
    async fn statistics_and_stopped_downloads_are_told() {
        let backend = Fake::default();
        *backend.items.lock().unwrap() = vec![
            item(1, State::Running),
            item(2, State::Running),
            item(3, State::Paused),
            item(4, State::Completed),
            item(5, State::Failed),
        ];
        let stats = ask(&backend, "aria2.getGlobalStat", json!([])).await["result"].clone();
        assert_eq!(stats["downloadSpeed"], "1000");
        assert_eq!(stats["numActive"], "2");
        assert_eq!(stats["numWaiting"], "1");
        assert_eq!(stats["numStopped"], "2");

        let stopped = ask(
            &backend,
            "aria2.tellStopped",
            json!([0, 10, ["gid", "status", "errorMessage"]]),
        )
        .await["result"]
            .clone();
        assert_eq!(stopped[0]["status"], "complete");
        assert_eq!(stopped[1]["status"], "error");
        assert_eq!(stopped[1]["errorMessage"], "the server answered 404");
        // A negative offset counts back from the end.
        let last = ask(&backend, "aria2.tellStopped", json!([-1, 1])).await["result"].clone();
        assert_eq!(last[0]["gid"], gid(5));

        assert_eq!(
            ask(&backend, "aria2.purgeDownloadResult", json!([])).await["result"],
            "OK"
        );
        assert_eq!(backend.items().len(), 3);
    }

    #[tokio::test]
    async fn the_speed_limit_is_set_as_a_global_option() {
        let backend = Fake::default();
        ask(
            &backend,
            "aria2.changeGlobalOption",
            json!([{ "max-overall-download-limit": "512K" }]),
        )
        .await;
        assert_eq!(backend.speed_limit(), Some(512 * 1024));
        let options = ask(&backend, "aria2.getGlobalOption", json!([])).await["result"].clone();
        assert_eq!(options["max-overall-download-limit"], "524288");
        ask(
            &backend,
            "aria2.changeGlobalOption",
            json!([{ "max-overall-download-limit": "0" }]),
        )
        .await;
        assert_eq!(backend.speed_limit(), None);
    }

    #[tokio::test]
    async fn batches_and_multicalls_answer_each_call() {
        let backend = Fake::default();
        let token = format!("token:{SECRET}");
        let multicall = json!({
            "jsonrpc": "2.0", "id": "m", "method": "system.multicall",
            "params": [[
                { "methodName": "aria2.getVersion", "params": [token] },
                { "methodName": "aria2.getVersion", "params": ["token:wrong"] },
            ]],
        });
        let answer = super::answer(&backend, SECRET, &multicall.to_string()).await;
        assert_eq!(answer["result"][0][0]["version"], ARIA2_VERSION);
        assert_eq!(answer["result"][1]["message"], "Unauthorized");

        let batch = json!([
            { "jsonrpc": "2.0", "id": 1, "method": "aria2.getGlobalStat", "params": [token] },
            { "jsonrpc": "2.0", "id": 2, "method": "aria2.nothing", "params": [token] },
        ]);
        let answers = super::answer(&backend, SECRET, &batch.to_string()).await;
        assert_eq!(answers[0]["id"], 1);
        assert_eq!(answers[1]["error"]["code"], -32601);
        assert_eq!(
            super::answer(&backend, SECRET, "{not json").await["error"]["code"],
            -32700
        );
    }

    #[test]
    fn only_this_computer_calls_unless_the_home_network_is_allowed() {
        assert!(peer_allowed("127.0.0.1".parse().unwrap(), false));
        assert!(!peer_allowed("192.168.1.9".parse().unwrap(), false));
        assert!(peer_allowed("192.168.1.9".parse().unwrap(), true));
        assert!(!peer_allowed("8.8.8.8".parse().unwrap(), true));
    }
}
