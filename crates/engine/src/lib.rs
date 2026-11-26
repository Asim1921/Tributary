//! Segmented, resumable HTTP downloads. Windows only.
//!
//! A download is split across several connections. Progress is saved to SQLite
//! only after the matching data has been flushed to disk, so after a crash the
//! database never claims bytes the file doesn't have.

/// English for the user, as `format!`, marked so the app's check finds its translations
/// (`ui/src/locales`). The window says it in the user's language.
macro_rules! text {
    ($($arguments:tt)*) => {
        format!($($arguments)*)
    };
}

/// English for the user as a plain `&'static str`, marked like `text!`.
macro_rules! en {
    ($text:literal) => {
        $text
    };
}

mod auth;
pub mod checksum;
mod disk;
mod engine;
mod error;
mod ftp;
mod limits;
pub mod metalink;
pub mod name;
mod parts;
mod remote;
mod scheduler;
pub mod segments;
pub mod share;
mod store;
mod transfer;
mod wildcard;

pub use auth::Login;
pub use checksum::Checksum;
pub use disk::{copy_mark, mark_from_internet};
pub use engine::{
    Config, DownloadEdit, Engine, Event, FetchedPage, FileInfo, ManualProxy, NetworkOptions,
    NewDownload, PreviewFile, ProxyMode, QueueInfo, ServerLimit,
};
pub use error::Error;
pub use limits::Quota;
pub use remote::LOGIN_NEEDED;
pub use scheduler::{EVERY_DAY, Moment, Queue, QueueId, QueueKind, RETRY_DELAY_SECONDS};
pub use store::{Download, DownloadId, State};
pub use transfer::RetryPolicy;
pub use wildcard::wildcard_match;
