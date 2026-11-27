//! RAR archives are unpacked in a helper process: Tributary itself, started with
//! `--unpack-rar`. The UnRAR library, through the `unrar` crate, crashes now and then on
//! split archives (an access violation after a hundred or so in one process, found by
//! stress-testing it on its own), and a crash in the app's own process would take the app
//! with it. In a helper, only the helper goes: the app tries once more in a fresh one, and
//! otherwise says the archive couldn't be unpacked. Reading archives from the internet
//! apart from the app is safer anyway.
//!
//! The job goes in on the helper's standard input (so passwords never show in the list of
//! running programs), and the answer comes back on its standard output, both as JSON.
//! ZIP, 7z and tar are read in Rust and stay in the app's process.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};

/// What starts Tributary as the helper.
pub const ARGUMENT: &str = "--unpack-rar";

/// How many helpers are tried before giving up on an archive.
const ATTEMPTS: u32 = 2;

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Job {
    first: PathBuf,
    dest: PathBuf,
    passwords: Vec<String>,
    max_bytes: u64,
    max_entries: u64,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "outcome")]
enum Answer {
    Done {
        top_level: Vec<PathBuf>,
        files: Vec<PathBuf>,
        bytes: u64,
        password: Option<String>,
        left_out: Vec<String>,
    },
    Failed {
        kind: String,
        detail: String,
    },
}

fn to_answer(result: Result<archive::Unpacked, archive::Error>) -> Answer {
    use archive::Error as E;
    match result {
        Ok(done) => Answer::Done {
            top_level: done.top_level,
            files: done.files,
            bytes: done.bytes,
            password: done.password,
            left_out: done.left_out,
        },
        Err(error) => {
            let (kind, detail) = match error {
                E::NeedsPassword => ("needsPassword", String::new()),
                E::WrongPassword => ("wrongPassword", String::new()),
                E::MissingPart(name) => ("missingPart", name),
                E::Damaged(why) => ("damaged", why),
                E::TooLarge(limit) => ("tooLarge", limit.to_string()),
                E::TooManyEntries(limit) => ("tooManyEntries", limit.to_string()),
                E::Unsupported(what) => ("unsupported", what),
                E::Stopped => ("stopped", String::new()),
                E::Io(error) => ("io", error.to_string()),
            };
            Answer::Failed {
                kind: kind.to_owned(),
                detail,
            }
        }
    }
}

fn from_answer(answer: Answer) -> Result<archive::Unpacked, archive::Error> {
    use archive::Error as E;
    match answer {
        Answer::Done {
            top_level,
            files,
            bytes,
            password,
            left_out,
        } => Ok(archive::Unpacked {
            top_level,
            files,
            bytes,
            password,
            left_out,
        }),
        Answer::Failed { kind, detail } => Err(match kind.as_str() {
            "needsPassword" => E::NeedsPassword,
            "wrongPassword" => E::WrongPassword,
            "missingPart" => E::MissingPart(detail),
            "tooLarge" => E::TooLarge(detail.parse().unwrap_or_default()),
            "tooManyEntries" => E::TooManyEntries(detail.parse().unwrap_or_default()),
            "unsupported" => E::Unsupported(detail),
            "stopped" => E::Stopped,
            "io" => E::Io(std::io::Error::other(detail)),
            _ => E::Damaged(detail),
        }),
    }
}

/// In the helper: reads the job, unpacks, and writes the answer. Returns the exit code.
pub fn serve() -> i32 {
    let mut input = String::new();
    if std::io::stdin().read_to_string(&mut input).is_err() {
        return 2;
    }
    let Ok(job) = serde_json::from_str::<Job>(&input) else {
        return 2;
    };
    let options = archive::Options {
        passwords: job.passwords,
        max_bytes: job.max_bytes,
        max_entries: job.max_entries,
    };
    let result = archive::unpack(&job.first, &job.dest, &options, &AtomicBool::new(false));
    let answer = serde_json::to_string(&to_answer(result)).unwrap_or_default();
    let mut output = std::io::stdout();
    if output
        .write_all(answer.as_bytes())
        .and_then(|()| output.flush())
        .is_err()
    {
        return 3;
    }
    0
}

/// Removes what a helper that crashed left half-made: its hidden unpacking folder, named
/// with its process number.
fn tidy_after(dest: &Path, process: u32) {
    let start = format!(".tributary-unpacking-{process}-");
    let Ok(entries) = std::fs::read_dir(dest) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with(&start) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Unpacks an archive: a RAR one in a helper process, anything else here.
pub fn unpack(
    first: &Path,
    dest: &Path,
    options: &archive::Options,
    stop: &AtomicBool,
) -> Result<archive::Unpacked, archive::Error> {
    if archive::format_of(first) != Some(archive::Format::Rar) {
        return archive::unpack(first, dest, options, stop);
    }
    std::fs::create_dir_all(dest)?;
    let program = std::env::current_exe()?;
    let job = serde_json::to_string(&Job {
        first: first.to_path_buf(),
        dest: dest.to_path_buf(),
        passwords: options.passwords.clone(),
        max_bytes: options.max_bytes,
        max_entries: options.max_entries,
    })
    .map_err(std::io::Error::other)?;

    for _ in 0..ATTEMPTS {
        let mut child = crate::finishing::quiet_command(&program)
            .arg(ARGUMENT)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()?;
        let process = child.id();
        if let Some(mut input) = child.stdin.take() {
            let _ = input.write_all(job.as_bytes());
        }
        // The answer is read beside the waiting, so a large one can't stall the helper.
        let mut output = child.stdout.take();
        let reader = std::thread::spawn(move || {
            let mut text = String::new();
            if let Some(output) = output.as_mut() {
                let _ = output.read_to_string(&mut text);
            }
            text
        });
        let status = loop {
            if stop.load(Ordering::Relaxed) {
                let _ = child.kill();
                let _ = child.wait();
                tidy_after(dest, process);
                return Err(archive::Error::Stopped);
            }
            match child.try_wait()? {
                Some(status) => break status,
                None => std::thread::sleep(Duration::from_millis(50)),
            }
        };
        let text = reader.join().unwrap_or_default();
        if status.success()
            && let Ok(answer) = serde_json::from_str::<Answer>(&text)
        {
            return from_answer(answer);
        }
        // It crashed: what it left goes, and a fresh helper tries.
        tidy_after(dest, process);
    }
    Err(archive::Error::Damaged(
        "the RAR reader stopped unexpectedly".to_owned(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_go_both_ways_unchanged() {
        let done = archive::Unpacked {
            top_level: vec![PathBuf::from("D:/x/a")],
            files: vec![PathBuf::from("D:/x/a/b.txt")],
            bytes: 12,
            password: Some("p".to_owned()),
            left_out: vec!["../evil".to_owned()],
        };
        let text = serde_json::to_string(&to_answer(Ok(done.clone()))).unwrap();
        let back = from_answer(serde_json::from_str(&text).unwrap()).unwrap();
        assert_eq!(back, done);

        for error in [
            archive::Error::NeedsPassword,
            archive::Error::WrongPassword,
            archive::Error::MissingPart("a.part3.rar".to_owned()),
            archive::Error::TooLarge(5),
        ] {
            let before = error.to_string();
            let text = serde_json::to_string(&to_answer(Err(error))).unwrap();
            let after = from_answer(serde_json::from_str(&text).unwrap())
                .unwrap_err()
                .to_string();
            assert_eq!(after, before);
        }
    }

    #[test]
    fn a_crashed_helpers_leftovers_are_removed_and_nothing_else() {
        let dest = tempfile::tempdir().unwrap();
        std::fs::create_dir(dest.path().join(".tributary-unpacking-4242-0")).unwrap();
        std::fs::create_dir(dest.path().join(".tributary-unpacking-99-0")).unwrap();
        std::fs::write(dest.path().join("kept.txt"), "x").unwrap();
        tidy_after(dest.path(), 4242);
        let mut left: Vec<String> = std::fs::read_dir(dest.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        assert_eq!(left, [".tributary-unpacking-99-0", "kept.txt"]);
    }
}
