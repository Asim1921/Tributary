//! Share links from cloud storage, turned into the file they share.
//!
//! People pass on a Google Drive, Dropbox, OneDrive or MediaFire link, which leads to a
//! page about the file rather than to the file. Each is turned into the file's own address
//! just before the download asks for it, every time it starts. The share link stays the
//! download's address, because the addresses these sites hand out for the file itself can
//! expire within hours, while the share link lasts.
//!
//! Only what the site offers anyone with the link is used. A file that needs a login, a
//! captcha or a paid account, or that the site has stopped offering for now, is reported
//! as such and left alone.
//!
//! The follow-up addresses keep the scheme of the link given, which is always `https` in
//! practice. That lets the tests stand in for these sites over plain HTTP through a proxy.

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use reqwest::header::{CONTENT_TYPE, HeaderMap, RANGE};
use reqwest::{Client, Response, StatusCode, Url};

use crate::remote::{self, Problem};

/// The most of a site's page that's read while looking for the file on it.
const MAX_PAGE_BYTES: usize = 512 << 10;

/// A site whose share links lead to a page about the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Site {
    GoogleDrive,
    Dropbox,
    OneDrive,
    MediaFire,
}

impl Site {
    /// The site's own name, the same in every language.
    pub fn name(self) -> &'static str {
        match self {
            Self::GoogleDrive => "Google Drive",
            Self::Dropbox => "Dropbox",
            Self::OneDrive => "OneDrive",
            Self::MediaFire => "MediaFire",
        }
    }
}

/// The file a share link leads to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    pub url: String,
    /// The name the site gives the file, when the file's own answer may not.
    pub name: Option<String>,
}

/// Which site a share link is from, if it's from one handled here. Addresses that already
/// lead to the file, such as `dl.dropboxusercontent.com`, aren't share links.
pub fn site_of(address: &str) -> Option<Site> {
    let url = Url::parse(address).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = url.host_str()?.to_ascii_lowercase();
    let path = url.path();

    match host.as_str() {
        "drive.google.com" | "docs.google.com" | "drive.usercontent.google.com" => {
            (drive_target(&url).is_some()).then_some(Site::GoogleDrive)
        }
        "www.dropbox.com" | "dropbox.com" => ["/s/", "/scl/fi/", "/scl/fo/", "/sh/"]
            .iter()
            .any(|start| path.starts_with(start))
            .then_some(Site::Dropbox),
        "1drv.ms" | "onedrive.live.com" => Some(Site::OneDrive),
        "www.mediafire.com" | "mediafire.com" => mediafire_key(&url).map(|_| Site::MediaFire),
        _ if host.ends_with(".sharepoint.com") && is_sharepoint_share(path) => Some(Site::OneDrive),
        _ => None,
    }
}

/// Finds the file a share link leads to.
pub async fn resolve(
    client: &Client,
    address: &str,
    headers: &HeaderMap,
) -> Result<Resolved, Problem> {
    let url = Url::parse(address).map_err(|error| Problem::Fatal(error.to_string()))?;
    match site_of(address) {
        Some(Site::GoogleDrive) => google_drive(client, &url, headers).await,
        Some(Site::Dropbox) => dropbox(client, &url, headers).await,
        Some(Site::OneDrive) => onedrive(client, &url, headers).await,
        Some(Site::MediaFire) => mediafire(client, &url, headers).await,
        None => Ok(Resolved {
            url: address.to_owned(),
            name: None,
        }),
    }
}

// ---------------------------------------------------------------------------------------
// Google Drive

/// What a Google address names.
#[derive(Debug, Clone, PartialEq, Eq)]
enum DriveTarget {
    /// A stored file, by its ID.
    File(String),
    /// A Google Docs, Sheets or Slides file, which has no file of its own and is saved as
    /// the Office format that matches it.
    Document {
        kind: &'static str,
        id: String,
    },
    Folder,
}

fn drive_target(url: &Url) -> Option<DriveTarget> {
    let host = url.host_str()?.to_ascii_lowercase();
    let segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    let query_id = || {
        url.query_pairs()
            .find(|(key, _)| key == "id")
            .map(|(_, value)| value.into_owned())
            .filter(|id| is_drive_id(id))
    };

    if host == "docs.google.com" {
        // docs.google.com/document/d/ID/edit, and the old /uc?id=ID
        if let [kind, "d", id, ..] = segments.as_slice()
            && is_drive_id(id)
        {
            let kind = match *kind {
                "document" => "document",
                "spreadsheets" => "spreadsheets",
                "presentation" => "presentation",
                _ => return None,
            };
            return Some(DriveTarget::Document {
                kind,
                id: (*id).to_owned(),
            });
        }
        return (segments.as_slice() == ["uc"])
            .then(query_id)
            .flatten()
            .map(DriveTarget::File);
    }

    match segments.as_slice() {
        // drive.google.com/file/d/ID/view, and /file/u/0/d/ID/view
        ["file", "d", id, ..] | ["file", "u", _, "d", id, ..] if is_drive_id(id) => {
            Some(DriveTarget::File((*id).to_owned()))
        }
        ["drive", "folders", ..] | ["drive", "u", _, "folders", ..] => Some(DriveTarget::Folder),
        ["open"] | ["uc"] | ["download"] => query_id().map(DriveTarget::File),
        _ => None,
    }
}

fn is_drive_id(id: &str) -> bool {
    id.len() >= 10
        && id.len() <= 100
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

async fn google_drive(
    client: &Client,
    url: &Url,
    headers: &HeaderMap,
) -> Result<Resolved, Problem> {
    let scheme = url.scheme();
    let id = match drive_target(url) {
        Some(DriveTarget::File(id)) => id,
        Some(DriveTarget::Document { kind, id }) => {
            let format = match kind {
                "document" => "docx",
                "spreadsheets" => "xlsx",
                _ => "pptx",
            };
            return Ok(Resolved {
                url: format!("{scheme}://docs.google.com/{kind}/d/{id}/export?format={format}"),
                name: None,
            });
        }
        Some(DriveTarget::Folder) => {
            return Err(Problem::Fatal(text!(
                "a Google Drive folder can't be downloaded as one; open it and add its files"
            )));
        }
        None => return Err(Problem::Fatal(text!("this isn't a Google Drive file link"))),
    };

    let direct =
        format!("{scheme}://drive.usercontent.google.com/download?id={id}&export=download");
    let response = first_look(client, &direct, headers).await?;
    if is_sign_in(&response) {
        return Err(Problem::Fatal(text!(
            "this Google Drive file is private: only people it's shared with can download it"
        )));
    }
    match response.status() {
        StatusCode::NOT_FOUND => {
            return Err(Problem::Fatal(text!(
                "Google Drive has no such file: it may have been deleted"
            )));
        }
        StatusCode::FORBIDDEN | StatusCode::UNAUTHORIZED => {
            return Err(Problem::Fatal(text!(
                "this Google Drive file is private: only people it's shared with can download it"
            )));
        }
        _ => {}
    }
    if !is_html(&response) {
        let ok = response.status().is_success();
        drop(response);
        return if ok {
            Ok(Resolved {
                url: direct,
                name: None,
            })
        } else {
            Err(Problem::retry(text!(
                "Google Drive didn't answer as expected"
            )))
        };
    }

    let base = response.url().clone();
    let page = read_page(response).await?;
    drive_page(&page, &base)
}

/// Reads Google Drive's page in place of a file: the warning it shows before a file too
/// large to scan for viruses, or the reason it won't offer the file.
fn drive_page(page: &str, base: &Url) -> Result<Resolved, Problem> {
    if let Some(form) = find_form(page, "download-form") {
        let mut url = base
            .join(&form.action)
            .map_err(|error| Problem::Fatal(error.to_string()))?;
        url.query_pairs_mut().clear().extend_pairs(&form.fields);
        let name = between(page, "class=\"uc-name-size\"", "</span>")
            .and_then(|part| between(part, "\">", "</a>"))
            .map(decode_entities);
        return Ok(Resolved {
            url: url.into(),
            name,
        });
    }

    let lower = page.to_ascii_lowercase();
    if lower.contains("too many users have viewed or downloaded")
        || lower.contains("download quota")
        || lower.contains("quota exceeded")
    {
        return Err(Problem::Fatal(text!(
            "Google Drive won't offer this file for now, because too many people have downloaded it recently; try again in a day"
        )));
    }
    if lower.contains("accounts.google.com") && lower.contains("sign in") {
        return Err(Problem::Fatal(text!(
            "this Google Drive file is private: only people it's shared with can download it"
        )));
    }
    Err(Problem::Fatal(text!(
        "Google Drive showed a page instead of the file"
    )))
}

// ---------------------------------------------------------------------------------------
// Dropbox

async fn dropbox(client: &Client, url: &Url, headers: &HeaderMap) -> Result<Resolved, Problem> {
    let direct = dropbox_direct(url);
    let response = first_look(client, direct.as_str(), headers).await?;
    let status = response.status();
    if status == StatusCode::NOT_FOUND || status == StatusCode::GONE || is_html(&response) {
        return Err(Problem::Fatal(text!(
            "Dropbox says this link doesn't work: the file may have been deleted, or the link turned off"
        )));
    }
    if status == StatusCode::FORBIDDEN || status == StatusCode::UNAUTHORIZED {
        return Err(Problem::Fatal(text!(
            "this Dropbox file isn't shared with everyone who has the link"
        )));
    }
    if !status.is_success() {
        return Err(Problem::from_status(status, response.headers()));
    }
    Ok(Resolved {
        url: direct.into(),
        name: None,
    })
}

/// The same link, asking for the file rather than its page. A folder comes as a ZIP.
fn dropbox_direct(url: &Url) -> Url {
    let kept: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(key, _)| key != "dl" && key != "raw")
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect();
    let mut direct = url.clone();
    direct.set_fragment(None);
    direct
        .query_pairs_mut()
        .clear()
        .extend_pairs(&kept)
        .append_pair("dl", "1");
    direct
}

// ---------------------------------------------------------------------------------------
// OneDrive and SharePoint

fn is_sharepoint_share(path: &str) -> bool {
    // https://contoso.sharepoint.com/:u:/g/personal/…, and the older /personal/… links
    let colon_share = path.len() > 4
        && path.starts_with("/:")
        && path.as_bytes().get(3) == Some(&b':')
        && path.as_bytes().get(4) == Some(&b'/');
    colon_share || path.contains("/personal/") || path.contains("/sites/")
}

async fn onedrive(client: &Client, url: &Url, headers: &HeaderMap) -> Result<Resolved, Problem> {
    let host = url.host_str().unwrap_or_default().to_ascii_lowercase();
    let not_shared = || {
        Problem::Fatal(text!(
            "OneDrive didn't share this file: the link may need a login, have expired, or lead to a folder"
        ))
    };

    // SharePoint and OneDrive for work or school give the file for `download=1`.
    if host.ends_with(".sharepoint.com") {
        let mut direct = url.clone();
        direct.set_fragment(None);
        let kept: Vec<(String, String)> = url
            .query_pairs()
            .filter(|(key, _)| key != "download")
            .map(|(key, value)| (key.into_owned(), value.into_owned()))
            .collect();
        direct
            .query_pairs_mut()
            .clear()
            .extend_pairs(&kept)
            .append_pair("download", "1");
        let response = first_look(client, direct.as_str(), headers).await?;
        if !response.status().is_success() || is_html(&response) || is_sign_in(&response) {
            return Err(not_shared());
        }
        return Ok(Resolved {
            url: direct.into(),
            name: None,
        });
    }

    // Personal OneDrive: the shares API gives the file of any link shared with everyone.
    let scheme = url.scheme();
    let mut link = url.clone();
    link.set_fragment(None);
    let encoded = URL_SAFE_NO_PAD.encode(link.as_str());
    let api = format!("{scheme}://api.onedrive.com/v1.0/shares/u!{encoded}/root/content");
    let response = first_look(client, &api, headers).await?;
    if response.status().is_success() && !is_html(&response) {
        return Ok(Resolved {
            url: api,
            name: None,
        });
    }
    if response.status().is_server_error() {
        return Err(Problem::from_status(response.status(), response.headers()));
    }
    drop(response);

    // Older onedrive.live.com links name the file directly, and its download address is
    // the same with `download` in place of `redir` or `embed`.
    if host == "onedrive.live.com"
        && let Some(direct) = onedrive_live_download(url)
    {
        let response = first_look(client, direct.as_str(), headers).await?;
        if response.status().is_success() && !is_html(&response) {
            return Ok(Resolved {
                url: direct.into(),
                name: None,
            });
        }
    }
    Err(not_shared())
}

fn onedrive_live_download(url: &Url) -> Option<Url> {
    let path = url.path().trim_end_matches('/');
    if !matches!(path, "/redir" | "/embed" | "/download") {
        return None;
    }
    let has = |name: &str| url.query_pairs().any(|(key, _)| key == name);
    if !has("resid") {
        return None;
    }
    let mut direct = url.clone();
    direct.set_path("/download");
    direct.set_fragment(None);
    Some(direct)
}

// ---------------------------------------------------------------------------------------
// MediaFire

/// The key in a MediaFire file link: `/file/KEY/name/file`, `/file/KEY`, `/download/KEY`,
/// `/view/KEY` or `/?KEY`. Folders aren't files.
fn mediafire_key(url: &Url) -> Option<String> {
    let segments: Vec<&str> = url.path_segments()?.filter(|s| !s.is_empty()).collect();
    let key = match segments.as_slice() {
        ["file" | "download" | "view" | "file_premium", key, ..] => (*key).to_owned(),
        [] => url.query()?.split('&').next()?.to_owned(),
        _ => return None,
    };
    let valid = key.len() >= 6 && key.len() <= 40 && key.bytes().all(|b| b.is_ascii_alphanumeric());
    valid.then_some(key)
}

async fn mediafire(client: &Client, url: &Url, headers: &HeaderMap) -> Result<Resolved, Problem> {
    let mut page_url = url.clone();
    page_url.set_fragment(None);
    let response = client
        .get(page_url.as_str())
        .headers(headers.clone())
        .send()
        .await
        .map_err(Problem::from_request)?;

    let final_url = response.url().clone();
    if final_url.path().contains("error.php") || response.status() == StatusCode::NOT_FOUND {
        return Err(Problem::Fatal(text!(
            "MediaFire has no such file: it may have been removed"
        )));
    }
    if !response.status().is_success() {
        return Err(Problem::from_status(response.status(), response.headers()));
    }
    // A file that's no page at all is the file itself.
    if !is_html(&response) {
        return Ok(Resolved {
            url: final_url.into(),
            name: None,
        });
    }
    let page = read_page(response).await?;
    mediafire_page(&page, &final_url)
}

/// Finds the download button on a MediaFire file page. Its address is in `href`, or on
/// newer pages base64-encoded in `data-scrambled-url`.
fn mediafire_page(page: &str, base: &Url) -> Result<Resolved, Problem> {
    let button = find_tag(page, "id=\"downloadButton\"").ok_or_else(|| {
        if page.to_ascii_lowercase().contains("dangerous") {
            Problem::Fatal(text!("MediaFire has blocked this file as dangerous"))
        } else {
            Problem::Fatal(text!("MediaFire showed a page without a download button"))
        }
    })?;

    let from_href = attribute(button, "href")
        .map(|href| decode_entities(&href))
        .filter(|href| href.starts_with("http") || href.starts_with("//"));
    let from_scrambled = || {
        let encoded = attribute(button, "data-scrambled-url")?;
        let bytes = STANDARD.decode(encoded.trim()).ok()?;
        String::from_utf8(bytes).ok()
    };
    let address = from_href.or_else(from_scrambled).ok_or_else(|| {
        Problem::Fatal(text!("MediaFire showed a page without a download button"))
    })?;
    let url = base
        .join(&address)
        .map_err(|error| Problem::Fatal(error.to_string()))?;

    let name = between(page, "<div class=\"filename\">", "</div>")
        .map(|text| decode_entities(text.trim()))
        .filter(|text| !text.is_empty());
    Ok(Resolved {
        url: url.into(),
        name,
    })
}

// ---------------------------------------------------------------------------------------
// Shared helpers

/// Asks for the first byte only, so a file costs nothing and a page comes whole.
async fn first_look(client: &Client, url: &str, headers: &HeaderMap) -> Result<Response, Problem> {
    client
        .get(url)
        .headers(headers.clone())
        .header(RANGE, "bytes=0-0")
        .send()
        .await
        .map_err(Problem::from_request)
}

fn is_html(response: &Response) -> bool {
    remote::text(response.headers(), CONTENT_TYPE).is_some_and(|kind| {
        let kind = kind.to_ascii_lowercase();
        kind.starts_with("text/html") || kind.contains("xhtml")
    })
}

/// The site sent us to its sign-in page.
fn is_sign_in(response: &Response) -> bool {
    let host = response.url().host_str().unwrap_or_default();
    host == "accounts.google.com" || host == "login.live.com" || host == "login.microsoftonline.com"
}

async fn read_page(mut response: Response) -> Result<String, Problem> {
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(Problem::from_request)? {
        data.extend_from_slice(&chunk);
        if data.len() > MAX_PAGE_BYTES {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&data).into_owned())
}

/// A form's address and its hidden fields.
struct Form {
    action: String,
    fields: Vec<(String, String)>,
}

fn find_form(page: &str, id: &str) -> Option<Form> {
    let marker = format!("id=\"{id}\"");
    let at = page.find(&marker)?;
    let start = page[..at].rfind("<form")?;
    let end = page[start..]
        .find("</form>")
        .map_or(page.len(), |end| start + end);
    let form = &page[start..end];
    let open = &form[..form.find('>')? + 1];
    let action = attribute(open, "action").map(|a| decode_entities(&a))?;

    let mut fields = Vec::new();
    let mut rest = form;
    while let Some(index) = rest.find("<input") {
        rest = &rest[index..];
        let close = rest.find('>').unwrap_or(rest.len());
        let tag = &rest[..close];
        rest = &rest[close..];
        if attribute(tag, "type").as_deref() != Some("hidden") {
            continue;
        }
        if let (Some(name), Some(value)) = (attribute(tag, "name"), attribute(tag, "value")) {
            fields.push((decode_entities(&name), decode_entities(&value)));
        }
    }
    Some(Form { action, fields })
}

/// The opening tag holding `marker`.
fn find_tag<'a>(page: &'a str, marker: &str) -> Option<&'a str> {
    let at = page.find(marker)?;
    let start = page[..at].rfind('<')?;
    let end = page[at..].find('>').map_or(page.len(), |end| at + end);
    Some(&page[start..end])
}

/// An attribute's value in a tag, quoted with either kind of quote.
fn attribute(tag: &str, name: &str) -> Option<String> {
    let mut search = 0;
    while let Some(found) = tag[search..].find(name) {
        let at = search + found;
        search = at + name.len();
        let before = tag[..at].chars().next_back();
        if !before.is_some_and(char::is_whitespace) {
            continue;
        }
        let rest = tag[search..].trim_start();
        let Some(rest) = rest.strip_prefix('=') else {
            continue;
        };
        let rest = rest.trim_start();
        let quote = rest.chars().next()?;
        if quote == '"' || quote == '\'' {
            let value = &rest[1..];
            return value.find(quote).map(|end| value[..end].to_owned());
        }
        let end = rest
            .find(|c: char| c.is_whitespace() || c == '>')
            .unwrap_or(rest.len());
        return Some(rest[..end].to_owned());
    }
    None
}

fn between<'a>(text: &'a str, start: &str, end: &str) -> Option<&'a str> {
    let from = text.find(start)? + start.len();
    let to = text[from..].find(end)? + from;
    Some(&text[from..to])
}

fn decode_entities(text: &str) -> String {
    text.replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&#x27;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    #[test]
    fn share_links_are_recognised_by_site() {
        let cases = [
            (
                "https://drive.google.com/file/d/1l_5RK28JRL19wpT22B-DY9We3TVXnnQQ/view?usp=sharing",
                Some(Site::GoogleDrive),
            ),
            (
                "https://drive.google.com/file/u/0/d/1l_5RK28JRL19wpT22B-DY9We3TVXnnQQ/view",
                Some(Site::GoogleDrive),
            ),
            (
                "https://drive.google.com/open?id=1l_5RK28JRL19wpT22B-DY9We3TVXnnQQ",
                Some(Site::GoogleDrive),
            ),
            (
                "https://drive.google.com/uc?id=1l_5RK28JRL19wpT22B-DY9We3TVXnnQQ&export=download",
                Some(Site::GoogleDrive),
            ),
            (
                "https://docs.google.com/document/d/1AbCdEfGhIjKlMnOpQrStUvWxYz0123456789/edit",
                Some(Site::GoogleDrive),
            ),
            (
                "https://drive.google.com/drive/folders/1AbCdEfGhIjKlMnOpQrStUv",
                Some(Site::GoogleDrive),
            ),
            ("https://drive.google.com/drive/my-drive", None),
            (
                "https://www.dropbox.com/scl/fi/abc123/report.pdf?rlkey=xyz&dl=0",
                Some(Site::Dropbox),
            ),
            (
                "https://www.dropbox.com/s/abc123/photo.jpg?dl=0",
                Some(Site::Dropbox),
            ),
            ("https://www.dropbox.com/home", None),
            ("https://dl.dropboxusercontent.com/s/abc123/photo.jpg", None),
            ("https://1drv.ms/u/s!AbCdEf?e=xyz", Some(Site::OneDrive)),
            (
                "https://1drv.ms/u/c/0123456789abcdef/EaBcDeF",
                Some(Site::OneDrive),
            ),
            (
                "https://contoso-my.sharepoint.com/:u:/g/personal/jo_contoso_com/EaBc?e=x",
                Some(Site::OneDrive),
            ),
            ("https://contoso.sharepoint.com/", None),
            (
                "https://www.mediafire.com/file/abcdef123456/setup.zip/file",
                Some(Site::MediaFire),
            ),
            (
                "https://www.mediafire.com/?abcdef123456",
                Some(Site::MediaFire),
            ),
            ("https://www.mediafire.com/folder/abcdef123456/stuff", None),
            (
                "https://example.com/file/d/1l_5RK28JRL19wpT22B-DY9We3TVXnnQQ/view",
                None,
            ),
            (
                "ftp://drive.google.com/file/d/1l_5RK28JRL19wpT22B-DY9We3TVXnnQQ/view",
                None,
            ),
        ];
        for (address, expected) in cases {
            assert_eq!(site_of(address), expected, "{address}");
        }
    }

    #[test]
    fn google_docs_files_are_saved_as_office_files() {
        let target = drive_target(&url(
            "https://docs.google.com/spreadsheets/d/1AbCdEfGhIjKlMnOpQrStUvWxYz/edit#gid=0",
        ));
        assert_eq!(
            target,
            Some(DriveTarget::Document {
                kind: "spreadsheets",
                id: "1AbCdEfGhIjKlMnOpQrStUvWxYz".to_owned()
            })
        );
    }

    /// Google Drive's real warning page, as it was on 2026-11-26, cut down to its form.
    const DRIVE_WARNING: &str = r#"<!DOCTYPE html><html><head><title>Google Drive - Virus scan warning</title></head><body><div class="uc-main"><div id="uc-text"><p class="uc-warning-caption">Google Drive can't scan this file for viruses.</p><p class="uc-warning-subcaption"><span class="uc-name-size"><a href="/open?id=1l_5RK28JRL19wpT22B-DY9We3TVXnnQQ">fcn8s_from_caffe.npz</a> (476M)</span> is too large for Google to scan for viruses. Would you still like to download this file?</p><form id="download-form" action="https://drive.usercontent.google.com/download" method="get"><input type="submit" id="uc-download-link" class="goog-inline-block jfk-button jfk-button-action" value="Download anyway"/><input type="hidden" name="id" value="1l_5RK28JRL19wpT22B-DY9We3TVXnnQQ"><input type="hidden" name="export" value="download"><input type="hidden" name="confirm" value="t"><input type="hidden" name="uuid" value="6686c602-0855-447c-955d-d9cf969b5315"></form></div></div></body></html>"#;

    #[test]
    fn the_virus_scan_warning_leads_to_the_file() {
        let base = url("https://drive.usercontent.google.com/download?id=x&export=download");
        let resolved = drive_page(DRIVE_WARNING, &base).unwrap();
        assert_eq!(
            resolved.url,
            "https://drive.usercontent.google.com/download?id=1l_5RK28JRL19wpT22B-DY9We3TVXnnQQ&export=download&confirm=t&uuid=6686c602-0855-447c-955d-d9cf969b5315"
        );
        assert_eq!(resolved.name.as_deref(), Some("fcn8s_from_caffe.npz"));
    }

    #[test]
    fn a_drive_file_over_its_quota_is_reported_not_worked_around() {
        let page = "<html><body><p>Sorry, you can't view or download this file at this time.</p><p>Too many users have viewed or downloaded this file recently.</p></body></html>";
        let base = url("https://drive.usercontent.google.com/download?id=x");
        let Err(Problem::Fatal(reason)) = drive_page(page, &base) else {
            panic!("expected a fatal problem");
        };
        assert!(reason.contains("too many people"), "{reason}");
    }

    #[test]
    fn dropbox_links_ask_for_the_file() {
        let direct = dropbox_direct(&url(
            "https://www.dropbox.com/scl/fi/abc123/report.pdf?rlkey=xyz&dl=0#top",
        ));
        assert_eq!(
            direct.as_str(),
            "https://www.dropbox.com/scl/fi/abc123/report.pdf?rlkey=xyz&dl=1"
        );
    }

    #[test]
    fn old_onedrive_links_have_a_download_address() {
        let direct = onedrive_live_download(&url(
            "https://onedrive.live.com/redir?resid=ABC!123&authkey=!xyz",
        ))
        .unwrap();
        assert_eq!(
            direct.as_str(),
            "https://onedrive.live.com/download?resid=ABC!123&authkey=!xyz"
        );
        assert!(onedrive_live_download(&url("https://onedrive.live.com/?id=abc")).is_none());
    }

    #[test]
    fn the_mediafire_button_is_found_plain_or_scrambled() {
        let base = url("https://www.mediafire.com/file/abcdef123456/setup.zip/file");
        let plain = r#"<div class="filename">setup.zip</div><a class="input popsok" aria-label="Download file" href="https://download1234.mediafire.com/abc/abcdef123456/setup.zip" id="downloadButton">Download (2MB)</a>"#;
        let resolved = mediafire_page(plain, &base).unwrap();
        assert_eq!(
            resolved.url,
            "https://download1234.mediafire.com/abc/abcdef123456/setup.zip"
        );
        assert_eq!(resolved.name.as_deref(), Some("setup.zip"));

        let hidden = STANDARD.encode("https://download9.mediafire.com/x/abcdef123456/setup.zip");
        let scrambled = format!(
            r#"<a class="input popsok" href="javascript:void(0)" data-scrambled-url="{hidden}" id="downloadButton">Download</a>"#
        );
        let resolved = mediafire_page(&scrambled, &base).unwrap();
        assert_eq!(
            resolved.url,
            "https://download9.mediafire.com/x/abcdef123456/setup.zip"
        );

        assert!(mediafire_page("<html>nothing here</html>", &base).is_err());
    }

    #[test]
    fn attributes_are_read_whichever_quotes_they_use() {
        let tag = r#"<input type='hidden' name="uuid" value=abc data-value="no">"#;
        assert_eq!(attribute(tag, "type").as_deref(), Some("hidden"));
        assert_eq!(attribute(tag, "value").as_deref(), Some("abc"));
        assert_eq!(attribute(tag, "name").as_deref(), Some("uuid"));
    }
}
