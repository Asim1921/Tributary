//! Stand-ins for cloud storage sites, reached by using this server as an HTTP proxy, so a
//! request names the real site (`http://drive.google.com/…`) and arrives here. They answer
//! the way the real sites did on 2026-11-26, with test files in place of real ones.
//!
//! | Site | Addresses and answers |
//! |------|----------------------|
//! | Google Drive | `drive.google.com/file/d/ID/view`, and `drive.usercontent.google.com/download?id=ID`: `smallFile01` is the file (1 MiB, named `small.bin`); `largeFile01` shows the virus-scan warning, whose form leads to the file (3 MiB, `large.bin`); `quotaFile01` says too many people downloaded it; `privateFile01` sends to the sign-in page; anything else is 404 |
//! | Google Docs | `docs.google.com/document/d/docFile0001/export?format=docx`: a file named `Notes.docx` |
//! | Dropbox | `www.dropbox.com/scl/fi/KEY/NAME?dl=1` redirects to `dl.dropboxusercontent.com`, 2 MiB named NAME; KEY `gone` gets an HTML page as a dead link does |
//! | OneDrive | `api.onedrive.com/v1.0/shares/u!ENC/root/content` for the link `http://1drv.ms/u/s!shared` redirects to the file (2 MiB, `report.bin`); other links get 400. `onedrive.live.com/download?resid=OLD!1` is the file. `contoso-my.sharepoint.com/:u:/g/…?download=1` is the file, without `download=1` a page |
//! | MediaFire | `www.mediafire.com/file/abcdef123456/setup.zip/file` has a download button (2 MiB `setup.zip`); key `scrambled123` hides its address in `data-scrambled-url`; others redirect to `/error.php` |

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};

/// What a request to one of these sites gets.
#[derive(Debug, PartialEq, Eq)]
pub enum Reply {
    Page(String),
    Redirect(String),
    Status(u16),
    /// A test file, by its `/file/` name and options.
    File {
        name: String,
        query: String,
    },
}

/// Whether this host is one of the stand-in sites.
pub fn is_share_host(host: &str) -> bool {
    matches!(
        host,
        "drive.google.com"
            | "drive.usercontent.google.com"
            | "docs.google.com"
            | "accounts.google.com"
            | "www.dropbox.com"
            | "dl.dropboxusercontent.com"
            | "api.onedrive.com"
            | "onedrive.live.com"
            | "public.files.1drv.com"
            | "contoso-my.sharepoint.com"
            | "www.mediafire.com"
            | "download1234.mediafire.com"
            | "gfs.userstorage.mega.co.nz"
    )
}

fn value<'a>(query: &'a str, key: &str) -> Option<&'a str> {
    query.split('&').find_map(|pair| {
        let (name, value) = pair.split_once('=')?;
        (name == key).then_some(value)
    })
}

fn file(name: &str, query: &str) -> Reply {
    Reply::File {
        name: name.to_owned(),
        query: query.to_owned(),
    }
}

/// Answers a request for one of the stand-in sites.
pub fn reply(host: &str, path: &str, query: &str) -> Reply {
    match host {
        "drive.google.com" => match path.strip_prefix("/file/d/") {
            Some(rest) => {
                let id = rest.split('/').next().unwrap_or_default();
                Reply::Page(format!(
                    "<html><head><title>{id} - Google Drive</title></head><body>viewer</body></html>"
                ))
            }
            None => Reply::Status(404),
        },
        "drive.usercontent.google.com" if path == "/download" => drive_download(query),
        "accounts.google.com" => {
            Reply::Page("<html><title>Sign in - Google Accounts</title></html>".to_owned())
        }
        "docs.google.com" if path == "/document/d/docFile0001/export" => {
            file("1M.bin", "seed=7&filename=Notes.docx")
        }
        "www.dropbox.com" => dropbox(path, query),
        "dl.dropboxusercontent.com" => {
            let name = path.rsplit('/').next().unwrap_or("file.bin");
            file("2M.bin", &format!("seed=3&filename={name}"))
        }
        "api.onedrive.com" => onedrive_api(path),
        "public.files.1drv.com" => file("2M.bin", "seed=4&filename=report.bin"),
        "onedrive.live.com" if path == "/download" && value(query, "resid") == Some("OLD!1") => {
            file("2M.bin", "seed=5&filename=old.bin")
        }
        "contoso-my.sharepoint.com" if path.starts_with("/:u:/g/") => {
            if value(query, "download") == Some("1") {
                file("2M.bin", "seed=6&filename=team.bin")
            } else {
                Reply::Page("<html><title>SharePoint</title></html>".to_owned())
            }
        }
        "www.mediafire.com" => mediafire(path),
        "download1234.mediafire.com" => file("2M.bin", "seed=8"),
        "gfs.userstorage.mega.co.nz" => match crate::mega::file_for(path) {
            Some((name, query)) => file(name, query),
            None => Reply::Status(404),
        },
        _ => Reply::Status(404),
    }
}

fn drive_download(query: &str) -> Reply {
    match value(query, "id").unwrap_or_default() {
        "smallFile01" => file("1M.bin", "seed=11&filename=small.bin"),
        "largeFile01" => {
            let confirmed = value(query, "confirm") == Some("t")
                && value(query, "uuid") == Some("0b5c-test-uuid");
            if confirmed {
                file("3M.bin", "seed=12&filename=large.bin")
            } else {
                Reply::Page(DRIVE_WARNING.to_owned())
            }
        }
        "quotaFile01" => Reply::Page(
            "<html><body><p>Sorry, you can't view or download this file at this time.</p><p>Too many users have viewed or downloaded this file recently. Please try accessing the file again later.</p></body></html>".to_owned(),
        ),
        "privateFile01" => Reply::Redirect(
            "http://accounts.google.com/ServiceLogin?continue=x".to_owned(),
        ),
        _ => Reply::Status(404),
    }
}

/// The real warning page's form, with the scheme this server is reached by.
const DRIVE_WARNING: &str = r#"<!DOCTYPE html><html><head><title>Google Drive - Virus scan warning</title></head><body><div class="uc-main"><div id="uc-text"><p class="uc-warning-caption">Google Drive can't scan this file for viruses.</p><p class="uc-warning-subcaption"><span class="uc-name-size"><a href="/open?id=largeFile01">large.bin</a> (3M)</span> is too large for Google to scan for viruses. Would you still like to download this file?</p><form id="download-form" action="http://drive.usercontent.google.com/download" method="get"><input type="submit" id="uc-download-link" value="Download anyway"/><input type="hidden" name="id" value="largeFile01"><input type="hidden" name="export" value="download"><input type="hidden" name="confirm" value="t"><input type="hidden" name="uuid" value="0b5c-test-uuid"></form></div></div></body></html>"#;

fn dropbox(path: &str, query: &str) -> Reply {
    let Some(rest) = path.strip_prefix("/scl/fi/") else {
        return Reply::Status(404);
    };
    let mut parts = rest.split('/');
    let (Some(key), Some(name)) = (parts.next(), parts.next()) else {
        return Reply::Status(404);
    };
    if key == "gone" {
        return Reply::Page("<html><title>Dropbox - Error</title><body>That didn't work for some reason</body></html>".to_owned());
    }
    if value(query, "dl") == Some("1") {
        Reply::Redirect(format!(
            "http://dl.dropboxusercontent.com/cd/0/get/temp/{name}"
        ))
    } else {
        Reply::Page(format!("<html><title>{name} | Dropbox</title></html>"))
    }
}

fn onedrive_api(path: &str) -> Reply {
    let encoded = path
        .strip_prefix("/v1.0/shares/u!")
        .and_then(|rest| rest.strip_suffix("/root/content"));
    let link = encoded
        .and_then(|encoded| URL_SAFE_NO_PAD.decode(encoded).ok())
        .and_then(|bytes| String::from_utf8(bytes).ok());
    if link.as_deref() == Some("http://1drv.ms/u/s!shared") {
        Reply::Redirect("http://public.files.1drv.com/y4mTEMP/report.bin?download".to_owned())
    } else {
        Reply::Status(400)
    }
}

fn mediafire(path: &str) -> Reply {
    let link = "http://download1234.mediafire.com/tmp/abcdef123456/setup.zip";
    match path {
        "/file/abcdef123456/setup.zip/file" => Reply::Page(format!(
            r#"<html><body><div class="filename">setup.zip</div><a class="input popsok" aria-label="Download file" href="{link}" id="downloadButton">Download (2MB)</a></body></html>"#
        )),
        "/file/scrambled123/setup.zip/file" => Reply::Page(format!(
            r#"<html><body><div class="filename">setup.zip</div><a class="input popsok" href="javascript:void(0)" data-scrambled-url="{}" id="downloadButton">Download (2MB)</a></body></html>"#,
            STANDARD.encode(link)
        )),
        "/error.php" => Reply::Page("<html><title>MediaFire - Error</title></html>".to_owned()),
        _ => Reply::Redirect("/error.php?errno=320&origin=download".to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_warning_form_leads_to_the_file_only_when_confirmed() {
        assert!(matches!(
            reply(
                "drive.usercontent.google.com",
                "/download",
                "id=largeFile01&export=download"
            ),
            Reply::Page(_)
        ));
        assert_eq!(
            reply(
                "drive.usercontent.google.com",
                "/download",
                "id=largeFile01&export=download&confirm=t&uuid=0b5c-test-uuid"
            ),
            file("3M.bin", "seed=12&filename=large.bin")
        );
    }
}
