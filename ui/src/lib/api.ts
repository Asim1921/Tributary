import { invoke } from '@tauri-apps/api/core';
import { listen, type UnlistenFn } from '@tauri-apps/api/event';
import { open, save } from '@tauri-apps/plugin-dialog';

import { t } from './locale.svelte';

import type {
  Checksum,
  AddRequest,
  AddVideoRequest,
  CaptureEvent,
  CategoryChoice,
  Download,
  EditRequest,
  FileInfo,
  GrabberFile,
  GrabberProgress,
  GrabberProject,
  ProgressEvent,
  ProjectView,
  Queue,
  ScanResult,
  Settings,
  StateEvent,
  VideoDetails,
  UpdateInfo,
  ListView,
  PhoneStatus,
  TorrentPreview,
  LinkPackage,
  CollectorAdded,
  UnpackFinished,
  RuleLogEntry,
  PreviousDownload,
} from './types';

/** What the app says when a server wants a login it doesn't have. */
export const LOGIN_NEEDED = 'this site needs a login';

/** What the app says when a site needs yt-dlp and it isn't installed. */
export const YTDLP_MISSING = 'yt-dlp is needed for this site';

export const listDownloads = () => invoke<Download[]>('list_downloads');
export const inspectUrl = (
  url: string,
  username?: string,
  password?: string,
  captureToken?: number,
) => invoke<FileInfo>('inspect_url', { url, username, password, captureToken });
export const addDownload = (request: AddRequest) => invoke<number>('add_download', { request });
export const pauseDownload = (id: number) => invoke<void>('pause_download', { id });
export const resumeDownload = (id: number) => invoke<void>('resume_download', { id });
export const stopAll = () => invoke<void>('stop_all');
export const removeDownload = (id: number, deleteFile: boolean) =>
  invoke<void>('remove_download', { id, deleteFile });
export const editDownload = (id: number, edit: EditRequest) =>
  invoke<void>('edit_download', { id, edit });
export const checkForUpdate = () => invoke<UpdateInfo | null>('check_for_update');
export const waitingUpdate = () => invoke<UpdateInfo | null>('waiting_update');
export const appVersion = () => invoke<string>('app_version');
export const restartToUpdate = () => invoke<void>('restart_to_update');
export const onUpdateReady = (handler: (update: UpdateInfo) => void): Promise<UnlistenFn> =>
  listen<UpdateInfo>('update-ready', (event) => handler(event.payload));
export const inspectList = (url: string) => invoke<ListView>('inspect_list', { url });
export const addList = (chosen: number[], destDir: string, later: boolean) =>
  invoke<number>('add_list', { chosen, destDir, later });
export const getFreshLink = (id: number) => invoke<string | null>('get_fresh_link', { id });
export const stopWaitingForLink = (id: number) => invoke<void>('stop_waiting_for_link', { id });
export const setMirrors = (id: number, mirrors: string[]) => invoke<void>('set_mirrors', { id, mirrors });
export const phoneStatus = () => invoke<PhoneStatus>('phone_status');
/** The language the app speaks, or would speak if `chosen` were picked ('' for Windows'). */
export const appLanguage = (chosen?: string) => invoke<string>('app_language', { chosen });
export const onLanguageChanged = (handler: (code: string) => void): Promise<UnlistenFn> =>
  listen<string>('language-changed', (event) => handler(event.payload));
export const setPhone = (on: boolean) => invoke<PhoneStatus>('set_phone', { on });
export const newPhoneCode = () => invoke<PhoneStatus>('new_phone_code');
export const inspectTorrent = (url: string) => invoke<TorrentPreview>('inspect_torrent', { url });
export const addTorrent = (chosen: number[], destDir: string, keepSharing: boolean, later: boolean) =>
  invoke<number>('add_torrent', { chosen, destDir, keepSharing, later });
export const chooseForMagnetLinks = () => invoke<void>('choose_for_magnet_links');
export const onTorrentOffered = (handler: (url: string) => void): Promise<UnlistenFn> =>
  listen<string>('torrent-offered', (event) => handler(event.payload));
export const findChecksum = (url: string, fileName?: string) =>
  invoke<Checksum | null>('find_checksum', { url, fileName });
export const setChecksum = (id: number, checksum: string | null) =>
  invoke<void>('set_checksum', { id, checksum });
export const openFile = (id: number) => invoke<void>('open_file', { id });
export const showInFolder = (id: number) => invoke<void>('show_in_folder', { id });
export const dragFiles = (ids: number[]) => invoke<void>('drag_files', { ids });
export const windowReady = () => invoke<CaptureEvent[]>('window_ready');
export const inspectVideo = (
  url: string,
  fileName?: string,
  captureToken?: number,
  page?: boolean,
) => invoke<VideoDetails>('inspect_video', { url, fileName, captureToken, page });
export const installYtdlp = () => invoke<string>('install_ytdlp');
export const addVideo = (request: AddVideoRequest) => invoke<void>('add_video', { request });
export const listProjects = () => invoke<ProjectView[]>('list_projects');
export const newProject = (template: string, startUrl: string) =>
  invoke<GrabberProject>('new_project', { template, startUrl });
export const saveProject = (project: GrabberProject) =>
  invoke<number>('save_project', { project });
export const deleteProject = (id: number) => invoke<void>('delete_project', { id });
export const startExploring = (id: number) => invoke<void>('start_exploring', { id });
export const stopExploring = (id: number) => invoke<void>('stop_exploring', { id });
export const projectFiles = (id: number) => invoke<GrabberFile[]>('project_files', { id });
export const downloadProjectFiles = (id: number, urls: string[]) =>
  invoke<number>('download_project_files', { id, urls });
export const getSettings = () => invoke<Settings>('get_settings');
export const saveSettings = (settings: Settings) => invoke<void>('save_settings', { settings });
export const suggestCategory = (fileName: string, url: string) =>
  invoke<CategoryChoice>('suggest_category', { fileName, url });
export const listQueues = () => invoke<Queue[]>('list_queues');
export const saveQueue = (queue: Queue) => invoke<number>('save_queue', { queue });
export const deleteQueue = (id: number) => invoke<void>('delete_queue', { id });
export const startQueue = (id: number) => invoke<void>('start_queue', { id });
export const stopQueue = (id: number) => invoke<void>('stop_queue', { id });
export const setDownloadQueue = (id: number, queueId: number | null) =>
  invoke<void>('set_download_queue', { id, queueId });
export const reorderQueue = (ids: number[]) => invoke<void>('reorder_queue', { ids });
export const cancelShutdown = () => invoke<void>('cancel_shutdown');
export const loginAndResume = (
  id: number,
  username: string,
  password: string,
  remember: boolean,
) => invoke<void>('login_and_resume', { id, username, password, remember });
export const saveSiteLogin = (pattern: string, username: string, password: string) =>
  invoke<void>('save_site_login', { pattern, username, password });
export const deleteSiteLogin = (pattern: string) =>
  invoke<void>('delete_site_login', { pattern });
export const setProxyPassword = (password: string) =>
  invoke<void>('set_proxy_password', { password });
export const playSound = (path: string) => invoke<boolean>('play_sound', { path });
export const discardCapture = (token: number) => invoke<void>('discard_capture', { token });
export const addBatch = (
  token: number,
  urls: string[],
  destDir: string,
  queueId: number | null,
  paused: boolean,
  gallery = false,
) => invoke<number>('add_batch', { token, urls, destDir, queueId, paused, gallery });
export const extensionFolder = () => invoke<string>('extension_folder');
export const addDroppedLink = (url: string) => invoke<void>('add_dropped_link', { url });
export const exportData = (path: string) => invoke<number>('export_data', { path });
export const importData = (path: string) => invoke<number>('import_data', { path });

export const onProgress = (handler: (event: ProgressEvent) => void): Promise<UnlistenFn> =>
  listen<ProgressEvent>('download-progress', (event) => handler(event.payload));

export const onState = (handler: (event: StateEvent) => void): Promise<UnlistenFn> =>
  listen<StateEvent>('download-state', (event) => handler(event.payload));

export const onQueuesChanged = (handler: () => void): Promise<UnlistenFn> =>
  listen('queues-changed', () => handler());

export const onGrabberProgress = (
  handler: (event: GrabberProgress) => void,
): Promise<UnlistenFn> =>
  listen<GrabberProgress>('grabber-progress', (event) => handler(event.payload));

export const onGrabberFinished = (handler: (id: number) => void): Promise<UnlistenFn> =>
  listen<number>('grabber-finished', (event) => handler(event.payload));

export const onVideoProblem = (handler: (problem: string) => void): Promise<UnlistenFn> =>
  listen<string>('video-problem', (event) => handler(event.payload));

export const onCapture = (handler: (event: CaptureEvent) => void): Promise<UnlistenFn> =>
  listen<CaptureEvent>('capture', (event) => handler(event.payload));

export const onScanFinished = (handler: (result: ScanResult) => void): Promise<UnlistenFn> =>
  listen<ScanResult>('scan-finished', (event) => handler(event.payload));

export const onShutdownPending = (handler: (seconds: number) => void): Promise<UnlistenFn> =>
  listen<number>('shutdown-pending', (event) => handler(event.payload));

/** Asks where to save an export. Returns null if they cancel. */
export async function pickSavePath(): Promise<string | null> {
  return save({
    defaultPath: 'tributary-export.json',
    filters: [{ name: t('Tributary export'), extensions: ['json'] }],
  });
}

/** Asks the user for a file. Returns null if they cancel. */
export async function pickFile(name: string, extensions: string[]): Promise<string | null> {
  const chosen = await open({ multiple: false, filters: [{ name, extensions }] });
  return typeof chosen === 'string' ? chosen : null;
}

/** Asks the user for a folder. Returns null if they cancel. */
export async function pickFolder(current?: string): Promise<string | null> {
  const chosen = await open({ directory: true, multiple: false, defaultPath: current });
  return typeof chosen === 'string' ? chosen : null;
}

// The Link Collector
export const collectorList = () => invoke<LinkPackage[]>('collector_list');
export const collectorAddText = (text: string) => invoke<CollectorAdded>('collector_add_text', { text });
export const collectorAddClipboard = () => invoke<CollectorAdded>('collector_add_clipboard');
export const collectorAddCapture = (token: number, urls: string[]) =>
  invoke<CollectorAdded>('collector_add_capture', { token, urls });
export const collectorRemove = (ids: number[]) => invoke<void>('collector_remove', { ids });
export const collectorRecheck = (ids: number[]) => invoke<void>('collector_recheck', { ids });
export const collectorRename = (packageId: number, name: string) =>
  invoke<void>('collector_rename', { package: packageId, name });
export const collectorMove = (ids: number[], packageId: number | null, name: string | null) =>
  invoke<void>('collector_move', { ids, package: packageId, name });
export const collectorStart = (
  ids: number[],
  destDir: string,
  packageFolders: boolean,
  queueId: number | null,
  paused: boolean,
) => invoke<number>('collector_start', { ids, destDir, packageFolders, queueId, paused });
export const onCollector = (handler: (packages: LinkPackage[]) => void): Promise<UnlistenFn> =>
  listen<LinkPackage[]>('collector', (event) => handler(event.payload));
export const onCollectorOpen = (handler: () => void): Promise<UnlistenFn> =>
  listen('collector-open', () => handler());

// Unpacking archives
export const unpackDownload = (id: number, password: string | null = null, remember = false) =>
  invoke<void>('unpack_download', { id, password, remember });
export const openUnpacked = (id: number) => invoke<void>('open_unpacked', { id });
export const archivePasswords = () => invoke<string[]>('archive_passwords');
export const setArchivePasswords = (passwords: string[]) =>
  invoke<void>('set_archive_passwords', { passwords });
export const onUnpackFinished = (handler: (event: UnpackFinished) => void): Promise<UnlistenFn> =>
  listen<UnpackFinished>('unpack-finished', (event) => handler(event.payload));

// Rules after a download, and the download history
export const ruleLog = (id: number) => invoke<RuleLogEntry[]>('rule_log', { id });
export const downloadedBefore = (url: string, name: string | null, size: number | null) =>
  invoke<PreviousDownload | null>('downloaded_before', { url, name, size });
export const forgetHistory = () => invoke<void>('forget_history');

// Converting with ffmpeg
export const convertStart = (
  source: { download?: number; path?: string },
  preset: import('./convert').Preset,
  from: number | null,
  to: number | null,
  replace: boolean,
) => invoke<number>('convert_start', { source, preset, from, to, replace });
export const convertStop = (job: number) => invoke<void>('convert_stop', { job });
export const onConvertProgress = (
  handler: (event: { job: number; download: number | null; percent: number }) => void,
): Promise<UnlistenFn> => listen('convert-progress', (event) => handler(event.payload as never));
export const onConvertFinished = (
  handler: (event: { job: number; download: number | null; output: string | null; problem: string | null }) => void,
): Promise<UnlistenFn> => listen('convert-finished', (event) => handler(event.payload as never));

/** Plays a download, or a torrent's video, as it comes. Returns the address the player got. */
export const previewDownload = (id: number) => invoke<string>('preview_download', { id });

// gallery-dl
/** Finds a gallery's pictures through gallery-dl; they're then offered as a page's are. */
export const galleryList = (url: string) => invoke<number>('gallery_list', { url });
export const installGalleryDl = () => invoke<string>('install_gallery_dl');

// The aria2-compatible API
export interface RpcStatus {
  running: boolean;
  address: string | null;
  secret: string;
  port: number;
  homeNetwork: boolean;
  problem: string | null;
}
export const rpcStatus = () => invoke<RpcStatus>('rpc_status');
export const setRpc = (on: boolean, port: number, homeNetwork: boolean) =>
  invoke<RpcStatus>('set_rpc', { on, port, homeNetwork });
export const newRpcSecret = () => invoke<RpcStatus>('new_rpc_secret');
/** Settings changed from outside the window, such as the speed limit from a phone. */
export const onSettingsChanged = (handler: () => void): Promise<UnlistenFn> =>
  listen('settings-changed', () => handler());
