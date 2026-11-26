//! Unpacking real archives: RAR files made by WinRAR 7 (in `fixtures/`), and ZIP, 7z and
//! tar archives made here by the same libraries other programs use.

use std::fs::{self, File};
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use archive::{Error, Options, Unpacked, parts_of, unpack};
use tempfile::TempDir;

const PASSWORD: &str = "open sesame";

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

/// What's in every test archive: the same two files WinRAR was given.
fn hello() -> &'static [u8] {
    b"Hello from inside the archive.\n"
}

fn data() -> Vec<u8> {
    (0..300_000u32)
        .map(|i| ((i * 31 + 7) % 251) as u8)
        .collect()
}

fn not_stopped() -> AtomicBool {
    AtomicBool::new(false)
}

fn options(passwords: &[&str]) -> Options {
    Options {
        passwords: passwords
            .iter()
            .map(|password| (*password).to_owned())
            .collect(),
        ..Options::default()
    }
}

fn run(archive: &Path, dest: &Path, passwords: &[&str]) -> Result<Unpacked, Error> {
    unpack(archive, dest, &options(passwords), &not_stopped())
}

#[track_caller]
fn assert_contents(dest: &Path) {
    assert_eq!(fs::read(dest.join("hello.txt")).unwrap(), hello());
    assert_eq!(fs::read(dest.join("sub").join("data.bin")).unwrap(), data());
}

/// The folder holds nothing at all, not even the hidden one used while unpacking.
#[track_caller]
fn assert_empty(dest: &Path) {
    let left: Vec<_> = fs::read_dir(dest)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert!(left.is_empty(), "left behind: {left:?}");
}

/// Copies fixtures into a folder of their own, so a test can take parts away.
fn copy_fixtures(names: &[&str]) -> TempDir {
    let folder = tempfile::tempdir().unwrap();
    for name in names {
        fs::copy(fixture(name), folder.path().join(name)).unwrap();
    }
    folder
}

// RAR, as made by WinRAR

#[test]
fn a_rar_archive_unpacks() {
    let dest = tempfile::tempdir().unwrap();
    let unpacked = run(&fixture("plain.rar"), dest.path(), &[]).unwrap();
    assert_contents(dest.path());
    assert_eq!(unpacked.bytes, 300_031);
    assert_eq!(unpacked.files.len(), 2);
    assert_eq!(unpacked.password, None);
}

#[test]
fn an_encrypted_rar_tries_each_password_and_says_which_fitted() {
    let dest = tempfile::tempdir().unwrap();
    assert!(matches!(
        run(&fixture("secret.rar"), dest.path(), &[]),
        Err(Error::NeedsPassword)
    ));
    assert!(matches!(
        run(
            &fixture("secret.rar"),
            dest.path(),
            &["wrong", "also wrong"]
        ),
        Err(Error::WrongPassword)
    ));
    assert_empty(dest.path());

    let unpacked = run(&fixture("secret.rar"), dest.path(), &["wrong", PASSWORD]).unwrap();
    assert_contents(dest.path());
    assert_eq!(unpacked.password.as_deref(), Some(PASSWORD));
}

#[test]
fn a_rar_with_encrypted_names_needs_its_password_too() {
    let dest = tempfile::tempdir().unwrap();
    assert!(matches!(
        run(&fixture("secret-names.rar"), dest.path(), &[]),
        Err(Error::NeedsPassword)
    ));
    assert!(matches!(
        run(&fixture("secret-names.rar"), dest.path(), &["nope"]),
        Err(Error::WrongPassword)
    ));
    run(&fixture("secret-names.rar"), dest.path(), &[PASSWORD]).unwrap();
    assert_contents(dest.path());
}

#[test]
fn a_split_rar_unpacks_from_any_of_its_parts() {
    let parts = copy_fixtures(&["split.part1.rar", "split.part2.rar", "split.part3.rar"]);
    let dest = tempfile::tempdir().unwrap();
    run(&parts.path().join("split.part1.rar"), dest.path(), &[]).unwrap();
    assert_contents(dest.path());

    let again = tempfile::tempdir().unwrap();
    run(&parts.path().join("split.part2.rar"), again.path(), &[]).unwrap();
    assert_contents(again.path());

    let found = parts_of(&parts.path().join("split.part1.rar"));
    let names: Vec<_> = found
        .iter()
        .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        names,
        ["split.part1.rar", "split.part2.rar", "split.part3.rar"]
    );
}

#[test]
fn a_missing_part_is_named_and_nothing_is_left_behind() {
    let parts = copy_fixtures(&["split.part1.rar", "split.part2.rar"]);
    let dest = tempfile::tempdir().unwrap();
    let result = run(&parts.path().join("split.part1.rar"), dest.path(), &[]);
    assert!(matches!(result, Err(Error::MissingPart(_))), "{result:?}");
    assert_empty(dest.path());
}

// ZIP

fn zip_with(entries: impl FnOnce(&mut zip::ZipWriter<Cursor<Vec<u8>>>)) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
    entries(&mut writer);
    writer.finish().unwrap().into_inner()
}

fn standard_zip(password: Option<&'static str>) -> Vec<u8> {
    zip_with(|writer| {
        let mut options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        if let Some(password) = password {
            options = options.with_aes_encryption(zip::AesMode::Aes256, password);
        }
        writer.start_file("hello.txt", options).unwrap();
        writer.write_all(hello()).unwrap();
        writer.add_directory("sub/", options).unwrap();
        writer.start_file("sub/data.bin", options).unwrap();
        writer.write_all(&data()).unwrap();
    })
}

fn write_file(folder: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let path = folder.join(name);
    File::create(&path).unwrap().write_all(bytes).unwrap();
    path
}

#[test]
fn a_zip_unpacks_and_an_encrypted_one_takes_its_password() {
    let source = tempfile::tempdir().unwrap();
    let plain = write_file(source.path(), "plain.zip", &standard_zip(None));
    let secret = write_file(source.path(), "secret.zip", &standard_zip(Some(PASSWORD)));

    let dest = tempfile::tempdir().unwrap();
    run(&plain, dest.path(), &[]).unwrap();
    assert_contents(dest.path());

    let locked = tempfile::tempdir().unwrap();
    assert!(matches!(
        run(&secret, locked.path(), &[]),
        Err(Error::NeedsPassword)
    ));
    assert!(matches!(
        run(&secret, locked.path(), &["no"]),
        Err(Error::WrongPassword)
    ));
    assert_empty(locked.path());
    let unpacked = run(&secret, locked.path(), &["no", PASSWORD]).unwrap();
    assert_contents(locked.path());
    assert_eq!(unpacked.password.as_deref(), Some(PASSWORD));
}

#[test]
fn entries_that_would_leave_the_folder_are_left_out() {
    let source = tempfile::tempdir().unwrap();
    let options = zip::write::SimpleFileOptions::default();
    let bytes = zip_with(|writer| {
        for name in [
            "../escaped.txt",
            "/absolute.txt",
            "C:/drive.txt",
            "docs/../../escaped2.txt",
            "kept.txt",
        ] {
            writer.start_file(name, options).unwrap();
            writer.write_all(b"x").unwrap();
        }
        writer
            .add_symlink("link", "../../Windows", options)
            .unwrap();
    });
    let evil = write_file(source.path(), "evil.zip", &bytes);

    let outer = tempfile::tempdir().unwrap();
    let dest = outer.path().join("inside");
    let unpacked = run(&evil, &dest, &[]).unwrap();

    assert_eq!(fs::read(dest.join("kept.txt")).unwrap(), b"x");
    assert_eq!(unpacked.files, [dest.join("kept.txt")]);
    assert_eq!(unpacked.left_out.len(), 5, "{:?}", unpacked.left_out);
    // Nothing reached the folder above, or anywhere else.
    let beside: Vec<_> = fs::read_dir(outer.path())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(beside, ["inside"]);
    assert!(!Path::new("C:/drive.txt").exists() || fs::read("C:/drive.txt").unwrap() != b"x");
}

#[test]
fn an_archive_that_would_unpack_to_too_much_stops_and_leaves_nothing() {
    let source = tempfile::tempdir().unwrap();
    // 64 MiB of zeros compresses to about 64 KiB.
    let bytes = zip_with(|writer| {
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated);
        writer.start_file("zeros.bin", options).unwrap();
        let block = vec![0u8; 1 << 20];
        for _ in 0..64 {
            writer.write_all(&block).unwrap();
        }
    });
    let bomb = write_file(source.path(), "bomb.zip", &bytes);
    assert!(fs::metadata(&bomb).unwrap().len() < 200_000);

    let dest = tempfile::tempdir().unwrap();
    let small = Options {
        max_bytes: 8 << 20,
        ..Options::default()
    };
    let result = unpack(&bomb, dest.path(), &small, &not_stopped());
    assert!(matches!(result, Err(Error::TooLarge(_))), "{result:?}");
    assert_empty(dest.path());
    assert_eq!(Options::limit_for(64 << 10), 1 << 30);
    assert_eq!(Options::limit_for(100 << 20), 100_000 << 20);
    assert_eq!(Options::limit_for(10 << 30), 1 << 40);
}

#[test]
fn a_stopped_unpack_leaves_nothing() {
    let dest = tempfile::tempdir().unwrap();
    let stop = AtomicBool::new(true);
    let result = unpack(
        &fixture("plain.rar"),
        dest.path(),
        &Options::default(),
        &stop,
    );
    assert!(matches!(result, Err(Error::Stopped)), "{result:?}");
    assert_empty(dest.path());
}

#[test]
fn names_already_taken_get_the_next_free_one() {
    let dest = tempfile::tempdir().unwrap();
    run(&fixture("plain.rar"), dest.path(), &[]).unwrap();
    let second = run(&fixture("plain.rar"), dest.path(), &[]).unwrap();
    let names: Vec<_> = second
        .top_level
        .iter()
        .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names, ["hello (1).txt", "sub (1)"]);
    assert_contents(dest.path());
}

// 7z, and files split into .001 pieces

fn seven_zip(password: Option<&str>) -> Vec<u8> {
    use sevenz_rust2::encoder_options::AesEncoderOptions;
    use sevenz_rust2::{ArchiveEntry, ArchiveWriter, EncoderMethod};

    let mut writer = ArchiveWriter::new(Cursor::new(Vec::new())).unwrap();
    if let Some(password) = password {
        writer.set_content_methods(vec![
            AesEncoderOptions::new(password.into()).into(),
            EncoderMethod::LZMA2.into(),
        ]);
        writer.set_encrypt_header(true);
    }
    writer
        .push_archive_entry(ArchiveEntry::new_file("hello.txt"), Some(hello()))
        .unwrap();
    writer
        .push_archive_entry(ArchiveEntry::new_directory("sub"), None::<&[u8]>)
        .unwrap();
    writer
        .push_archive_entry(
            ArchiveEntry::new_file("sub/data.bin"),
            Some(data().as_slice()),
        )
        .unwrap();
    writer.finish().unwrap().into_inner()
}

#[test]
fn a_7z_unpacks_and_an_encrypted_one_takes_its_password() {
    let source = tempfile::tempdir().unwrap();
    let plain = write_file(source.path(), "plain.7z", &seven_zip(None));
    let secret = write_file(source.path(), "secret.7z", &seven_zip(Some(PASSWORD)));

    let dest = tempfile::tempdir().unwrap();
    run(&plain, dest.path(), &[]).unwrap();
    assert_contents(dest.path());

    let locked = tempfile::tempdir().unwrap();
    assert!(matches!(
        run(&secret, locked.path(), &[]),
        Err(Error::NeedsPassword)
    ));
    assert!(matches!(
        run(&secret, locked.path(), &["no"]),
        Err(Error::WrongPassword)
    ));
    assert_empty(locked.path());
    run(&secret, locked.path(), &[PASSWORD]).unwrap();
    assert_contents(locked.path());
}

/// Cuts a file into pieces as 7-Zip's "split to volumes" does.
fn split_into(folder: &Path, name: &str, bytes: &[u8], piece: usize) -> Vec<PathBuf> {
    bytes
        .chunks(piece)
        .enumerate()
        .map(|(index, chunk)| write_file(folder, &format!("{name}.{:03}", index + 1), chunk))
        .collect()
}

#[test]
fn pieces_of_a_split_7z_or_zip_are_read_as_one() {
    let source = tempfile::tempdir().unwrap();
    let pieces = split_into(source.path(), "films.7z", &seven_zip(None), 200);
    assert!(pieces.len() > 2, "{} pieces", pieces.len());
    let dest = tempfile::tempdir().unwrap();
    run(&pieces[0], dest.path(), &[]).unwrap();
    assert_contents(dest.path());

    let zipped = split_into(source.path(), "photos.zip", &standard_zip(None), 4096);
    let dest = tempfile::tempdir().unwrap();
    run(&zipped[0], dest.path(), &[]).unwrap();
    assert_contents(dest.path());

    // A piece with no format in its name is known by its first bytes.
    let bare = split_into(source.path(), "backup", &standard_zip(None), 4096);
    let dest = tempfile::tempdir().unwrap();
    run(&bare[0], dest.path(), &[]).unwrap();
    assert_contents(dest.path());
}

#[test]
fn a_split_file_missing_a_piece_says_so() {
    let source = tempfile::tempdir().unwrap();
    let pieces = split_into(source.path(), "films.7z", &seven_zip(None), 200);
    fs::remove_file(pieces.last().unwrap()).unwrap();
    let dest = tempfile::tempdir().unwrap();
    let result = run(&pieces[0], dest.path(), &[]);
    assert!(result.is_err(), "{result:?}");
    assert_empty(dest.path());
}

// tar

fn tar_gz(extra: impl FnOnce(&mut tar::Builder<Vec<u8>>)) -> Vec<u8> {
    let mut builder = tar::Builder::new(Vec::new());
    let mut add = |name: &str, bytes: &[u8]| {
        let mut header = tar::Header::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        builder.append_data(&mut header, name, bytes).unwrap();
    };
    add("hello.txt", hello());
    add("sub/data.bin", &data());
    extra(&mut builder);
    let tar = builder.into_inner().unwrap();
    let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    gz.write_all(&tar).unwrap();
    gz.finish().unwrap()
}

#[test]
fn a_tar_gz_unpacks_without_its_links() {
    let source = tempfile::tempdir().unwrap();
    let bytes = tar_gz(|builder| {
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Symlink);
        header.set_size(0);
        builder.append_link(&mut header, "escape", "/etc").unwrap();
    });
    let archive = write_file(source.path(), "release.tar.gz", &bytes);
    let dest = tempfile::tempdir().unwrap();
    let unpacked = run(&archive, dest.path(), &[]).unwrap();
    assert_contents(dest.path());
    assert_eq!(unpacked.left_out, ["escape"]);
    assert!(!dest.path().join("escape").exists());

    let mut decoded = Vec::new();
    flate2::read::GzDecoder::new(bytes.as_slice())
        .read_to_end(&mut decoded)
        .unwrap();
    let plain_tar = write_file(source.path(), "release.tar", &decoded);
    let dest = tempfile::tempdir().unwrap();
    run(&plain_tar, dest.path(), &[]).unwrap();
    assert_contents(dest.path());
}

#[test]
fn something_that_is_not_an_archive_is_refused() {
    let source = tempfile::tempdir().unwrap();
    let fake = write_file(source.path(), "fake.zip", b"this is not a zip file at all");
    let dest = tempfile::tempdir().unwrap();
    assert!(matches!(
        run(&fake, dest.path(), &[]),
        Err(Error::Damaged(_))
    ));
    let text = write_file(source.path(), "notes.txt", b"hi");
    assert!(matches!(
        run(&text, dest.path(), &[]),
        Err(Error::Unsupported(_))
    ));
    assert_empty(dest.path());
}
