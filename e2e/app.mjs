// Drives the real app through WebView2's debugging port, against the local test server.
//
//   npm run e2e
//
// Uses a temporary data folder, so real downloads and settings are never touched.
// Screenshots go to the folder in E2E_SCREENSHOTS, or are skipped if it isn't set.

import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import {
  copyFileSync,
  createReadStream,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  statSync,
  rmSync,
  writeFileSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { setTimeout as sleep } from 'node:timers/promises';
import { pathToFileURL } from 'node:url';

import { chromium } from 'playwright-core';

const ROOT = resolve(import.meta.dirname, '..');
const APP = process.env.E2E_APP ?? join(ROOT, 'target', 'release', 'tributary.exe');
const SERVER = join(ROOT, 'target', 'release', 'testserver.exe');
const HOST = join(ROOT, 'target', 'release', 'tributary-host.exe');
// Shares a small torrent from this computer only: cargo build --release --example seed -p tributary
const SEEDER = join(ROOT, 'target', 'release', 'examples', 'seed.exe');
const SEEDER_PORT = 8799;
const PIPE = `\\\\.\\pipe\\tributary-e2e-${process.pid}`;
const SERVER_PORT = 8791;
const DEBUG_PORT = 9333;
const BASE = `http://127.0.0.1:${SERVER_PORT}`;
const VIDEO_SECONDS = 6;
const SCREENSHOTS = process.env.E2E_SCREENSHOTS;

const dataDir = mkdtempSync(join(tmpdir(), 'tributary-e2e-data-'));
const downloadDir = mkdtempSync(join(tmpdir(), 'tributary-e2e-files-'));
const videoDir = mkdtempSync(join(tmpdir(), 'tributary-e2e-video-'));
const grabDir = mkdtempSync(join(tmpdir(), 'tributary-e2e-grab-'));
// Kept outside the app's data folder, because the request log holds the test cookies.
const serverLog = join(grabDir, 'server.jsonl');

const results = [];
const appErrors = [];
const pageErrors = [];
let activePage;
let server;
let app;
let browser;

async function step(name, run) {
  // E2E_ONLY=<pattern> runs just the steps whose names match, for chasing one problem.
  if (process.env.E2E_ONLY && !new RegExp(process.env.E2E_ONLY).test(name)) return;
  // E2E_SKIP=<pattern> leaves steps out, such as the clipboard's while the screen is locked.
  if (process.env.E2E_SKIP && new RegExp(process.env.E2E_SKIP).test(name)) {
    console.log(`skip ${name}`);
    return;
  }

  const started = Date.now();
  try {
    await run();
    results.push({ name, passed: true });
    console.log(`ok   ${name} (${Date.now() - started} ms)`);
  } catch (error) {
    results.push({ name, passed: false });
    console.log(`FAIL ${name}\n     ${String(error.message ?? error).split('\n').join('\n     ')}`);
    if (activePage) {
      await shot(activePage, 'failure').catch(() => {});
      const rows = await activePage.locator('tbody tr').allInnerTexts().catch(() => []);
      console.log(`     rows: ${rows.map((row) => row.replace(/\s+/g, ' ')).join(' | ')}`);
      const collected = await activePage
        .evaluate(() => window.__TAURI_INTERNALS__.invoke('collector_list'))
        .catch(() => []);
      if (collected.length > 0) console.log(`     collector: ${JSON.stringify(collected)}`);
      const said = appErrors.join('').trim();
      if (said) console.log(`     the app said: ${said.slice(-2000).split('\n').join('\n     ')}`);
      const failed = await activePage
        .evaluate(() => window.__TAURI_INTERNALS__.invoke('list_downloads'))
        .catch(() => []);
      for (const download of failed.filter((item) => item.error)) {
        console.log(`     ${download.url}: ${download.error}`);
      }
      for (const message of pageErrors) console.log(`     window error: ${message}`);
    }
    throw error;
  }
}

async function sha256(path) {
  const hash = createHash('sha256');
  for await (const chunk of createReadStream(path)) hash.update(chunk);
  return hash.digest('hex');
}

const trackSha256 = (name) =>
  execFileSync(SERVER, ['sha256-track', name], { encoding: 'utf8' }).trim();

/** Makes a real video, so that what's saved can be played back and checked. */
function makeVideo(...output) {
  execFileSync(
    'ffmpeg',
    [
      '-y',
      '-loglevel',
      'error',
      '-f',
      'lavfi',
      '-i',
      `testsrc=duration=${VIDEO_SECONDS}:size=320x240:rate=15`,
      '-f',
      'lavfi',
      '-i',
      `sine=frequency=440:duration=${VIDEO_SECONDS}`,
      '-c:v',
      'libx264',
      '-preset',
      'ultrafast',
      '-c:a',
      'aac',
      ...output,
    ],
    { cwd: videoDir, stdio: ['ignore', 'ignore', 'inherit'] },
  );
}

/** Asks ffprobe what a file really contains. */
function probe(path) {
  const output = execFileSync(
    'ffprobe',
    ['-v', 'error', '-show_entries', 'stream=codec_type:format=duration', '-of', 'json', path],
    { encoding: 'utf8' },
  );
  const { streams, format } = JSON.parse(output);
  return {
    kinds: streams.map((stream) => stream.codec_type).sort(),
    seconds: Number(format.duration),
  };
}

/** Each stream in a file: its kind, codec, language and whether it's a cover. */
function streamsOf(path) {
  const output = execFileSync(
    'ffprobe',
    [
      '-v', 'error',
      '-show_entries', 'stream=codec_type,codec_name:stream_tags=language:stream_disposition=attached_pic',
      '-of', 'json', path,
    ],
    { encoding: 'utf8' },
  );
  return JSON.parse(output).streams.map((stream) => ({
    kind: stream.codec_type,
    codec: stream.codec_name,
    language: stream.tags?.language ?? null,
    cover: stream.disposition?.attached_pic === 1,
  }));
}

function assertRealVideo(path) {
  const { kinds, seconds } = probe(path);
  assert.deepEqual(kinds, ['audio', 'video']);
  assert.ok(Math.abs(seconds - VIDEO_SECONDS) < 1, `lasts ${seconds} seconds`);
}

function expectedSha256(name) {
  return execFileSync(SERVER, ['sha256', name], { encoding: 'utf8' }).trim();
}

async function shot(page, name) {
  if (!SCREENSHOTS) return;
  mkdirSync(SCREENSHOTS, { recursive: true });
  await page.screenshot({ path: join(SCREENSHOTS, `${name}.png`) });
}

async function connect() {
  for (let attempt = 0; attempt < 60; attempt += 1) {
    try {
      const connected = await chromium.connectOverCDP(`http://127.0.0.1:${DEBUG_PORT}`);
      const page = connected.contexts()[0]?.pages()[0];
      if (page) return { connected, page };
      await connected.close();
    } catch {
      // The app is still starting.
    }
    await sleep(500);
  }
  throw new Error('the app never opened its debugging port');
}

/** Adds a URL through the same dialogs a person would use. */
async function addThroughDialogs(page, url) {
  await page.getByRole('button', { name: 'Add URL' }).first().click();
  await page.getByLabel('Address').fill(url);
  await page.getByRole('button', { name: 'Continue' }).click();
  await page.getByLabel('Folder').fill(downloadDir);
  await page.getByRole('button', { name: 'Start download' }).click();
}

const rowFor = (page, name) => page.locator('tbody tr', { hasText: name });

/** The internet tag Windows reads from a file, or null if it has none. */
function zoneOf(path) {
  try {
    return readFileSync(`${path}:Zone.Identifier`, 'utf8');
  } catch {
    return null;
  }
}

/** Sends one message through the real host program, exactly as a browser does. */
function askHost(message, env = { ...process.env, TRIBUTARY_PIPE: PIPE }) {
  return new Promise((resolve, reject) => {
    const host = spawn(HOST, [], { stdio: ['pipe', 'pipe', 'ignore'], env });
    const chunks = [];

    host.stdout.on('data', (data) => {
      chunks.push(data);
      const bytes = Buffer.concat(chunks);
      if (bytes.length >= 4 && bytes.length >= 4 + bytes.readUInt32LE(0)) {
        host.stdin.end();
        resolve(JSON.parse(bytes.subarray(4, 4 + bytes.readUInt32LE(0)).toString()));
      }
    });
    host.on('error', reject);

    const body = Buffer.from(JSON.stringify(message));
    const length = Buffer.alloc(4);
    length.writeUInt32LE(body.length);
    host.stdin.write(Buffer.concat([length, body]));
  });
}

/** Runs a PowerShell clipboard command. Clipboard access needs a single-threaded host. */
function clipboard(command) {
  return execFileSync('pwsh', ['-NoProfile', '-STA', '-Command', command], {
    encoding: 'utf8',
  }).trim();
}

const RUN_KEY = 'HKCU\\Software\\Microsoft\\Windows\\CurrentVersion\\Run';

/** What Windows will run at sign-in for this app, or an empty string if nothing. */
function startupEntry() {
  try {
    const output = execFileSync('reg', ['query', RUN_KEY], { encoding: 'utf8' });
    return output.split('\n').find((line) => /tributary/i.test(line))?.trim() ?? '';
  } catch {
    return '';
  }
}

try {
  assert.ok(existsSync(APP), `the app isn't built: ${APP}`);
  assert.ok(existsSync(SERVER), `the test server isn't built: ${SERVER}`);

  // Set before the app starts, so a test can never write to the real Downloads folder.
  writeFileSync(
    join(dataDir, 'settings.json'),
    JSON.stringify({ downloadDir, ...(process.env.E2E_ONLY ? { showCompleteDialog: false } : {}) }),
  );

  server = spawn(SERVER, ['--port', String(SERVER_PORT), '--files', videoDir, '--log', serverLog], {
    stdio: ['ignore', 'pipe', 'ignore'],
  });
  const ftpBase = await new Promise((resolve, reject) => {
    server.stdout.on('data', (data) => {
      const found = /ftp on (\S+)/.exec(String(data));
      if (found) resolve(found[1]);
    });
    server.on('exit', () => reject(new Error('the test server stopped')));
  });

  const appEnv = {
    ...process.env,
    TRIBUTARY_DATA_DIR: dataDir,
    TRIBUTARY_PIPE: PIPE,
    // "Get a fresh link" would open the file's page in the real browser.
    TRIBUTARY_NO_BROWSER: '1',
    // A test copy shares the installed app's ID, so its notifications would land in the
    // user's own notification list.
    TRIBUTARY_NO_NOTIFICATIONS: '1',
    // Watching while downloading gives an address, which the steps play themselves.
    TRIBUTARY_NO_PLAYER: '1',
    // The phone page listens on this computer only, not the home network.
    TRIBUTARY_PHONE_ADDRESS: '127.0.0.1',
    // Torrents find the local seeder directly, and nothing reaches the internet.
    TRIBUTARY_NO_DHT: '1',
    TRIBUTARY_TORRENT_PEERS: `127.0.0.1:${SEEDER_PORT}`,
    WEBVIEW2_USER_DATA_FOLDER: join(dataDir, 'webview'),
    WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: `--remote-debugging-port=${DEBUG_PORT}`,
  };
  app = spawn(APP, [], { stdio: ['ignore', 'ignore', 'pipe'], env: appEnv });
  // What the app says on its error output, such as a panic, kept for when a step fails.
  app.stderr.on('data', (data) => appErrors.push(data.toString()));
  app.on('exit', (code, signal) => appErrors.push(`[the app exited: code ${code}, signal ${signal}]`));

  /** Starts the app a second time, which passes its command line to the running copy. */
  const launch = (...args) =>
    execFileSync(APP, args, { env: appEnv, stdio: 'ignore', timeout: 15_000 });

  const { connected, page } = await connect();
  browser = connected;
  activePage = page;
  page.setDefaultTimeout(20_000);
  page.on('pageerror', (error) => pageErrors.push(error.message));

  await step('opens on an empty list', async () => {
    await page.getByRole('heading', { name: 'No downloads yet' }).waitFor();
    await shot(page, '01-empty');
  });

  await step('the Add URL dialog refuses an address it cannot download', async () => {
    await page.getByRole('button', { name: 'Add URL' }).first().click();
    await page.getByLabel('Address').fill('ftp-not-a-web-address');
    assert.equal(await page.getByRole('button', { name: 'Continue' }).isDisabled(), true);
    await page.getByRole('button', { name: 'Cancel' }).click();
  });

  await step('the start dialog reports the size before downloading', async () => {
    await page.getByRole('button', { name: 'Add URL' }).first().click();
    await page.getByLabel('Address').fill(`${BASE}/file/24M.bin`);
    await page.getByRole('button', { name: 'Continue' }).click();
    await page.getByText('24.0 MB').waitFor();
    await page.getByText('Supported').waitFor();
    assert.equal(await page.getByLabel('Save as').inputValue(), '24M.bin');
    await shot(page, '02-start-dialog');
  });

  await step('a download finishes with the correct content', async () => {
    await page.getByLabel('Folder').fill(downloadDir);
    await page.getByRole('button', { name: 'Start download' }).click();
    await page.getByRole('heading', { name: 'Download complete' }).waitFor();
    await shot(page, '03-complete');
    assert.equal(await sha256(join(downloadDir, '24M.bin')), expectedSha256('24M.bin'));
    // Tagged as from the internet, as a browser tags its downloads, so Windows checks it.
    assert.equal(
      zoneOf(join(downloadDir, '24M.bin')),
      `[ZoneTransfer]\r\nZoneId=3\r\nHostUrl=${BASE}/file/24M.bin\r\n`,
    );
    await page.getByRole('button', { name: 'Close' }).click();
    await rowFor(page, '24M.bin').getByText('Complete').waitFor();
  });

  await step('shows live progress, then stops and resumes to a correct file', async () => {
    await addThroughDialogs(page, `${BASE}/file/40M.bin?rate=2M`);
    const row = rowFor(page, '40M.bin');
    await row.getByText('Downloading').waitFor();

    await row.dblclick();
    await page.getByRole('img', { name: 'Progress of each connection' }).waitFor();
    await page.getByText('/s', { exact: false }).first().waitFor();
    await sleep(1200);
    await shot(page, '04-progress');

    await page.getByRole('dialog').getByRole('button', { name: 'Stop' }).click();
    await page.getByRole('dialog').getByRole('button', { name: 'Resume' }).waitFor();
    assert.ok(
      readdirSync(downloadDir).some((name) => name.endsWith('.part')),
      'a partial file should exist while stopped',
    );

    await page.getByRole('dialog').getByRole('button', { name: 'Resume' }).click();
    await page.getByRole('heading', { name: 'Download complete' }).waitFor({ timeout: 30_000 });
    await page.getByRole('button', { name: 'Close' }).click();
    assert.equal(await sha256(join(downloadDir, '40M.bin')), expectedSha256('40M.bin'));
  });

  await step('a failed download shows its reason', async () => {
    await page.getByRole('button', { name: 'Add URL' }).first().click();
    await page.getByLabel('Address').fill(`${BASE}/missing/file.zip`);
    await page.getByRole('button', { name: 'Continue' }).click();
    await page.getByText("Couldn't check this file", { exact: false }).waitFor();
    await page.getByRole('button', { name: 'Cancel' }).click();
  });

  await step('sorting by a column works, and filters narrow the list', async () => {
    await page.getByRole('button', { name: 'File name' }).click();
    const names = await page.locator('tbody tr td:first-child').allInnerTexts();
    assert.deepEqual(names, ['24M.bin', '40M.bin']);

    await page.getByRole('button', { name: 'File name' }).click();
    const reversed = await page.locator('tbody tr td:first-child').allInnerTexts();
    assert.deepEqual(reversed, ['40M.bin', '24M.bin']);

    await page.getByRole('button', { name: /^Unfinished/ }).click();
    assert.equal(await page.locator('tbody tr').count(), 0);
    await page.getByRole('button', { name: /^All downloads/ }).click();
  });

  await step('the right-click menu and properties save a description', async () => {
    await rowFor(page, '24M.bin').click({ button: 'right' });
    await shot(page, '05-menu');
    await page.getByRole('menuitem', { name: 'Properties' }).click();
    await page.getByLabel('Description').fill('checked by the test');
    await page.getByRole('button', { name: 'Save' }).click();
    await page.getByRole('dialog').waitFor({ state: 'hidden' });

    await rowFor(page, '24M.bin').click({ button: 'right' });
    await page.getByRole('menuitem', { name: 'Properties' }).click();
    assert.equal(await page.getByLabel('Description').inputValue(), 'checked by the test');
    await page.getByRole('button', { name: 'Cancel' }).click();
  });

  await step('options change the theme and are saved to disk', async () => {
    await page.getByRole('button', { name: 'Options' }).click();
    await page.getByLabel('Theme').selectOption('dark');
    await page.getByRole('button', { name: 'Save' }).click();
    await page.waitForFunction(() => document.documentElement.dataset.theme === 'dark');
    await shot(page, '06-dark');

    const saved = JSON.parse(readFileSync(join(dataDir, 'settings.json'), 'utf8'));
    assert.equal(saved.theme, 'dark');
  });

  await step('turning off the start dialog downloads straight away', async () => {
    await page.getByRole('button', { name: 'Options' }).click();
    await page.getByRole('tab', { name: 'Downloads' }).click();
    await page.getByLabel('Default folder').fill(downloadDir);
    await page.getByLabel('Ask before starting a download').uncheck();
    await page.getByRole('button', { name: 'Save' }).click();
    await page.getByRole('dialog').waitFor({ state: 'hidden' });

    await page.getByRole('button', { name: 'Add URL' }).first().click();
    await page.getByLabel('Address').fill(`${BASE}/file/3M.bin`);
    await page.getByRole('button', { name: 'Continue' }).click();
    await page.getByRole('heading', { name: 'Download complete' }).waitFor();
    await page.getByRole('button', { name: 'Close' }).click();
    assert.equal(await sha256(join(downloadDir, '3M.bin')), expectedSha256('3M.bin'));
  });

  await step('hiding a toolbar button and a column takes effect', async () => {
    await page.getByRole('button', { name: 'Options' }).click();
    await page.getByRole('tab', { name: 'Toolbar' }).click();
    await page.getByRole('checkbox', { name: 'Clear finished' }).uncheck();
    await page.getByRole('tab', { name: 'Columns' }).click();
    await page.getByRole('checkbox', { name: 'Speed' }).uncheck();
    await page.getByRole('button', { name: 'Save' }).click();
    await page.getByRole('dialog').waitFor({ state: 'hidden' });

    // The dialog closes before saving finishes, so these wait rather than check at once.
    await page.getByRole('toolbar').getByRole('button', { name: 'Clear finished' }).waitFor({ state: 'detached', timeout: 5000 });
    await page.locator('thead').getByRole('button', { name: 'Speed' }).waitFor({ state: 'detached', timeout: 5000 });
    await shot(page, '07-customised');
  });

  await step('deleting can remove the file from disk too', async () => {
    await rowFor(page, '3M.bin').click();
    await page.keyboard.press('Delete');
    await page.getByLabel('Also delete the finished file from disk').check();
    await page.getByRole('button', { name: 'Delete' }).last().click();
    await rowFor(page, '3M.bin').waitFor({ state: 'detached' });
    assert.equal(existsSync(join(downloadDir, '3M.bin')), false);
  });

  await step('start with Windows can be turned on and off', async () => {
    const setStartup = async (on) => {
      await page.getByRole('button', { name: 'Options' }).click();
      await page.getByLabel('Start with Windows').setChecked(on);
      await page.getByRole('button', { name: 'Save' }).click();
      await page.getByRole('dialog').waitFor({ state: 'hidden' });
      await sleep(500);
    };

    try {
      await setStartup(true);
      assert.match(startupEntry(), /tributary\.exe.*--minimized/i);
      await setStartup(false);
      assert.equal(startupEntry(), '');
    } finally {
      // A failure mustn't leave the test copy starting with Windows.
      if (startupEntry()) {
        execFileSync('reg', ['delete', RUN_KEY, '/v', 'Tributary', '/f'], { stdio: 'ignore' });
      }
    }
  });

  await step('warns before saving a web page as a file', async () => {
    await page.getByRole('button', { name: 'Options' }).click();
    await page.getByRole('tab', { name: 'Downloads' }).click();
    await page.getByLabel('Ask before starting a download').check();
    await page.getByRole('button', { name: 'Save' }).click();
    await page.getByRole('dialog').waitFor({ state: 'hidden' });
    await sleep(300);

    await page.getByRole('button', { name: 'Add URL' }).first().click();
    await page.getByLabel('Address').fill(`${BASE}/`);
    await page.getByRole('button', { name: 'Continue' }).click();
    await page.getByText('This address is a web page', { exact: false }).waitFor();
    await shot(page, '08-web-page-warning');
    await page.getByRole('button', { name: 'Cancel' }).click();
  });

  await step('what you type is kept when the file check finishes afterwards', async () => {
    const typed = join(downloadDir, 'chosen by hand');

    await page.getByRole('button', { name: 'Add URL' }).first().click();
    await page.getByLabel('Address').fill(`${BASE}/file/1M.typed?delay=1500`);
    await page.getByRole('button', { name: 'Continue' }).click();
    await page.getByLabel('Folder').fill(typed);
    await page.getByLabel('Save as').fill('my own name.bin');

    await page.getByText('1.0 MB').waitFor();
    await sleep(300);
    assert.equal(await page.getByLabel('Folder').inputValue(), typed);
    assert.equal(await page.getByLabel('Save as').inputValue(), 'my own name.bin');
    await page.getByRole('button', { name: 'Cancel' }).click();
  });

  await step('files are sorted into categories, which filter the list', async () => {
    await page.getByRole('button', { name: 'Add URL' }).first().click();
    await page.getByLabel('Address').fill(`${BASE}/file/2M.mp4`);
    await page.getByRole('button', { name: 'Continue' }).click();
    await page.getByLabel('Save as').waitFor();
    await page.waitForFunction(() => !document.body.innerText.includes('Checking the file'));
    assert.equal(await page.getByLabel('Category').inputValue(), 'Video');
    await page.getByRole('button', { name: 'Start download' }).click();

    // Also turns off the complete message, which would get in the way of the queue tests.
    await page.getByRole('heading', { name: 'Download complete' }).waitFor();
    await page.getByLabel("Don't show this again").check();
    await page.getByRole('button', { name: 'Close' }).click();
    await page.getByRole('dialog').waitFor({ state: 'hidden' });

    await page.getByRole('button', { name: /^Video/ }).click();
    await rowFor(page, '2M.mp4').waitFor();
    assert.equal(await page.locator('tbody tr').count(), 1);
    await page.getByRole('button', { name: /^All downloads/ }).click();
  });

  await step('the speed limit is respected in the real app', async () => {
    await page.getByRole('button', { name: 'Options' }).click();
    await page.getByRole('tab', { name: 'Connection' }).click();
    await page.getByLabel('Limit download speed').check();
    await page.getByLabel('Speed limit').fill('2048');
    await page.getByRole('button', { name: 'Save' }).click();
    await page.getByRole('dialog').waitFor({ state: 'hidden' });
    await sleep(300);

    const began = Date.now();
    await addThroughDialogs(page, `${BASE}/file/6M.zip`);
    await rowFor(page, '6M.zip').getByText('Complete').waitFor();
    const seconds = (Date.now() - began) / 1000;
    assert.ok(seconds > 2.6 && seconds < 4, `6 MiB at 2 MiB/s took ${seconds}s, expected about 3s`);
    assert.equal(await sha256(join(downloadDir, '6M.zip')), expectedSha256('6M.zip'));

    await page.getByRole('button', { name: 'Options' }).click();
    await page.getByRole('tab', { name: 'Connection' }).click();
    await page.getByLabel('Limit download speed').uncheck();
    await page.getByRole('button', { name: 'Save' }).click();
    await page.getByRole('dialog').waitFor({ state: 'hidden' });
  });

  await step('a new queue runs its files and then its after-queue program', async () => {
    const marker = join(dataDir, 'queue finished.txt');

    await page.getByRole('button', { name: 'Scheduler' }).click();
    await page.getByRole('button', { name: 'New queue' }).click();
    await page.getByLabel('Queue name').fill('Evening');
    await page.getByLabel('Files at once').fill('1');
    await page.getByRole('tab', { name: 'When it ends' }).click();
    await page.getByLabel('Run a program or open a file').fill(`echo done> "${marker}"`);
    await page.getByRole('dialog').getByRole('button', { name: 'Save' }).click();
    await page.getByRole('dialog').getByRole('button', { name: 'Start now' }).waitFor();
    await shot(page, '09-scheduler');
    await page.getByRole('button', { name: 'Close' }).click();

    for (const name of ['3M.qa', '3M.qb']) {
      await page.getByRole('button', { name: 'Add URL' }).first().click();
      await page.getByLabel('Address').fill(`${BASE}/file/${name}?rate=4M&run=queue`);
      await page.getByRole('button', { name: 'Continue' }).click();
      await page.getByRole('button', { name: 'Download later' }).waitFor();
      await page.waitForFunction(() => !document.body.innerText.includes('Checking the file'));
      await page.getByLabel('Folder').fill(downloadDir);
      await page.getByLabel('Queue for later').selectOption({ label: 'Evening' });
      await page.getByRole('button', { name: 'Download later' }).click();
      await page.getByRole('dialog').waitFor({ state: 'hidden' });
    }

    await page.getByRole('button', { name: /^Evening/ }).click();
    assert.equal(await page.locator('tbody tr').count(), 2);

    await page.getByRole('toolbar').getByRole('button', { name: 'Start queue' }).click();
    await page.getByRole('button', { name: /^All downloads/ }).click();
    await rowFor(page, '3M.qa').getByText('Complete').waitFor();
    await rowFor(page, '3M.qb').getByText('Complete').waitFor();

    for (let attempt = 0; attempt < 50 && !existsSync(marker); attempt += 1) await sleep(100);
    assert.ok(existsSync(marker), 'the after-queue program should have run');
    assert.equal(await sha256(join(downloadDir, '3M.qa')), expectedSha256('3M.qa'));
    assert.equal(await sha256(join(downloadDir, '3M.qb')), expectedSha256('3M.qb'));
    assert.equal(
      await page.getByRole('button', { name: /^Evening/ }).locator('.count').innerText(),
      '0',
      'finished files should leave the queue',
    );
  });

  // Waits for the clock, so it can be skipped while working on other steps.
  await step('a queue really starts by itself at its scheduled time', async () => {
    if (process.env.E2E_SKIP_TIMED) return;

    const start = new Date(Date.now() + 70_000);
    const time = `${String(start.getHours()).padStart(2, '0')}:${String(start.getMinutes()).padStart(2, '0')}`;

    await page.getByRole('button', { name: 'Scheduler' }).click();
    await page.getByRole('button', { name: /^Evening/ }).last().click();
    await page.getByLabel('Start at').fill(time);
    await page.getByRole('dialog').getByRole('button', { name: 'Save' }).click();
    await sleep(300);
    await page.getByRole('button', { name: 'Close' }).click();

    await page.getByRole('button', { name: 'Add URL' }).first().click();
    await page.getByLabel('Address').fill(`${BASE}/file/2M.timed`);
    await page.getByRole('button', { name: 'Continue' }).click();
    await page.getByRole('button', { name: 'Download later' }).waitFor();
    await page.waitForFunction(() => !document.body.innerText.includes('Checking the file'));
    await page.getByLabel('Folder').fill(downloadDir);
    await page.getByLabel('Queue for later').selectOption({ label: 'Evening' });
    await page.getByRole('button', { name: 'Download later' }).click();
    await page.getByRole('dialog').waitFor({ state: 'hidden' });

    await rowFor(page, '2M.timed').waitFor();
    assert.equal(existsSync(join(downloadDir, '2M.timed')), false, 'it must not start early');

    await rowFor(page, '2M.timed').getByText('Complete').waitFor({ timeout: 135_000 });
    const finished = new Date();
    const scheduled = new Date(start);
    scheduled.setSeconds(0, 0);
    assert.ok(finished >= scheduled, `finished at ${finished}, scheduled for ${scheduled}`);
    assert.equal(await sha256(join(downloadDir, '2M.timed')), expectedSha256('2M.timed'));
  });

  /** Opens Options on a tab, changes things, and saves. */
  async function inOptions(tab, change) {
    await page.getByRole('button', { name: 'Options' }).click();
    await page.getByRole('tab', { name: tab }).click();
    await change();
    await page.getByRole('button', { name: 'Save' }).click();
    // Only Options closing: a message may open straight after, as a refused setting does.
    await page.getByRole('dialog', { name: 'Options' }).waitFor({ state: 'hidden' });
    await sleep(300);
  }

  await step('downloads over FTP', async () => {
    await addThroughDialogs(page, `${ftpBase}pub/4M.ftp`);
    await rowFor(page, '4M.ftp').getByText('Complete').waitFor();
    assert.equal(await sha256(join(downloadDir, '4M.ftp')), expectedSha256('4M.ftp'));
    assert.match(zoneOf(join(downloadDir, '4M.ftp')) ?? '', /^\[ZoneTransfer\]\r\nZoneId=3\r\n/);
  });

  await step('marking downloads as from the internet can be turned off in Options', async () => {
    const mark = /Mark downloads as coming from the internet/;
    await inOptions('Security', () => page.getByLabel(mark).uncheck());
    assert.equal(JSON.parse(readFileSync(join(dataDir, 'settings.json'), 'utf8')).markDownloads, false);
    try {
      await addThroughDialogs(page, `${BASE}/file/5M.bin`);
      await rowFor(page, '5M.bin').getByText('Complete').waitFor();
      assert.equal(zoneOf(join(downloadDir, '5M.bin')), null);
    } finally {
      await inOptions('Security', () => page.getByLabel(mark).check());
    }
  });

  await step('the start dialog asks for a login, and the download works with it', async () => {
    await page.getByRole('button', { name: 'Add URL' }).first().click();
    await page.getByLabel('Address').fill(`${BASE}/file/2M.login?basic=alice:secret`);
    await page.getByRole('button', { name: 'Continue' }).click();

    await page.getByLabel('User name').waitFor();
    await page.getByText('needs a login', { exact: false }).waitFor();
    await shot(page, '10-login');

    await page.getByLabel('User name').fill('alice');
    await page.getByLabel('Password').fill('secret');
    await page.getByRole('button', { name: 'Try again' }).click();
    await page.getByRole('dialog').getByText('2.0 MB').waitFor();

    await page.getByRole('button', { name: 'Start download' }).click();
    await rowFor(page, '2M.login').getByText('Complete').waitFor();
    assert.equal(await sha256(join(downloadDir, '2M.login')), expectedSha256('2M.login'));
  });

  await step('a download that fails for a login prompts for one', async () => {
    await inOptions('Downloads', () => page.getByLabel('Ask before starting a download').uncheck());

    await page.getByRole('button', { name: 'Add URL' }).first().click();
    await page.getByLabel('Address').fill(`${BASE}/file/2M.prompt?digest=bob:%68unter2`);
    await page.getByRole('button', { name: 'Continue' }).click();

    await page.getByRole('heading', { name: 'Login needed' }).waitFor();
    await page.getByLabel('User name').fill('bob');
    await page.getByLabel('Password').fill('wrong password');
    await page.getByRole('button', { name: 'Try again' }).click();

    // A wrong password asks again rather than failing quietly. The dialog can close and
    // open again faster than it can be seen closed, so its emptied fields show it's new.
    await page.waitForFunction(() => {
      const field = [...document.querySelectorAll('dialog[open] input')].find((input) => input.type === 'text');
      return field !== undefined && field.value === '';
    });
    await page.getByRole('heading', { name: 'Login needed' }).waitFor();
    await page.getByLabel('User name').fill('bob');
    await page.getByLabel('Password').fill('hunter2');
    await page.getByRole('button', { name: 'Try again' }).click();

    await rowFor(page, '2M.prompt').getByText('Complete').waitFor();
    assert.equal(await sha256(join(downloadDir, '2M.prompt')), expectedSha256('2M.prompt'));
  });

  await step('a saved site login is used without asking', async () => {
    await page.getByRole('button', { name: 'Options' }).click();
    await page.getByRole('tab', { name: 'Logins' }).click();
    await page.getByLabel('Site').fill('127.0.0.*');
    await page.getByLabel('User name').fill('carol');
    await page.getByLabel('Password').fill('saved-pass');
    await page.getByRole('button', { name: 'Add login' }).click();
    await page.getByText('127.0.0.* (carol)').waitFor();
    await page.getByRole('button', { name: 'Save' }).click();
    await page.getByRole('dialog').waitFor({ state: 'hidden' });

    await page.getByRole('button', { name: 'Add URL' }).first().click();
    await page.getByLabel('Address').fill(`${BASE}/file/1M.saved?basic=carol:%73aved-pass`);
    await page.getByRole('button', { name: 'Continue' }).click();
    await rowFor(page, '1M.saved').getByText('Complete').waitFor();

    const settings = readFileSync(join(dataDir, 'settings.json'), 'utf8');
    assert.ok(settings.includes('carol'));
    assert.ok(!settings.includes('saved-pass'), 'a password reached the settings file');
    const database = readFileSync(join(dataDir, 'downloads.db'));
    assert.ok(!database.includes('saved-pass'), 'a password reached the database');

    await page.getByRole('button', { name: 'Options' }).click();
    await page.getByRole('tab', { name: 'Logins' }).click();
    await page.getByRole('button', { name: 'Remove 127.0.0.*' }).click();
    await page.getByText('127.0.0.* (carol)').waitFor({ state: 'detached' });
    await page.getByRole('button', { name: 'Save' }).click();
    await page.getByRole('dialog').waitFor({ state: 'hidden' });
  });

  await step('downloads through a proxy set in Options', async () => {
    await inOptions('Proxy', async () => {
      await page.getByLabel('Connect through').selectOption('manual');
      await page.getByLabel('Proxy address').fill(BASE);
    });

    // This host doesn't exist, so finishing proves the proxy was used.
    await page.getByRole('button', { name: 'Add URL' }).first().click();
    await page.getByLabel('Address').fill('http://tributary.invalid/file/1M.proxied');
    await page.getByRole('button', { name: 'Continue' }).click();
    await rowFor(page, '1M.proxied').getByText('Complete').waitFor();

    await inOptions('Proxy', () => page.getByLabel('Connect through').selectOption('system'));
  });

  await step('a Google Drive share link shows its real file in the Link Collector, and downloads it', async () => {
    // The test server stands in for Google Drive when it's the proxy.
    await inOptions('Proxy', async () => {
      await page.getByLabel('Connect through').selectOption('manual');
      await page.getByLabel('Proxy address').fill(BASE);
    });
    try {
      const share = 'http://drive.google.com/file/d/largeFile01/view?usp=sharing';
      await page.getByRole('button', { name: 'Link Collector' }).click();
      await page.locator('#collector-text').fill(`${share}\nhttp://drive.google.com/file/d/quotaFile01/view`);
      await page.getByRole('button', { name: 'Add links' }).click();

      const link = page.locator(`#collector-packages li[data-url="${share}"]`);
      await link.getByText('Online').waitFor({ timeout: 15000 });
      await link.getByText('large.bin').waitFor();
      await link.getByText('Google Drive').waitFor();
      await page.getByText('too many people have downloaded it', { exact: false }).waitFor();

      await page.locator('#collector-folder').fill(downloadDir);
      await page.locator('#collector-package-folders').uncheck();
      await page.getByRole('button', { name: 'Start now' }).click();
      await rowFor(page, 'large.bin').getByText('Complete').waitFor();
      assert.equal(await sha256(join(downloadDir, 'large.bin')), execFileSync(SERVER, ['sha256', '3M.bin', '12'], { encoding: 'utf8' }).trim());

      // A MEGA link: its name and file come encrypted, and are read with the key after #.
      const mega = 'http://mega.nz/file/TestFile01#AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8';
      await page.getByRole('button', { name: 'Link Collector' }).click();
      await page.locator('#collector-text').fill(mega);
      await page.getByRole('button', { name: 'Add links' }).click();
      const megaLink = page.locator(`#collector-packages li[data-url="${mega}"]`);
      await megaLink.getByText('Online').waitFor({ timeout: 15000 });
      await megaLink.getByText('Holiday film.mp4').waitFor();
      await megaLink.getByText('MEGA', { exact: true }).waitFor();
      await page.locator('#collector-folder').fill(downloadDir);
      await page.locator('#collector-package-folders').uncheck();
      await page.getByRole('button', { name: 'Start now' }).click();
      await rowFor(page, 'Holiday film.mp4').getByText('Complete').waitFor();
      assert.equal(
        await sha256(join(downloadDir, 'Holiday film.mp4')),
        execFileSync(SERVER, ['sha256', '3M.bin', '21'], { encoding: 'utf8' }).trim(),
      );
    } finally {
      await inOptions('Proxy', () => page.getByLabel('Connect through').selectOption('system'));
    }
  });

  await step('a bad proxy address is refused with a clear message', async () => {
    await inOptions('Proxy', async () => {
      await page.getByLabel('Connect through').selectOption('manual');
      await page.getByLabel('Proxy address').fill('not a proxy');
    });
    await page.getByRole('heading', { name: 'Something went wrong' }).waitFor();
    await page.getByText("isn't valid", { exact: false }).waitFor();
    await page.getByRole('button', { name: 'Close' }).click();
  });

  await step('the virus scanner runs and a warning is shown', async () => {
    await inOptions('Security', async () => {
      await page.getByLabel('Scan finished downloads for viruses').check();
      await page.getByLabel('Scanner program').fill('C:\\Windows\\System32\\cmd.exe');
      await page.getByLabel('Scanner arguments').fill('/c exit 2');
    });

    await page.getByRole('button', { name: 'Add URL' }).first().click();
    await page.getByLabel('Address').fill(`${BASE}/file/1M.scanned`);
    await page.getByRole('button', { name: 'Continue' }).click();

    await page.getByRole('heading', { name: 'Virus scan warning' }).waitFor();
    await page.getByText('code 2', { exact: false }).waitFor();
    await shot(page, '11-scan-warning');
    await page.getByRole('button', { name: 'Close' }).click();

    await inOptions('Security', () =>
      page.getByLabel('Scan finished downloads for viruses').uncheck(),
    );
  });

  await step('settings and the list can be exported and imported', async () => {
    const invoke = (command, args) =>
      page.evaluate(([name, values]) => window.__TAURI_INTERNALS__.invoke(name, values), [command, args]);
    const file = join(dataDir, 'export.json');

    const exported = await invoke('export_data', { path: file });
    assert.ok(exported > 5, `exported ${exported} downloads`);

    const text = readFileSync(file, 'utf8');
    assert.ok(text.includes('2M.login'));
    assert.ok(!text.includes('saved-pass') && !text.includes('hunter2'), 'a password was exported');

    assert.equal(await invoke('import_data', { path: file }), 0, 'finished files are not re-added');
  });

  await step('the complete message buttons work, and a missing file is explained', async () => {
    await inOptions('Downloads', () =>
      page.getByLabel('Show a message when a download finishes').check(),
    );

    await page.getByRole('button', { name: 'Add URL' }).first().click();
    await page.getByLabel('Address').fill(`${BASE}/file/1M.gone`);
    await page.getByRole('button', { name: 'Continue' }).click();
    await page.getByRole('heading', { name: 'Download complete' }).waitFor();

    // Removing the file means pressing Open can't launch anything on the desktop.
    rmSync(join(downloadDir, '1M.gone'));
    await page.getByRole('button', { name: 'Open file' }).click();
    await page.getByRole('heading', { name: 'Something went wrong' }).waitFor();
    await page.getByText('no longer there', { exact: false }).waitFor();
    await page.getByRole('button', { name: 'Close' }).click();
  });

  /** Opens the start dialog for an address and waits for the file check. */
  async function startDialogFor(url) {
    await page.getByRole('button', { name: 'Add URL' }).first().click();
    await page.getByLabel('Address').fill(url);
    await page.getByRole('button', { name: 'Continue' }).click();
    await page.getByText('Supported').waitFor();
    await page.getByLabel('Folder').fill(downloadDir);
  }

  await step('Find fills in the checksum a site publishes, and the finished file is checked', async () => {
    await inOptions('Downloads', () => page.getByLabel('Ask before starting a download').check());
    await startDialogFor(`${BASE}/file/6M.bin`);
    await page.getByRole('button', { name: 'Find' }).click();
    await page.getByText('Found the SHA-256 checksum', { exact: false }).waitFor();
    assert.equal(await page.getByLabel('Checksum').inputValue(), expectedSha256('6M.bin'));
    await shot(page, '50-checksum-found');

    await page.getByRole('button', { name: 'Start download' }).click();
    await page.getByRole('heading', { name: 'Download complete' }).waitFor();
    await page.getByText('SHA-256 checksum matches', { exact: false }).waitFor();
    await page.getByRole('button', { name: 'Close' }).click();
    await rowFor(page, '6M.bin').getByText('Complete, verified').waitFor();
  });

  await step('a file that does not match its checksum is flagged, and a corrected one is checked at once', async () => {
    await startDialogFor(`${BASE}/file/7M.bin`);
    await page.getByLabel('Checksum').fill('0'.repeat(64));
    await page.getByRole('button', { name: 'Start download' }).click();
    await page.getByRole('heading', { name: 'Download complete' }).waitFor();
    await page.getByText("The SHA-256 checksum doesn't match", { exact: false }).waitFor();
    await shot(page, '51-checksum-mismatch');
    await page.getByRole('button', { name: 'Close' }).click();

    const row = rowFor(page, '7M.bin');
    await row.getByText("Checksum doesn't match").waitFor();
    assert.equal(await row.getAttribute('data-mismatch'), 'true');

    await row.click({ button: 'right' });
    await page.getByRole('menuitem', { name: 'Properties' }).click();
    await page.getByText("SHA-256: doesn't match").waitFor();
    await page.getByLabel('Checksum').fill(`SHA-256: ${expectedSha256('7M.bin').toUpperCase()}`);
    await page.getByRole('button', { name: 'Save' }).click();
    await row.getByText('Complete, verified').waitFor();
    assert.equal(await row.getAttribute('data-mismatch'), null);
  });

  await step('an expired link carries on with a fresh one from the browser, keeping its progress', async () => {
    await startDialogFor(`${BASE}/file/16M.fresh?rate=512K&expire_after_ms=1500&token=old`);
    await page.getByRole('button', { name: 'Start download' }).click();
    const row = rowFor(page, '16M.fresh');
    await row.waitFor();
    await page.waitForFunction(() =>
      [...document.querySelectorAll('tbody tr')].some((item) => /16M\.fresh.*Downloading [1-9]/.test(item.textContent)),
    );
    await row.click();
    await page.getByRole('button', { name: 'Stop', exact: true }).click();
    await sleep(1700);
    // Resumed after the link expired, it's refused, and the list says why.
    await page.getByRole('button', { name: 'Resume', exact: true }).click();
    await row.getByText('Link expired').waitFor();

    await row.click({ button: 'right' });
    await page.getByRole('menuitem', { name: 'Get a fresh link' }).click();
    // Added by address, it doesn't know its page, so it says to find it.
    await page.getByText("doesn't say which page it came from", { exact: false }).waitFor();
    await page.getByRole('button', { name: 'Close' }).click();
    await row.getByText('Waiting for a fresh link…').waitFor();

    // The browser hands over the same file at a fresh address: no dialog, it carries on.
    const reply = await askHost({ type: 'download', url: `${BASE}/file/16M.fresh?token=fresh`, fileName: '16M.fresh' });
    assert.equal(reply.ok, true);
    await row.getByText('Complete', { exact: true }).waitFor({ timeout: 30_000 });
    // Only the usual "complete" message: no start dialog asked about the fresh link.
    assert.equal(await page.getByRole('heading', { name: 'Download file' }).count(), 0, 'a dialog asked about the fresh link');
    if (await page.getByRole('heading', { name: 'Download complete' }).count()) {
      await page.getByRole('button', { name: 'Close' }).click();
    }
    assert.equal(await sha256(join(downloadDir, '16M.fresh')), expectedSha256('16M.fresh'));
    assert.equal(await page.locator('tbody tr', { hasText: '16M.fresh' }).count(), 1, 'a second download was added');
  });

  await step('a paired phone can send a link, which the PC asks about, and nothing else', async () => {
    await page.getByRole('button', { name: 'Options' }).click();
    await page.getByRole('tab', { name: 'Phone' }).click();
    await page.getByLabel('Let my phone send links over the home network').check();
    await page.getByLabel('QR code for your phone').waitFor();
    const address = (await page.getByText(/^http:\/\/127\.0\.0\.1:\d+\/#[0-9a-f]{64}$/).textContent()).trim();
    await shot(page, '54-phone');
    await page.getByRole('button', { name: 'Cancel' }).click();
    const [origin, code] = address.split('/#');

    const send = (body, token = code) =>
      fetch(`${origin}/add`, {
        method: 'POST',
        headers: { 'x-tributary-token': token, 'content-type': 'application/json' },
        body: JSON.stringify(body),
      });
    // The page itself needs no code; everything else does.
    assert.equal((await fetch(`${origin}/`)).status, 200);
    assert.equal((await fetch(`${origin}/list`)).status, 403);
    assert.equal((await send({ url: `${BASE}/file/1M.phone` }, 'f'.repeat(64))).status, 403);
    assert.equal((await send({ url: 'file:///C:/Windows/win.ini' })).status, 400);
    assert.equal((await send({ url: `${BASE}/file/1M.phone`, padding: 'x'.repeat(20_000) })).status, 413);

    assert.equal((await send({ url: `${BASE}/file/1M.phone` })).status, 202);
    // The PC asks about it, as it does a link from the browser.
    await page.getByRole('heading', { name: 'Download file' }).waitFor();
    await page.getByLabel('Folder').fill(downloadDir);
    await page.getByRole('button', { name: 'Start download' }).click();
    await rowFor(page, '1M.phone').getByText('Complete', { exact: true }).waitFor();
    if (await page.getByRole('heading', { name: 'Download complete' }).count()) {
      await page.getByRole('button', { name: 'Close' }).click();
    }
    // Spaced out as a phone's page would be: its server allows 20 requests a second in all.
    const list = async () => {
      await sleep(60);
      return (await fetch(`${origin}/list`, { headers: { 'x-tributary-token': code } })).json();
    };
    const listed = (await list()).items;
    assert.ok(listed.some((item) => item.name === '1M.phone' && item.state === 'complete'));
    // Never an address or a folder.
    assert.ok(
      listed.every((item) => Object.keys(item).sort().join() === 'id,name,percent,size,speed,state'),
      'the list says more than it should',
    );
    const act = async (path, body) => {
      await sleep(60);
      return fetch(`${origin}${path}`, {
        method: 'POST',
        headers: { 'x-tributary-token': code, 'content-type': 'application/json' },
        body: JSON.stringify(body),
      });
    };
    // At most a few times a second: the phone's server allows 20 requests a second in all.
    const until = async (check, what) => {
      for (let tries = 0; tries < 120; tries += 1) {
        if (await check()) return;
        await sleep(250);
      }
      throw new Error(`never ${what}`);
    };

    // Started at once, with no question on the computer.
    assert.equal((await send({ url: `${BASE}/file/2M.phonenow`, now: true })).status, 201);
    await rowFor(page, '2M.phonenow').getByText('Complete', { exact: true }).waitFor();
    assert.equal(await sha256(join(downloadDir, '2M.phonenow')), expectedSha256('2M.phonenow'));
    assert.equal(await page.getByRole('heading', { name: 'Download file' }).count(), 0);
    // With the finish message on, as in a full run, it's closed so the window can be used.
    try {
      await page.getByRole('heading', { name: 'Download complete' }).waitFor({ timeout: 3000 });
      await page.getByRole('button', { name: 'Close' }).click();
    } catch {
      // Not shown.
    }

    // A slow one is stopped, carried on and taken off the list from the phone.
    await send({ url: `${BASE}/file/8M.phoneslow?rate=256K`, now: true });
    const slowState = async () => (await list()).items.find((item) => item.name === '8M.phoneslow');
    await until(async () => (await slowState())?.state === 'downloading', 'downloading');
    const slow = await slowState();
    assert.equal((await act('/pause', { id: slow.id })).status, 200);
    await until(async () => (await slowState()).state === 'stopped', 'stopped');
    assert.equal((await act('/resume', { id: slow.id })).status, 200);
    await until(async () => (await slowState()).state === 'downloading', 'carried on');

    // Stopped again and put in the main queue, it runs when the phone starts the queue, and
    // stops when the phone stops it.
    assert.equal((await act('/pause', { id: slow.id })).status, 200);
    await until(async () => (await slowState()).state === 'stopped', 'stopped again');
    const main = (await list()).queues.find((queue) => queue.name === 'Main queue');
    await page.evaluate(
      ({ id, queueId }) => window.__TAURI_INTERNALS__.invoke('set_download_queue', { id, queueId }),
      { id: slow.id, queueId: main.id },
    );
    assert.equal((await act('/queue', { id: main.id, start: true })).status, 200);
    await until(async () => (await slowState()).state === 'downloading', 'started by its queue');
    assert.equal((await act('/queue', { id: main.id, start: false })).status, 200);
    await until(async () => (await slowState()).state !== 'downloading', 'stopped with its queue');

    assert.equal((await act('/remove', { id: slow.id })).status, 200);
    await until(async () => (await slowState()) === undefined, 'taken off the list');
    await rowFor(page, '8M.phoneslow').waitFor({ state: 'detached' });
    assert.equal((await act('/pause', { id: 999999 })).status, 400);

    // The speed limit, which the window then shows too.
    assert.equal((await act('/speed', { kb: 300 })).status, 200);
    assert.equal((await list()).speedLimit, 300 * 1024);
    await page.getByRole('button', { name: 'Options' }).click();
    await page.getByRole('tab', { name: 'Connection' }).click();
    assert.equal(await page.getByLabel('Speed limit (KB per second, all downloads together)').inputValue(), '300');
    assert.ok(await page.getByLabel('Limit download speed').isChecked());
    await page.getByRole('button', { name: 'Cancel' }).click();
    assert.equal((await act('/speed', { kb: null })).status, 200);
    assert.equal((await list()).speedLimit, null);

    // Turned off, nothing listens.
    await page.getByRole('button', { name: 'Options' }).click();
    await page.getByRole('tab', { name: 'Phone' }).click();
    await page.getByLabel('Let my phone send links over the home network').uncheck();
    await page.getByRole('button', { name: 'Cancel' }).click();
    await assert.rejects(fetch(`${origin}/`));
  });

  await step('programs made for aria2 can add, watch and control downloads through its API', async () => {
    await page.getByRole('button', { name: 'Options' }).click();
    await page.getByRole('tab', { name: 'Phone' }).click();
    await page.locator('#options-rpc-port').fill('6899');
    await page.locator('#options-rpc').check();
    await page.locator('#options-rpc-secret').waitFor();
    const secret = (await page.locator('#options-rpc-secret').textContent()).trim();
    const address = (await page.locator('#options-rpc-address').textContent()).trim();
    await page.getByRole('button', { name: 'Cancel' }).click();
    assert.equal(address, 'http://127.0.0.1:6899/jsonrpc');
    assert.equal(secret.length, 64);

    let calls = 0;
    const post = async (body) =>
      (await fetch(address, { method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(body) })).json();
    const rpc = (method, ...params) =>
      post({ jsonrpc: '2.0', id: (calls += 1), method, params: [`token:${secret}`, ...params] });
    const until = async (check, what) => {
      for (let tries = 0; tries < 150; tries += 1) {
        if (await check()) return;
        await sleep(100);
      }
      throw new Error(`never ${what}`);
    };

    // Nothing without the secret; a page's script may ask, as AriaNg in a browser does.
    const refused = await post({ jsonrpc: '2.0', id: 1, method: 'aria2.getGlobalStat', params: ['token:wrong'] });
    assert.equal(refused.error.message, 'Unauthorized');
    const preflight = await fetch(address, { method: 'OPTIONS' });
    assert.equal(preflight.status, 204);
    assert.equal(preflight.headers.get('access-control-allow-origin'), '*');
    assert.equal((await rpc('aria2.getVersion')).result.version, '1.37.0');

    // Added into a folder and under a name of its choosing, and started at once.
    const folder = join(downloadDir, 'from-aria2');
    const { result: gid } = await rpc('aria2.addUri', [`${BASE}/file/3M.rpc`], { dir: folder, out: 'via-rpc.bin' });
    assert.match(gid, /^[0-9a-f]{16}$/);
    await rowFor(page, 'via-rpc.bin').getByText('Complete', { exact: true }).waitFor();
    assert.equal(await sha256(join(folder, 'via-rpc.bin')), expectedSha256('3M.rpc'));
    const done = (await rpc('aria2.tellStatus', gid, ['status', 'totalLength', 'completedLength', 'files'])).result;
    assert.equal(done.status, 'complete');
    assert.equal(done.totalLength, String(3 * 1024 * 1024));
    assert.equal(done.completedLength, done.totalLength);
    assert.equal(done.files[0].path, join(folder, 'via-rpc.bin'));
    assert.ok((await rpc('aria2.tellStopped', 0, 100, ['gid'])).result.some((item) => item.gid === gid));

    // A slow one is paused, carried on, counted and removed.
    const { result: slow } = await rpc('aria2.addUri', [`${BASE}/file/8M.rpcslow?rate=256K`], {});
    const statusOf = async () => (await rpc('aria2.tellStatus', slow, ['status'])).result?.status;
    await until(async () => (await statusOf()) === 'active', 'active');
    assert.ok(Number((await rpc('aria2.getGlobalStat')).result.numActive) >= 1);
    assert.ok((await rpc('aria2.tellActive', ['gid'])).result.some((item) => item.gid === slow));
    assert.equal((await rpc('aria2.pause', slow)).result, slow);
    await until(async () => (await statusOf()) === 'paused', 'paused');
    assert.equal((await rpc('aria2.unpause', slow)).result, slow);
    await until(async () => (await statusOf()) === 'active', 'active again');
    assert.equal((await rpc('aria2.remove', slow)).result, slow);
    await until(async () => (await rpc('aria2.tellStatus', slow)).error?.code === 1, 'removed');
    await rowFor(page, '8M.rpcslow').waitFor({ state: 'detached' });

    // The speed limit as aria2's global option.
    await rpc('aria2.changeGlobalOption', { 'max-overall-download-limit': '2M' });
    assert.equal((await rpc('aria2.getGlobalOption')).result['max-overall-download-limit'], String(2 * 1024 * 1024));
    await rpc('aria2.changeGlobalOption', { 'max-overall-download-limit': '0' });
    assert.equal((await rpc('aria2.getGlobalOption')).result['max-overall-download-limit'], '0');

    // A finished one leaves the list, and its file stays.
    assert.equal((await rpc('aria2.removeDownloadResult', gid)).result, 'OK');
    await rowFor(page, 'via-rpc.bin').waitFor({ state: 'detached' });
    assert.ok(existsSync(join(folder, 'via-rpc.bin')));

    // Several calls at once.
    const token = `token:${secret}`;
    const many = await post({
      jsonrpc: '2.0',
      id: 'm',
      method: 'system.multicall',
      params: [[{ methodName: 'aria2.getVersion', params: [token] }, { methodName: 'aria2.getGlobalStat', params: [token] }]],
    });
    assert.equal(many.result.length, 2);
    assert.equal(many.result[0][0].version, '1.37.0');

    // Turned off, nothing listens.
    await page.getByRole('button', { name: 'Options' }).click();
    await page.getByRole('tab', { name: 'Phone' }).click();
    await page.locator('#options-rpc').uncheck();
    await page.getByRole('button', { name: 'Cancel' }).click();
    await assert.rejects(fetch(address, { method: 'OPTIONS' }));
  });

  await step('a torrent downloads only the files chosen, into a folder of its own', async () => {
    const seeder = spawn(SEEDER, [videoDir, String(SEEDER_PORT)], { stdio: ['ignore', 'pipe', 'ignore'] });
    try {
      const said = await new Promise((resolve, reject) => {
        let text = '';
        seeder.stdout.on('data', (data) => {
          text += data;
          if (text.includes('seeding')) resolve(text);
        });
        seeder.on('exit', () => reject(new Error('the seeder stopped')));
        setTimeout(() => reject(new Error('the seeder never started')), 60_000);
      });
      const sha = /sha256 a\.bin ([0-9a-f]{64})/.exec(said)[1];

      await page.getByRole('button', { name: 'Add URL' }).first().click();
      await page.getByLabel('Address').fill(`${BASE}/static/album.torrent`);
      await page.getByRole('button', { name: 'Continue' }).click();
      await page.getByRole('heading', { name: 'album' }).waitFor({ timeout: 60_000 });
      assert.equal(await page.getByRole('checkbox', { name: /\.bin/ }).count(), 2);
      await page.getByRole('checkbox', { name: /b\.bin/ }).uncheck();
      await page.getByText('1 of 2 files', { exact: false }).waitFor();
      await page.getByLabel('Folder').fill(downloadDir);
      await shot(page, '55-torrent');
      await page.getByRole('button', { name: 'Download', exact: true }).click();
      await page.getByRole('dialog').waitFor({ state: 'hidden' });

      const row = rowFor(page, 'album');
      await row.getByText('Complete', { exact: true }).waitFor({ timeout: 60_000 });
      if (await page.getByRole('heading', { name: 'Download complete' }).count()) {
        await page.getByRole('button', { name: 'Close' }).click();
      }
      assert.equal(await sha256(join(downloadDir, 'album', 'a.bin')), sha);
      assert.equal(await row.getAttribute('data-state'), 'completed');
      // Its size is the chosen file's, not the whole torrent's.
      await row.getByText('1.4 MB', { exact: true }).waitFor();

      // The engine's own tools don't apply to a torrent; its magnet link can be copied.
      await row.click({ button: 'right' });
      await shot(page, '56-torrent-menu');
      assert.ok(await page.getByRole('menuitem', { name: 'Properties' }).isDisabled());
      assert.ok(await page.getByRole('menuitem', { name: 'Get a fresh link' }).isDisabled());
      assert.ok(await page.getByRole('menuitem', { name: 'Copy address' }).isEnabled());
      await page.keyboard.press('Escape');
    } finally {
      seeder.kill();
    }
  });

  // Archives made by WinRAR 7 for the archive crate's own tests, served by the test server.
  const FIXTURES = join(ROOT, 'crates', 'archive', 'tests', 'fixtures');
  const serveArchive = (fixture, as) => {
    copyFileSync(join(FIXTURES, fixture), join(videoDir, as));
    return `${BASE}/static/${encodeURIComponent(as)}`;
  };
  const HELLO = 'Hello from inside the archive.\n';
  const assertUnpacked = (folder) => {
    assert.equal(readFileSync(join(folder, 'hello.txt'), 'utf8'), HELLO);
    assert.equal(statSync(join(folder, 'sub', 'data.bin')).size, 300_000);
  };

  await step('a downloaded RAR is unpacked into a folder of its own, tagged as from the internet', async () => {
    await inOptions('Downloads', () =>
      page.getByLabel('Show a message when a download finishes').uncheck(),
    );
    await addThroughDialogs(page, serveArchive('plain.rar', 'Photos.rar'));
    await rowFor(page, 'Photos.rar').getByText('Complete, unpacked').waitFor({ timeout: 20_000 });
    const folder = join(downloadDir, 'Photos');
    assertUnpacked(folder);
    assert.match(zoneOf(join(folder, 'hello.txt')) ?? '', /ZoneId=3/);
    assert.match(zoneOf(join(folder, 'sub', 'data.bin')) ?? '', /ZoneId=3/);
    assert.ok(existsSync(join(downloadDir, 'Photos.rar')), 'the archive was deleted');
    await shot(page, '14-unpacked');
  });

  await step('a split RAR waits until all its parts are in, then unpacks once', async () => {
    const urls = [1, 2, 3].map((n) => serveArchive(`split.part${n}.rar`, `Show.part${n}.rar`));
    await addThroughDialogs(page, urls[0]);
    await addThroughDialogs(page, urls[1]);
    await rowFor(page, 'Show.part1.rar').getByText('Complete', { exact: true }).waitFor();
    await rowFor(page, 'Show.part2.rar').getByText('Complete', { exact: true }).waitFor();
    await sleep(2000);
    assert.ok(!existsSync(join(downloadDir, 'Show')), 'it was unpacked before every part was in');
    assert.equal(await page.getByRole('heading', { name: 'Something went wrong' }).count(), 0);

    await addThroughDialogs(page, urls[2]);
    for (const n of [1, 2, 3]) {
      await rowFor(page, `Show.part${n}.rar`).getByText('Complete, unpacked').waitFor({ timeout: 20_000 });
    }
    assertUnpacked(join(downloadDir, 'Show'));
  });

  await step('an archive with a password asks for it, says when it is wrong, and remembers it', async () => {
    await addThroughDialogs(page, serveArchive('secret.rar', 'Locked.rar'));
    await page.getByRole('heading', { name: 'Archive password' }).waitFor({ timeout: 20_000 });
    await page.getByRole('textbox', { name: 'Password', exact: true }).fill('not it');
    await page.getByRole('button', { name: 'Unpack', exact: true }).click();
    await page.getByText("that password doesn't open it").waitFor({ timeout: 20_000 });
    await page.getByRole('textbox', { name: 'Password', exact: true }).fill('open sesame');
    await page.getByRole('button', { name: 'Unpack', exact: true }).click();
    await rowFor(page, 'Locked.rar').getByText('Complete, unpacked').waitFor({ timeout: 20_000 });
    assertUnpacked(join(downloadDir, 'Locked'));

    // Remembered: another archive with the same password opens without asking.
    await addThroughDialogs(page, serveArchive('secret-names.rar', 'Locked-again.rar'));
    await rowFor(page, 'Locked-again.rar').getByText('Complete, unpacked').waitFor({ timeout: 20_000 });
    assert.equal(await page.getByRole('heading', { name: 'Archive password' }).count(), 0);
    assertUnpacked(join(downloadDir, 'Locked-again'));

    // The list is in Options, kept apart from the real app's, and can be emptied there.
    await inOptions('Archives', async () => {
      assert.equal(await page.locator('#options-passwords').inputValue(), 'open sesame');
      await page.locator('#options-passwords').fill('');
    });
    const settings = readFileSync(join(dataDir, 'settings.json'), 'utf8');
    assert.ok(!settings.includes('open sesame'), 'the password reached the settings file');
  });

  await step('with unpacking off an archive is left alone, and Unpack in the menu does it', async () => {
    await inOptions('Archives', () => page.locator('#options-unpack').uncheck());
    await addThroughDialogs(page, serveArchive('plain.rar', 'Kept.rar'));
    await rowFor(page, 'Kept.rar').getByText('Complete', { exact: true }).waitFor();
    await sleep(1500);
    assert.ok(!existsSync(join(downloadDir, 'Kept')), 'it was unpacked with unpacking off');

    await rowFor(page, 'Kept.rar').click({ button: 'right' });
    await page.getByRole('menuitem', { name: 'Unpack', exact: true }).click();
    await rowFor(page, 'Kept.rar').getByText('Complete, unpacked').waitFor({ timeout: 20_000 });
    assertUnpacked(join(downloadDir, 'Kept'));
    await inOptions('Archives', () => page.locator('#options-unpack').check());
  });

  /** Adds a rule in Options > Rules: the file types it's for, and its steps. */
  async function addRule(name, types, steps) {
    await inOptions('Rules', async () => {
      await page.locator('#options-add-rule').click();
      const rule = page.locator('#options-rules li.rule').last();
      await rule.getByLabel('Rule name').fill(name);
      await rule.getByLabel('File types').fill(types);
      await rule.getByLabel('File types').blur();
      for (const [kind, fill] of steps) {
        await rule.getByLabel('Step to add').selectOption(kind);
        await rule.getByRole('button', { name: 'Add step' }).click();
        const step = rule.locator('li.step').last();
        for (const [label, value] of Object.entries(fill)) {
          const field = step.getByLabel(label, { exact: true });
          if (value === true) await field.check();
          else if (label === 'Convert to') await field.selectOption(value);
          else await field.fill(value);
        }
      }
    });
  }

  async function removeRules() {
    await inOptions('Rules', async () => {
      while ((await page.locator('#options-rules li.rule').count()) > 0) {
        await page.locator('#options-rules li.rule').first().getByRole('button', { name: 'Delete' }).click();
      }
    });
  }

  /** The rule log in a download's properties. */
  async function ruleLogOf(name) {
    await rowFor(page, name).click({ button: 'right' });
    await page.getByRole('menuitem', { name: 'Properties' }).click();
    // The log is read once the dialog opens.
    await page.locator('#properties-rule-log li').first().waitFor();
    const log = await page.locator('#properties-rule-log li').allInnerTexts();
    await page.getByRole('button', { name: 'Cancel' }).click();
    return log;
  }

  await step('a rule renames a finished document and moves it into a folder by its category', async () => {
    await inOptions('Downloads', () =>
      page.getByLabel('Show a message when a download finishes').uncheck(),
    );
    await addRule('Sort PDFs', 'pdf', [
      ['rename', { 'New name': '{date} {name}' }],
      ['move', { 'Folder to move to': 'Sorted\\{category}' }],
    ]);
    const saved = JSON.parse(readFileSync(join(dataDir, 'settings.json'), 'utf8'));
    assert.equal(saved.afterRules[0].then[1].folder, 'Sorted\\{category}');

    await addThroughDialogs(page, `${BASE}/file/1M.pdf?filename=quarterly.pdf`);
    const today = new Date().toLocaleDateString('sv');
    const name = `${today} quarterly.pdf`;
    await rowFor(page, name).getByText('Complete', { exact: true }).waitFor({ timeout: 20_000 });
    const log = await ruleLogOf(name);
    const moved = join(downloadDir, 'Sorted', 'Documents', name);
    assert.ok(existsSync(moved), `not moved: ${JSON.stringify(log)}`);
    assert.equal(await sha256(moved), expectedSha256('1M.pdf'));
    assert.ok(!existsSync(join(downloadDir, 'quarterly.pdf')), 'the original stayed behind');
    assert.match(zoneOf(moved) ?? '', /ZoneId=3/);

    assert.deepEqual(log, [
      `Sort PDFs, Rename: renamed to ${name}`,
      `Sort PDFs, Move to a folder: moved to ${join(downloadDir, 'Sorted', 'Documents')}`,
    ]);
  });

  await step('a rule runs a program and waits for it, and a step that fails stops the rest', async () => {
    await removeRules();
    await addRule('Copy notes', 'txt', [
      ['run', { Program: 'C:\\Windows\\System32\\cmd.exe', Arguments: '/c copy "{file}" "{folder}\\copied-by-rule.txt"' }],
      ['run', { Program: 'C:\\Windows\\System32\\cmd.exe', Arguments: '/c exit 3' }],
      ['rename', { 'New name': 'never {name}' }],
    ]);
    await addThroughDialogs(page, `${BASE}/file/2K.txt?filename=minutes.txt`);
    await rowFor(page, 'minutes.txt').getByText('Complete, a rule failed').waitFor({ timeout: 20_000 });
    assert.equal(await sha256(join(downloadDir, 'copied-by-rule.txt')), expectedSha256('2K.txt'));
    assert.ok(existsSync(join(downloadDir, 'minutes.txt')), 'the file was renamed after the failure');

    const log = await ruleLogOf('minutes.txt');
    assert.deepEqual(log, [
      'Copy notes, Run a program: the program finished',
      'Copy notes, Run a program: the program ended with code 3',
    ]);
    await removeRules();
  });

  await step('a file downloaded before is pointed out, by its address or its name and size', async () => {
    await addThroughDialogs(page, `${BASE}/file/1M.again`);
    await rowFor(page, '1M.again').getByText('Complete', { exact: true }).waitFor();

    const ask = async (url) => {
      await page.getByRole('button', { name: 'Add URL' }).first().click();
      await page.getByLabel('Address').fill(url);
      await page.getByRole('button', { name: 'Continue' }).click();
      await page.getByLabel('Save as').waitFor();
      await sleep(800);
      const text = (await page.locator('#start-downloaded-before').count())
        ? await page.locator('#start-downloaded-before').innerText()
        : null;
      await page.getByRole('button', { name: 'Cancel' }).click();
      return text;
    };
    assert.match((await ask(`${BASE}/file/1M.again`)) ?? '', /You downloaded this before/);
    assert.match((await ask(`${BASE}/file/1M.again?run=mirror`)) ?? '', /A file with this name and size/);
    assert.equal(await ask(`${BASE}/file/1M.never-before`), null);

    await inOptions('Downloads', () => page.locator('#options-warn-before').uncheck());
    assert.equal(await ask(`${BASE}/file/1M.again`), null);
    await inOptions('Downloads', () => page.locator('#options-warn-before').check());
  });

  await step('a finished video converts to MP3 with progress, and to a GIF of a part', async () => {
    makeVideo('to-convert.mp4');
    await addThroughDialogs(page, `${BASE}/static/to-convert.mp4`);
    await rowFor(page, 'to-convert.mp4').getByText('Complete', { exact: true }).waitFor();

    await rowFor(page, 'to-convert.mp4').click({ button: 'right' });
    await page.getByRole('menuitem', { name: 'Convert…' }).click();
    await page.getByRole('heading', { name: 'Convert' }).waitFor();
    await page.getByRole('radio', { name: /^MP3/ }).check();
    await page.locator('#convert-start').click();
    await page.locator('#convert-done').getByText('to-convert.mp3', { exact: false }).waitFor({ timeout: 60_000 });
    const mp3 = probe(join(downloadDir, 'to-convert.mp3'));
    assert.deepEqual(mp3.kinds, ['audio']);
    assert.ok(Math.abs(mp3.seconds - VIDEO_SECONDS) < 0.5, `lasts ${mp3.seconds} seconds`);
    assert.match(zoneOf(join(downloadDir, 'to-convert.mp3')) ?? '', /ZoneId=3/);

    await page.getByRole('radio', { name: /^GIF/ }).check();
    await page.getByLabel('From', { exact: true }).fill('0:01');
    await page.getByLabel('To', { exact: true }).fill('0:03');
    await page.locator('#convert-start').click();
    await page.locator('#convert-done').getByText('to-convert.gif', { exact: false }).waitFor({ timeout: 60_000 });
    const gif = probe(join(downloadDir, 'to-convert.gif'));
    assert.deepEqual(gif.kinds, ['video']);
    assert.ok(Math.abs(gif.seconds - 2) < 0.5, `the GIF lasts ${gif.seconds} seconds`);
    await shot(page, '15-convert');
    await page.getByRole('button', { name: 'Close' }).click();
    // The original is untouched, and still the download's file.
    assert.deepEqual(probe(join(downloadDir, 'to-convert.mp4')).kinds, ['audio', 'video']);
  });

  await step('a rule converts finished videos to MP3, replacing them', async () => {
    await addRule('Music from videos', 'mkv', [['convert', { 'Convert to': 'mp3', 'Replace the original': true }]]);
    makeVideo('rule-clip.mkv');
    await addThroughDialogs(page, `${BASE}/static/rule-clip.mkv`);
    await rowFor(page, 'rule-clip.mp3').getByText('Complete', { exact: true }).waitFor({ timeout: 60_000 });
    assert.ok(!existsSync(join(downloadDir, 'rule-clip.mkv')), 'the original stayed');
    assert.deepEqual(probe(join(downloadDir, 'rule-clip.mp3')).kinds, ['audio']);
    await removeRules();
  });

  await step('a file on disk converts too, as the Convert button does', async () => {
    makeVideo('loose.mp4');
    const source = join(videoDir, 'loose.mp4');
    await page.evaluate(
      (path) =>
        window.__TAURI_INTERNALS__.invoke('convert_start', {
          source: { path },
          preset: 'sound',
          from: null,
          to: null,
          replace: false,
        }),
      source,
    );
    const made = join(videoDir, 'loose.m4a');
    for (let tries = 0; tries < 100 && !existsSync(made); tries += 1) await sleep(200);
    await sleep(500);
    assert.deepEqual(probe(made).kinds, ['audio']);
  });

  /** A download's id in the list, by its file's name. */
  const idOf = async (name) => {
    const list = await page.evaluate(() => window.__TAURI_INTERNALS__.invoke('list_downloads'));
    const found = list.find((download) => download.fileName === name);
    assert.ok(found, `${name} isn't in the list`);
    return found.id;
  };

  await step('a video can be watched while it downloads: its end and start come first, and match the file', async () => {
    const size = 40 * 1024 * 1024;
    await addThroughDialogs(page, `${BASE}/file/40M.bin?rate=1M&filename=watch-me.mp4`);
    await rowFor(page, 'watch-me.mp4').getByText('Downloading', { exact: false }).waitFor();
    const id = await idOf('watch-me.mp4');

    // As from the right-click menu, whose player the test plays itself.
    await rowFor(page, 'watch-me.mp4').click({ button: 'right' });
    assert.equal(await page.getByRole('menuitem', { name: 'Watch while it downloads' }).isDisabled(), false);
    await page.keyboard.press('Escape');
    const address = await page.evaluate((id) => window.__TAURI_INTERNALS__.invoke('preview_download', { id }), id);
    assert.match(address, /^http:\/\/127\.0\.0\.1:\d+\/[0-9a-f]{32}\/watch-me\.mp4$/);

    const start = await fetch(address, { headers: { Range: 'bytes=0-' } });
    assert.equal(start.status, 206);
    assert.equal(start.headers.get('content-type'), 'video/mp4');
    assert.match(start.headers.get('content-range') ?? '', new RegExp(`^bytes 0-\\d+/${size}$`));
    const first = Buffer.from(await start.arrayBuffer());

    // As a player does: each answer holds what's on disk, and it asks again for the rest.
    const tailFrom = size - 1024 * 1024;
    const pieces = [];
    let at = tailFrom;
    while (at < size) {
      const answer = await fetch(address, { headers: { Range: `bytes=${at}-${size - 1}` } });
      assert.equal(answer.status, 206);
      const piece = Buffer.from(await answer.arrayBuffer());
      assert.ok(piece.length > 0);
      pieces.push(piece);
      at += piece.length;
    }
    const last = Buffer.concat(pieces);
    assert.equal(last.length, 1024 * 1024);
    // The end came while the rest was still on its way.
    const during = await page.evaluate(() => window.__TAURI_INTERNALS__.invoke('list_downloads'));
    assert.notEqual(during.find((download) => download.id === id).state, 'completed', 'it had finished already');

    // Nobody else can reach it.
    assert.equal((await fetch(address.replace(/\/[0-9a-f]{32}\//, '/0000/'))).status, 404);

    await rowFor(page, 'watch-me.mp4').getByText('Complete', { exact: true }).waitFor({ timeout: 120_000 });
    const whole = readFileSync(join(downloadDir, 'watch-me.mp4'));
    assert.ok(first.length > 0 && whole.subarray(0, first.length).equals(first), 'the start differs from the file');
    assert.ok(whole.subarray(tailFrom).equals(last), 'the end differs from the file');
  });

  await step('a player can read a video through the address it is given', async () => {
    makeVideo('played.mp4');
    await addThroughDialogs(page, `${BASE}/static/played.mp4`);
    await rowFor(page, 'played.mp4').getByText('Complete', { exact: true }).waitFor();
    const id = await idOf('played.mp4');
    const address = await page.evaluate((id) => window.__TAURI_INTERNALS__.invoke('preview_download', { id }), id);
    const played = probe(address);
    assert.deepEqual(played.kinds, ['audio', 'video']);
    assert.ok(Math.abs(played.seconds - VIDEO_SECONDS) < 0.5, `lasts ${played.seconds} seconds`);
  });

  await step('gallery-dl finds full-size pictures on a page, which save through the Page media queue', async () => {
    const fake = join(grabDir, 'fake-gallery-dl.cmd');
    writeFileSync(fake, `@node "${join(import.meta.dirname, 'fake-gallery-dl.mjs')}" %*\r\n`);
    await inOptions('Video', () => page.getByLabel('gallery-dl program').fill(fake));

    const lookAt = async (address) => {
      await page.getByRole('button', { name: 'Add URL' }).first().click();
      await page.getByLabel('Address').fill(address);
      await page.getByRole('button', { name: 'Continue' }).click();
      await page.locator('#start-gallery').click();
    };

    await lookAt(`${BASE}/gallery`);
    await page.getByRole('heading', { name: 'Save pictures and videos' }).waitFor();
    // The video gallery-dl would hand to yt-dlp isn't offered.
    assert.equal(await page.getByRole('checkbox', { name: /full-/ }).count(), 3);
    const folder = join(downloadDir, 'gallery-dl');
    await page.locator('#batch-folder').fill(folder);
    await page.getByRole('button', { name: 'Download all' }).click();
    for (const [name, size] of [['full-one.jpg', '3K'], ['full-two.png', '4K'], ['full-three.webp', '5K']]) {
      await rowFor(page, name).getByText('Complete', { exact: true }).waitFor({ timeout: 30_000 });
      assert.equal(await sha256(join(folder, name)), expectedSha256(`${size}.gdl`));
    }

    await lookAt(`${BASE}/video?gdl=error`);
    await page.getByText("gallery-dl couldn't read this page: Requested gallery could not be found").waitFor();
    await page.getByRole('button', { name: 'Cancel' }).click();
  });

  await step('a file that only looks like an archive is listed as such, and Unpack says why', async () => {
    await addThroughDialogs(page, `${BASE}/file/1M.fakezip?filename=notreally.zip`);
    await rowFor(page, 'notreally.zip').getByText("Complete, couldn't unpack").waitFor({ timeout: 20_000 });
    // Done on its own, it doesn't interrupt.
    assert.equal(await page.getByRole('dialog').count(), 0);

    await rowFor(page, 'notreally.zip').click({ button: 'right' });
    await page.getByRole('menuitem', { name: 'Unpack', exact: true }).click();
    await page.getByText("notreally.zip couldn't be unpacked: the archive is damaged or incomplete").waitFor({
      timeout: 20_000,
    });
    await page.getByRole('button', { name: 'Close' }).click();
    // Back as the steps after these expect it.
    await inOptions('Downloads', () =>
      page.getByLabel('Show a message when a download finishes').check(),
    );
  });

  await step('a site that publishes no checksum says so, and a mistyped one is refused', async () => {
    await startDialogFor(`${BASE}/sums/9M.nosum`);
    await page.getByRole('button', { name: 'Find' }).click();
    await page.getByText("The site doesn't publish a checksum beside this file.").waitFor();
    assert.equal(await page.getByLabel('Checksum').inputValue(), '');

    await page.getByLabel('Checksum').fill('abc123');
    await page.getByText("isn't a checksum Tributary can check", { exact: false }).waitFor();
    assert.ok(await page.getByRole('button', { name: 'Start download' }).isDisabled());
    await page.getByLabel('Checksum').fill('');
    assert.ok(await page.getByRole('button', { name: 'Start download' }).isEnabled());
    await page.getByRole('button', { name: 'Cancel' }).click();
    await page.getByRole('dialog').waitFor({ state: 'hidden' });
    assert.equal(await rowFor(page, '9M.nosum').count(), 0);
  });

  await step('the host program reports the capture settings', async () => {
    await inOptions('Downloads', () => page.getByLabel('Ask before starting a download').check());

    const reply = await askHost({ type: 'settings' });

    assert.equal(reply.ok, true);
    assert.equal(reply.enabled, true);
    assert.ok(reply.fileTypes.includes('zip'));
    assert.equal(reply.forceKey, 'ctrl');
    assert.equal(reply.skipKey, 'alt');
    assert.equal(reply.videoPanel, true);
    // The extension compares this with its own, to reload itself after an update.
    assert.match(reply.appVersion, /^\d+\.\d+\.\d+$/);

    // This is shown to be picked in the browser, so it has to be an ordinary path.
    const folder = await page.evaluate(() => window.__TAURI_INTERNALS__.invoke('extension_folder'));
    assert.ok(!folder.startsWith('\\\\?'), folder);
  });

  await step('a captured download keeps its cookies, without the window ever seeing them', async () => {
    const reply = await askHost({
      type: 'download',
      url: `${BASE}/file/2M.cap?require_cookie=session%3D%63aptured-cookie-7`,
      cookies: 'session=captured-cookie-7',
      userAgent: 'Test Browser/1.0',
      referrer: `${BASE}/`,
      fileName: '2M.cap',
    });
    assert.equal(reply.ok, true);

    await page.getByRole('heading', { name: 'Download file' }).waitFor();
    await page.getByRole('dialog').getByText('2.0 MB').waitFor();
    assert.ok(
      !(await page.content()).includes('captured-cookie-7'),
      'the cookie reached the window',
    );
    await shot(page, '12-captured');

    await page.getByRole('button', { name: 'Start download' }).click();
    await page.getByRole('heading', { name: 'Download complete' }).waitFor();
    await page.getByRole('button', { name: 'Close' }).click();
    assert.equal(await sha256(join(downloadDir, '2M.cap')), expectedSha256('2M.cap'));

    const database = readFileSync(join(dataDir, 'downloads.db'));
    assert.ok(!database.includes('captured-cookie-7'), 'the cookie reached the database');
  });

  await step('declining a captured download forgets it', async () => {
    await askHost({ type: 'download', url: `${BASE}/file/1M.declined` });
    await page.getByRole('heading', { name: 'Download file' }).waitFor();
    await page.getByRole('button', { name: 'Cancel' }).click();
    await page.getByRole('dialog').waitFor({ state: 'hidden' });
    assert.equal(await rowFor(page, '1M.declined').count(), 0);
  });

  await step('several links can be chosen from', async () => {
    await inOptions('Downloads', () =>
      page.getByLabel('Show a message when a download finishes').uncheck(),
    );

    const reply = await askHost({
      type: 'batch',
      items: ['1M.ba', '1M.bb', '1M.bc'].map((name) => ({ url: `${BASE}/file/${name}` })),
    });
    assert.equal(reply.ok, true);

    await page.getByRole('heading', { name: 'Download links' }).waitFor();
    await page.getByRole('checkbox', { name: '1M.bc' }).uncheck();
    await shot(page, '13-batch');
    await page.getByRole('button', { name: 'Start now' }).click();

    await rowFor(page, '1M.ba').getByText('Complete').waitFor();
    await rowFor(page, '1M.bb').getByText('Complete').waitFor();
    assert.equal(await rowFor(page, '1M.bc').count(), 0, 'the unchecked link was downloaded');
    assert.equal(await sha256(join(downloadDir, '1M.ba')), expectedSha256('1M.ba'));
  });

  /** The Link Collector's package of this name. */
  const packageNamed = (name) => page.locator(`#collector-packages section[data-package="${name}"]`);
  const collectedLink = (url) => page.locator(`#collector-packages li[data-url="${url}"]`);

  await step('the Link Collector checks pasted links, puts a split archive together and downloads into package folders', async () => {
    const part1 = `${BASE}/file/1M.ca?filename=Clip.part1.rar`;
    const part2 = `${BASE}/file/2M.cb?filename=Clip.part2.rar`;
    const plain = `${BASE}/file/1M.cc`;
    const gone = `${BASE}/file/1M.cd?fail=404&fail_times=99`;
    // The parts are test files named like a RAR, not real archives, so nothing unpacks them.
    await inOptions('Archives', () => page.locator('#options-unpack').uncheck());

    await page.getByRole('button', { name: 'Add URL' }).first().click();
    await page.getByRole('button', { name: 'Many links…' }).click();
    await page.getByRole('heading', { name: 'Link Collector' }).waitFor();
    await page
      .locator('#collector-text')
      .fill(`Here are the parts: ${part1}, and ${part2}.\n<a href="${plain}">extra</a> and a dead one ${gone} — plus ${plain} again.`);
    await page.getByRole('button', { name: 'Add links' }).click();
    await page.locator('#collector-note').getByText('4 links added').waitFor();

    // The parts of the archive come together once their names are known.
    await packageNamed('Clip').locator('li', { hasText: 'Online' }).nth(1).waitFor({ timeout: 15000 });
    await collectedLink(gone).getByText('Offline').waitFor();
    await packageNamed('127.0.0.1').getByText('the server answered 404', { exact: false }).waitFor();
    await shot(page, '13b-collector');

    await page.getByRole('button', { name: 'Remove offline' }).click();
    await collectedLink(gone).waitFor({ state: 'detached' });
    await page.locator('#collector-folder').fill(downloadDir);
    await page.getByRole('button', { name: 'Start now' }).click();
    await page.getByRole('heading', { name: 'Link Collector' }).waitFor({ state: 'hidden' });

    await rowFor(page, 'Clip.part1.rar').getByText('Complete').waitFor();
    await rowFor(page, 'Clip.part2.rar').getByText('Complete').waitFor();
    await rowFor(page, '1M.cc').getByText('Complete').waitFor();
    assert.equal(await sha256(join(downloadDir, 'Clip', 'Clip.part1.rar')), expectedSha256('1M.ca'));
    assert.equal(await sha256(join(downloadDir, 'Clip', 'Clip.part2.rar')), expectedSha256('2M.cb'));
    assert.equal(await sha256(join(downloadDir, '127.0.0.1', '1M.cc')), expectedSha256('1M.cc'));
    assert.equal(await rowFor(page, '1M.cd').count(), 0, 'the offline link was downloaded');

    // What was downloaded has left the collector; it's kept in a file between runs.
    const saved = JSON.parse(readFileSync(join(dataDir, 'collector.json'), 'utf8'));
    assert.deepEqual(saved.packages, []);
    await inOptions('Archives', () => page.locator('#options-unpack').check());
  });

  await step('links sent from a page can go to the Link Collector, keeping their cookies', async () => {
    const url = `${BASE}/file/1M.ce?require_cookie=collected%3D1`;
    const reply = await askHost({
      type: 'batch',
      items: [{ url, cookies: 'collected=1', referrer: `${BASE}/` }],
    });
    assert.equal(reply.ok, true);

    await page.getByRole('heading', { name: 'Download links' }).waitFor();
    await page.getByRole('button', { name: 'To the Link Collector' }).click();
    await page.getByRole('heading', { name: 'Link Collector' }).waitFor();
    // The check itself needed the cookie: without it the server answers 403.
    await collectedLink(url).getByText('Online').waitFor({ timeout: 15000 });

    await page.locator('#collector-folder').fill(downloadDir);
    await page.locator('#collector-package-folders').uncheck();
    await page.getByRole('button', { name: 'Start now' }).click();
    await rowFor(page, '1M.ce').getByText('Complete').waitFor();
    assert.equal(await sha256(join(downloadDir, '1M.ce')), expectedSha256('1M.ce'));
    const saved = readFileSync(join(dataDir, 'collector.json'), 'utf8');
    assert.ok(!saved.includes('collected=1'), 'the cookie was saved with the collector');
  });

  await step('the host refuses what it should', async () => {
    for (const url of ['file:///C:/Windows/win.ini', 'javascript:alert(1)', 'not a url']) {
      const reply = await askHost({ type: 'download', url });
      assert.equal(reply.ok, false, `${url} was accepted`);
    }
    assert.equal((await askHost({ type: 'nonsense' })).ok, false);
    assert.equal(await page.getByRole('dialog').count(), 0, 'nothing should have opened');
  });

  await step('a link dragged onto the window starts a download', async () => {
    await page.evaluate((url) => {
      const data = new DataTransfer();
      data.setData('text/uri-list', url);
      window.dispatchEvent(new DragEvent('drop', { dataTransfer: data, bubbles: true }));
    }, `${BASE}/file/1M.dragged`);

    await page.getByRole('heading', { name: 'Download file' }).waitFor();
    await page.getByRole('dialog').getByText('1.0 MB').waitFor();
    await page.getByRole('button', { name: 'Cancel' }).click();
  });

  await step('the drop target window works', async () => {
    await inOptions('Browser', () => page.getByLabel('Show a small window to drop links on').check());

    let target;
    for (let attempt = 0; attempt < 50 && !target; attempt += 1) {
      target = browser.contexts()[0].pages().find((item) => item.url().endsWith('#drop'));
      if (!target) await sleep(100);
    }
    assert.ok(target, 'the drop target window never opened');

    await target.getByRole('region', { name: 'Drop a link here' }).waitFor();
    await target.evaluate((url) => {
      const data = new DataTransfer();
      data.setData('text/uri-list', url);
      document
        .querySelector('.target')
        .dispatchEvent(new DragEvent('drop', { dataTransfer: data, bubbles: true }));
    }, `${BASE}/file/1M.droptarget`);

    await page.getByRole('heading', { name: 'Download file' }).waitFor();
    await page.getByRole('button', { name: 'Cancel' }).click();

    await inOptions('Browser', () =>
      page.getByLabel('Show a small window to drop links on').uncheck(),
    );
  });

  await step('a copied link is offered, and the clipboard is put back', async () => {
    const kind = clipboard(
      `Add-Type -AssemblyName System.Windows.Forms;
       $c = [System.Windows.Forms.Clipboard];
       if ($c::ContainsImage() -or $c::ContainsFileDropList()) { 'other' }
       elseif ($c::ContainsText()) { 'text' } else { 'empty' }`,
    );
    if (kind === 'other') {
      console.log('     skipped: something other than text is on the clipboard');
      return;
    }
    const before = kind === 'text' ? clipboard('Get-Clipboard -Raw') : null;

    try {
      await inOptions('Browser', () =>
        page.getByLabel('Offer to download links copied to the clipboard').check(),
      );

      clipboard(`Set-Clipboard -Value '${BASE}/file/1M.zip'`);
      await page.getByRole('heading', { name: 'Download file' }).waitFor({ timeout: 8000 });
      await page.getByRole('button', { name: 'Cancel' }).click();

      // Ordinary text must not open anything.
      clipboard("Set-Clipboard -Value 'just some ordinary copied words'");
      await sleep(2500);
      assert.equal(await page.getByRole('dialog').count(), 0);

      await inOptions('Browser', () =>
        page.getByLabel('Offer to download links copied to the clipboard').uncheck(),
      );
    } finally {
      if (before === null) {
        clipboard("Set-Clipboard -Value $null");
      } else {
        writeFileSync(join(dataDir, 'clipboard.txt'), before);
        clipboard(`Get-Content -Raw -LiteralPath '${join(dataDir, 'clipboard.txt')}' | Set-Clipboard`);
      }
    }
  });

  await step('several copied download links go to the Link Collector, ordinary page links do not', async () => {
    const kind = clipboard(
      `Add-Type -AssemblyName System.Windows.Forms;
       $c = [System.Windows.Forms.Clipboard];
       if ($c::ContainsImage() -or $c::ContainsFileDropList()) { 'other' }
       elseif ($c::ContainsText()) { 'text' } else { 'empty' }`,
    );
    if (kind === 'other') {
      console.log('     skipped: something other than text is on the clipboard');
      return;
    }
    const before = kind === 'text' ? clipboard('Get-Clipboard -Raw') : null;
    const text = join(dataDir, 'copied.txt');

    try {
      await inOptions('Browser', () =>
        page.getByLabel('Offer to download links copied to the clipboard').check(),
      );

      // Two pages are no reason to open anything.
      writeFileSync(text, `See ${BASE}/ and ${BASE}/video for more.`);
      clipboard(`Get-Content -Raw -LiteralPath '${text}' | Set-Clipboard`);
      await sleep(2500);
      assert.equal(await page.getByRole('dialog').count(), 0);

      writeFileSync(text, `Mirror list:\n${BASE}/file/1M.zip?run=copied1\n${BASE}/file/2M.zip?run=copied2\nHome: ${BASE}/`);
      clipboard(`Get-Content -Raw -LiteralPath '${text}' | Set-Clipboard`);
      await page.getByRole('heading', { name: 'Link Collector' }).waitFor({ timeout: 8000 });
      await page.locator(`#collector-packages li[data-url="${BASE}/file/1M.zip?run=copied1"]`).waitFor();
      await page.locator(`#collector-packages li[data-url="${BASE}/file/2M.zip?run=copied2"]`).waitFor();
      assert.equal(await page.locator('#collector-packages li[data-url]').count(), 2);

      await page.getByRole('button', { name: 'Select all' }).click();
      await page.getByRole('button', { name: 'Remove', exact: true }).click();
      await page.getByText('No links collected yet.').waitFor();
      await page.getByRole('button', { name: 'Close' }).click();

      await inOptions('Browser', () =>
        page.getByLabel('Offer to download links copied to the clipboard').uncheck(),
      );
    } finally {
      if (before === null) {
        clipboard("Set-Clipboard -Value $null");
      } else {
        writeFileSync(join(dataDir, 'clipboard.txt'), before);
        clipboard(`Get-Content -Raw -LiteralPath '${join(dataDir, 'clipboard.txt')}' | Set-Clipboard`);
      }
    }
  });

  /** Opens the video dialog for an address, through Add URL. */
  async function openVideo(url) {
    await page.getByRole('button', { name: 'Add URL' }).first().click();
    await page.getByLabel('Address').fill(url);
    await page.getByRole('button', { name: 'Continue' }).click();
    await page.getByRole('heading', { name: 'Save video' }).waitFor();
  }

  async function saveVideo(name) {
    await page.getByLabel('Save as').fill(name);
    await page.getByLabel('Folder').fill(downloadDir);
    await page.getByRole('button', { name: 'Start download' }).click();
    await page.getByRole('dialog').waitFor({ state: 'hidden' });
  }

  await step('a stream offers its qualities and saves the one chosen', async () => {
    await inOptions('Downloads', () =>
      page.getByLabel('Show a message when a download finishes').uncheck(),
    );
    await openVideo(`${BASE}/media/master.m3u8`);

    await page.getByRole('radio', { name: '720p' }).waitFor();
    assert.equal(await page.getByRole('radio', { name: '720p' }).isChecked(), true, 'best first');
    await page.getByText('0:24').first().waitFor();
    await shot(page, '12-video-dialog');

    await page.getByRole('radio', { name: '360p' }).check();
    await saveVideo('chosen');

    await rowFor(page, 'chosen.ts').getByText('Complete').waitFor();
    assert.equal(await sha256(join(downloadDir, 'chosen.ts')), trackSha256('low'));
  });

  await step('a stream is recognised even when its address does not show it', async () => {
    await page.getByRole('button', { name: 'Add URL' }).first().click();
    await page.getByLabel('Address').fill(`${BASE}/media/play`);
    await page.getByRole('button', { name: 'Continue' }).click();

    await page.getByRole('heading', { name: 'Save video' }).waitFor();
    await page.getByRole('radio', { name: '720p' }).waitFor();
    await page.getByRole('button', { name: 'Cancel' }).click();
  });

  await step('protected and live videos are refused, and nothing is saved', async () => {
    const before = await page.locator('tbody tr').count();

    for (const [name, words] of [
      ['encrypted.m3u8', 'protected'],
      ['sample-aes.m3u8', 'protected'],
      ['session-key.m3u8', 'protected'],
      ['mixed-master.m3u8', 'protected'],
      ['dash-protected.mpd', 'protected'],
      ['live.m3u8', 'live stream'],
      ['dash-live.mpd', 'live stream'],
    ]) {
      await openVideo(`${BASE}/media/${name}`);
      await page.getByRole('alert').getByText(words).waitFor();
      assert.equal(
        await page.getByRole('button', { name: 'Start download' }).count(),
        0,
        `${name} can be started`,
      );
      await page.getByRole('button', { name: 'Close' }).click();
      await page.getByRole('dialog').waitFor({ state: 'hidden' });
    }

    assert.equal(await page.locator('tbody tr').count(), before);
  });

  await step('a real video saved from a stream plays with picture and sound', async () => {
    makeVideo(
      '-f',
      'hls',
      '-hls_time',
      '2',
      '-hls_playlist_type',
      'vod',
      '-hls_segment_filename',
      'real%03d.ts',
      'real.m3u8',
    );

    await openVideo(`${BASE}/static/real.m3u8`);
    await saveVideo('real');
    await rowFor(page, 'real.ts').getByText('Complete').waitFor();

    assertRealVideo(join(downloadDir, 'real.ts'));
  });

  await step('separate picture and sound become one real video with ffmpeg', async () => {
    makeVideo(
      '-map',
      '0:v',
      '-map',
      '1:a',
      '-f',
      'hls',
      '-hls_time',
      '2',
      '-hls_playlist_type',
      'vod',
      '-var_stream_map',
      'v:0,agroup:sound a:0,agroup:sound,default:yes',
      '-master_pl_name',
      'split.m3u8',
      '-hls_segment_filename',
      'split%v_%03d.ts',
      'split%v.m3u8',
    );

    await openVideo(`${BASE}/static/split.m3u8`);
    await page.getByText('joined into one file', { exact: false }).first().waitFor();
    await saveVideo('joined');

    const deadline = Date.now() + 20_000;
    const joined = join(downloadDir, 'joined.ts');
    while (Date.now() < deadline && existsSync(join(downloadDir, 'joined.audio.ts'))) {
      await sleep(100);
    }
    assert.ok(!existsSync(join(downloadDir, 'joined.audio.ts')), 'the sound file should be gone');
    await rowFor(page, 'joined.ts').getByText('Complete').waitFor();
    await page.waitForFunction(
      () => ![...document.querySelectorAll('tbody tr')].some((row) => row.textContent.includes('joined.audio')),
    );

    assertRealVideo(joined);
    // ffmpeg writes a new file, which keeps the tag the downloaded picture had.
    assert.match(zoneOf(joined) ?? '', /^\[ZoneTransfer\]\r\nZoneId=3\r\n/);
  });

  await step('without ffmpeg, picture and sound are saved whole as two files', async () => {
    await inOptions('Video', () => page.getByLabel('ffmpeg program').fill('C:\\no\\such\\ffmpeg.exe'));

    await openVideo(`${BASE}/media/dash.mpd`);
    await page.getByText('stay as two files', { exact: false }).first().waitFor();
    await saveVideo('apart');

    // One item in the list. Once both are done, the sound is put beside the video.
    await rowFor(page, 'apart.mp4').getByText('Complete').waitFor();
    const keptSound = join(downloadDir, 'apart.audio.m4a');
    const deadline = Date.now() + 15_000;
    while (Date.now() < deadline && !existsSync(keptSound)) await sleep(100);
    assert.equal(await page.locator('tbody tr', { hasText: 'apart.audio' }).count(), 0, 'the sound is listed on its own');

    assert.equal(await sha256(join(downloadDir, 'apart.mp4')), trackSha256('v720'));
    assert.equal(await sha256(keptSound), trackSha256('a128'));

    await inOptions('Video', () => page.getByLabel('ffmpeg program').fill(''));
  });

  await step('if ffmpeg cannot join them, both files stay and the reason is shown', async () => {
    // Random bytes aren't video, so the real ffmpeg gives up on them.
    await openVideo(`${BASE}/media/dash.mpd`);
    await saveVideo('unjoinable');

    await page.getByRole('heading', { name: 'Something went wrong' }).waitFor();
    await page.getByText('stay as two files', { exact: false }).waitFor();
    await page.getByText('sound is saved beside the video, as unjoinable.audio.m4a', { exact: false }).waitFor();
    await page.getByRole('button', { name: 'Close' }).click();

    assert.ok(existsSync(join(downloadDir, 'unjoinable.mp4')));
    assert.ok(existsSync(join(downloadDir, 'unjoinable.audio.m4a')));
  });

  await step('a video sent by the browser uses its cookie for every part', async () => {
    const url = `${BASE}/media/low.m3u8?require_cookie=visitor%3Dyes`;
    const reply = await askHost({
      type: 'download',
      url,
      video: true,
      cookies: 'visitor=yes',
      fileName: 'A film: part 2?',
    });
    assert.equal(reply.ok, true);

    await page.getByRole('heading', { name: 'Save video' }).waitFor();
    await page.getByRole('radio', { name: 'Video' }).waitFor();
    assert.equal(await page.getByLabel('Save as').inputValue(), 'A film: part 2?');
    await page.getByLabel('Folder').fill(downloadDir);
    await page.getByRole('button', { name: 'Start download' }).click();

    const row = page.locator('tbody tr', { hasText: 'A film' });
    await row.getByText('Complete').waitFor();

    const rows = await page.evaluate(() => window.__TAURI_INTERNALS__.invoke('list_downloads'));
    const saved = rows.find((item) => item.fileName?.startsWith('A film'));
    assert.equal(await sha256(saved.finalPath), trackSha256('low'));
  });

  await step('a stopped stream resumes to a correct file', async () => {
    await openVideo(`${BASE}/media/high.m3u8?rate=100K`);
    await saveVideo('interrupted');

    const row = rowFor(page, 'interrupted.ts');
    await row.getByText('Downloading').waitFor();
    await sleep(900);
    const id = await page.evaluate(async () => {
      const rows = await window.__TAURI_INTERNALS__.invoke('list_downloads');
      return rows.find((item) => item.fileName === 'interrupted.ts').id;
    });
    await page.evaluate((target) => window.__TAURI_INTERNALS__.invoke('pause_download', { id: target }), id);
    await row.getByText('Stopped').waitFor();

    await page.evaluate((target) => window.__TAURI_INTERNALS__.invoke('resume_download', { id: target }), id);
    await row.getByText('Complete').waitFor({ timeout: 30_000 });
    assert.equal(await sha256(join(downloadDir, 'interrupted.ts')), trackSha256('high'));
  });

  /** Goes through the grabber's wizard and starts exploring. */
  async function startProject({ template, folder, delay = 100, exclude = '*/trap/*', repeat }) {
    await page.getByRole('toolbar').getByRole('button', { name: 'Grabber' }).click();
    await page.getByRole('heading', { name: 'Site grabber' }).waitFor();
    await page.getByRole('button', { name: 'New project' }).click();

    await page.getByLabel('Starting address').fill(`${BASE}/site/`);
    await page.getByRole('radio', { name: template }).check();
    await page.getByRole('button', { name: 'Next' }).click();

    await page.getByLabel('How many links deep').fill('6');
    await page.getByLabel('Most pages to read').fill('30');
    await page.getByLabel('Wait between pages').fill(String(delay));
    await page.getByLabel('Never read pages matching').fill(exclude);
    await page.getByRole('button', { name: 'Next' }).click();

    await page.getByLabel('Save into').fill(folder);
    await page.getByRole('button', { name: 'Next' }).click();

    if (repeat) await page.getByLabel('Run this project again by itself').check();
    await page.getByRole('button', { name: 'Start exploring' }).click();
  }

  async function closeGrabber() {
    await page.getByRole('button', { name: 'Back to projects' }).click();
    await page.getByRole('button', { name: 'Close' }).click();
    await page.getByRole('dialog').waitFor({ state: 'hidden' });
  }

  const finished = () => page.getByRole('status').getByText('Finished').waitFor({ timeout: 30_000 });

  await step('the grabber explores a site and offers what it found', async () => {
    const folder = join(grabDir, 'documents');
    await startProject({ template: 'Documents', folder });
    await finished();
    await shot(page, '13-grabber');

    const files = page.getByRole('list', { name: 'Files found' });
    await files.getByText('report.pdf', { exact: false }).first().waitFor();
    assert.equal(await files.getByText('via-base.pdf').count(), 1, 'found through a base tag');
    assert.equal(await files.getByText('deep-report.pdf').count(), 1, 'found four levels down');
    assert.equal(await files.getByText('data.zip').count(), 0, 'not a document');
    assert.equal(await files.getByText('hidden.zip').count(), 0, 'robots.txt keeps this out');
    await page.getByText('left alone for robots.txt', { exact: false }).waitFor();

    // Only what's picked gets saved.
    await files.getByLabel('deep-report.pdf').uncheck();
    await files.getByLabel('notes.txt').uncheck();
    await files.getByLabel('via-base.pdf').uncheck();
    await page.getByRole('button', { name: 'Download selected' }).click();
    await page.getByText('Added 1 file', { exact: false }).waitFor();
    await closeGrabber();

    await rowFor(page, 'report.pdf').getByText('Complete').waitFor();
    assert.equal(
      await sha256(join(folder, 'report.pdf')),
      execFileSync(SERVER, ['sha256', '60K.pdf', '50008'], { encoding: 'utf8' }).trim(),
    );
    assert.ok(!existsSync(join(folder, 'notes.txt')));
  });

  await step('a project can be reopened, and download all fetches only what is left', async () => {
    await page.getByRole('toolbar').getByRole('button', { name: 'Grabber' }).click();
    await page.getByRole('button', { name: 'Open' }).first().click();

    const files = page.getByRole('list', { name: 'Files found' });
    await files.getByText('report.pdf', { exact: false }).first().waitFor();
    assert.equal(await files.getByLabel('report.pdf').first().isDisabled(), true, 'already saved');

    await page.getByRole('button', { name: 'Download all' }).click();
    await page.getByText('Added 3 files', { exact: false }).waitFor();
    await closeGrabber();

    const folder = join(grabDir, 'documents');
    await rowFor(page, 'notes.txt').getByText('Complete').waitFor();
    await rowFor(page, 'deep-report.pdf').getByText('Complete').waitFor();
    assert.ok(!existsSync(join(folder, 'report (1).pdf')), 'nothing was saved twice');
  });

  await step('exploring can be stopped and carried on later', async () => {
    await startProject({ template: 'All files', folder: join(grabDir, 'stopped'), delay: 400 });
    await page.getByRole('status').getByText('Exploring').waitFor();
    await sleep(1000);
    await page.getByRole('dialog').getByRole('button', { name: 'Stop', exact: true }).click();

    const carryOn = page.getByRole('button', { name: 'Continue exploring' });
    await carryOn.waitFor({ timeout: 8000 });
    const partly = await page.getByRole('status').first().textContent();

    await page.getByRole('button', { name: 'Back to projects' }).click();
    await page.getByRole('button', { name: 'Open' }).last().click();
    await carryOn.click();
    await finished();

    const pages = (text) => Number(/(\d+) pages? read/.exec(text)[1]);
    const whole = await page.getByRole('status').first().textContent();
    assert.ok(pages(whole) > pages(partly), `${partly} then ${whole}`);
    await closeGrabber();
  });

  await step('a mistake in a project is explained', async () => {
    await page.getByRole('toolbar').getByRole('button', { name: 'Grabber' }).click();
    await page.getByRole('button', { name: 'New project' }).click();
    await page.getByLabel('Starting address').fill('not an address');
    await page.getByRole('button', { name: 'Next' }).click();

    // It's caught straight away, on the step where the mistake can be put right.
    await page.getByRole('alert').getByText('address', { exact: false }).waitFor();
    assert.equal(await page.getByLabel('Starting address').count(), 1);

    await page.getByLabel('Starting address').fill(`${BASE}/site/`);
    await page.getByRole('button', { name: 'Next' }).click();
    await page.getByLabel('Project name').fill('');
    await page.getByRole('button', { name: 'Next' }).click();
    await page.getByRole('button', { name: 'Next' }).click();
    await page.getByRole('button', { name: 'Start exploring' }).click();
    await page.getByRole('alert').getByText('needs a name', { exact: false }).waitFor();

    await page.getByRole('button', { name: 'Cancel' }).click();
    await page.getByRole('button', { name: 'Close' }).click();
    await page.getByRole('dialog').waitFor({ state: 'hidden' });
  });

  await step('a whole site saved offline opens with the network turned off', async () => {
    const folder = join(grabDir, 'offline');
    await startProject({ template: 'Whole site', folder });
    await finished();
    await closeGrabber();

    const home = join(folder, `127.0.0.1_${SERVER_PORT}`, 'site', 'index.html');
    const logo = join(dirname(home), 'images', 'logo.png');
    const deadline = Date.now() + 20_000;
    while (Date.now() < deadline && !existsSync(logo)) await sleep(100);
    assert.ok(existsSync(home), 'the first page was not saved');
    assert.ok(existsSync(logo), 'the picture was not saved');
    await sleep(800);

    // A separate private Edge, with no connection at all.
    const edge = await chromium.launch({ channel: 'msedge', headless: true });
    try {
      const context = await edge.newContext({ offline: true });
      const reader = await context.newPage();
      const visited = [];
      reader.on('request', (request) => visited.push(request.url()));

      await reader.goto(pathToFileURL(home).href);
      assert.equal(await reader.title(), 'Home');

      await reader.getByRole('link', { name: 'About' }).click();
      await reader.waitForURL('**/about.html');
      assert.equal(await reader.title(), 'About');

      await reader.getByRole('link', { name: 'Deeper' }).click();
      await reader.waitForURL('**/deep/one.html');
      await reader.getByRole('link', { name: 'Two' }).click();
      await reader.waitForURL('**/deep/two.html');
      assert.equal(await reader.title(), 'Two');

      const live = visited.filter((url) => !url.startsWith('file:'));
      assert.deepEqual(live, [], 'the saved site reached for the network');
    } finally {
      await edge.close();
    }
  });

  await step('a repeating project runs by itself and saves only what is new', async () => {
    const scheduleData = join(dataDir, 'schedule-data');
    const folder = join(grabDir, 'scheduled');
    mkdirSync(scheduleData);
    mkdirSync(folder);
    writeFileSync(join(scheduleData, 'settings.json'), JSON.stringify({ downloadDir: folder }));

    const projectsFile = join(scheduleData, 'projects.json');
    writeFileSync(
      projectsFile,
      JSON.stringify({
        projects: [
          {
            id: 1,
            name: 'Scheduled',
            startUrl: `${BASE}/site/`,
            fileTypes: ['pdf'],
            excludePages: ['*/trap/*'],
            maxDepth: 6,
            delayMs: 100,
            folder,
            repeatHours: 1,
            nextRun: 1,
          },
        ],
      }),
    );

    const runApp = () =>
      spawn(APP, ['--minimized'], {
        stdio: 'ignore',
        env: {
          ...process.env,
          TRIBUTARY_DATA_DIR: scheduleData,
          TRIBUTARY_PIPE: `${PIPE}-schedule`,
          WEBVIEW2_USER_DATA_FOLDER: join(scheduleData, 'webview'),
          WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: '',
        },
      });

    const project = () => JSON.parse(readFileSync(projectsFile, 'utf8')).projects[0];
    const waitUntil = async (check, what) => {
      const deadline = Date.now() + 25_000;
      while (Date.now() < deadline) {
        if (check()) return;
        await sleep(150);
      }
      throw new Error(`never happened: ${what}`);
    };

    const first = runApp();
    try {
      const pdfs = ['report.pdf', 'via-base.pdf', 'deep-report.pdf'];
      await waitUntil(
        () => pdfs.every((name) => existsSync(join(folder, name))),
        'the scheduled run saved the files',
      );
      await waitUntil(() => project().savedFiles?.length === 3, 'the files were recorded');
    } finally {
      first.kill();
    }
    await sleep(800);

    const ran = project();
    assert.ok(ran.nextRun > Date.now() / 1000, 'the next run should be in the future');
    assert.ok(ran.lastRun > 1);

    // Make it due again. Everything on the site is already saved, so nothing should repeat.
    writeFileSync(projectsFile, JSON.stringify({ projects: [{ ...ran, nextRun: 1, crawl: null }] }));
    const second = runApp();
    try {
      await waitUntil(() => project().crawl?.finished === true, 'the second run finished');
      await sleep(1000);
    } finally {
      second.kill();
    }

    const saved = readdirSync(folder).filter((name) => name.endsWith('.pdf')).sort();
    assert.deepEqual(saved, ['deep-report.pdf', 'report.pdf', 'via-base.pdf']);
  });

  // A stand-in for yt-dlp, so these steps need no network and are strict about how it's run.
  const fakeYtdlp = join(grabDir, 'fake-ytdlp.cmd');
  const fakeScript = join(import.meta.dirname, 'fake-ytdlp.mjs');
  writeFileSync(fakeYtdlp, `@node "${fakeScript}" %*\r\n`);
  const fakeLog = join(import.meta.dirname, 'fake-ytdlp.log');
  rmSync(fakeLog, { force: true });
  const serverSaw = () =>
    existsSync(serverLog)
      ? readFileSync(serverLog, 'utf8').trim().split('\n').filter(Boolean).map((line) => JSON.parse(line))
      : [];

  /** Gets to the video dialog for a page, the way Add URL does. */
  async function lookForVideo(query = '') {
    await page.getByRole('button', { name: 'Add URL' }).first().click();
    await page.getByLabel('Address').fill(`${BASE}/video${query}`);
    await page.getByRole('button', { name: 'Continue' }).click();
    await page.getByRole('button', { name: 'Look for a video on this page' }).click();
    await page.getByRole('heading', { name: 'Save video' }).waitFor();
  }

  await step('a page whose video is hidden from downloading is read through yt-dlp, joined and played', async () => {
    makeVideo('-map', '0:v', 'pic.mp4');
    makeVideo('-map', '1:a', 'snd.m4a');
    await inOptions('Video', () => page.getByLabel('yt-dlp program').fill(fakeYtdlp));

    await lookForVideo();
    await page.getByRole('radio', { name: '240p' }).waitFor();
    // The plain file and its sound alone are offered, not the stream.
    assert.deepEqual(
      (await page.getByRole('radio').evaluateAll((items) => items.map((item) => item.parentElement.textContent))).map(
        (text) => text.replace(/\s+/g, ' ').trim().split(' about')[0].split(' 0:')[0],
      ),
      ['240p', 'Audio only, 64 kbps (M4A)'],
    );
    await page.getByText('go against that site', { exact: false }).waitFor();
    await page.getByText('joined into one file', { exact: false }).first().waitFor();
    assert.equal(await page.getByLabel('Save as').inputValue(), 'Fake film: part 1?', "the site's own title");
    await shot(page, '14-page-video');
    await saveVideo('Fake film');

    // Done means one file with picture and sound in it. The sound is fetched out of sight,
    // so at no point is there a sound file in the folder, or a sound item in the list.
    const joined = join(downloadDir, 'Fake film.mp4');
    const joinedUp = () => {
      try {
        return probe(joined).kinds.join() === 'audio,video';
      } catch {
        return false; // Not finished arriving yet.
      }
    };
    const seen = new Set();
    const deadline = Date.now() + 30_000;
    while (Date.now() < deadline && !joinedUp()) {
      for (const name of readdirSync(downloadDir)) if (name.startsWith('Fake film') && name.includes('.audio')) seen.add(name);
      for (const row of await page.locator('tbody tr').allInnerTexts()) if (row.includes('Fake film.audio')) seen.add('a row for the sound');
      await sleep(50);
    }
    assert.ok(joinedUp(), 'picture and sound never ended up in one file');
    assert.deepEqual([...seen], [], 'the sound showed up on its own');

    await rowFor(page, 'Fake film.mp4').getByText('Complete').waitFor();
    assert.equal(await page.locator('tbody tr', { hasText: 'Fake film.audio.m4a' }).count(), 0);
    assert.ok(!existsSync(join(downloadDir, 'Fake film.audio.m4a')), 'a sound file was left in the folder');
    const working = join(dataDir, 'sound');
    assert.deepEqual(existsSync(working) ? readdirSync(working) : [], [], "the sound was left in Tributary's own folder");
    assertRealVideo(joined);

    // What the server was sent: the safe headers only, and never a cookie.
    const fetched = serverSaw().filter((entry) => entry.target.startsWith('/static/pic.mp4'));
    assert.ok(fetched.length > 0, 'the picture was never fetched');
    for (const entry of fetched) {
      const names = entry.headers.map(([name]) => name.toLowerCase());
      assert.ok(!names.includes('cookie'), 'a cookie went to the video server');
      assert.ok(!names.includes('authorization'), 'a login went to the video server');
      assert.equal(entry.headers.find(([name]) => name.toLowerCase() === 'user-agent')[1], 'FakeAgent/1');
    }
    assert.ok(readFileSync(fakeLog, 'utf8').includes('/video'), 'yt-dlp was never run');
  });

  await step('subtitles and the cover picture go into the video', async () => {
    writeFileSync(join(videoDir, 'subs.en.vtt'), 'WEBVTT\n\n00:00.000 --> 00:02.000\nHello there\n');
    execFileSync('ffmpeg', ['-y', '-loglevel', 'error', '-f', 'lavfi', '-i', 'color=c=teal:s=320x180', '-frames:v', '1', 'cover.jpg'], {
      cwd: videoDir,
    });

    await lookForVideo('?case=extras');
    await page.getByRole('radio', { name: '240p' }).waitFor();
    // Written ones, then automatic ones without the machine translations.
    assert.deepEqual(await page.getByLabel('Subtitles').locator('option').allInnerTexts(), [
      'None',
      'English',
      'English (automatic)',
    ]);
    await page.getByLabel('Subtitles').selectOption({ label: 'English' });
    await page.getByLabel('Add the cover picture').check();
    await shot(page, '52-video-extras');
    await saveVideo('With extras');

    const finished = join(downloadDir, 'With extras.mp4');
    await rowFor(page, 'With extras.mp4').getByText('Complete', { exact: true }).waitFor({ timeout: 30_000 });
    const streams = streamsOf(finished);
    assert.deepEqual(
      streams.map((stream) => [stream.kind, stream.codec, stream.cover]),
      [
        ['video', 'h264', false],
        ['audio', 'aac', false],
        ['subtitle', 'mov_text', false],
        ['video', 'mjpeg', true],
      ],
    );
    // Nothing was left beside it or in Tributary's own folder, and it's still tagged.
    assert.deepEqual(readdirSync(downloadDir).filter((name) => name.startsWith('With extras')), ['With extras.mp4']);
    const working = join(dataDir, 'sound');
    assert.deepEqual(existsSync(working) ? readdirSync(working) : [], []);
    assert.match(zoneOf(finished) ?? '', /ZoneId=3/);
    // The subtitles and cover were fetched with no cookie, like the video.
    const extras = serverSaw().filter((entry) => /subs\.en\.vtt|cover\.jpg/.test(entry.target));
    assert.equal(extras.length, 2);
    for (const entry of extras) {
      assert.ok(!entry.headers.some(([name]) => /cookie|authorization/i.test(name)));
    }
  });

  await step('sound alone saves as M4A, or as an MP3 with its cover', async () => {
    await lookForVideo('?case=extras');
    await page.getByRole('radio', { name: /Audio only/ }).check();
    assert.equal(await page.getByLabel('Subtitles').count(), 0, 'subtitles are for pictures');
    assert.ok(await page.getByLabel('Add the cover picture').isChecked(), 'music shows its cover');
    await page.getByLabel('Convert to MP3').check();
    await saveVideo('Just the sound');

    const mp3 = join(downloadDir, 'Just the sound.mp3');
    await rowFor(page, 'Just the sound.mp3').getByText('Complete', { exact: true }).waitFor({ timeout: 30_000 });
    assert.deepEqual(
      streamsOf(mp3).map((stream) => [stream.kind, stream.codec, stream.cover]),
      [
        ['audio', 'mp3', false],
        ['video', 'mjpeg', true],
      ],
    );
    assert.ok(!existsSync(join(downloadDir, 'Just the sound.m4a')), 'the M4A was left behind');
    assert.match(zoneOf(mp3) ?? '', /ZoneId=3/);

    // Without either, the sound is saved just as the site has it.
    await lookForVideo('?case=extras');
    await page.getByRole('radio', { name: /Audio only/ }).check();
    await page.getByLabel('Add the cover picture').uncheck();
    await saveVideo('Plain sound');
    await rowFor(page, 'Plain sound.m4a').getByText('Complete', { exact: true }).waitFor({ timeout: 30_000 });
    assert.equal(await sha256(join(downloadDir, 'Plain sound.m4a')), await sha256(join(videoDir, 'snd.m4a')));
  });

  await step('only part of a video can be saved, cut exactly, with its sound', async () => {
    await lookForVideo('?case=extras');
    await page.getByRole('radio', { name: '240p' }).waitFor();
    await page.getByLabel('Subtitles').selectOption({ label: 'None' });
    await page.getByLabel('Save only part of it').check();
    await page.getByLabel('From', { exact: true }).fill('0:02');
    await page.getByLabel('To', { exact: true }).fill('0:01');
    await page.getByText('The end has to come after the start.').waitFor();
    assert.ok(await page.getByRole('button', { name: 'Start download' }).isDisabled());
    await page.getByLabel('To', { exact: true }).fill('0:04');
    await page.getByLabel('Cut exactly', { exact: false }).check();
    await saveVideo('Just a part');

    const part = join(downloadDir, 'Just a part.mp4');
    await rowFor(page, 'Just a part.mp4').getByText('Complete', { exact: true }).waitFor({ timeout: 30_000 });
    const { kinds, seconds } = probe(part);
    assert.deepEqual(kinds, ['audio', 'video']);
    assert.ok(Math.abs(seconds - 2) < 0.3, `lasts ${seconds} seconds`);
  });

  await step('a playlist offers its videos, and saves the ones chosen one at a time', async () => {
    await lookForVideo('?case=playlist');
    await page.getByText('list of videos, not one video', { exact: false }).waitFor();
    await page.getByRole('button', { name: 'Choose videos from this list' }).click();
    await page.getByRole('heading', { name: 'Videos in Fake list' }).waitFor();

    assert.equal(await page.getByRole('checkbox').count(), 3);
    // A private video is shown, but can't be chosen.
    assert.ok(await page.getByRole('checkbox', { name: /Private video/ }).isDisabled());
    await page.getByText('2 of 3 chosen').waitFor();
    await page.getByRole('checkbox', { name: /Second talk/ }).uncheck();
    await shot(page, '53-playlist');

    const folder = join(downloadDir, 'from a list');
    await page.getByLabel('Folder').fill(folder);
    await page.getByRole('button', { name: 'Download 1 video' }).click();
    await page.getByRole('dialog').waitFor({ state: 'hidden' });

    await rowFor(page, 'Post a.mp4').getByText('Complete', { exact: true }).waitFor({ timeout: 30_000 });
    assert.deepEqual(readdirSync(folder), ['Post a.mp4']);
    // The list was read once, then only the chosen video's own page.
    const lines = readFileSync(fakeLog, 'utf8').trim().split('\n').map((line) => JSON.parse(line));
    assert.ok(lines.some((line) => line.includes('--flat-playlist')));
    assert.ok(!lines.some((line) => line.at(-1).endsWith('/reel/b')), 'an unchosen video was read');
  });

  await step('protected, live, login-only and list-only pages are refused, and nothing is saved', async () => {
    const before = await page.locator('tbody tr').count();

    for (const [query, words] of [
      ['?case=drm', 'protected'],
      ['?case=live', 'live stream'],
      ['?case=private', 'login or a paid account'],
      ['?case=playlist', 'list of videos, not one video'],
      ['?case=broken', "couldn't read this page"],
    ]) {
      await lookForVideo(query);
      await page.getByRole('alert').getByText(words, { exact: false }).waitFor();
      assert.equal(await page.getByRole('button', { name: 'Start download' }).count(), 0, `${query} can be started`);
      await page.getByRole('button', { name: 'Close' }).click();
      await page.getByRole('dialog').waitFor({ state: 'hidden' });
    }
    assert.equal(await page.locator('tbody tr').count(), before);
  });

  await step('a page offered only as HLS is read and saved by Tributary itself', async () => {
    const before = serverSaw().length;

    await lookForVideo('?case=hls');
    await page.getByRole('radio', { name: /^720p/ }).waitFor();
    await page.getByRole('radio', { name: /^360p/ }).waitFor();
    assert.equal(await page.getByLabel('Save as').inputValue(), 'Streamed film');
    await saveVideo('Streamed film');
    await rowFor(page, 'Streamed film.ts').getByText('Complete').waitFor();
    assert.ok(statSync(join(downloadDir, 'Streamed film.ts')).size > 0);

    // The stream and its parts were asked for with yt-dlp's headers, and never a cookie.
    const asked = serverSaw()
      .slice(before)
      .filter((entry) => entry.target.startsWith('/media/') || /^\/file\/[^?]+\.ts\?/.test(entry.target));
    assert.ok(asked.some((entry) => entry.target.startsWith('/media/master.m3u8')), 'the list was never read');
    assert.ok(asked.some((entry) => entry.target.startsWith('/file/')), 'no part was fetched');
    for (const entry of asked) {
      const names = entry.headers.map(([name]) => name.toLowerCase());
      assert.ok(!names.includes('cookie'), `a cookie went with ${entry.target}`);
      assert.equal(entry.headers.find(([name]) => name.toLowerCase() === 'user-agent')?.[1], 'FakeAgent/1', entry.target);
    }
  });

  await step("a stream whose full list is turned away is read quality by quality", async () => {
    const before = serverSaw().length;

    await lookForVideo('?case=hls-guarded');
    await page.getByRole('radio', { name: /^720p/ }).waitFor();
    await page.getByRole('radio', { name: /^360p/ }).waitFor();
    await saveVideo('Guarded film');
    await rowFor(page, 'Guarded film.ts').getByText('Complete').waitFor();
    assert.ok(statSync(join(downloadDir, 'Guarded film.ts')).size > 0);

    const asked = serverSaw().slice(before);
    assert.ok(asked.some((entry) => entry.target.startsWith('/file/1K.m3u8') && entry.status === 403), 'the full list was tried first');
    assert.ok(asked.some((entry) => entry.target.startsWith('/media/high.m3u8') && entry.status === 200), "the best quality's own list was read");
  });

  await step("a page's pictures and videos are saved together, and a video needing a login is told once", async () => {
    const reply = await askHost({
      type: 'batch',
      gallery: true,
      title: 'A page: of pictures?',
      items: [
        { url: `${BASE}/file/40K.jpg?seed=1`, kind: 'image' },
        { url: `${BASE}/file/40K.jpg?seed=2`, kind: 'image' },
        { url: `${BASE}/video?case=private`, page: true, video: true },
        { url: `${BASE}/watch/3`, page: true, video: true },
      ],
    });
    assert.equal(reply.ok, true);

    await page.getByRole('heading', { name: 'Save pictures and videos' }).waitFor();
    await page.getByText('2 pictures and 2 videos', { exact: false }).waitFor();
    const folder = join(downloadDir, 'A page of pictures');
    assert.equal(await page.getByLabel('Folder', { exact: true }).inputValue(), folder);
    await page.getByRole('button', { name: 'Download all' }).click();

    // One message for the video that needs a login, after the others are read.
    await page.getByRole('heading', { name: 'Something went wrong' }).waitFor({ timeout: 30_000 });
    await page.getByText("1 of 2 videos couldn't be saved", { exact: false }).waitFor();
    await page.getByText('login or a paid account', { exact: false }).waitFor();
    await page.getByRole('button', { name: 'Close' }).click();

    const deadline = Date.now() + 30_000;
    const arrived = () => (existsSync(folder) ? readdirSync(folder).filter((name) => !name.endsWith('.part')) : []);
    while (Date.now() < deadline && arrived().length < 3) await sleep(200);
    assert.deepEqual(arrived().sort(), ['40K (1).jpg', '40K.jpg', 'Post 3.mp4'].sort());
  });

  await step('without yt-dlp the dialog offers to install it, and runs nothing', async () => {
    await inOptions('Video', () => page.getByLabel('yt-dlp program').fill('C:\\no\\such\\yt-dlp.exe'));
    const before = readFileSync(fakeLog, 'utf8');

    await lookForVideo();
    await page.getByRole('button', { name: 'Install yt-dlp' }).waitFor();
    await page.getByText('checked against their published checksum', { exact: false }).waitFor();
    assert.equal(await page.getByRole('button', { name: 'Start download' }).count(), 0);
    await page.getByRole('button', { name: 'Close' }).click();
    await page.getByRole('dialog').waitFor({ state: 'hidden' });

    assert.equal(readFileSync(fakeLog, 'utf8'), before, 'something ran with no program chosen');
    await inOptions('Video', () => page.getByLabel('yt-dlp program').fill(''));
  });

  await step('a second launch hands its command line to the running app', async () => {
    await inOptions('Downloads', () =>
      page.getByLabel('Show a message when a download finishes').uncheck(),
    );

    const folder = join(dataDir, 'from-command-line');
    mkdirSync(folder);
    launch('--add', `${BASE}/file/1M.cli`, '--folder', folder, '--name', 'named.bin', '--silent');
    await rowFor(page, 'named.bin').getByText('Complete').waitFor();
    assert.equal(await sha256(join(folder, 'named.bin')), expectedSha256('1M.cli'));

    // Without --silent the user still gets to decide.
    launch('--add', `${BASE}/file/1M.asked`);
    await page.getByRole('heading', { name: 'Download file' }).waitFor();
    await page.getByRole('button', { name: 'Cancel' }).click();
    await page.getByRole('dialog').waitFor({ state: 'hidden' });

    // --later waits in the main queue until the queue is started.
    launch('--add', `${BASE}/file/1M.queued`, '--later');
    const queued = rowFor(page, '1M.queued');
    await queued.waitFor();
    await sleep(1000);
    assert.notEqual(await queued.getAttribute('data-state'), 'completed');

    launch('--start-queue');
    await queued.getByText('Complete').waitFor();

    // With no dialog to choose in, a stream saves its best quality.
    launch('--add', `${BASE}/media/master.m3u8`, '--folder', folder, '--name', 'best', '--silent');
    await rowFor(page, 'best.ts').getByText('Complete').waitFor();
    assert.equal(await sha256(join(folder, 'best.ts')), trackSha256('high'));

    // A checksum given on the command line is checked once the file is in.
    launch(
      '--add', `${BASE}/file/1M.sum`, '--folder', folder, '--silent',
      '--checksum', `sha256:${expectedSha256('1M.sum')}`,
    );
    await rowFor(page, '1M.sum').getByText('Complete, verified').waitFor();

    // A bad command line is ignored rather than breaking the running app.
    launch('--nonsense');
    await sleep(300);
    assert.equal(app.exitCode, null);
  });

  await step('only finished rows can be dragged out, and nothing moves without a held button', async () => {
    const invoke = (command, args) =>
      page.evaluate(([name, values]) => window.__TAURI_INTERNALS__.invoke(name, values), [command, args]);

    const gone = rowFor(page, '1M.gone');
    assert.equal(await gone.getAttribute('draggable'), 'true');

    launch('--add', `${BASE}/file/1M.undone`, '--later');
    const undone = rowFor(page, '1M.undone');
    await undone.waitFor();
    assert.equal(await undone.getAttribute('draggable'), 'false');

    // Starting a drag reaches the app, which explains that the file has gone.
    await gone.dispatchEvent('dragstart');
    await page.getByRole('heading', { name: 'Something went wrong' }).waitFor();
    await page.getByText('no longer there', { exact: false }).waitFor();
    await page.getByRole('button', { name: 'Close' }).click();

    await assert.rejects(invoke('drag_files', { ids: [999_999] }), /no longer there/);

    // With no button held Windows would drop straight onto whatever is under the cursor,
    // so this must return without doing anything. A hang here would mean a stuck window.
    const rows = await invoke('list_downloads');
    const present = rows.find(
      (row) => row.state === 'completed' && row.finalPath && existsSync(row.finalPath),
    );
    assert.ok(present, 'this check needs a finished file');
    const answered = await Promise.race([
      invoke('drag_files', { ids: [present.id] }).then(() => 'returned'),
      sleep(5000).then(() => 'hung'),
    ]);
    assert.equal(answered, 'returned');
    assert.ok(existsSync(present.finalPath), 'the file should not have moved');
  });

  await step('the app stays open after a command line download if something else is running', async () => {
    launch('--add', `${BASE}/file/40M.busy?rate=2M`, '--folder', downloadDir, '--silent');
    await rowFor(page, '40M.busy').getByText('Downloading').waitFor();

    const url = `${BASE}/file/1M.notlast`;
    launch('--add', url, '--folder', downloadDir, '--silent', '--quit-when-done');
    await rowFor(page, '1M.notlast').getByText('Complete').waitFor();
    await sleep(1500);
    assert.equal(app.exitCode, null, 'the app closed during another download');

    await page.evaluate(() => window.__TAURI_INTERNALS__.invoke('stop_all'));
  });

  await step('the everyday controls do what they say', async () => {
    const saved = () => JSON.parse(readFileSync(join(dataDir, 'settings.json'), 'utf8'));
    const toolbar = page.getByRole('toolbar');
    const buttonNames = () =>
      toolbar
        .getByRole('button')
        .evaluateAll((buttons) => buttons.map((button) => button.getAttribute('aria-label')));
    const headings = async () =>
      (await page.locator('thead th').allTextContents()).map((text) => text.replace(/[▲▼]/g, '').trim());

    // Stop all stops what's running, and leaves it in the list.
    await addThroughDialogs(page, `${BASE}/file/40M.stopall?rate=1M`);
    const running = rowFor(page, '40M.stopall');
    await running.getByText('Downloading').waitFor();
    await toolbar.getByRole('button', { name: 'Stop all' }).click();
    await running.getByText(/^Stopped/).waitFor();

    // A hidden button can come back, and buttons can move.
    const before = await buttonNames();
    await inOptions('Toolbar', async () => {
      await page.getByRole('checkbox', { name: 'Clear finished' }).check();
      const options = page.getByRole('dialog').getByRole('listitem').filter({ hasText: 'Options' });
      await options.getByRole('button', { name: 'Move up' }).click();
    });
    await toolbar.getByRole('button', { name: 'Clear finished' }).waitFor();
    const after = await buttonNames();
    // Above the button that was just above it.
    const above = before[before.indexOf('Options') - 1];
    assert.ok(
      after.indexOf('Options') < after.indexOf(above),
      `Options should have moved up: ${before} became ${after}`,
    );

    // The buttons can be made small, and go back again.
    await inOptions('Toolbar', () => page.getByLabel('Button size').selectOption('small'));
    await page.locator('.toolbar.small').waitFor();
    await inOptions('Toolbar', () => page.getByLabel('Button size').selectOption('large'));
    await page.locator('.toolbar.small').waitFor({ state: 'detached' });

    // Columns can be moved.
    const columnsBefore = await headings();
    await inOptions('Columns', async () => {
      const size = page.getByRole('dialog').getByRole('listitem').filter({ hasText: 'Size' });
      await size.getByRole('button', { name: 'Move down' }).click();
    });
    await page.waitForFunction(
      (old) => [...document.querySelectorAll('thead th')].map((cell) => cell.textContent).join() !== old,
      (await page.locator('thead th').allTextContents()).join(),
      { timeout: 3000 },
    ).catch(() => {});
    const columnsAfter = await headings();
    assert.ok(
      columnsAfter.indexOf('Size') > columnsBefore.indexOf('Size'),
      `Size should have moved: ${columnsBefore} became ${columnsAfter}`,
    );

    // Columns can be dragged wider, and that's remembered.
    const heading = page.locator('thead th', { hasText: 'Size' });
    const savedWidth = () => saved().columns.find((column) => column.id === 'size').width;
    const widthBefore = (await heading.boundingBox()).width;
    const storedBefore = savedWidth();
    const handle = await heading.locator('.resize').boundingBox();
    const y = handle.y + handle.height / 2;
    await page.mouse.move(handle.x + handle.width / 2, y);
    await page.mouse.down();
    // A fractional position, as a real mouse gives on a scaled display.
    await page.mouse.move(handle.x + 70.4, y + 0.3, { steps: 5 });
    await page.mouse.up();
    await sleep(500);
    const widthAfter = (await heading.boundingBox()).width;
    assert.ok(widthAfter > widthBefore + 40, `went from ${widthBefore} to ${widthAfter}`);
    // The table stretches to fill the window, so what's on screen isn't what's stored.
    assert.ok(savedWidth() > storedBefore + 40, `stored ${storedBefore}, then ${savedWidth()}`);

    // Clear finished takes finished rows off the list, and leaves their files alone.
    await toolbar.getByRole('button', { name: 'Clear finished' }).click();
    await rowFor(page, 'chosen.ts').waitFor({ state: 'detached' });
    await running.waitFor();
    assert.ok(existsSync(join(downloadDir, 'chosen.ts')), 'the file should still be there');

    // The last folder used can be offered next time.
    const lastFolder = join(grabDir, 'last-folder');
    await inOptions('Downloads', () => page.getByLabel('Offer the last folder used').check());
    await page.getByRole('button', { name: 'Add URL' }).first().click();
    await page.getByLabel('Address').fill(`${BASE}/file/1M.first`);
    await page.getByRole('button', { name: 'Continue' }).click();
    await page.getByRole('button', { name: 'Start download' }).waitFor();
    await page.getByLabel('Folder').fill(lastFolder);
    await page.getByRole('button', { name: 'Start download' }).click();
    await rowFor(page, '1M.first').getByText('Complete').waitFor();

    await page.getByRole('button', { name: 'Add URL' }).first().click();
    await page.getByLabel('Address').fill(`${BASE}/file/1M.second`);
    await page.getByRole('button', { name: 'Continue' }).click();
    await page.getByRole('dialog').getByText('1.0 MB').waitFor();
    assert.equal(await page.getByLabel('Folder').inputValue(), lastFolder);
    await page.getByRole('button', { name: 'Cancel' }).click();
    await page.getByRole('dialog').waitFor({ state: 'hidden' });
    await inOptions('Downloads', () => page.getByLabel('Offer the last folder used').uncheck());

    // The address history can be cleared.
    assert.ok(saved().urlHistory.length > 0);
    await inOptions('Downloads', () =>
      page.getByRole('button', { name: 'Clear address history' }).click(),
    );
    assert.deepEqual(saved().urlHistory, []);
    await page.getByRole('button', { name: 'Add URL' }).first().click();
    assert.equal(await page.locator('#url-history option').count(), 0);
    await page.getByRole('button', { name: 'Cancel' }).click();
    await page.getByRole('dialog').waitFor({ state: 'hidden' });
  });

  await step('no password or cookie reaches any file the app wrote', async () => {
    // One more secret, this time in the address itself.
    const withLogin = BASE.replace('http://', 'http://alice:url-secret-9@');
    await addThroughDialogs(page, `${withLogin}/file/1M.urlpass`);
    await rowFor(page, '1M.urlpass').getByText('Complete').waitFor();
    await sleep(700);

    const walk = (folder) =>
      readdirSync(folder, { withFileTypes: true }).flatMap((entry) => {
        const path = join(folder, entry.name);
        return entry.isDirectory() ? walk(path) : [path];
      });

    const secrets = ['hunter2', 'saved-pass', 'captured-cookie-7', 'visitor=yes', 'url-secret-9'];
    const files = walk(dataDir);
    let read = 0;

    for (const file of files) {
      let text;
      try {
        text = readFileSync(file, 'latin1');
      } catch {
        continue; // A file the browser engine holds locked.
      }
      read += 1;
      for (const secret of secrets) {
        assert.ok(!text.includes(secret), `${secret} reached ${file}`);
      }
    }

    assert.ok(read > 20, `only ${read} files could be read`);
    assert.ok(files.some((file) => file.endsWith('settings.json')));
    assert.ok(files.some((file) => file.endsWith('downloads.db')));
  });

  await step('the window speaks each language, right to left for Urdu and Arabic', async () => {
    // Found by what they do, since their names change with the language.
    const chooseLanguage = async (code) => {
      await page.locator('[data-action="options"]').click();
      const options = page.getByRole('dialog');
      await options.getByRole('tab').first().click();
      await options.locator('select:has(option[value="ur"])').selectOption(code);
      await options.locator('.footer button.primary').click();
      await options.waitFor({ state: 'hidden' });
      await sleep(300);
    };
    // The main screen's own words: names the user gave queues and files aren't counted.
    const mainScreenWords = () =>
      page.evaluate(() =>
        [
          ...[...document.querySelectorAll('.toolbar button')].map((button) => button.title),
          ...['.toolbar', 'nav h2', 'thead', 'footer'].flatMap((selector) =>
            [...document.querySelectorAll(selector)].map((element) => element.innerText),
          ),
        ].join('\n'),
      );
    // Names, and keys on the keyboard, are the same in every language.
    const KEEP = new Set(['Tributary', 'Windows']);

    for (const [code, dir] of [['ur', 'rtl'], ['ar', 'rtl'], ['hi', 'ltr'], ['es', 'ltr']]) {
      await chooseLanguage(code);
      assert.equal(await page.evaluate(() => document.documentElement.lang), code);
      assert.equal(await page.evaluate(() => document.documentElement.dir), dir);
      if (code !== 'es') {
        const english = ((await mainScreenWords()).match(/[A-Za-z]{4,}/g) ?? []).filter((word) => !KEEP.has(word));
        assert.deepEqual(english, [], `${code}: English left on the main screen`);
      }
      await shot(page, `60-${code}-main`);
      for (const action of ['add', 'scheduler', 'grabber', 'options']) {
        await page.locator(`[data-action="${action}"]`).click();
        await page.getByRole('dialog').waitFor();
        await shot(page, `61-${code}-${action}`);
        await page.keyboard.press('Escape');
        await page.getByRole('dialog').waitFor({ state: 'hidden' });
      }
    }

    // What the app's Rust side says, here an engine error, comes out in the language too.
    await chooseLanguage('ur');
    await page.locator('[data-action="add"]').click();
    await page.getByRole('dialog').locator('input').first().fill(`${BASE}/static/missing.torrent`);
    await page.getByRole('dialog').locator('button[type="submit"]').click();
    const refused = page.getByRole('alert');
    await refused.waitFor({ timeout: 30_000 });
    const said = await refused.innerText();
    assert.match(said, /سرور نے جواب دیا: \u2068?404 Not Found/, said);
    await shot(page, '62-ur-error');
    await page.keyboard.press('Escape');
    await page.getByRole('dialog').waitFor({ state: 'hidden' });

    // Back to Windows' own language, English on this computer.
    await chooseLanguage('');
    assert.equal(await page.evaluate(() => document.documentElement.lang), 'en');
    assert.equal(await page.evaluate(() => document.documentElement.dir), 'ltr');
    await page.getByRole('button', { name: 'Options' }).waitFor();
  });

  await step('no script error happened anywhere in the run', async () => {
    assert.deepEqual(pageErrors, []);
  });

  await step('a file sent while the app is still starting is not lost', async () => {
    const earlyData = join(dataDir, 'early-data');
    mkdirSync(earlyData);
    writeFileSync(join(earlyData, 'settings.json'), JSON.stringify({ downloadDir }));

    const early = spawn(APP, ['--add', `${BASE}/file/1M.early`], {
      stdio: 'ignore',
      env: {
        ...process.env,
        TRIBUTARY_DATA_DIR: earlyData,
        TRIBUTARY_PIPE: `${PIPE}-early`,
        WEBVIEW2_USER_DATA_FOLDER: join(earlyData, 'webview'),
        WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: `--remote-debugging-port=${DEBUG_PORT + 1}`,
      },
    });

    let earlyBrowser;
    try {
      for (let attempt = 0; attempt < 60 && !earlyBrowser; attempt += 1) {
        earlyBrowser = await chromium
          .connectOverCDP(`http://127.0.0.1:${DEBUG_PORT + 1}`)
          .catch(() => null);
        if (!earlyBrowser) await sleep(250);
      }
      assert.ok(earlyBrowser, 'the second app never answered');

      const earlyPage = earlyBrowser.contexts()[0].pages()[0];
      await earlyPage.getByRole('heading', { name: 'Download file' }).waitFor({ timeout: 10_000 });
      await earlyPage.getByRole('dialog').getByText('1.0 MB').waitFor();
    } finally {
      await earlyBrowser?.close().catch(() => {});
      early.kill();
    }
  });

  await step('the browser host starts a closed app, and the download reaches it', async () => {
    const coldData = join(dataDir, 'cold-data');
    const coldPort = DEBUG_PORT + 2;
    mkdirSync(coldData);
    writeFileSync(join(coldData, 'settings.json'), JSON.stringify({ downloadDir }));
    const coldEnv = {
      ...process.env,
      TRIBUTARY_DATA_DIR: coldData,
      TRIBUTARY_PIPE: `${PIPE}-cold`,
      WEBVIEW2_USER_DATA_FOLDER: join(coldData, 'webview'),
      WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: `--remote-debugging-port=${coldPort}`,
    };

    let coldBrowser;
    try {
      // The host finds the app beside itself, as it does in a real install.
      const reply = await askHost({ type: 'download', url: `${BASE}/file/1M.cold` }, coldEnv);
      assert.equal(reply.ok, true, JSON.stringify(reply));

      for (let attempt = 0; attempt < 60 && !coldBrowser; attempt += 1) {
        coldBrowser = await chromium.connectOverCDP(`http://127.0.0.1:${coldPort}`).catch(() => null);
        if (!coldBrowser) await sleep(250);
      }
      assert.ok(coldBrowser, 'the host never started the app');

      const coldPage = coldBrowser.contexts()[0].pages()[0];
      await coldPage.getByRole('heading', { name: 'Download file' }).waitFor({ timeout: 10_000 });
      await coldPage.getByRole('dialog').getByText('1.0 MB').waitFor();
    } finally {
      await coldBrowser?.close().catch(() => {});
      // The host started it, so this test has no handle to close it with.
      execFileSync(
        APP,
        ['--add', `${BASE}/file/1M.closing`, '--silent', '--quit-when-done'],
        { env: coldEnv, stdio: 'ignore', timeout: 15_000 },
      );
    }

    let closed = false;
    for (let attempt = 0; attempt < 40 && !closed; attempt += 1) {
      closed = await fetch(`http://127.0.0.1:${coldPort}/json`).then(() => false, () => true);
      if (!closed) await sleep(250);
    }
    assert.ok(closed, 'the app the host started never closed');
  });

  await step('a script can download a file with no window, and the app then closes', async () => {
    const folder = join(dataDir, 'script-files');
    const scriptData = join(dataDir, 'script-data');
    mkdirSync(folder);
    mkdirSync(scriptData);
    writeFileSync(join(scriptData, 'settings.json'), JSON.stringify({ downloadDir: folder }));

    const scripted = spawn(
      APP,
      ['--add', `${BASE}/file/2M.script`, '--silent', '--quit-when-done', '--minimized'],
      {
        stdio: 'ignore',
        env: {
          ...process.env,
          TRIBUTARY_DATA_DIR: scriptData,
          TRIBUTARY_PIPE: `${PIPE}-script`,
          WEBVIEW2_USER_DATA_FOLDER: join(scriptData, 'webview'),
          WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS: '',
        },
      },
    );

    const exitCode = await Promise.race([
      new Promise((done) => scripted.once('exit', done)),
      sleep(30_000).then(() => 'still running'),
    ]);
    if (exitCode === 'still running') scripted.kill();

    assert.equal(exitCode, 0);
    assert.equal(await sha256(join(folder, '2M.script')), expectedSha256('2M.script'));
  });
} finally {
  await browser?.close().catch(() => {});
  app?.kill();

  // The saved login goes to the real Credential Manager, so it's always removed.
  try {
    execFileSync('cmdkey', ['/delete:Tributary/site/127.0.0.*'], { stdio: 'ignore' });
  } catch {
    // Normally already gone.
  }

  server?.kill();
  await sleep(1000);
  rmSync(dataDir, { recursive: true, force: true, maxRetries: 5, retryDelay: 300 });
  rmSync(downloadDir, { recursive: true, force: true, maxRetries: 5, retryDelay: 300 });
  rmSync(videoDir, { recursive: true, force: true, maxRetries: 5, retryDelay: 300 });
  rmSync(grabDir, { recursive: true, force: true, maxRetries: 5, retryDelay: 300 });

  const passed = results.filter((result) => result.passed).length;
  console.log(`\n${passed} of ${results.length} steps passed`);
}
