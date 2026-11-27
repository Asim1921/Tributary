//! Unpacks downloaded archives: ZIP, 7z, RAR (split into `.partN.rar` or `.r00` volumes
//! too), files split into `.001`, `.002`… pieces, and tar, plain or gzipped.
//!
//! Archives come from the internet, so nothing in one is trusted:
//!
//! - An entry's path can't leave the folder it's unpacked into: `..`, absolute paths,
//!   drive letters and network paths are refused, and each part of a path is made a
//!   valid Windows name (device names such as `CON` included).
//! - Links of any kind are never made, so nothing can point outside the folder.
//! - What's unpacked has a size limit, so a small archive that expands to terabytes (a
//!   "zip bomb") stops early, as does one with millions of entries.
//! - Everything is unpacked into a hidden folder first and moved into place only once the
//!   whole archive has come out right. A wrong password, a damaged archive or a stop
//!   leaves nothing behind.
//!
//! Portable: nothing here is Windows-only.

use std::fs::{self, File};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

mod names;

pub use names::{is_archive, is_first_part, safe_path, same_set, set_name};

/// What an archive file is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Zip,
    SevenZip,
    Rar,
    Tar,
    TarGz,
}

/// Why an archive couldn't be unpacked. The app says these in the user's words.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("the archive needs a password")]
    NeedsPassword,
    #[error("none of the passwords fits")]
    WrongPassword,
    #[error("a part of the archive is missing: {0}")]
    MissingPart(String),
    #[error("the archive is damaged: {0}")]
    Damaged(String),
    #[error("the archive would unpack to more than {0} bytes")]
    TooLarge(u64),
    #[error("the archive holds more than {0} entries")]
    TooManyEntries(u64),
    #[error("this kind of archive can't be unpacked: {0}")]
    Unsupported(String),
    #[error("stopped")]
    Stopped,
    #[error(transparent)]
    Io(#[from] io::Error),
}

/// How to unpack.
#[derive(Debug, Clone)]
pub struct Options {
    /// Tried in turn when the archive is encrypted.
    pub passwords: Vec<String>,
    /// The most that may come out, in bytes.
    pub max_bytes: u64,
    /// The most entries an archive may hold.
    pub max_entries: u64,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            passwords: Vec::new(),
            max_bytes: 1 << 40,
            max_entries: 1_000_000,
        }
    }
}

impl Options {
    /// The limit for an archive of this size: at most 1000 times larger, which no honest
    /// archive comes near and every zip bomb goes far past, and at least 1 GiB.
    pub fn limit_for(archive_bytes: u64) -> u64 {
        archive_bytes.saturating_mul(1000).clamp(1 << 30, 1 << 40)
    }
}

/// What came out of an archive.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Unpacked {
    /// What was put in the destination folder: files and folders at its top level.
    pub top_level: Vec<PathBuf>,
    /// Every file unpacked, with its final path.
    pub files: Vec<PathBuf>,
    pub bytes: u64,
    /// The password that opened it, if one was needed.
    pub password: Option<String>,
    /// Entries left out because their path or kind wasn't safe, by their name in the
    /// archive.
    pub left_out: Vec<String>,
}

/// The format of an archive, by its name, or by its first bytes for a `.001` piece.
pub fn format_of(path: &Path) -> Option<Format> {
    let name = path.file_name()?.to_string_lossy().to_ascii_lowercase();
    if let Some(stem) = names::split_piece_stem(&name) {
        return match names::extension(stem) {
            Some("zip") => Some(Format::Zip),
            Some("7z") => Some(Format::SevenZip),
            Some("rar") => Some(Format::Rar),
            _ => sniff(path),
        };
    }
    names::format_by_name(&name)
}

/// Reads an archive's signature.
fn sniff(path: &Path) -> Option<Format> {
    let mut start = [0u8; 8];
    let read = File::open(path)
        .and_then(|mut file| file.read(&mut start))
        .ok()?;
    let start = &start[..read];
    if start.starts_with(b"PK\x03\x04") {
        Some(Format::Zip)
    } else if start.starts_with(&[0x37, 0x7A, 0xBC, 0xAF, 0x27, 0x1C]) {
        Some(Format::SevenZip)
    } else if start.starts_with(b"Rar!\x1A\x07") {
        Some(Format::Rar)
    } else {
        None
    }
}

/// Every file of the archive whose first part is `first`, as they are on disk: one file,
/// or each volume or piece that's there. For deleting them once unpacked.
pub fn parts_of(first: &Path) -> Vec<PathBuf> {
    let Some(folder) = first.parent() else {
        return vec![first.to_path_buf()];
    };
    let Some(name) = first
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
    else {
        return vec![first.to_path_buf()];
    };
    let mut parts = vec![first.to_path_buf()];
    let Ok(entries) = fs::read_dir(folder) else {
        return parts;
    };
    for entry in entries.flatten() {
        let other = entry.file_name().to_string_lossy().into_owned();
        if other != name && names::same_set(&name, &other) {
            parts.push(entry.path());
        }
    }
    parts.sort();
    parts
}

/// Unpacks an archive into `dest`, which is made if need be. `first` is the archive, or
/// the first part of a split one. Checks `stop` as it goes.
pub fn unpack(
    first: &Path,
    dest: &Path,
    options: &Options,
    stop: &AtomicBool,
) -> Result<Unpacked, Error> {
    let format =
        format_of(first).ok_or_else(|| Error::Unsupported(first.to_string_lossy().into_owned()))?;
    fs::create_dir_all(dest)?;

    // Without a password first. Only an encrypted archive is tried with each one.
    let mut tries: Vec<Option<&str>> = vec![None];
    tries.extend(
        options
            .passwords
            .iter()
            .map(|password| Some(password.as_str())),
    );
    let mut needed_password = false;

    for password in tries {
        if password.is_some() && !needed_password {
            break;
        }
        let staging = Staging::new(dest)?;
        let mut out = Writer::new(&staging.path, options, stop);
        let result = match format {
            Format::Zip => unpack_zip(first, password, &mut out),
            Format::SevenZip => unpack_7z(first, password, &mut out),
            Format::Rar => unpack_rar(first, password, &mut out),
            Format::Tar => unpack_tar(Box::new(open_whole(first)?), &mut out),
            Format::TarGz => unpack_tar(
                Box::new(flate2::read::GzDecoder::new(open_whole(first)?)),
                &mut out,
            ),
        };
        match result {
            Ok(()) => {
                let left_out = std::mem::take(&mut out.left_out);
                let bytes = out.bytes;
                let mut unpacked = staging.move_into(dest)?;
                unpacked.bytes = bytes;
                unpacked.left_out = left_out;
                unpacked.password = password.map(str::to_owned);
                return Ok(unpacked);
            }
            // Encrypted: try the next password.
            Err(Error::NeedsPassword | Error::WrongPassword) => needed_password = true,
            Err(other) => return Err(other),
        }
    }
    if options.passwords.is_empty() {
        Err(Error::NeedsPassword)
    } else {
        Err(Error::WrongPassword)
    }
}

/// Opens an archive that may be split into `.001` pieces as one stream.
fn open_whole(first: &Path) -> Result<Pieces, Error> {
    Pieces::open(first)
}

// ---------------------------------------------------------------------------------------
// Writing what comes out

/// A hidden folder beside the destination, removed if it's dropped before being moved.
struct Staging {
    path: PathBuf,
    moved: bool,
}

impl Staging {
    fn new(dest: &Path) -> io::Result<Self> {
        for attempt in 0..1000u32 {
            let path = dest.join(format!(
                ".tributary-unpacking-{}-{attempt}",
                std::process::id()
            ));
            match fs::create_dir(&path) {
                Ok(()) => {
                    return Ok(Self { path, moved: false });
                }
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::other("no room for an unpacking folder"))
    }

    /// Moves what was unpacked into `dest`. Anything with a name already taken there gets
    /// the next free one, such as `notes (1).txt`.
    fn move_into(mut self, dest: &Path) -> io::Result<Unpacked> {
        let mut unpacked = Unpacked::default();
        let mut entries: Vec<PathBuf> = fs::read_dir(&self.path)?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<io::Result<_>>()?;
        entries.sort();
        for from in entries {
            let name = from
                .file_name()
                .map(|name| name.to_os_string())
                .unwrap_or_default();
            let to = free_name(&dest.join(&name));
            fs::rename(&from, &to)?;
            if to.is_dir() {
                collect_files(&to, &mut unpacked.files)?;
            } else {
                unpacked.files.push(to.clone());
            }
            unpacked.top_level.push(to);
        }
        unpacked.files.sort();
        self.moved = true;
        let _ = fs::remove_dir(&self.path);
        Ok(unpacked)
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        if !self.moved {
            let _ = fs::remove_dir_all(&self.path);
        }
    }
}

fn collect_files(folder: &Path, files: &mut Vec<PathBuf>) -> io::Result<()> {
    for entry in fs::read_dir(folder)? {
        let path = entry?.path();
        if path.is_dir() {
            collect_files(&path, files)?;
        } else {
            files.push(path);
        }
    }
    Ok(())
}

/// The path, or the first `name (N).ext` beside it that's free.
pub fn free_name(path: &Path) -> PathBuf {
    if !path.exists() {
        return path.to_path_buf();
    }
    let parent = path.parent().unwrap_or(Path::new(""));
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let (stem, extension) = match name.rsplit_once('.') {
        Some((stem, extension)) if !stem.is_empty() && !path.is_dir() => {
            (stem.to_owned(), format!(".{extension}"))
        }
        _ => (name.clone(), String::new()),
    };
    (1..)
        .map(|n| parent.join(format!("{stem} ({n}){extension}")))
        .find(|candidate| !candidate.exists())
        .unwrap_or_else(|| path.to_path_buf())
}

/// Writes entries into the staging folder, keeping to the limits.
struct Writer<'a> {
    root: &'a Path,
    options: &'a Options,
    stop: &'a AtomicBool,
    bytes: u64,
    entries: u64,
    left_out: Vec<String>,
}

impl<'a> Writer<'a> {
    fn new(root: &'a Path, options: &'a Options, stop: &'a AtomicBool) -> Self {
        Self {
            root,
            options,
            stop,
            bytes: 0,
            entries: 0,
            left_out: Vec::new(),
        }
    }

    fn check_stop(&self) -> Result<(), Error> {
        if self.stop.load(Ordering::Relaxed) {
            Err(Error::Stopped)
        } else {
            Ok(())
        }
    }

    /// Where an entry goes, or `None` if it's left out, as a path leaving the folder is.
    fn place(&mut self, name: &str) -> Result<Option<PathBuf>, Error> {
        self.check_stop()?;
        self.entries += 1;
        if self.entries > self.options.max_entries {
            return Err(Error::TooManyEntries(self.options.max_entries));
        }
        match safe_path(name) {
            Some(relative) => Ok(Some(self.root.join(relative))),
            None => {
                self.left_out.push(name.to_owned());
                Ok(None)
            }
        }
    }

    fn leave_out(&mut self, name: &str) {
        self.left_out.push(name.to_owned());
    }

    fn folder(&mut self, name: &str) -> Result<(), Error> {
        if let Some(path) = self.place(name)? {
            fs::create_dir_all(path)?;
        }
        Ok(())
    }

    /// Makes room for a file whose size the archive gives, before writing it.
    fn expect(&self, size: u64) -> Result<(), Error> {
        if self.bytes.saturating_add(size) > self.options.max_bytes {
            Err(Error::TooLarge(self.options.max_bytes))
        } else {
            Ok(())
        }
    }

    fn file(&mut self, name: &str, data: &mut dyn Read) -> Result<(), Error> {
        let Some(path) = self.place(name)? else {
            // Read past it, so a format that streams can carry on.
            io::copy(data, &mut io::sink())?;
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let path = free_name(&path);
        let mut file = File::create(&path)?;
        let mut buffer = vec![0u8; 256 << 10];
        loop {
            self.check_stop()?;
            let read = match data.read(&mut buffer) {
                Ok(0) => break,
                Ok(read) => read,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(read_error(error)),
            };
            self.bytes += read as u64;
            if self.bytes > self.options.max_bytes {
                return Err(Error::TooLarge(self.options.max_bytes));
            }
            file.write_all(&buffer[..read])?;
        }
        file.flush()?;
        Ok(())
    }
}

/// A read that fails part way through an entry means bad data, or with an encrypted
/// entry usually a wrong password; the caller decides which.
fn read_error(error: io::Error) -> Error {
    match error.kind() {
        io::ErrorKind::InvalidData | io::ErrorKind::UnexpectedEof | io::ErrorKind::Other => {
            Error::Damaged(error.to_string())
        }
        _ => Error::Io(error),
    }
}

/// Unix file types in the top bits of a mode, and Windows' reparse point attribute, which
/// mark links.
const UNIX_TYPE_MASK: u32 = 0o170_000;
const UNIX_SYMLINK: u32 = 0o120_000;
const WINDOWS_REPARSE_POINT: u32 = 0x400;

// ---------------------------------------------------------------------------------------
// ZIP

fn unpack_zip(first: &Path, password: Option<&str>, out: &mut Writer) -> Result<(), Error> {
    let reader = BufReader::new(open_whole(first)?);
    let mut archive = zip::ZipArchive::new(reader).map_err(zip_error)?;
    if archive.len() as u64 > out.options.max_entries {
        return Err(Error::TooManyEntries(out.options.max_entries));
    }
    let declared: u64 = (0..archive.len())
        .filter_map(|index| archive.by_index_raw(index).ok().map(|entry| entry.size()))
        .fold(0u64, u64::saturating_add);
    out.expect(declared)?;

    for index in 0..archive.len() {
        let encrypted = archive
            .by_index_raw(index)
            .map(|entry| entry.encrypted())
            .map_err(zip_error)?;
        if encrypted && password.is_none() {
            return Err(Error::NeedsPassword);
        }
        let mut entry = match (encrypted, password) {
            (true, Some(password)) => archive
                .by_index_decrypt(index, password.as_bytes())
                .map_err(zip_error)?,
            _ => archive.by_index(index).map_err(zip_error)?,
        };
        let name = entry.name().map_err(zip_error)?.into_owned();
        let is_link = entry.is_symlink()
            || entry
                .unix_mode()
                .is_some_and(|mode| mode & UNIX_TYPE_MASK == UNIX_SYMLINK);
        if is_link {
            out.leave_out(&name);
            continue;
        }
        if entry.is_dir() {
            out.folder(&name)?;
            continue;
        }
        out.expect(entry.size())?;
        match out.file(&name, &mut entry) {
            // A wrong ZipCrypto password gets past its one-byte check now and then, and
            // shows itself as data that doesn't match its CRC.
            Err(Error::Damaged(_)) if encrypted => return Err(Error::WrongPassword),
            other => other?,
        }
    }
    Ok(())
}

fn zip_error(error: zip::result::ZipError) -> Error {
    use zip::result::ZipError;
    match error {
        ZipError::InvalidPassword => Error::WrongPassword,
        ZipError::UnsupportedArchive(text) if text == ZipError::PASSWORD_REQUIRED => {
            Error::NeedsPassword
        }
        ZipError::UnsupportedArchive(text) => Error::Unsupported(text.to_string()),
        ZipError::Io(error) => read_error(error),
        other => Error::Damaged(other.to_string()),
    }
}

// ---------------------------------------------------------------------------------------
// 7z

fn unpack_7z(first: &Path, password: Option<&str>, out: &mut Writer) -> Result<(), Error> {
    use sevenz_rust2::{ArchiveReader, Password};

    let source = open_whole(first)?;
    let secret = password.map_or_else(Password::empty, Password::new);
    let mut reader =
        ArchiveReader::new(source, secret).map_err(|error| sevenz_error(error, password))?;

    let entries = &reader.archive().files;
    if entries.len() as u64 > out.options.max_entries {
        return Err(Error::TooManyEntries(out.options.max_entries));
    }
    out.expect(
        entries
            .iter()
            .map(|entry| entry.size)
            .fold(0, u64::saturating_add),
    )?;

    let mut failure: Option<Error> = None;
    let result = reader.for_each_entries(|entry, data| {
        let attributes = entry.windows_attributes;
        let is_link = entry.has_windows_attributes
            && (attributes & WINDOWS_REPARSE_POINT != 0
                || (attributes & 0x8000 != 0
                    && (attributes >> 16) & UNIX_TYPE_MASK == UNIX_SYMLINK));
        let step = if entry.is_anti_item {
            Ok(())
        } else if is_link {
            out.leave_out(&entry.name);
            io::copy(data, &mut io::sink())
                .map(|_| ())
                .map_err(read_error)
        } else if entry.is_directory {
            out.folder(&entry.name)
        } else {
            out.file(&entry.name, data)
        };
        match step {
            Ok(()) => Ok(true),
            Err(error) => {
                failure = Some(error);
                Err(sevenz_rust2::Error::Other("stopped unpacking".into()))
            }
        }
    });
    if let Some(error) = failure {
        return Err(match error {
            Error::Damaged(_) if password.is_some() => Error::WrongPassword,
            other => other,
        });
    }
    result.map_err(|error| sevenz_error(error, password))
}

fn sevenz_error(error: sevenz_rust2::Error, password: Option<&str>) -> Error {
    use sevenz_rust2::Error as E;
    match error {
        E::PasswordRequired => Error::NeedsPassword,
        E::MaybeBadPassword(_) => Error::WrongPassword,
        // With a password given, damage is far more likely the wrong password.
        E::ChecksumVerificationFailed | E::NextHeaderCrcMismatch if password.is_some() => {
            Error::WrongPassword
        }
        E::UnsupportedCompressionMethod(method) => Error::Unsupported(method),
        E::Io(error, _) | E::FileOpen(error, _) => read_error(error),
        other if password.is_some() => {
            // A wrong password for an encrypted header gives an unreadable header.
            let _ = other;
            Error::WrongPassword
        }
        other => Error::Damaged(other.to_string()),
    }
}

// ---------------------------------------------------------------------------------------
// RAR

/// UnRAR keeps some of its state in globals, so two archives read at once in one process
/// can trip over each other. Every RAR archive is read under this lock.
static UNRAR: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn unpack_rar(first: &Path, password: Option<&str>, out: &mut Writer) -> Result<(), Error> {
    use unrar::Archive;
    use unrar::error::{Code, When};

    let _one_at_a_time = UNRAR
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    if names::split_piece_stem(&first.to_string_lossy().to_ascii_lowercase()).is_some() {
        return Err(Error::Unsupported(text_name(first)));
    }
    let rar_error = |error: unrar::error::UnrarError| -> Error {
        match error.code {
            Code::MissingPassword => Error::NeedsPassword,
            Code::BadPassword => Error::WrongPassword,
            // An older archive checks a password only by the data it decrypts.
            Code::BadData if password.is_some() => Error::WrongPassword,
            Code::EOpen if error.when != When::Open => Error::MissingPart(text_name(first)),
            Code::EOpen => Error::Io(io::Error::new(io::ErrorKind::NotFound, error.to_string())),
            Code::BadData | Code::BadArchive | Code::UnknownFormat | Code::EReference => {
                Error::Damaged(error.to_string())
            }
            Code::ECreate | Code::EWrite => Error::Io(io::Error::other(error.to_string())),
            _ => Error::Damaged(error.to_string()),
        }
    };

    let archive = match password {
        Some(password) => Archive::with_password(first, password),
        None => Archive::new(first),
    };
    // A later volume opened by mistake is opened at the first.
    let archive = archive.as_first_part();
    let mut cursor = archive.open_for_processing().map_err(rar_error)?;
    loop {
        let Some(header) = cursor.read_header().map_err(rar_error)? else {
            break;
        };
        let entry = header.entry();
        let name = entry.filename.to_string_lossy().replace('\\', "/");
        let (encrypted, directory, unpacked_size, attributes) = (
            entry.is_encrypted(),
            entry.is_directory(),
            entry.unpacked_size,
            entry.file_attr,
        );
        if encrypted && password.is_none() {
            return Err(Error::NeedsPassword);
        }
        let is_link = attributes & WINDOWS_REPARSE_POINT != 0
            || (attributes & UNIX_TYPE_MASK == UNIX_SYMLINK && !cfg!(windows));
        if is_link {
            out.leave_out(&name);
            cursor = header.skip().map_err(rar_error)?;
            continue;
        }
        if directory {
            out.folder(&name)?;
            cursor = header.skip().map_err(rar_error)?;
            continue;
        }
        out.expect(unpacked_size)?;
        let Some(path) = out.place(&name)? else {
            cursor = header.skip().map_err(rar_error)?;
            continue;
        };
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let path = free_name(&path);
        cursor = header.extract_to(&path).map_err(rar_error)?;
        // What came out, which is what the header said unless it lied.
        let written = fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
        out.bytes = out.bytes.saturating_add(written);
        if out.bytes > out.options.max_bytes {
            return Err(Error::TooLarge(out.options.max_bytes));
        }
    }
    Ok(())
}

fn text_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

// ---------------------------------------------------------------------------------------
// tar

fn unpack_tar(data: Box<dyn Read + '_>, out: &mut Writer) -> Result<(), Error> {
    let mut archive = tar::Archive::new(data);
    for entry in archive.entries().map_err(read_error)? {
        let mut entry = entry.map_err(read_error)?;
        let name = String::from_utf8_lossy(&entry.path_bytes()).into_owned();
        match entry.header().entry_type() {
            tar::EntryType::Regular | tar::EntryType::Continuous => {
                out.expect(entry.size())?;
                out.file(&name, &mut entry)?;
            }
            tar::EntryType::Directory => out.folder(&name)?,
            // Metadata for the entries around it, not files.
            tar::EntryType::XGlobalHeader | tar::EntryType::XHeader => {}
            tar::EntryType::GNULongName | tar::EntryType::GNULongLink => {}
            // Links, devices and the like are never made.
            _ => out.leave_out(&name),
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------
// Pieces: a file split into name.001, name.002… read as one

/// The pieces of a split file, read in order as if they were one. A file that isn't
/// split is its own only piece.
struct Pieces {
    files: Vec<(File, u64)>,
    position: u64,
    total: u64,
}

impl Pieces {
    fn open(first: &Path) -> Result<Self, Error> {
        let name = first.to_string_lossy().to_ascii_lowercase();
        let paths = if names::split_piece_stem(&name).is_some() {
            names::piece_paths(first)
        } else {
            vec![first.to_path_buf()]
        };
        let mut files = Vec::new();
        for (index, path) in paths.iter().enumerate() {
            let file = File::open(path).map_err(|error| {
                if error.kind() == io::ErrorKind::NotFound && index > 0 {
                    Error::MissingPart(text_name(path))
                } else {
                    Error::Io(error)
                }
            })?;
            let size = file.metadata()?.len();
            files.push((file, size));
        }
        let total = files.iter().map(|(_, size)| size).sum();
        Ok(Self {
            files,
            position: 0,
            total,
        })
    }

    /// The piece holding `position`, and where in it.
    fn locate(&self, position: u64) -> Option<(usize, u64)> {
        let mut start = 0;
        for (index, (_, size)) in self.files.iter().enumerate() {
            if position < start + size {
                return Some((index, position - start));
            }
            start += size;
        }
        None
    }
}

impl Read for Pieces {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let Some((index, offset)) = self.locate(self.position) else {
            return Ok(0);
        };
        let (file, size) = &mut self.files[index];
        file.seek(SeekFrom::Start(offset))?;
        let room = (*size - offset).min(buffer.len() as u64) as usize;
        let read = file.read(&mut buffer[..room])?;
        self.position += read as u64;
        Ok(read)
    }
}

impl Seek for Pieces {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let target = match to {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::End(offset) => self.total.checked_add_signed(offset),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
        };
        let target = target
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "seek before the start"))?;
        self.position = target;
        Ok(target)
    }
}

/// Whether `path` is inside `folder`, going by their parts, for checks in the app.
pub fn is_inside(path: &Path, folder: &Path) -> bool {
    let normal = |path: &Path| -> Vec<String> {
        path.components()
            .filter(|part| !matches!(part, Component::CurDir))
            .map(|part| part.as_os_str().to_string_lossy().to_lowercase())
            .collect()
    };
    let path = normal(path);
    let folder = normal(folder);
    path.len() > folder.len() && path.starts_with(&folder)
}
