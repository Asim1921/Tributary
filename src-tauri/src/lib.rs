//! The desktop app: connects the download engine to the window and the tray.

#[macro_use]
mod messages;
mod after_queue;
mod capture;
mod collector;
mod commands;
mod convert;
mod data;
mod finishing;
mod gallerydl;
mod history;
mod notices;
mod phone;
mod preview;
mod rar_helper;
mod refresh;
mod remote;
mod rpc;
mod rules;
mod rules_after;
mod scanner;
mod secrets;
mod settings;
mod site_grabber;
mod system;
mod torrents;
mod unpacking;
mod updates;
mod video;
mod ytdlp;

use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;

use engine::{Config, DownloadId, Engine, Event, QueueId, State};
use serde::Serialize;
use tauri::menu::{Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{App, AppHandle, Emitter, Manager, WebviewUrl, WebviewWindowBuilder, WindowEvent};
use tauri_plugin_autostart::MacosLauncher;
use tokio::sync::broadcast::error::RecvError;

use crate::after_queue::{AfterAction, SHUTDOWN_DELAY_SECONDS, WakeTimer};
use crate::capture::Captured;
use crate::commands::{AddRequest, AppState, add_download_now, apply_to_engine, state_name};
use crate::scanner::ScanResult;
use crate::settings::{Settings, Sounds};
use crate::site_grabber::Grabber;
use crate::system::Invocation;

/// How often the wake timer is brought up to date.
const WAKE_TIMER_REFRESH: Duration = Duration::from_secs(60);

/// How often the clipboard is checked for changes.
const CLIPBOARD_INTERVAL: Duration = Duration::from_secs(1);

const HOST_FILE: &str = "tributary-host.exe";
const DROP_TARGET_WINDOW: &str = "droptarget";

/// Passed when Windows starts the app at sign-in, so it opens in the tray.
const MINIMIZED_FLAG: &str = "--minimized";
pub(crate) const MAIN_WINDOW: &str = "main";

/// Keeps data in another folder, so automated tests never touch real downloads.
const DATA_DIR_VARIABLE: &str = "TRIBUTARY_DATA_DIR";

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ProgressPayload {
    id: i64,
    downloaded: u64,
    total: Option<u64>,
    bytes_per_second: u64,
    segments: Vec<SegmentPayload>,
}

#[derive(Debug, Clone, Serialize)]
struct SegmentPayload {
    start: u64,
    end: u64,
    written: u64,
}

#[derive(Debug, Clone, Serialize)]
struct StatePayload {
    id: i64,
    state: &'static str,
}

pub(crate) fn show_main_window(app: &AppHandle) {
    if let Some(window) = app.get_webview_window(MAIN_WINDOW) {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

/// Shows or hides the small window links can be dropped on.
pub(crate) fn sync_drop_target(app: &AppHandle, show: bool) {
    match (app.get_webview_window(DROP_TARGET_WINDOW), show) {
        (Some(window), false) => {
            let _ = window.close();
        }
        (None, true) => {
            let built = WebviewWindowBuilder::new(
                app,
                DROP_TARGET_WINDOW,
                WebviewUrl::App("index.html#drop".into()),
            )
            .title(say!("Tributary drop target").local())
            .inner_size(84.0, 84.0)
            .decorations(false)
            .resizable(false)
            .always_on_top(true)
            .skip_taskbar(true)
            .disable_drag_drop_handler()
            .build();

            // A new window turns remembering back on for the whole app.
            if let Ok(window) = built {
                system::stop_remembering_typed_text(&window);
            }
        }
        _ => {}
    }
}

/// Carries out what a command line asked for. A command line arrives on the main thread,
/// and starting a download needs the async runtime, which that thread isn't part of.
fn handle_arguments(app: &AppHandle, arguments: &[String]) {
    let Ok(invocation) = system::parse_arguments(arguments) else {
        return;
    };
    let app = app.clone();
    tauri::async_runtime::spawn(async move { carry_out(app, invocation).await });
}

async fn carry_out(handle: AppHandle, invocation: Invocation) {
    let app = &handle;
    let state = app.state::<AppState>();

    if let Some(add) = invocation.add.as_ref()
        && torrents::is_torrent_address(&add.url)
    {
        // A magnet link from the browser, or a torrent's address: the window asks which
        // files to get.
        show_main_window(app);
        let _ = app.emit("torrent-offered", add.url.trim().to_owned());
    } else if let Some(add) = invocation.add {
        let file = Captured {
            url: add.url,
            file_name: add.name,
            folder: add.folder,
            checksum: add.checksum,
            ..Captured::default()
        };
        if file.is_stream() && (add.later || add.silent) {
            video::add_best(handle.clone(), file, add.later, add.quit_when_done).await;
        } else if add.later {
            let _ = add_download_now(&state, AddRequest::from_captured(file).later(), Vec::new());
        } else if add.silent {
            let added = add_download_now(&state, AddRequest::from_captured(file), Vec::new());
            if let (true, Ok(id)) = (add.quit_when_done, added) {
                state.quit_after(id);
                // A small file can finish before anything was listening for it.
                let id = DownloadId(id);
                if state
                    .engine
                    .get(id)
                    .is_ok_and(|download| download.state == State::Completed)
                {
                    quit_if_asked(app, id);
                }
            }
        } else {
            let _ = capture::receive(app, vec![file], false);
        }
    }

    if invocation.start_queue {
        let _ = state.engine.start_queue(QueueId::MAIN);
    }
}

/// Offers links copied to the clipboard, if that's turned on.
fn watch_clipboard(app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        let mut last_sequence = system::clipboard_sequence();
        loop {
            tokio::time::sleep(CLIPBOARD_INTERVAL).await;

            let sequence = system::clipboard_sequence();
            if sequence == last_sequence {
                continue;
            }
            last_sequence = sequence;

            let settings = app.state::<AppState>().settings_snapshot();
            if !settings.watch_clipboard {
                continue;
            }
            let Some(text) = system::clipboard_text() else {
                continue;
            };
            // Several download links copied at once go to the Link Collector to be looked
            // over. Links to ordinary pages, as any copied paragraph may hold, don't count.
            let links: Vec<String> = collector::find_links(&text)
                .into_iter()
                .filter(|link| {
                    engine::share::site_of(link).is_some()
                        || system::download_link(link, &settings.capture_types).is_some()
                })
                .collect();
            if links.len() > 1 {
                let files = links
                    .into_iter()
                    .map(|url| Captured {
                        url,
                        ..Captured::default()
                    })
                    .collect();
                let added = collector::collect(&app, files);
                if added.added > 0 {
                    show_main_window(&app);
                    let _ = app.emit("collector-open", ());
                }
                continue;
            }
            let link = system::download_link(&text, &settings.capture_types);
            if let Some(url) = link {
                let file = Captured {
                    url,
                    ..Captured::default()
                };
                let _ = capture::receive(&app, vec![file], false);
            }
        }
    });
}

/// Saves progress on every download before leaving.
fn quit(app: &AppHandle) {
    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        handle.state::<AppState>().unpacking.stop_all();
        handle.state::<AppState>().conversions.stop_all();
        let _ = handle.state::<AppState>().stop_all().await;
        handle.exit(0);
    });
}

/// Closes the app once every download a command line was waiting for has finished. It
/// stays open if it's still needed: for another download, or for a virus scan whose
/// warning would otherwise never be seen.
fn quit_if_asked(app: &AppHandle, id: DownloadId) {
    let state = app.state::<AppState>();
    if !state.finished_waiting_for(id.0) {
        return;
    }

    let busy = state
        .engine
        .list()
        .is_ok_and(|downloads| downloads.iter().any(|item| item.state == State::Running));
    if !busy && !state.is_joining() && !state.settings_snapshot().scan_enabled {
        quit(app);
    }
}

fn stop_all(app: &AppHandle) {
    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        let _ = handle.state::<AppState>().stop_all().await;
    });
}

/// The tray menu's items, to say them again when the language changes.
struct TrayItems {
    open: MenuItem<tauri::Wry>,
    stop: MenuItem<tauri::Wry>,
    exit: MenuItem<tauri::Wry>,
}

impl TrayItems {
    fn say(&self) {
        let _ = self.open.set_text(say!("Open Tributary").local());
        let _ = self.stop.set_text(say!("Stop all downloads").local());
        let _ = self.exit.set_text(say!("Quit").local());
    }
}

/// Speaks the language chosen in Options, or Windows' own if none is, in the tray and
/// notifications from now on.
pub fn apply_language(app: &AppHandle, chosen: &str) {
    let code = messages::pick_language(chosen, &messages::windows_languages());
    messages::set_language(&code);
    if let Some(items) = app.try_state::<TrayItems>() {
        items.say();
    }
    let _ = app.emit("language-changed", code);
}

fn build_tray(app: &App) -> tauri::Result<()> {
    let open = MenuItem::with_id(
        app,
        "open",
        say!("Open Tributary").local(),
        true,
        None::<&str>,
    )?;
    let stop = MenuItem::with_id(
        app,
        "stop-all",
        say!("Stop all downloads").local(),
        true,
        None::<&str>,
    )?;
    let exit = MenuItem::with_id(app, "quit", say!("Quit").local(), true, None::<&str>)?;
    let menu = Menu::with_items(app, &[&open, &stop, &exit])?;
    app.manage(TrayItems {
        open: open.clone(),
        stop: stop.clone(),
        exit: exit.clone(),
    });

    let mut tray = TrayIconBuilder::with_id("main")
        .tooltip("Tributary")
        .menu(&menu)
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id.as_ref() {
            "open" => show_main_window(app),
            "stop-all" => stop_all(app),
            "quit" => quit(app),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main_window(tray.app_handle());
            }
        });

    if let Some(icon) = app.default_window_icon() {
        tray = tray.icon(icon.clone());
    }
    tray.build(app)?;
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ScanPayload {
    id: i64,
    file: String,
    /// Empty when the file is clean.
    problem: String,
}

/// Runs the virus scanner on a finished file, if that's turned on.
fn scan_finished_file(app: &AppHandle, id: DownloadId) {
    let state = app.state::<AppState>();
    let settings = state
        .settings
        .lock()
        .map(|settings| settings.clone())
        .unwrap_or_default();
    if !settings.scan_enabled {
        return;
    }
    let Some(path) = state
        .engine
        .get(id)
        .ok()
        .and_then(|download| download.final_path)
    else {
        return;
    };

    let handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let result = scanner::scan(&settings.scanner_path, &settings.scanner_arguments, &path);
        let problem = match result {
            ScanResult::Clean => String::new(),
            ScanResult::Flagged(code) => text!("the scanner reported a problem (code {code})"),
            ScanResult::Failed(reason) => text!("the scanner couldn't run: {reason}"),
        };
        let _ = handle.emit(
            "scan-finished",
            ScanPayload {
                id: id.0,
                file: path.to_string_lossy().into_owned(),
                problem,
            },
        );
    });
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ChecksumPayload {
    id: i64,
    matches: bool,
}

/// Checks a finished file against the checksum it was given, if it was given one. The list
/// says "Checking…" meanwhile, and a mismatch plays the failure sound.
pub(crate) fn check_checksum(app: &AppHandle, id: DownloadId) {
    let state = app.state::<AppState>();
    let ready = state
        .engine
        .get(id)
        .is_ok_and(|download| download.checksum.is_some() && download.state == State::Completed);
    if !ready || !state.start_checking(id.0) {
        return;
    }
    let _ = app.emit("queues-changed", ());

    let handle = app.clone();
    tauri::async_runtime::spawn(async move {
        let state = handle.state::<AppState>();
        let result = state.engine.verify_checksum(id).await;
        state.finish_checking(id.0);
        notices::finished(&handle, id);
        // An archive is unpacked once it's known to be right.
        unpacking::after_download(&handle, id);
        rules_after::settled(&handle, id);
        if let Ok(Some(matches)) = result {
            if !matches {
                play_event_sound(&handle, |sounds| &sounds.failed);
            }
            let _ = handle.emit("checksum-finished", ChecksumPayload { id: id.0, matches });
        }
        let _ = handle.emit("queues-changed", ());
    });
}

/// Plays the sound the user chose for an event, if any.
fn play_event_sound(app: &AppHandle, choose: impl Fn(&Sounds) -> &str) {
    if let Ok(settings) = app.state::<AppState>().settings.lock() {
        let sound = choose(&settings.sounds);
        if !sound.is_empty() {
            scanner::play_sound(sound);
        }
    }
}

/// Carries out what a queue was set to do when it ends.
fn run_after_action(app: &AppHandle, id: QueueId) {
    let state = app.state::<AppState>();
    let action = state
        .engine
        .queues()
        .ok()
        .and_then(|queues| queues.into_iter().find(|info| info.queue.id == id))
        .map(|info| AfterAction::parse(&info.queue.after_action))
        .unwrap_or_default();

    if !action.program.trim().is_empty() {
        let _ = after_queue::run_program(&action.program);
    }
    if action.shutdown && after_queue::start_shutdown(action.force).is_ok() {
        show_main_window(app);
        let _ = app.emit("shutdown-pending", SHUTDOWN_DELAY_SECONDS);
    }
}

/// Forwards engine events to the window for as long as the app runs.
fn forward_events(app: AppHandle, engine: &Engine) {
    let mut events = engine.subscribe();

    tauri::async_runtime::spawn(async move {
        loop {
            match events.recv().await {
                Ok(Event::Progress {
                    id,
                    downloaded,
                    total,
                    bytes_per_second,
                    segments,
                }) => {
                    app.state::<remote::Speeds>().set(id.0, bytes_per_second);
                    let _ = app.emit(
                        "download-progress",
                        ProgressPayload {
                            id: id.0,
                            downloaded,
                            total,
                            bytes_per_second,
                            segments: segments
                                .into_iter()
                                .map(|segment| SegmentPayload {
                                    start: segment.start,
                                    end: segment.end,
                                    written: segment.written,
                                })
                                .collect(),
                        },
                    );
                }
                Ok(Event::State { id, state }) => {
                    if state != State::Running {
                        app.state::<remote::Speeds>().clear(id.0);
                    }
                    // Noted before the window hears it's finished, so the window waits for
                    // the answer rather than calling the file done.
                    if state == State::Completed {
                        check_checksum(&app, id);
                        video::finish_if_ready(&app, id);
                        // Waits for the checksum check, if one has just begun.
                        unpacking::after_download(&app, id);
                        // Waits for all of the above.
                        rules_after::settled(&app, id);
                    }
                    let _ = app.emit(
                        "download-state",
                        StatePayload {
                            id: id.0,
                            state: state_name(state),
                        },
                    );
                    match state {
                        State::Completed => {
                            play_event_sound(&app, |sounds| &sounds.complete);
                            notices::completed(&app, id);
                            scan_finished_file(&app, id);
                            quit_if_asked(&app, id);
                        }
                        State::Failed => {
                            play_event_sound(&app, |sounds| &sounds.failed);
                            notices::failed(&app, id);
                        }
                        State::Running | State::Paused => {}
                    }
                }
                Ok(Event::Queues) => {
                    let _ = app.emit("queues-changed", ());
                }
                Ok(Event::QueueFinished { id }) => {
                    play_event_sound(&app, |sounds| &sounds.queue);
                    notices::queue_finished(&app, id);
                    run_after_action(&app, id);
                    let _ = app.emit("queues-changed", ());
                }
                // A burst of events was missed. The next ones bring things up to date.
                Err(RecvError::Lagged(_)) => {}
                Err(RecvError::Closed) => return,
            }
        }
    });
}

fn setup(app: &mut App) -> Result<(), Box<dyn std::error::Error>> {
    let paths = app.path();
    let (data_dir, config_dir) = match std::env::var_os(DATA_DIR_VARIABLE) {
        Some(folder) => (PathBuf::from(&folder), PathBuf::from(folder)),
        None => (paths.app_data_dir()?, paths.app_config_dir()?),
    };
    let settings_path = config_dir.join("settings.json");
    let default_download_dir = paths.download_dir()?;
    std::fs::create_dir_all(&data_dir)?;

    let settings = Settings::load(&settings_path, &default_download_dir);
    messages::set_language(&messages::pick_language(
        &settings.language,
        &messages::windows_languages(),
    ));
    let engine = Engine::open(&data_dir.join("downloads.db"), Config::default())?;
    // A bad saved proxy shouldn't stop the app opening. Options can correct it.
    let _ = apply_to_engine(&engine, &settings);
    app.manage(remote::Speeds::default());
    forward_events(app.handle().clone(), &engine);

    let scheduler = engine.clone();
    tauri::async_runtime::spawn(async move { scheduler.run_scheduler().await });

    app.manage(AppState {
        engine,
        settings: Mutex::new(settings),
        settings_path,
        wake_timer: WakeTimer::new(),
        pending: Mutex::default(),
        quit_after: Mutex::default(),
        video_choices: Mutex::default(),
        joining: Mutex::default(),
        video_extras: Mutex::default(),
        video_list: Mutex::default(),
        awaiting_link: Mutex::default(),
        checking: Mutex::default(),
        notices: Mutex::default(),
        grabber: Grabber::open(data_dir.join("projects.json")),
        collector: collector::Collector::open(data_dir.join("collector.json")),
        unpacking: unpacking::Unpacking::open(data_dir.join("unpacked.json")),
        rules: rules_after::Rules::open(data_dir.join("rules-log.json")),
        history: history::History::open(data_dir.join("history.json")),
        conversions: convert::Conversions::default(),
    });
    app.state::<AppState>().attach_site_logins();
    // The download history starts from what's already finished in the list.
    {
        let state = app.state::<AppState>();
        state.history.seed(|| {
            state
                .engine
                .list()
                .unwrap_or_default()
                .into_iter()
                .filter(|download| download.state == State::Completed)
                .filter_map(|download| {
                    let path = download.final_path?;
                    Some(history::Entry {
                        name: download.file_name.unwrap_or_else(|| {
                            path.file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .into_owned()
                        }),
                        url: download.url,
                        size: download.size,
                        finished_at: download.completed_at.unwrap_or_default(),
                        path,
                    })
                })
                .collect()
        });
    }
    build_tray(app)?;

    app.manage(Mutex::new(updates::Pending::default()));
    app.manage(phone::Phone::default());
    app.manage(preview::Previews::default());
    app.manage(rpc::Rpc::default());
    app.manage(torrents::Torrents::new(&data_dir));
    torrents::watch(app.handle().clone());
    phone::start_if_wanted(app.handle());
    rpc::start_if_wanted(app.handle());
    updates::watch(app.handle().clone());
    capture::serve(app.handle().clone());
    video::finish_leftovers(app.handle());
    watch_clipboard(app.handle().clone());
    // Links collected before the app was closed and not yet checked.
    collector::check_waiting(app.handle());
    site_grabber::watch_schedule(app.handle().clone());

    // Only an installed copy registers, so a test can't redirect the real browsers.
    if std::env::var_os(DATA_DIR_VARIABLE).is_none()
        && let Ok(resources) = app.path().resource_dir()
    {
        let host = resources.join(HOST_FILE);
        if host.exists() {
            let _ = system::register_with_browsers(&data_dir, &host);
        }
        if let Ok(own) = std::env::current_exe() {
            let _ = system::offer_for_magnet_links(&own);
        }
    }

    let show_drop_target = app.state::<AppState>().settings_snapshot().show_drop_target;
    sync_drop_target(app.handle(), show_drop_target);

    let handle = app.handle().clone();
    tauri::async_runtime::spawn(async move {
        loop {
            handle.state::<AppState>().update_wake_timer();
            tokio::time::sleep(WAKE_TIMER_REFRESH).await;
        }
    });

    if let Some(window) = app.get_webview_window(MAIN_WINDOW) {
        system::stop_remembering_typed_text(&window);
    }

    let arguments: Vec<String> = std::env::args().skip(1).collect();
    if !arguments.iter().any(|arg| arg == MINIMIZED_FLAG) {
        show_main_window(app.handle());
    }
    handle_arguments(app.handle(), &arguments);
    Ok(())
}

/// What starts Tributary as its own RAR-unpacking helper, rather than as the app.
pub const RAR_HELPER_ARGUMENT: &str = rar_helper::ARGUMENT;

/// Runs as the RAR-unpacking helper. Returns the exit code.
pub fn rar_helper() -> i32 {
    rar_helper::serve()
}

pub fn run() {
    let mut context = tauri::generate_context!();

    // The lock that keeps to one copy follows the identifier. Each test folder gets its
    // own, so a test runs beside the user's copy and still behaves as a single app.
    if let Some(folder) = std::env::var_os(DATA_DIR_VARIABLE) {
        let mut hasher = DefaultHasher::new();
        folder.hash(&mut hasher);
        context.config_mut().identifier = format!("app.tributary.test.{:x}", hasher.finish());
    }

    let result = tauri::Builder::default()
        // Registered first so a second launch never reaches the shared database.
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            let arguments = args.get(1..).unwrap_or_default();
            if arguments.is_empty() {
                show_main_window(app);
            }
            handle_arguments(app, arguments);
        }))
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            Some(vec![MINIMIZED_FLAG]),
        ))
        .setup(setup)
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                let app = window.app_handle();
                let to_tray = app
                    .state::<AppState>()
                    .settings
                    .lock()
                    .map(|settings| settings.close_to_tray)
                    .unwrap_or(true);

                api.prevent_close();
                if to_tray {
                    let _ = window.hide();
                } else {
                    quit(app);
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::list_downloads,
            collector::collector_list,
            collector::collector_add_text,
            collector::collector_add_clipboard,
            collector::collector_add_capture,
            collector::collector_remove,
            collector::collector_recheck,
            collector::collector_rename,
            collector::collector_move,
            collector::collector_start,
            unpacking::unpack_download,
            unpacking::open_unpacked,
            unpacking::archive_passwords,
            unpacking::set_archive_passwords,
            rules_after::rule_log,
            convert::convert_start,
            preview::preview_download,
            gallerydl::gallery_list,
            rpc::rpc_status,
            rpc::set_rpc,
            rpc::new_rpc_secret,
            gallerydl::install_gallery_dl,
            convert::convert_stop,
            history::downloaded_before,
            history::forget_history,
            commands::inspect_url,
            commands::add_download,
            commands::pause_download,
            commands::resume_download,
            commands::stop_all,
            commands::remove_download,
            commands::edit_download,
            commands::open_file,
            commands::show_in_folder,
            commands::drag_files,
            commands::window_ready,
            video::inspect_video,
            video::add_video,
            ytdlp::install_ytdlp,
            site_grabber::list_projects,
            site_grabber::new_project,
            site_grabber::save_project,
            site_grabber::delete_project,
            site_grabber::start_exploring,
            site_grabber::stop_exploring,
            site_grabber::project_files,
            site_grabber::download_project_files,
            commands::get_settings,
            commands::save_settings,
            commands::suggest_category,
            commands::list_queues,
            commands::save_queue,
            commands::delete_queue,
            commands::start_queue,
            commands::stop_queue,
            commands::set_download_queue,
            commands::reorder_queue,
            commands::cancel_shutdown,
            commands::login_and_resume,
            commands::save_site_login,
            commands::delete_site_login,
            commands::set_proxy_password,
            commands::play_sound,
            commands::export_data,
            commands::import_data,
            commands::discard_capture,
            commands::find_checksum,
            video::inspect_list,
            refresh::get_fresh_link,
            refresh::stop_waiting_for_link,
            video::add_list,
            updates::check_for_update,
            phone::phone_status,
            commands::app_language,
            torrents::inspect_torrent,
            torrents::add_torrent,
            torrents::choose_for_magnet_links,
            phone::set_phone,
            phone::new_phone_code,
            updates::waiting_update,
            updates::app_version,
            updates::restart_to_update,
            commands::set_checksum,
            commands::set_mirrors,
            commands::add_batch,
            commands::extension_folder,
            commands::add_dropped_link,
        ])
        .run(context);

    if let Err(error) = result {
        eprintln!("Tributary stopped: {error}");
    }
}
