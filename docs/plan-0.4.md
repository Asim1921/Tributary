# Tributary 0.4: from download manager to all-in-one downloader

## Context

Tributary 0.3.0 (commit `7fe0a56`) covers all of IDM, plus video through yt-dlp, torrents, the site grabber, mirrors and Metalinks, sending links from a phone, and five languages. Every row in `research/idm/feature-checklist.md` is done. People still open other tools for:
- **cloud share links and multi-part archives** (JDownloader)
- **converting and previewing media** (FDM, HandBrake)
- **image galleries** (gallery-dl)
- **automation and remote control** (aria2/Motrix front-ends)

They also need a version for **Linux and macOS**.

The user chose four themes for 0.4: Links & archives, Media toolbox, Automation & remote, and Linux + macOS. The work is split into several milestones, each shipped and tested on its own as before.

The plan for the previous version was lost because it was never saved, so saving comes first.

## Step 0: save to memory (first thing after approval)

- `memory/feedback-save-plans.md` (feedback): always save agreed plans to memory and to a file in the project. **Why:** the plan for 0.4 was lost between sessions. **How:** write both as soon as a plan is agreed.
- `memory/project-tributary-0-4-plan.md` (project): the milestone list below, with the date 2026-11-26.
- Add one line for each to `MEMORY.md`.
- Copy this plan to `tributary/docs/plan-0.4.md`, and add a `todo` row for each milestone to `research/idm/feature-checklist.md`.

## Ground rule for all new code

New features have to work on all three systems. Windows-only calls stay behind a new `src-tauri/src/platform/` module. Today `windows_sys` is spread across `system.rs`, `capture.rs`, `after_queue.rs`, `secrets.rs`, `scanner.rs`, `messages.rs`, `video.rs` and `crates/engine/src/disk.rs`. New milestones must not add `windows_sys` anywhere else.

## Milestones

### M19: Link Collector and cloud share links
- A **Link Collector** window. You paste or drop many links, or send them from clipboard watching or the "all links on page" menu. Links are grouped into packages by name and site, duplicates are removed, and each one is checked first (name, size, online or offline). Then you start or queue a whole package or pick what you want.
- **Resolvers** that turn public share links into the real file: Google Drive, including the large-file "can't scan for viruses" page; Dropbox (`dl=1`); OneDrive and SharePoint public links; MediaFire.
- **MEGA**: the file is decrypted with AES-CTR using the key in the link's `#fragment`. This is a stretch goal for this milestone, otherwise it moves to M22.
- Where it fits: a `crates/engine/src/resolve/` module (one file per host), called before a link enters the store. The collector UI goes under `ui/src/components`.
- **Never**: get around login, captcha or quota walls, or hosts' premium-only limits. Public links only, with the same position on terms as video.
- Tests: fake Drive, Dropbox, OneDrive and MediaFire responses in `crates/testserver/src/scenario.rs`. Real public sample files checked by hand-run scripts.

### M20: Archives
- After a download, unpack ZIP, 7z, multi-part RAR (`.partN.rar` / `.r00`) and split archives (`.001`). Unpacking waits for every part of a package.
- A **password list** kept with Tributary's other saved logins (Windows Credential Manager through `secrets.rs`, and a keyring on the other systems from M24). Passwords are tried in order, and the list remembers which one worked for each site.
- Options: unpack into a subfolder or beside the archive, delete the archives after unpacking succeeds, unpack archives found inside.
- Protected against archive tricks: paths that escape the folder (zip-slip), absolute paths, archives that expand to an enormous size, and Windows device names (reuse the existing folder-name sanitising from M11).
- Crates: `zip`, `sevenz-rust2` and `unrar`. The unrar licence allows unpacking only, so check its terms before adding it.
- Where it fits: a new `crates/archive` crate. The step after a download is added to `finishing.rs`, and Mark of the Web is copied onto the unpacked files using `disk.rs`.

### M21: Rules after a download
- **Rules** in Options: *when* (category, site, file type, size or queue matches) → *then* any of: unpack, rename by a pattern (`{name} {date} {site}`), move to a folder, convert (an M22 preset), check the checksum, run a program with the file's path.
- Rules apply in order, a log shows what each one did, and a failed step leaves the file where it is.
- **Already downloaded?** A history of addresses and finished checksums warns before the same file is downloaded twice.
- Where it fits: `src-tauri/src/rules_after.rs`, run once a download has settled (after its checksum, video finishing and unpacking). `finishing.rs` is video finishing and stays as it is. It reuses `rules.rs`'s site patterns for the *when* part.
- Done 2026-11-27. The *convert* step comes with M22's presets.

### M22: Media toolbox
- **Convert** finished or existing files with ffmpeg presets: MP4 (H.264/AAC), MP3, a phone-friendly size, a smaller file at the same look, sound alone, a GIF from a section. It uses the ffmpeg already found in `video.rs` and the section and cut code from M14. A progress bar is read from ffmpeg's `-progress` output.
- **Watch while it downloads**: a "Preview" action switches a video to downloading in order, first and last pieces first (in `crates/engine/src/scheduler.rs`), and opens it in the default player. Torrents use librqbit's streaming.
- **Image galleries with gallery-dl**, handled like yt-dlp. Installed from its own releases with the checksum checked (copy `ytdlp.rs::install_into`), never given cookies, and adding to the M11 "Page media" queue. It's needed for sites where scrolling the page only gives previews.

### M23: Remote control and an API
- Turn the M16 phone page (`phone.rs`, hyper server, pairing code) into a **full remote page**: the list with progress, add, stop, resume, delete, queues and speed limit. It stays limited to the home network, paired with a code, and rate-limited as today.
- An **aria2-compatible JSON-RPC** (`aria2.addUri`, `tellActive`, `pause`, `unpause`, `remove`, `getGlobalStat`, and `system.multicall`) with a secret token, off by default. Existing tools (AriaNg, browser add-ons made for aria2, scripts, Sonarr/Radarr-style setups) then work with Tributary unchanged.
- Where it fits: `phone.rs` is split into `remote/server.rs`, `remote/page.rs` and `remote/rpc.rs`, and the RPC calls the same commands as `commands.rs`.

### M24: Linux and macOS
Move each Windows-only part behind `platform/` and write the other two versions:

| Part | Windows today | Linux | macOS |
|---|---|---|---|
| Mark of the Web (`disk.rs`) | Zone.Identifier | `user.xdg.origin.url` xattr | `com.apple.quarantine` xattr |
| Saved logins (`secrets.rs`) | Credential Manager | Secret Service (`keyring` crate) | Keychain (`keyring`) |
| Notifications (`notices.rs`) | WinRT toast | `tauri-plugin-notification` | same |
| Sounds (`scanner.rs`) | PlaySoundW | `rodio` | `rodio` |
| Shutdown and wake (`after_queue.rs`) | Win32 | `systemctl poweroff`; wake marked as not available | `osascript`/`pmset` |
| Clipboard, registry, magnet (`system.rs`) | Win32 | tauri clipboard plugin, `xdg-mime` | tauri clipboard plugin, LaunchServices / Info.plist |
| Browser host (`capture.rs`, `crates/host`) | pipe ACL + registry | unix socket (0600) + manifest folders for each browser | same |
| UI language (`messages.rs`) | GetUserPreferredUILanguages | `LANG` | `NSLocale` via `sys-locale` |

- Packages: AppImage and .deb, and a .dmg. The updater gets a feed for each system.
- Building macOS packages needs a Mac. Signing and notarising need an Apple developer account, which is the user's, like the store accounts.
- Tests: CI builds on GitHub Actions for all three. The Rust and UI suites run on Linux and macOS runners. The browser host and e2e lanes run on a real Linux VM, and on a Mac when one is available.

### M25: Release 0.4.0
- Every new `done` row in the checklist has a named test, and the sabotage check is done (each new e2e test fails with its feature broken).
- Update the README, the website in all five languages, and TRANSLATIONS.md with the new text.
- `website/scripts/release.ps1 -Version 0.4.0` (the M13 one-command build), extended for the other systems in M24, then a LinkedIn post in `ad/` as before.

## Still left out
DRM or encrypted video, getting around logins, captchas or premium limits, live streams, Usenet and debrid services (could be considered after 0.4), and a kernel driver to capture from any application.

## Verification for each milestone
1. `cargo test --workspace` and the UI suite (`npm test`). New testserver scenarios for each resolver, archive type and RPC call.
2. App e2e (`e2e/`) steps for each feature, each one sabotage-checked.
3. Hand-run checks on real public sources (sample Drive, Dropbox and MediaFire files, real multi-part RAR and 7z files, AriaNg connected to the RPC, the remote page from a real phone), written up in the checklist with dates, as in earlier milestones.
4. Install the build and check it in the user's own browser before each milestone is called done.
