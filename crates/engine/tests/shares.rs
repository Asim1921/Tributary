//! Cloud storage share links, downloaded through the test server standing in for the sites
//! (see `testserver::shares`). The engine reaches them through it as an HTTP proxy, so the
//! real sites' addresses are used and nothing leaves this computer.

use std::fs;
use std::path::Path;
use std::time::Duration;

use engine::{
    Config, Download, Engine, Error, ManualProxy, NetworkOptions, NewDownload, ProxyMode,
    RetryPolicy, State,
};
use sha2::{Digest, Sha256};
use tempfile::TempDir;
use testserver::{TestServer, content};

const MIB: u64 = 1 << 20;

struct Setup {
    engine: Engine,
    folder: TempDir,
    proxy: TestServer,
}

async fn setup() -> Setup {
    let folder = tempfile::tempdir().unwrap();
    let config = Config {
        min_split: 64 << 10,
        retry: RetryPolicy {
            attempts: 2,
            base_delay: Duration::from_millis(10),
            max_delay: Duration::from_millis(50),
        },
        checkpoint_interval: Duration::from_millis(100),
        ..Config::default()
    };
    let engine = Engine::open(&folder.path().join("downloads.db"), config).unwrap();
    let proxy = TestServer::start(testserver::Config::default())
        .await
        .unwrap();
    engine
        .set_network(&NetworkOptions {
            proxy: ProxyMode::Manual(ManualProxy {
                url: format!("http://{}", proxy.addr()),
                ..ManualProxy::default()
            }),
            ..NetworkOptions::default()
        })
        .unwrap();
    Setup {
        engine,
        folder,
        proxy,
    }
}

impl Setup {
    async fn download(&self, url: &str, headers: Vec<(String, String)>) -> Download {
        let id = self
            .engine
            .add(NewDownload {
                url: url.to_owned(),
                dest_dir: self.folder.path().join("out"),
                headers,
                ..NewDownload::default()
            })
            .unwrap();
        self.engine.wait(id).await.unwrap()
    }

    fn targets(&self) -> Vec<String> {
        self.proxy
            .records()
            .into_iter()
            .map(|record| record.target)
            .collect()
    }
}

fn sha256_of(path: &Path) -> String {
    Sha256::digest(fs::read(path).unwrap())
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

#[track_caller]
fn assert_file(download: &Download, name: &str, seed: u64, size: u64) {
    assert_eq!(download.state, State::Completed, "{:?}", download.error);
    let path = download.final_path.as_ref().unwrap();
    assert_eq!(path.file_name().unwrap().to_str(), Some(name));
    assert_eq!(sha256_of(path), content::sha256(seed, size));
}

#[track_caller]
fn assert_failed_with(download: &Download, words: &str) {
    assert_eq!(download.state, State::Failed);
    let error = download.error.as_deref().unwrap_or_default();
    assert!(error.contains(words), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_google_drive_share_link_downloads_the_file() {
    let setup = setup().await;
    let download = setup
        .download(
            "http://drive.google.com/file/d/smallFile01/view?usp=sharing",
            vec![],
        )
        .await;
    assert_file(&download, "small.bin", 11, MIB);
    // The share link stays the download's address, as the file's own can expire.
    assert_eq!(
        download.url,
        "http://drive.google.com/file/d/smallFile01/view?usp=sharing"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_large_google_drive_file_goes_past_the_virus_scan_warning() {
    let setup = setup().await;
    let download = setup
        .download("http://drive.google.com/file/d/largeFile01/view", vec![])
        .await;
    assert_file(&download, "large.bin", 12, 3 * MIB);
    // Several connections took parts of it, as for any other file.
    let ranged = setup
        .targets()
        .iter()
        .filter(|target| target.contains("confirm=t"))
        .count();
    assert!(ranged > 2, "{ranged} requests for the file");
}

#[tokio::test(flavor = "multi_thread")]
async fn google_drive_refusals_are_explained_not_worked_around() {
    let setup = setup().await;
    let quota = setup
        .download(
            "http://drive.google.com/uc?id=quotaFile01&export=download",
            vec![],
        )
        .await;
    assert_failed_with(&quota, "too many people");

    let private = setup
        .download("http://drive.google.com/file/d/privateFile01/view", vec![])
        .await;
    assert_failed_with(&private, "private");

    let missing = setup
        .download("http://drive.google.com/file/d/missingFile01/view", vec![])
        .await;
    assert_failed_with(&missing, "no such file");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_google_docs_file_is_saved_as_an_office_file() {
    let setup = setup().await;
    let download = setup
        .download("http://docs.google.com/document/d/docFile0001/edit", vec![])
        .await;
    assert_file(&download, "Notes.docx", 7, MIB);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_dropbox_link_downloads_the_file_and_a_dead_one_says_so() {
    let setup = setup().await;
    let download = setup
        .download(
            "http://www.dropbox.com/scl/fi/abc123/holiday.mov?rlkey=xyz&dl=0",
            vec![],
        )
        .await;
    assert_file(&download, "holiday.mov", 3, 2 * MIB);

    let gone = setup
        .download("http://www.dropbox.com/scl/fi/gone/x.bin?dl=0", vec![])
        .await;
    assert_failed_with(&gone, "Dropbox says this link doesn't work");
}

#[tokio::test(flavor = "multi_thread")]
async fn onedrive_and_sharepoint_links_download_the_file() {
    let setup = setup().await;
    let personal = setup.download("http://1drv.ms/u/s!shared", vec![]).await;
    assert_file(&personal, "report.bin", 4, 2 * MIB);

    let old = setup
        .download(
            "http://onedrive.live.com/redir?resid=OLD!1&authkey=!k",
            vec![],
        )
        .await;
    assert_file(&old, "old.bin", 5, 2 * MIB);

    let work = setup
        .download(
            "http://contoso-my.sharepoint.com/:u:/g/personal/jo/EaBcD?e=x1",
            vec![],
        )
        .await;
    assert_file(&work, "team.bin", 6, 2 * MIB);

    let unshared = setup.download("http://1drv.ms/u/s!private", vec![]).await;
    assert_failed_with(&unshared, "OneDrive didn't share this file");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_mediafire_page_leads_to_its_file() {
    let setup = setup().await;
    let plain = setup
        .download(
            "http://www.mediafire.com/file/abcdef123456/setup.zip/file",
            vec![],
        )
        .await;
    assert_file(&plain, "setup.zip", 8, 2 * MIB);

    let scrambled = setup
        .download(
            "http://www.mediafire.com/file/scrambled123/setup.zip/file",
            vec![],
        )
        .await;
    // Into the same folder, so it's given the next free name.
    assert_file(&scrambled, "setup (1).zip", 8, 2 * MIB);

    let removed = setup
        .download(
            "http://www.mediafire.com/file/removed12345/x.zip/file",
            vec![],
        )
        .await;
    assert_failed_with(&removed, "MediaFire has no such file");
}

#[tokio::test(flavor = "multi_thread")]
async fn the_share_sites_cookies_stay_with_the_share_site() {
    let setup = setup().await;
    let download = setup
        .download(
            "http://www.dropbox.com/scl/fi/abc123/private.bin?dl=0",
            vec![("Cookie".to_owned(), "t=secret".to_owned())],
        )
        .await;
    assert_file(&download, "private.bin", 3, 2 * MIB);

    let records = setup.proxy.records();
    let share_got_it = records.iter().any(|record| {
        record.target.starts_with("http://www.dropbox.com")
            && record
                .headers
                .iter()
                .any(|(name, value)| name.eq_ignore_ascii_case("cookie") && value == "t=secret")
    });
    assert!(
        share_got_it,
        "the share site should still get its own cookie"
    );
    for record in records {
        let sent_cookie = record
            .headers
            .iter()
            .any(|(name, _)| name.eq_ignore_ascii_case("cookie"));
        if record
            .target
            .starts_with("http://dl.dropboxusercontent.com")
        {
            assert!(
                !sent_cookie,
                "the file's host got the cookie: {}",
                record.target
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn inspecting_a_share_link_tells_the_files_name_and_size() {
    let setup = setup().await;
    let info = setup
        .engine
        .inspect("http://drive.google.com/file/d/largeFile01/view", &[], None)
        .await
        .unwrap();
    assert_eq!(info.file_name, "large.bin");
    assert_eq!(info.size, Some(3 * MIB));
    assert!(info.resumable);
    assert!(!info.is_web_page);

    let refused = setup
        .engine
        .inspect("http://drive.google.com/file/d/quotaFile01/view", &[], None)
        .await;
    assert!(matches!(refused, Err(Error::Request(reason)) if reason.contains("too many people")));
}

/// The test server's MEGA key: the bytes 0 to 31.
const MEGA_KEY: &str = "AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8";

#[tokio::test(flavor = "multi_thread")]
async fn a_mega_file_is_decrypted_as_it_comes_over_several_connections() {
    let setup = setup().await;
    let link = format!("http://mega.nz/file/TestFile01#{MEGA_KEY}");
    let download = setup.download(&link, vec![]).await;
    assert_file(&download, "Holiday film.mp4", 21, 3 * MIB);

    let pieces = setup
        .targets()
        .iter()
        .filter(|target| target.starts_with("http://gfs.userstorage.mega.co.nz/"))
        .count();
    assert!(pieces > 2, "{pieces} requests for the file");
    // The key stays on this computer: only the file's handle goes to MEGA.
    assert!(
        !setup
            .targets()
            .iter()
            .any(|target| target.contains(MEGA_KEY))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn mega_refusals_are_explained_not_worked_around() {
    let setup = setup().await;
    let cases = [
        (
            format!("http://mega.nz/file/Taken01#{MEGA_KEY}"),
            "taken down",
        ),
        (
            format!("http://mega.nz/file/Quota01#{MEGA_KEY}"),
            "free transfer allowance",
        ),
        (
            format!("http://mega.nz/file/Missing01#{MEGA_KEY}"),
            "no such file",
        ),
        ("http://mega.nz/folder/abc#def".to_owned(), "folder"),
        // Another key opens nothing.
        (
            "http://mega.nz/file/TestFile01#CQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQkJCQk".to_owned(),
            "key doesn't fit",
        ),
    ];
    for (link, words) in cases {
        let download = setup.download(&link, vec![]).await;
        assert_failed_with(&download, words);
    }
}
