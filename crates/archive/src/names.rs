//! What an archive's file names say: its format, whether it's the first part of a split
//! set, and which files belong to the same set. Also the safe form of a path inside one.

use std::path::{Path, PathBuf};

use crate::Format;

/// Names Windows keeps for devices, which can't be file names whatever their extension.
const DEVICE_NAMES: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// The longest a single part of a path may be.
const MAX_PART: usize = 200;

pub(crate) fn extension(name: &str) -> Option<&str> {
    name.rsplit_once('.').map(|(_, extension)| extension)
}

fn digits(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

/// For a piece of a split file, such as `film.7z.001`, the name without its number.
pub(crate) fn split_piece_stem(name: &str) -> Option<&str> {
    let (stem, number) = name.rsplit_once('.')?;
    (number.len() == 3 && digits(number) && !stem.is_empty()).then_some(stem)
}

/// The format by name alone, for a file that isn't a `.001` piece.
pub(crate) fn format_by_name(lower: &str) -> Option<Format> {
    if lower.ends_with(".tar.gz") || lower.ends_with(".tgz") {
        return Some(Format::TarGz);
    }
    match extension(lower)? {
        "zip" => Some(Format::Zip),
        "7z" => Some(Format::SevenZip),
        "rar" => Some(Format::Rar),
        "tar" => Some(Format::Tar),
        extension
            if extension.len() == 3 && extension.starts_with('r') && digits(&extension[1..]) =>
        {
            Some(Format::Rar)
        }
        _ => None,
    }
}

/// Whether a file name is an archive's, or a part of one, that can be unpacked.
pub fn is_archive(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    split_piece_stem(&lower).is_some() || format_by_name(&lower).is_some()
}

/// Whether a file is where unpacking starts: a whole archive, or the first part of a
/// split one (`.part1.rar`, `.rar` with `.r00` after it, `.001`). Later parts aren't.
pub fn is_first_part(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if let Some(stem) = split_piece_stem(&lower) {
        return lower.ends_with(".001") && !stem.is_empty();
    }
    let Some(format) = format_by_name(&lower) else {
        return false;
    };
    if format != Format::Rar {
        return true;
    }
    let Some(stem) = lower.strip_suffix(".rar") else {
        // .r00, .r01… are always later volumes.
        return false;
    };
    match stem.rsplit_once('.') {
        Some((_, part)) => match part.strip_prefix("part") {
            Some(number) if digits(number) => number.trim_start_matches('0') == "1",
            _ => true,
        },
        None => true,
    }
}

/// The name of the archive a file is part of, when its name shows it's one part of
/// several: `film.part2.rar`, `film.r01`, `film.7z.003`, `film.zip.001`, `film.z01`, or
/// `film.rar` itself, whose other parts are `.r00` onwards.
pub fn set_name(name: &str) -> Option<String> {
    let lower = name.to_ascii_lowercase();
    let (stem, extension) = lower.rsplit_once('.')?;
    let keep = |length: usize| name[..length].to_owned();

    if extension == "rar" {
        if let Some((base, part)) = stem.rsplit_once('.')
            && let Some(number) = part.strip_prefix("part")
            && digits(number)
        {
            return Some(keep(base.len()));
        }
        return Some(keep(stem.len()));
    }
    if extension.len() == 3
        && (extension.starts_with('r') || extension.starts_with('z'))
        && digits(&extension[1..])
    {
        return Some(keep(stem.len()));
    }
    if digits(extension) && extension.len() == 3 {
        let base = stem
            .strip_suffix(".7z")
            .or_else(|| stem.strip_suffix(".zip"))
            .or_else(|| stem.strip_suffix(".rar"))
            .unwrap_or(stem);
        return Some(keep(base.len()));
    }
    None
}

/// Whether two file names are parts of the same split archive.
pub(crate) fn same_set(first: &str, other: &str) -> bool {
    let lower_first = first.to_ascii_lowercase();
    let lower_other = other.to_ascii_lowercase();
    // Pieces: film.7z.001 goes with film.7z.002, not with film.zip.002.
    if let (Some(a), Some(b)) = (
        split_piece_stem(&lower_first),
        split_piece_stem(&lower_other),
    ) {
        return a == b;
    }
    if split_piece_stem(&lower_first).is_some() || split_piece_stem(&lower_other).is_some() {
        return false;
    }
    let is_rar = |name: &str| format_by_name(name) == Some(Format::Rar);
    is_rar(&lower_first)
        && is_rar(&lower_other)
        && set_name(&lower_first).is_some()
        && set_name(&lower_first) == set_name(&lower_other)
}

/// The paths of every piece of a split file, `.001` onwards, as far as they go on
/// disk, then the next one, which is missing, if the last there is full-sized.
pub(crate) fn piece_paths(first: &Path) -> Vec<PathBuf> {
    let name = first
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    let Some(stem) = name.len().checked_sub(4).map(|end| &name[..end]) else {
        return vec![first.to_path_buf()];
    };
    let folder = first.parent().unwrap_or(Path::new(""));
    let mut paths = Vec::new();
    for number in 1..=999 {
        let path = folder.join(format!("{stem}.{number:03}"));
        if !path.exists() {
            // The pieces before the last one are all the same size. If the last one found
            // is that size too, there may well be more to come.
            let sizes: Vec<u64> = paths
                .iter()
                .filter_map(|path: &PathBuf| std::fs::metadata(path).ok().map(|meta| meta.len()))
                .collect();
            if let [.., before, last] = sizes.as_slice()
                && before == last
            {
                paths.push(path);
            }
            break;
        }
        paths.push(path);
    }
    paths
}

/// An entry's path made safe to use inside the folder it's unpacked into, or `None` if it
/// tries to leave it: `..`, an absolute path, a drive letter or a network path. Each part
/// becomes a valid Windows name.
pub fn safe_path(name: &str) -> Option<PathBuf> {
    let unified = name.replace('\\', "/");
    if unified.starts_with('/') || unified.starts_with("//") {
        return None;
    }
    let mut path = PathBuf::new();
    for (index, part) in unified.split('/').enumerate() {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." {
            return None;
        }
        // C:, or C:something, at the start is a drive.
        if index == 0 && part.len() >= 2 && part.as_bytes()[1] == b':' {
            return None;
        }
        path.push(safe_part(part)?);
    }
    (!path.as_os_str().is_empty()).then_some(path)
}

/// One part of a path as a valid Windows name.
fn safe_part(part: &str) -> Option<String> {
    let mut clean: String = part
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '|' | '?' | '*' => '_',
            c if c.is_control() => '_',
            c => c,
        })
        .collect();
    // Windows drops trailing dots and spaces, which could make two names the same.
    let trimmed = clean.trim_end_matches(['.', ' ']).len();
    clean.truncate(trimmed);
    if clean.is_empty() {
        return None;
    }
    let base = clean.split('.').next().unwrap_or_default().trim_end();
    if DEVICE_NAMES
        .iter()
        .any(|device| device.eq_ignore_ascii_case(base))
    {
        clean.insert(0, '_');
    }
    if clean.len() > MAX_PART {
        let mut end = MAX_PART;
        while !clean.is_char_boundary(end) {
            end -= 1;
        }
        clean.truncate(end);
    }
    Some(clean)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unsafe_paths_are_refused_and_odd_ones_made_valid() {
        let cases = [
            ("notes.txt", Some("notes.txt")),
            ("docs/a/b.txt", Some("docs/a/b.txt")),
            ("docs\\win\\c.txt", Some("docs/win/c.txt")),
            ("./x/./y.txt", Some("x/y.txt")),
            ("../evil.txt", None),
            ("docs/../../evil.txt", None),
            ("/etc/passwd", None),
            ("\\\\server\\share\\x", None),
            ("C:\\Windows\\evil.dll", None),
            ("C:evil.dll", None),
            ("CON", Some("_CON")),
            ("docs/aux.txt", Some("docs/_aux.txt")),
            ("what?.txt", Some("what_.txt")),
            ("trailing. ", Some("trailing")),
            ("", None),
            ("...", None),
        ];
        for (name, expected) in cases {
            let made = safe_path(name).map(|path| path.to_string_lossy().replace('\\', "/"));
            assert_eq!(made.as_deref(), expected, "{name}");
        }
    }

    #[test]
    fn first_parts_start_unpacking_and_later_ones_dont() {
        let first = [
            "a.zip",
            "a.7z",
            "a.rar",
            "a.part1.rar",
            "a.part01.rar",
            "a.7z.001",
            "a.001",
            "a.tar.gz",
            "A.TGZ",
            "a.tar",
        ];
        let later = [
            "a.part2.rar",
            "a.part10.rar",
            "a.r00",
            "a.r01",
            "a.7z.002",
            "a.zip.003",
            "a.z01",
            "a.txt",
            "a.exe",
        ];
        for name in first {
            assert!(is_first_part(name), "{name}");
        }
        for name in later {
            assert!(!is_first_part(name), "{name}");
        }
        assert!(is_archive("a.r05") && is_archive("a.7z.002") && !is_archive("a.mkv"));
    }

    #[test]
    fn split_archives_are_named_by_their_set() {
        let cases = [
            ("Film.part01.rar", Some("Film")),
            ("Film.part2.rar", Some("Film")),
            ("Film.rar", Some("Film")),
            ("Film.r00", Some("Film")),
            ("Film.z01", Some("Film")),
            ("Film.7z.001", Some("Film")),
            ("Film.zip.002", Some("Film")),
            ("Film.001", Some("Film")),
            ("Film.zip", None),
            ("Film.mkv", None),
            ("photo.raw", None),
        ];
        for (name, set) in cases {
            assert_eq!(set_name(name).as_deref(), set, "{name}");
        }
    }

    #[test]
    fn parts_of_one_set_are_told_from_others() {
        assert!(same_set("Film.part1.rar", "Film.part2.rar"));
        assert!(same_set("Film.rar", "Film.r00"));
        assert!(same_set("film.7z.001", "film.7z.002"));
        assert!(!same_set("film.7z.001", "film.zip.002"));
        assert!(!same_set("Film.part1.rar", "Other.part2.rar"));
        assert!(!same_set("Film.zip", "Film.z01"));
    }
}
