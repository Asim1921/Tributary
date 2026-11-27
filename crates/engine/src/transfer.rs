//! Moves bytes from the network to the file: several connections when the server
//! supports ranges, one otherwise.

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use reqwest::header::{ETAG, HeaderMap, IF_RANGE, RANGE};
use reqwest::{Client, RequestBuilder, Response, StatusCode};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::auth::Authenticator;
use crate::disk::PartFile;
use crate::ftp::{FtpBody, FtpTarget};
use crate::limits::Limits;
use crate::remote::{ContentRange, LOGIN_NEEDED, Problem, authorize, text};
use crate::segments::{Claim, SegmentMap};

/// How long to wait for the end of a response so its connection can be used again.
const REUSE_WAIT: Duration = Duration::from_millis(200);

/// Data is gathered to this size first, because network reads are far smaller than
/// what's efficient to hand to a disk.
const WRITE_BUFFER_BYTES: usize = 1 << 20;

/// How persistent to be. On a segmented download, progress that was kept resets the count.
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    /// Failures in a row before giving up.
    pub attempts: u32,
    pub base_delay: Duration,
    pub max_delay: Duration,
}

impl RetryPolicy {
    /// Doubles after each failure, up to `max_delay`. `failures` starts at 1.
    pub fn delay(&self, failures: u32) -> Duration {
        self.base_delay
            .saturating_mul(1u32 << failures.saturating_sub(1).min(16))
            .min(self.max_delay)
    }
}

/// How a transfer ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Ended {
    Finished,
    Stopped,
    Changed,
    Failed(String),
}

/// One run of one download, shared by its connections.
pub struct Job {
    pub client: Client,
    pub url: String,
    pub headers: HeaderMap,
    pub if_range: Option<String>,
    pub etag: Option<String>,
    pub size: Option<u64>,
    pub file: Arc<PartFile>,
    /// Unused when the server doesn't support ranges.
    pub map: Mutex<SegmentMap>,
    /// Bytes written so far, for progress reports.
    pub transferred: AtomicU64,
    pub stop: CancellationToken,
    pub policy: RetryPolicy,
    /// Shared by every download.
    pub limits: Arc<Limits>,
    pub auth: Option<Arc<Authenticator>>,
    /// Set for an FTP download.
    pub ftp: Option<FtpTarget>,
    /// Other servers with the same file, which take some of the parts.
    pub mirrors: Vec<Mirror>,
    /// Decrypts what arrives, for a file a share site sends encrypted.
    pub cipher: Option<crate::share::Cipher>,
    /// Connections open to the download's own address.
    pub main_active: AtomicUsize,
}

/// Another server with the same file. One that fails, or turns out to hold a different
/// file, is dropped for the rest of the run, and its parts go back to the others.
pub struct Mirror {
    pub url: String,
    /// What's sent to it. Cookies and logins only go to the download's own host.
    pub headers: HeaderMap,
    active: AtomicUsize,
    dropped: AtomicBool,
}

impl Mirror {
    pub fn new(url: String, headers: HeaderMap) -> Self {
        Self {
            url,
            headers,
            active: AtomicUsize::new(0),
            dropped: AtomicBool::new(false),
        }
    }

    pub fn dropped(&self) -> bool {
        self.dropped.load(Ordering::Relaxed)
    }
}

/// Where one connection is fetching from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Source {
    Main,
    Mirror(usize),
}

/// Holds a connection's place at its source, so the busiest source gets fewer new ones.
struct InUse<'a> {
    job: &'a Job,
    source: Source,
}

impl Drop for InUse<'_> {
    fn drop(&mut self) {
        match self.source {
            Source::Main => self.job.main_active.fetch_sub(1, Ordering::Relaxed),
            Source::Mirror(index) => self.job.mirrors[index]
                .active
                .fetch_sub(1, Ordering::Relaxed),
        };
    }
}

/// The bytes of a file arriving from a server.
enum Body {
    Http(Response),
    Ftp(Box<FtpBody>),
}

impl Body {
    async fn next(&mut self) -> Result<Option<Bytes>, Problem> {
        match self {
            Self::Http(response) => response.chunk().await.map_err(Problem::from_request),
            Self::Ftp(body) => body.next().await,
        }
    }

    /// Reads to the end of a response that has delivered everything, because a
    /// connection can only be reused once its response is finished.
    async fn finish(&mut self) {
        if let Self::Http(response) = self {
            let _ = tokio::time::timeout(REUSE_WAIT, response.chunk()).await;
        }
    }
}

impl Job {
    pub fn map(&self) -> MutexGuard<'_, SegmentMap> {
        self.map.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The source with the fewest connections now. The download's own address wins a tie.
    fn pick(&self) -> InUse<'_> {
        let main = self.main_active.load(Ordering::Relaxed);
        let quietest = self
            .mirrors
            .iter()
            .enumerate()
            .filter(|(_, mirror)| !mirror.dropped())
            .min_by_key(|(_, mirror)| mirror.active.load(Ordering::Relaxed));
        let source = match quietest {
            Some((index, mirror)) if mirror.active.load(Ordering::Relaxed) < main => {
                mirror.active.fetch_add(1, Ordering::Relaxed);
                Source::Mirror(index)
            }
            _ => {
                self.main_active.fetch_add(1, Ordering::Relaxed);
                Source::Main
            }
        };
        InUse { job: self, source }
    }

    async fn send(&self, request: RequestBuilder) -> Result<Response, Problem> {
        tokio::select! {
            () = self.stop.cancelled() => Err(Problem::Stopped),
            response = request.send() => response.map_err(Problem::from_request),
        }
    }

    /// Waits before a retry. Returns false if stopped meanwhile.
    async fn wait(&self, delay: Duration) -> bool {
        tokio::select! {
            () = self.stop.cancelled() => false,
            () = tokio::time::sleep(delay) => true,
        }
    }

    /// Counts received bytes against the limits, waiting if needed. Not reading is
    /// what slows the server down. Returns false if stopped meanwhile.
    async fn throttle(&self, bytes: usize) -> bool {
        let wait = self.limits.charge(bytes as u64);
        wait.is_zero() || self.wait(wait).await
    }

    /// Writes out `buffer` at `offset`, off the async threads, leaving it empty.
    async fn write(&self, buffer: &mut Vec<u8>, offset: u64) -> Result<(), Problem> {
        let file = Arc::clone(&self.file);
        let mut data = std::mem::take(buffer);
        let count = data.len() as u64;
        let cipher = self.cipher;

        let result = tokio::task::spawn_blocking(move || {
            // Decrypted by its place in the file, so pieces can arrive in any order.
            if let Some(cipher) = cipher {
                cipher.apply(&mut data, offset);
            }
            let written = file.write_at(&data, offset);
            (written, data)
        })
        .await;

        let (written, data) =
            result.map_err(|error| Problem::Fatal(text!("disk write stopped: {error}")))?;
        written.map_err(|error| Problem::Fatal(text!("could not write the file: {error}")))?;

        *buffer = data;
        buffer.clear();
        self.transferred.fetch_add(count, Ordering::Relaxed);
        Ok(())
    }
}

/// Runs up to `connections` connections until the file is complete or something stops it.
pub async fn run_segments(job: Arc<Job>, connections: usize) -> Ended {
    let mut workers = JoinSet::new();
    for _ in 0..connections.max(1) {
        workers.spawn(worker(Arc::clone(&job)));
    }

    let mut first_problem = None;
    while let Some(joined) = workers.join_next().await {
        let ended = joined.unwrap_or_else(|error| Ended::Failed(format!("{error}")));
        if ended != Ended::Finished && first_problem.is_none() {
            first_problem = Some(ended);
            job.stop.cancel();
        }
    }

    if job.map().is_complete() {
        return Ended::Finished;
    }
    first_problem.unwrap_or_else(|| Ended::Failed(text!("the transfer ended early")))
}

/// One connection: takes work until none is left.
async fn worker(job: Arc<Job>) -> Ended {
    let mut failures = 0;

    loop {
        if job.stop.is_cancelled() {
            return Ended::Stopped;
        }
        let Some(claim) = job.map().claim() else {
            return Ended::Finished;
        };

        let before = job.map().written(claim.index);
        let result = fetch_segment(&job, claim).await;
        let (progressed, others_active) = {
            let mut map = job.map();
            let progressed = map.written(claim.index) > before;
            map.release(claim.index);
            (progressed, map.has_owners())
        };

        match result {
            Ok(()) => failures = 0,
            Err(Problem::Stopped) => return Ended::Stopped,
            Err(Problem::Changed) => return Ended::Changed,
            Err(Problem::Fatal(reason)) => return Ended::Failed(reason),
            Err(Problem::LoginRequired { .. }) => {
                return Ended::Failed(LOGIN_NEEDED.to_owned());
            }
            Err(Problem::Retry { reason, wait }) => {
                failures = if progressed { 1 } else { failures + 1 };
                if failures > job.policy.attempts {
                    // Some servers cap connections per client. Leaving quietly lets
                    // the connections that do work finish this part later. Only the
                    // last one reports failure.
                    return if others_active {
                        Ended::Finished
                    } else {
                        Ended::Failed(reason)
                    };
                }
                if !job.wait(wait.unwrap_or(job.policy.delay(failures))).await {
                    return Ended::Stopped;
                }
            }
        }
    }
}

/// Opens one part of the file, by whichever protocol it uses, from the download's own
/// address or a mirror.
async fn open_range(job: &Job, claim: Claim) -> Result<(Body, Option<InUse<'_>>), Problem> {
    if let Some(target) = &job.ftp {
        let opening = FtpBody::open(target, claim.from);
        return tokio::select! {
            () = job.stop.cancelled() => Err(Problem::Stopped),
            body = opening => Ok((Body::Ftp(Box::new(body?)), None)),
        };
    }

    let in_use = job.pick();
    if let Source::Mirror(index) = in_use.source {
        let mirror = &job.mirrors[index];
        let request = job
            .client
            .get(&mirror.url)
            .headers(mirror.headers.clone())
            .header(RANGE, format!("bytes={}-{}", claim.from, claim.end - 1));
        // A mirror that can't serve the part is dropped; another source takes it.
        let checked = match job.send(request).await {
            Ok(response) => check_mirror(job, &response, claim).map(|()| response),
            Err(Problem::Stopped) => return Err(Problem::Stopped),
            Err(problem) => Err(problem_reason(&problem)),
        };
        return match checked {
            Ok(response) => Ok((Body::Http(response), Some(in_use))),
            Err(reason) => {
                mirror.dropped.store(true, Ordering::Relaxed);
                Err(Problem::retry(format!("a mirror was left out: {reason}")))
            }
        };
    }

    let mut request = job
        .client
        .get(&job.url)
        .headers(job.headers.clone())
        .header(RANGE, format!("bytes={}-{}", claim.from, claim.end - 1));
    if let Some(validator) = &job.if_range {
        request = request.header(IF_RANGE, validator);
    }
    let request = authorize(request, job.auth.as_deref(), &job.url);

    let response = job.send(request).await?;
    check_partial(job, &response, claim)?;
    Ok((Body::Http(response), Some(in_use)))
}

/// Whether a mirror's answer is the part asked for, of a file the same size. A mirror's
/// own validators mean nothing here, since they come from another server.
fn check_mirror(job: &Job, response: &Response, claim: Claim) -> Result<(), String> {
    if response.status() != StatusCode::PARTIAL_CONTENT {
        return Err(text!("it answered {status}", status = response.status()));
    }
    let range = ContentRange::from_headers(response.headers()).ok_or(en!("it gave no range"))?;
    if range.total != job.size {
        return Err(text!("its file is a different size"));
    }
    if range.start != Some(claim.from) {
        return Err(text!("it sent a different part"));
    }
    Ok(())
}

fn problem_reason(problem: &Problem) -> String {
    match problem {
        Problem::Retry { reason, .. } | Problem::Fatal(reason) => reason.clone(),
        Problem::LoginRequired { .. } => text!("it wants a login"),
        Problem::Changed => text!("its file changed"),
        Problem::Stopped => "stopped".to_owned(),
    }
}

async fn fetch_segment(job: &Job, claim: Claim) -> Result<(), Problem> {
    // The place at the source is held while the part arrives.
    let (mut body, _in_use) = open_range(job, claim).await?;

    let mut buffer = Vec::with_capacity(WRITE_BUFFER_BYTES);
    let mut position = claim.from;

    loop {
        let next = tokio::select! {
            () = job.stop.cancelled() => {
                flush(job, claim, &mut buffer, &mut position).await?;
                return Err(Problem::Stopped);
            }
            next = body.next() => next,
        };

        match next {
            Ok(Some(bytes)) => {
                let (taken, done) = {
                    let mut map = job.map();
                    let taken = map.accept(claim.index, bytes.len());
                    (taken, map.unfetched(claim.index) == 0)
                };
                buffer.extend_from_slice(&bytes[..taken]);

                if done || buffer.len() >= WRITE_BUFFER_BYTES {
                    flush(job, claim, &mut buffer, &mut position).await?;
                }
                // Before the `done` check, so a segment's last bytes count as well.
                let allowed = job.throttle(taken).await;
                if done {
                    if taken == bytes.len() {
                        body.finish().await;
                    }
                    return Ok(());
                }
                if !allowed {
                    flush(job, claim, &mut buffer, &mut position).await?;
                    return Err(Problem::Stopped);
                }
            }
            Ok(None) => {
                flush(job, claim, &mut buffer, &mut position).await?;
                return Err(Problem::retry(en!("the server ended the response early")));
            }
            Err(problem) => {
                // Bytes that did arrive are good, so keep them.
                flush(job, claim, &mut buffer, &mut position).await?;
                return Err(problem);
            }
        }
    }
}

async fn flush(
    job: &Job,
    claim: Claim,
    buffer: &mut Vec<u8>,
    position: &mut u64,
) -> Result<(), Problem> {
    let count = buffer.len() as u64;
    if count == 0 {
        return Ok(());
    }
    job.write(buffer, *position).await?;
    job.map().commit(claim.index, count);
    *position += count;
    Ok(())
}

/// Confirms a response really is the requested part of the same file.
fn check_partial(job: &Job, response: &Response, claim: Claim) -> Result<(), Problem> {
    match response.status() {
        StatusCode::PARTIAL_CONTENT => {}
        // A Digest nonce can expire during a long download. With a fresh one from the
        // server, the login still works, so this connection only needs another try.
        StatusCode::UNAUTHORIZED => {
            let problem = Problem::from_status(StatusCode::UNAUTHORIZED, response.headers());
            return match (&job.auth, problem) {
                (
                    Some(auth),
                    Problem::LoginRequired {
                        challenge: Some(fresh),
                    },
                ) => {
                    auth.renew(fresh);
                    Err(Problem::retry(en!("the login needs renewing")))
                }
                (_, problem) => Err(problem),
            };
        }
        // A whole file, or a range past the end, means the plan no longer fits the
        // server. That's what `If-Range` answers when the file has changed.
        StatusCode::OK | StatusCode::RANGE_NOT_SATISFIABLE => return Err(Problem::Changed),
        status => return Err(Problem::from_status(status, response.headers())),
    }

    let headers = response.headers();
    if let (Some(current), Some(expected)) = (text(headers, ETAG), &job.etag)
        && current != *expected
    {
        return Err(Problem::Changed);
    }

    let Some(range) = ContentRange::from_headers(headers) else {
        return Err(Problem::retry(en!(
            "the server sent no usable Content-Range"
        )));
    };
    if range.total.is_some() && range.total != job.size {
        return Err(Problem::Changed);
    }
    if range.start != Some(claim.from) {
        return Err(Problem::retry(en!("the server sent a different range")));
    }
    Ok(())
}

/// Fetches the file on one connection. Any failure restarts from the beginning,
/// because the server can't send just the missing part.
pub async fn run_stream(job: Arc<Job>) -> Ended {
    let mut failures = 0;

    loop {
        job.transferred.store(0, Ordering::Relaxed);

        match fetch_whole(&job).await {
            Ok(()) => return Ended::Finished,
            Err(Problem::Stopped) => return Ended::Stopped,
            Err(Problem::Changed) => return Ended::Changed,
            Err(Problem::Fatal(reason)) => return Ended::Failed(reason),
            Err(Problem::LoginRequired { .. }) => {
                return Ended::Failed(LOGIN_NEEDED.to_owned());
            }
            Err(Problem::Retry { reason, wait }) => {
                // Unlike with segments, nothing survives a failed attempt, so bytes
                // fetched during one are not progress. Counting them as progress
                // would retry forever against a server that always cuts off.
                failures += 1;
                if failures > job.policy.attempts {
                    return Ended::Failed(reason);
                }
                if !job.wait(wait.unwrap_or(job.policy.delay(failures))).await {
                    return Ended::Stopped;
                }
            }
        }
    }
}

/// Opens the whole file, by whichever protocol it uses.
async fn open_whole(job: &Job) -> Result<Body, Problem> {
    if let Some(target) = &job.ftp {
        let opening = FtpBody::open(target, 0);
        return tokio::select! {
            () = job.stop.cancelled() => Err(Problem::Stopped),
            body = opening => Ok(Body::Ftp(Box::new(body?))),
        };
    }

    let request = job.client.get(&job.url).headers(job.headers.clone());
    let request = authorize(request, job.auth.as_deref(), &job.url);
    let response = job.send(request).await?;
    if response.status() != StatusCode::OK {
        return Err(Problem::from_status(response.status(), response.headers()));
    }
    Ok(Body::Http(response))
}

async fn fetch_whole(job: &Job) -> Result<(), Problem> {
    let mut body = open_whole(job).await?;

    let mut buffer = Vec::with_capacity(WRITE_BUFFER_BYTES);
    let mut position = 0;

    loop {
        let next = tokio::select! {
            () = job.stop.cancelled() => return Err(Problem::Stopped),
            next = body.next() => next,
        };

        match next? {
            Some(bytes) => {
                buffer.extend_from_slice(&bytes);
                if buffer.len() >= WRITE_BUFFER_BYTES {
                    let count = buffer.len() as u64;
                    job.write(&mut buffer, position).await?;
                    position += count;
                }
                if !job.throttle(bytes.len()).await {
                    return Err(Problem::Stopped);
                }
            }
            None => break,
        }
    }

    let count = buffer.len() as u64;
    job.write(&mut buffer, position).await?;
    position += count;

    if job.size.is_some_and(|size| size != position) {
        return Err(Problem::retry(en!("the server ended the response early")));
    }
    job.file
        .set_len(position)
        .map_err(|error| Problem::Fatal(text!("could not write the file: {error}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delays_double_up_to_the_limit() {
        let policy = RetryPolicy {
            attempts: 5,
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(10),
        };

        let delays: Vec<u64> = (1..=6).map(|n| policy.delay(n).as_secs()).collect();
        assert_eq!(delays, [1, 2, 4, 8, 10, 10]);
    }

    #[test]
    fn huge_failure_counts_do_not_overflow() {
        let policy = RetryPolicy {
            attempts: 5,
            base_delay: Duration::from_secs(1),
            max_delay: Duration::from_secs(10),
        };
        assert_eq!(policy.delay(u32::MAX), Duration::from_secs(10));
    }
}
