//! Converting files with ffmpeg, by preset: MP4 that plays everywhere, MP3, a size for
//! phones, a smaller file that looks the same, the sound alone, or a GIF of a part.
//!
//! A conversion makes a new file beside the original, with the original's internet tag,
//! and never writes over anything. It can keep only part of the file, reports how far
//! it's got from ffmpeg's own progress, and can be stopped. A download that's converted
//! shows how far in the list, and can be replaced by what it became.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::io::{BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use engine::DownloadId;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State as Managed};

use crate::commands::AppState;
use crate::finishing::Section;

/// How long a GIF is when no part is chosen, in seconds. A whole film as a GIF would be
/// enormous.
const GIF_SECONDS: f64 = 10.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Preset {
    /// H.264 and AAC in MP4, which plays everywhere.
    Mp4,
    Mp3,
    /// No taller than 720 lines, at a modest bit rate.
    Phone,
    /// The same look in fewer bytes, taking longer to make.
    Smaller,
    /// The sound alone, as AAC in M4A.
    Sound,
    Gif,
}

impl Preset {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Mp4 | Self::Phone | Self::Smaller => "mp4",
            Self::Mp3 => "mp3",
            Self::Sound => "m4a",
            Self::Gif => "gif",
        }
    }

    /// Added to the name, so the new file says what it is beside the original.
    fn suffix(self) -> &'static str {
        match self {
            Self::Phone => " (phone)",
            Self::Smaller => " (smaller)",
            _ => "",
        }
    }

    fn needs_picture(self) -> bool {
        matches!(self, Self::Mp4 | Self::Phone | Self::Smaller | Self::Gif)
    }

    fn needs_sound(self) -> bool {
        matches!(self, Self::Mp3 | Self::Sound)
    }
}

/// What ffmpeg says about a file before converting it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Probe {
    pub seconds: Option<f64>,
    pub picture: bool,
    pub sound: bool,
}

/// Reads what `ffmpeg -i` writes about its input. A cover picture in a song isn't a
/// picture to convert.
pub fn parse_probe(text: &str) -> Probe {
    let mut probe = Probe::default();
    for line in text.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("Duration: ") {
            let clock = rest.split(',').next().unwrap_or_default().trim();
            probe.seconds = parse_clock(clock);
        }
        if line.starts_with("Stream #") {
            if line.contains(": Video:") && !line.contains("(attached pic)") {
                probe.picture = true;
            }
            if line.contains(": Audio:") {
                probe.sound = true;
            }
        }
    }
    probe
}

/// `01:02:03.45` in seconds.
fn parse_clock(clock: &str) -> Option<f64> {
    let mut seconds = 0.0;
    for part in clock.split(':') {
        seconds = seconds * 60.0 + part.trim().parse::<f64>().ok()?;
    }
    Some(seconds)
}

/// How far along, from one of ffmpeg's `-progress` lines: the time written so far, in
/// seconds. ffmpeg names microseconds `out_time_ms` as well as `out_time_us`.
pub fn progress_seconds(line: &str) -> Option<f64> {
    let (key, value) = line.trim().split_once('=')?;
    if key == "out_time_us" || key == "out_time_ms" {
        return value
            .trim()
            .parse::<f64>()
            .ok()
            .map(|micros| micros / 1_000_000.0);
    }
    None
}

/// Where the new file goes: beside the original, under a name nothing there has.
pub fn output_for(source: &Path, preset: Preset) -> PathBuf {
    let folder = source.parent().unwrap_or(Path::new(""));
    let stem = source
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut name = format!("{stem}{}.{}", preset.suffix(), preset.extension());
    let candidate = folder.join(&name);
    if candidate == source {
        name = format!("{stem} (converted).{}", preset.extension());
    }
    archive::free_name(&folder.join(name))
}

/// The part converted, as ffmpeg reads it. A GIF with no part chosen is its first seconds.
fn section_for(preset: Preset, section: Option<Section>) -> Option<Section> {
    section.or_else(|| {
        (preset == Preset::Gif).then_some(Section {
            from: 0.0,
            to: GIF_SECONDS,
            exact: true,
        })
    })
}

/// ffmpeg's arguments for a preset.
pub fn arguments(
    source: &Path,
    preset: Preset,
    section: Option<Section>,
    output: &Path,
) -> Vec<OsString> {
    let mut arguments: Vec<OsString> = [
        "-y",
        "-hide_banner",
        "-nostats",
        "-loglevel",
        "error",
        "-progress",
        "pipe:1",
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    if let Some(section) = section_for(preset, section) {
        arguments.extend([
            "-ss".into(),
            format!("{:.3}", section.from).into(),
            "-to".into(),
            format!("{:.3}", section.to).into(),
        ]);
    }
    arguments.push("-i".into());
    arguments.push(source.into());
    let specific: Vec<String> = match preset {
        Preset::Mp4 => [
            "-map",
            "0:v:0",
            "-map",
            "0:a:0?",
            "-c:v",
            "libx264",
            "-preset",
            "medium",
            "-crf",
            "20",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-b:a",
            "192k",
            "-movflags",
            "+faststart",
        ]
        .map(str::to_owned)
        .to_vec(),
        Preset::Phone => [
            "-map",
            "0:v:0",
            "-map",
            "0:a:0?",
            "-vf",
            "scale=-2:min(720\\,ih)",
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-crf",
            "26",
            "-maxrate",
            "2M",
            "-bufsize",
            "4M",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-b:a",
            "128k",
            "-ac",
            "2",
            "-movflags",
            "+faststart",
        ]
        .map(str::to_owned)
        .to_vec(),
        Preset::Smaller => [
            "-map",
            "0:v:0",
            "-map",
            "0:a:0?",
            "-c:v",
            "libx264",
            "-preset",
            "slow",
            "-crf",
            "26",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-b:a",
            "128k",
            "-movflags",
            "+faststart",
        ]
        .map(str::to_owned)
        .to_vec(),
        Preset::Mp3 => ["-map", "0:a:0", "-vn", "-c:a", "libmp3lame", "-q:a", "2"]
            .map(str::to_owned)
            .to_vec(),
        Preset::Sound => ["-map", "0:a:0", "-vn", "-c:a", "aac", "-b:a", "192k"]
            .map(str::to_owned)
            .to_vec(),
        Preset::Gif => [
            "-an",
            "-vf",
            "fps=12,scale=480:-2:flags=lanczos,split[a][b];[a]palettegen[p];[b][p]paletteuse",
            "-loop",
            "0",
        ]
        .map(str::to_owned)
        .to_vec(),
    };
    arguments.extend(specific.into_iter().map(OsString::from));
    arguments.push(output.into());
    arguments
}

/// Asks ffmpeg about a file. It answers on its error output and fails, because it's
/// given nothing to write; what it says is what counts.
pub fn probe(ffmpeg: &Path, source: &Path) -> Result<Probe, String> {
    let output = crate::finishing::ffmpeg_command(ffmpeg)
        .args(["-hide_banner".into(), "-i".into(), OsString::from(source)])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|error| text!("ffmpeg couldn't start: {error}"))?;
    Ok(parse_probe(&String::from_utf8_lossy(&output.stderr)))
}

/// Converts a file, calling `progress` with how far it's got, from 0 to 100. Returns the
/// new file. A stop or a failure leaves nothing behind.
pub fn convert(
    ffmpeg: &Path,
    source: &Path,
    preset: Preset,
    section: Option<Section>,
    stop: &AtomicBool,
    mut progress: impl FnMut(u8),
) -> Result<PathBuf, String> {
    if !source.is_file() {
        return Err(text!("the file isn't there any more"));
    }
    let probed = probe(ffmpeg, source)?;
    if preset.needs_picture() && !probed.picture {
        return Err(text!("this file has no picture to convert"));
    }
    if preset.needs_sound() && !probed.sound {
        return Err(text!("this file has no sound to convert"));
    }
    let section = section_for(preset, section);
    let length = match (section, probed.seconds) {
        (Some(section), Some(seconds)) => (section.to.min(seconds) - section.from).max(0.1),
        (Some(section), None) => (section.to - section.from).max(0.1),
        (None, Some(seconds)) => seconds.max(0.1),
        (None, None) => 0.0,
    };

    let output = output_for(source, preset);
    // ffmpeg picks the format from the name, so the extension stays last.
    let working = output.with_extension(format!("converting.{}", preset.extension()));
    let mut child = crate::finishing::ffmpeg_command(ffmpeg)
        .args(arguments(source, preset, section, &working))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| text!("ffmpeg couldn't start: {error}"))?;

    // What went wrong, if anything, is on its error output; read it beside the progress so
    // neither fills up and stalls ffmpeg.
    let mut errors = child.stderr.take();
    let complaint = std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(errors) = errors.as_mut() {
            let _ = errors.read_to_string(&mut text);
        }
        text
    });

    let mut stopped = false;
    if let Some(out) = child.stdout.take() {
        for line in BufReader::new(out).lines() {
            if stop.load(Ordering::Relaxed) {
                stopped = true;
                let _ = child.kill();
                break;
            }
            let Ok(line) = line else {
                break;
            };
            if let Some(done) = progress_seconds(&line)
                && length > 0.0
            {
                progress(((done / length) * 100.0).clamp(0.0, 99.0) as u8);
            }
        }
    }
    let status = child.wait().map_err(|error| error.to_string())?;
    let complaint = complaint.join().unwrap_or_default();

    if stopped || stop.load(Ordering::Relaxed) {
        let _ = fs::remove_file(&working);
        return Err(STOPPED.to_owned());
    }
    if !status.success() || !working.is_file() {
        let _ = fs::remove_file(&working);
        let reason = complaint
            .lines()
            .map(str::trim)
            .rfind(|line| !line.is_empty())
            .unwrap_or("")
            .to_owned();
        return Err(if reason.is_empty() {
            text!("ffmpeg couldn't convert it")
        } else {
            text!("ffmpeg couldn't convert it: {reason}")
        });
    }
    engine::copy_mark(source, &working);
    fs::rename(&working, &output).map_err(|error| text!("could not save the file: {error}"))?;
    progress(100);
    Ok(output)
}

const STOPPED: &str = en!("the conversion was stopped");

// ---------------------------------------------------------------------------------------
// In the app

struct Job {
    download: Option<i64>,
    stop: Arc<AtomicBool>,
    percent: u8,
}

/// The conversions going on.
#[derive(Default)]
pub struct Conversions {
    next: AtomicU64,
    jobs: Mutex<HashMap<u64, Job>>,
}

impl Conversions {
    fn new_job(&self) -> u64 {
        self.next.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn jobs(&self) -> MutexGuard<'_, HashMap<u64, Job>> {
        self.jobs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// How far a download's conversion has got, if it's being converted.
    pub fn percent_for(&self, download: i64) -> Option<u8> {
        self.jobs()
            .values()
            .find(|job| job.download == Some(download))
            .map(|job| job.percent)
    }

    pub fn stop_all(&self) {
        for job in self.jobs().values() {
            job.stop.store(true, Ordering::Relaxed);
        }
    }
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ProgressPayload {
    job: u64,
    download: Option<i64>,
    percent: u8,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct FinishedPayload {
    job: u64,
    download: Option<i64>,
    output: Option<PathBuf>,
    problem: Option<String>,
}

/// Converts here and now, showing progress for the download if there is one. When
/// `replace` is set and it worked, the original is deleted and the download becomes the
/// new file.
pub fn run(
    app: &AppHandle,
    download: Option<DownloadId>,
    source: &Path,
    preset: Preset,
    section: Option<Section>,
    replace: bool,
) -> Result<PathBuf, String> {
    let job = app.state::<AppState>().conversions.new_job();
    run_as(app, job, download, source, preset, section, replace)
}

/// `run`, under a job number already given out.
fn run_as(
    app: &AppHandle,
    job: u64,
    download: Option<DownloadId>,
    source: &Path,
    preset: Preset,
    section: Option<Section>,
    replace: bool,
) -> Result<PathBuf, String> {
    let state = app.state::<AppState>();
    let ffmpeg = crate::video::ffmpeg_for(&state).ok_or_else(|| {
        text!("converting needs ffmpeg: install it, or choose it in Options > Video")
    })?;
    let stop = Arc::new(AtomicBool::new(false));
    state.conversions.jobs().insert(
        job,
        Job {
            download: download.map(|id| id.0),
            stop: stop.clone(),
            percent: 0,
        },
    );
    let _ = app.emit("queues-changed", ());

    let mut last = u8::MAX;
    let result = convert(&ffmpeg, source, preset, section, &stop, |percent| {
        if percent == last {
            return;
        }
        last = percent;
        if let Some(job) = state.conversions.jobs().get_mut(&job) {
            job.percent = percent;
        }
        let _ = app.emit(
            "convert-progress",
            ProgressPayload {
                job,
                download: download.map(|id| id.0),
                percent,
            },
        );
    });

    let result = result.and_then(|output| {
        if let (true, Some(id)) = (replace, download) {
            crate::finishing::remove_patiently(source, 30, std::time::Duration::from_millis(100))
                .map_err(|error| {
                text!("it's converted, but the original couldn't be deleted: {error}")
            })?;
            let size = fs::metadata(&output).map(|meta| meta.len()).unwrap_or(0);
            state
                .engine
                .file_moved(id, &output, size)
                .map_err(|error| error.to_string())?;
        }
        Ok(output)
    });

    state.conversions.jobs().remove(&job);
    let _ = app.emit(
        "convert-finished",
        FinishedPayload {
            job,
            download: download.map(|id| id.0),
            output: result.as_ref().ok().cloned(),
            problem: result.as_ref().err().cloned(),
        },
    );
    let _ = app.emit("queues-changed", ());
    result
}

/// What to convert: a download in the list, or a file chosen on disk.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Source {
    pub download: Option<i64>,
    pub path: Option<PathBuf>,
}

/// Starts converting in the background. Progress and the end come as events, and the job's
/// number is returned to tell them apart.
#[tauri::command]
pub async fn convert_start(
    app: AppHandle,
    state: Managed<'_, AppState>,
    source: Source,
    preset: Preset,
    from: Option<f64>,
    to: Option<f64>,
    replace: bool,
) -> Result<u64, String> {
    let (download, path) = match (source.download, source.path) {
        (Some(id), _) => {
            let download = state
                .engine
                .get(DownloadId(id))
                .map_err(|error| error.to_string())?;
            let path = download
                .final_path
                .filter(|path| path.is_file())
                .ok_or(en!("the file isn't there any more"))?;
            (Some(DownloadId(id)), path)
        }
        (None, Some(path)) if path.is_file() => (None, path),
        _ => return Err(en!("the file isn't there any more").to_owned()),
    };
    if crate::video::ffmpeg_for(&state).is_none() {
        return Err(text!(
            "converting needs ffmpeg: install it, or choose it in Options > Video"
        ));
    }
    let section = match (from, to) {
        (Some(from), Some(to)) if to > from && from >= 0.0 => Some(Section {
            from,
            to,
            exact: true,
        }),
        (None, None) => None,
        _ => return Err(text!("the end has to come after the start")),
    };
    let job = state.conversions.new_job();
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _ = run_as(
            &app,
            job,
            download,
            &path,
            preset,
            section,
            replace && download.is_some(),
        );
    });
    Ok(job)
}

/// Stops a conversion. What it had made so far is deleted.
#[tauri::command]
pub async fn convert_stop(state: Managed<'_, AppState>, job: u64) -> Result<(), String> {
    if let Some(job) = state.conversions.jobs().get(&job) {
        job.stop.store(true, Ordering::Relaxed);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROBED: &str = "Input #0, mov,mp4,m4a,3gp,3g2,mj2, from 'clip.mp4':
  Metadata:
    major_brand     : isom
  Duration: 00:01:02.50, start: 0.000000, bitrate: 112 kb/s
  Stream #0:0[0x1](und): Video: h264 (High) (avc1 / 0x31637661), yuv420p(progressive), 320x240, 15 fps
  Stream #0:1[0x2](und): Audio: aac (LC) (mp4a / 0x6134706D), 44100 Hz, mono, fltp, 69 kb/s
At least one output file must be specified";

    #[test]
    fn what_ffmpeg_says_about_a_file_is_read() {
        let probe = parse_probe(PROBED);
        assert_eq!(probe.seconds, Some(62.5));
        assert!(probe.picture && probe.sound);

        let song = "  Duration: 00:03:00.00, start: 0.025057, bitrate: 320 kb/s
  Stream #0:0: Audio: mp3, 44100 Hz, stereo, fltp, 320 kb/s
  Stream #0:1: Video: mjpeg (Baseline), yuvj420p, 500x500, 90k tbr (attached pic)";
        let probe = parse_probe(song);
        assert!(probe.sound && !probe.picture);
        assert_eq!(parse_probe("  Duration: N/A, bitrate: N/A").seconds, None);
    }

    #[test]
    fn progress_lines_give_the_time_written() {
        assert_eq!(progress_seconds("out_time_us=2500000"), Some(2.5));
        assert_eq!(progress_seconds("out_time_ms=1000000"), Some(1.0));
        assert_eq!(progress_seconds("frame=30"), None);
        assert_eq!(progress_seconds("progress=end"), None);
    }

    #[test]
    fn the_new_file_goes_beside_the_original_and_never_over_it() {
        let folder = tempfile::tempdir().unwrap();
        let source = folder.path().join("Film.mp4");
        fs::write(&source, b"x").unwrap();
        assert_eq!(
            output_for(&source, Preset::Mp3),
            folder.path().join("Film.mp3")
        );
        assert_eq!(
            output_for(&source, Preset::Phone),
            folder.path().join("Film (phone).mp4")
        );
        assert_eq!(
            output_for(&source, Preset::Mp4),
            folder.path().join("Film (converted).mp4")
        );
        fs::write(folder.path().join("Film.mp3"), b"x").unwrap();
        assert_eq!(
            output_for(&source, Preset::Mp3),
            folder.path().join("Film (1).mp3")
        );
    }

    #[test]
    fn presets_ask_ffmpeg_for_what_they_say() {
        let text = |preset, section| {
            arguments(Path::new("in.mkv"), preset, section, Path::new("out"))
                .iter()
                .map(|argument| argument.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(" ")
        };
        assert!(text(Preset::Mp3, None).contains("-vn -c:a libmp3lame"));
        assert!(
            text(Preset::Mp4, None).contains("-c:v libx264")
                && text(Preset::Mp4, None).contains("+faststart")
        );
        assert!(text(Preset::Phone, None).contains("scale=-2:min(720\\,ih)"));
        assert!(text(Preset::Sound, None).contains("-vn -c:a aac"));
        // A GIF with no part chosen is its first seconds, and the cut comes before the input.
        let gif = text(Preset::Gif, None);
        assert!(gif.contains("-ss 0.000 -to 10.000 -i in.mkv"), "{gif}");
        assert!(gif.contains("palettegen"));
        let part = Section {
            from: 5.0,
            to: 7.5,
            exact: true,
        };
        assert!(text(Preset::Mp3, Some(part)).contains("-ss 5.000 -to 7.500 -i in.mkv"));
        assert!(
            text(Preset::Mp4, None)
                .starts_with("-y -hide_banner -nostats -loglevel error -progress pipe:1")
        );
    }

    /// The real ffmpeg, when it's there: a made-up video becomes an MP3, and a stop part
    /// way leaves nothing behind.
    #[test]
    fn a_real_video_converts_and_a_stop_leaves_nothing() {
        let Some(ffmpeg) = crate::video::find_ffmpeg("", std::env::var_os("PATH").as_deref())
        else {
            eprintln!("ffmpeg isn't on the PATH, so this is skipped");
            return;
        };
        let folder = tempfile::tempdir().unwrap();
        let source = folder.path().join("clip.mp4");
        let made = crate::finishing::ffmpeg_command(&ffmpeg)
            .args([
                "-y",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=4:size=160x120:rate=10",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:duration=4",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-c:a",
                "aac",
            ])
            .arg(&source)
            .status()
            .unwrap();
        assert!(made.success());

        let mut seen = Vec::new();
        let output = convert(
            &ffmpeg,
            &source,
            Preset::Mp3,
            None,
            &AtomicBool::new(false),
            |percent| seen.push(percent),
        )
        .unwrap();
        assert_eq!(output, folder.path().join("clip.mp3"));
        let probed = probe(&ffmpeg, &output).unwrap();
        assert!(probed.sound && !probed.picture);
        assert!((probed.seconds.unwrap() - 4.0).abs() < 0.3, "{probed:?}");
        assert_eq!(seen.last(), Some(&100));

        let gif = convert(
            &ffmpeg,
            &source,
            Preset::Gif,
            Some(Section {
                from: 1.0,
                to: 2.0,
                exact: true,
            }),
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap();
        assert!(probe(&ffmpeg, &gif).unwrap().picture);

        let stopped = convert(
            &ffmpeg,
            &source,
            Preset::Smaller,
            None,
            &AtomicBool::new(true),
            |_| {},
        );
        assert!(stopped.is_err());
        let left: Vec<_> = fs::read_dir(folder.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left.len(), 3, "{left:?}");

        let song = convert(
            &ffmpeg,
            &output,
            Preset::Phone,
            None,
            &AtomicBool::new(false),
            |_| {},
        );
        assert_eq!(song.unwrap_err(), "this file has no picture to convert");
    }
}
