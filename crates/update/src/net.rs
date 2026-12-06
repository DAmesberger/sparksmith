//! The network an update uses: two functions, so tests serve files instead,
//! and [`github`], which makes the real ones on `ureq`.
//!
//! Every request carries the same anonymous headers ([`crate::USER_AGENT`])
//! and nothing about the person; a download follows only links under
//! [`crate::DOWNLOAD_PREFIX`] (GitHub redirects them to its file host).

use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use ureq::ResponseExt;

/// Why a request failed. Automatic checks never show it; Check now does.
#[derive(Clone, Debug, PartialEq)]
pub enum FetchError {
    /// GitHub answered with its rate limit: no request for this many seconds.
    RateLimited { retry_after_s: u64 },
    /// Offline, timed out, a bad answer…
    Failed(String),
}

impl std::fmt::Display for FetchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FetchError::RateLimited { retry_after_s } => write!(
                f,
                "GitHub's limit for checks was reached; try again in {} min",
                retry_after_s.div_ceil(60).max(1)
            ),
            FetchError::Failed(why) => f.write_str(why),
        }
    }
}

impl std::error::Error for FetchError {}

/// An HTTPS GET: the body of a 200 answer, at most `limit` bytes, or why not.
pub type Get = Arc<dyn Fn(&str, usize) -> Result<Vec<u8>, FetchError> + Send + Sync>;

/// An HTTPS download to a file, calling `progress(done, total)` as it goes;
/// it stops when that returns false.
pub type Download = Arc<
    dyn Fn(&str, &Path, &dyn Fn(u64, Option<u64>) -> bool) -> Result<(), FetchError> + Send + Sync,
>;

/// How long GitHub may stay silent before a request is given up.
const SILENCE: Duration = Duration::from_secs(15);
/// Redirects followed (GitHub sends a download once to its file host).
const MAX_REDIRECTS: u32 = 3;
/// The hosts an answer may come from, after redirects: the API, the
/// releases and GitHub's file hosts for release assets.
const HOSTS: [&str; 4] = [
    "api.github.com",
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
];

/// A request goes only to this project's releases: the list, or one of its
/// assets.
fn may_ask(url: &str) -> bool {
    url == crate::RELEASES_API || url.starts_with(crate::DOWNLOAD_PREFIX)
}

/// The answer came, after redirects, over HTTPS from one of GitHub's hosts.
fn answered_by_github(uri: &ureq::http::Uri) -> bool {
    uri.scheme_str() == Some("https") && uri.host().is_some_and(|h| HOSTS.contains(&h))
}

/// The real network: GitHub over HTTPS (rustls, the bundled roots), with
/// the anonymous headers.
pub fn github() -> (Get, Download) {
    let agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_connect(Some(SILENCE))
        .timeout_resolve(Some(SILENCE))
        .timeout_per_read(Some(SILENCE))
        .timeout_per_write(Some(SILENCE))
        .user_agent(crate::USER_AGENT)
        .https_only(true)
        .max_redirects(MAX_REDIRECTS)
        .build()
        .new_agent();
    let for_get = agent.clone();
    let get: Get = Arc::new(move |url: &str, limit: usize| get_with(&for_get, url, limit));
    let download: Download = Arc::new(
        move |url: &str, to: &Path, progress: &dyn Fn(u64, Option<u64>) -> bool| {
            download_with(&agent, url, to, progress)
        },
    );
    (get, download)
}

fn get_with(agent: &ureq::Agent, url: &str, limit: usize) -> Result<Vec<u8>, FetchError> {
    if !may_ask(url) {
        return Err(FetchError::Failed(format!(
            "{url} is not a link of this project's releases"
        )));
    }
    let mut response = agent
        .get(url)
        .header("accept", "application/vnd.github+json")
        .header("x-github-api-version", "2022-11-28")
        .call()
        .map_err(|e| FetchError::Failed(format!("GitHub could not be reached: {e}")))?;
    if !answered_by_github(response.get_uri()) {
        return Err(FetchError::Failed(format!(
            "the answer came from {}, not GitHub",
            response.get_uri()
        )));
    }
    let status = response.status().as_u16();
    if let Some(wait) = rate_limit(status, response.headers()) {
        return Err(FetchError::RateLimited {
            retry_after_s: wait,
        });
    }
    if status != 200 {
        return Err(FetchError::Failed(format!("GitHub answered {status}")));
    }
    response
        .body_mut()
        .with_config()
        .limit(limit as u64)
        .read_to_vec()
        .map_err(|e| FetchError::Failed(format!("GitHub's answer could not be read: {e}")))
}

/// The wait GitHub asks for, when its answer is a rate limit: 403 or 429
/// with `retry-after`, or with no requests left before `x-ratelimit-reset`.
fn rate_limit(status: u16, headers: &ureq::http::HeaderMap) -> Option<u64> {
    if status != 403 && status != 429 {
        return None;
    }
    let number = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.trim().parse::<u64>().ok())
    };
    if let Some(after) = number("retry-after") {
        return Some(after);
    }
    if number("x-ratelimit-remaining") == Some(0) {
        let reset = number("x-ratelimit-reset")?;
        let now = crate::memo::unix_now() as u64;
        return Some(reset.saturating_sub(now).max(60));
    }
    (status == 429).then_some(60)
}

fn download_with(
    agent: &ureq::Agent,
    url: &str,
    to: &Path,
    progress: &dyn Fn(u64, Option<u64>) -> bool,
) -> Result<(), FetchError> {
    if !url.starts_with(crate::DOWNLOAD_PREFIX) {
        return Err(FetchError::Failed(format!(
            "{url} is not a link of this project's releases"
        )));
    }
    let mut response = agent
        .get(url)
        .call()
        .map_err(|e| FetchError::Failed(format!("the download could not start: {e}")))?;
    if !answered_by_github(response.get_uri()) {
        return Err(FetchError::Failed(format!(
            "the download came from {}, not GitHub",
            response.get_uri()
        )));
    }
    let status = response.status().as_u16();
    if status != 200 {
        return Err(FetchError::Failed(format!(
            "the download answered {status}"
        )));
    }
    let total = response
        .headers()
        .get("content-length")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok());
    let mut reader = response
        .body_mut()
        .with_config()
        .limit(crate::install::MAX_PACKAGE + 1)
        .reader();
    let mut file = std::fs::File::create(to)
        .map_err(|e| FetchError::Failed(format!("{}: {e}", to.display())))?;
    let mut buffer = vec![0u8; 1 << 16];
    let mut done = 0u64;
    loop {
        if !progress(done, total) {
            return Err(FetchError::Failed("cancelled".into()));
        }
        let n = reader
            .read(&mut buffer)
            .map_err(|e| FetchError::Failed(format!("the download stopped: {e}")))?;
        if n == 0 {
            break;
        }
        file.write_all(buffer.get(..n).unwrap_or_default())
            .map_err(|e| FetchError::Failed(format!("{}: {e}", to.display())))?;
        done = done.saturating_add(n as u64);
    }
    file.flush()
        .map_err(|e| FetchError::Failed(format!("{}: {e}", to.display())))?;
    file.sync_all()
        .map_err(|e| FetchError::Failed(format!("{}: {e}", to.display())))?;
    progress(done, total);
    Ok(())
}

/// A `Get` and a `Download` that read local files: the URL's last path part
/// is a file name in `dir` (the GitHub answer is `releases.json`). For tests
/// and for `SPARKSMITH_UPDATE_FEED`.
pub fn files(dir: &Path) -> (Get, Download) {
    let read_dir = dir.to_path_buf();
    let copy_dir = dir.to_path_buf();
    let name = |url: &str| -> String {
        if url.starts_with("https://api.github.com/") {
            "releases.json".into()
        } else {
            url.rsplit('/').next().unwrap_or_default().to_string()
        }
    };
    let get: Get = Arc::new(move |url: &str, limit: usize| {
        let path = read_dir.join(name(url));
        let mut body = Vec::new();
        std::fs::File::open(&path)
            .and_then(|f| f.take(limit as u64).read_to_end(&mut body))
            .map_err(|e| FetchError::Failed(format!("{}: {e}", path.display())))?;
        Ok(body)
    });
    let download: Download = Arc::new(
        move |url: &str, to: &Path, progress: &dyn Fn(u64, Option<u64>) -> bool| {
            let from = copy_dir.join(name(url));
            let total = std::fs::metadata(&from).map(|m| m.len()).ok();
            let mut input = std::fs::File::open(&from)
                .map_err(|e| FetchError::Failed(format!("{}: {e}", from.display())))?;
            let mut output = std::fs::File::create(to)
                .map_err(|e| FetchError::Failed(format!("{}: {e}", to.display())))?;
            let mut buffer = vec![0u8; 1 << 16];
            let mut done = 0u64;
            loop {
                if !progress(done, total) {
                    return Err(FetchError::Failed("cancelled".into()));
                }
                let n = input
                    .read(&mut buffer)
                    .map_err(|e| FetchError::Failed(e.to_string()))?;
                if n == 0 {
                    break;
                }
                output
                    .write_all(buffer.get(..n).unwrap_or_default())
                    .map_err(|e| FetchError::Failed(e.to_string()))?;
                done = done.saturating_add(n as u64);
            }
            progress(done, total);
            Ok(())
        },
    );
    (get, download)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &str)]) -> ureq::http::HeaderMap {
        let mut map = ureq::http::HeaderMap::new();
        for (k, v) in pairs {
            if let Ok(value) = ureq::http::HeaderValue::from_str(v) {
                map.insert(*k, value);
            }
        }
        map
    }

    #[test]
    fn only_the_project_s_releases_are_asked_and_only_github_answers()
    -> Result<(), Box<dyn std::error::Error>> {
        assert!(may_ask(crate::RELEASES_API));
        assert!(may_ask(&format!(
            "{}v1/SHA256SUMS.txt",
            crate::DOWNLOAD_PREFIX
        )));
        assert!(!may_ask(
            "https://api.github.com/repos/someone/else/releases"
        ));
        assert!(!may_ask("https://example.com/SHA256SUMS.txt"));
        let uri = |s: &str| s.parse::<ureq::http::Uri>();
        assert!(answered_by_github(&uri(
            "https://objects.githubusercontent.com/x"
        )?));
        assert!(answered_by_github(&uri("https://api.github.com/repos")?));
        // A redirect to another host, or to plain HTTP, is refused.
        assert!(!answered_by_github(&uri("https://evil.example/x")?));
        assert!(!answered_by_github(&uri("http://github.com/x")?));
        assert!(!answered_by_github(&uri(
            "https://github.com.evil.example/x"
        )?));
        Ok(())
    }

    #[test]
    fn github_s_rate_limit_answers_give_their_wait() {
        assert_eq!(
            rate_limit(429, &headers(&[("retry-after", "120")])),
            Some(120)
        );
        assert_eq!(
            rate_limit(403, &headers(&[("retry-after", "30")])),
            Some(30)
        );
        let reset = (crate::memo::unix_now() as u64 + 900).to_string();
        let wait = rate_limit(
            403,
            &headers(&[
                ("x-ratelimit-remaining", "0"),
                ("x-ratelimit-reset", &reset),
            ]),
        );
        assert!(wait.is_some_and(|w| (890..=900).contains(&w)), "{wait:?}");
        // A plain 403 (no limit headers) is a failure, not a limit.
        assert_eq!(rate_limit(403, &headers(&[])), None);
        assert_eq!(rate_limit(429, &headers(&[])), Some(60));
        assert_eq!(rate_limit(200, &headers(&[("retry-after", "5")])), None);
    }

    #[test]
    fn a_download_outside_the_project_s_releases_is_refused()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let (_, download) = github();
        let result = download(
            "https://example.com/x.tar.xz",
            &dir.path().join("x"),
            &|_, _| true,
        );
        assert!(matches!(result, Err(FetchError::Failed(why)) if why.contains("not a link")));
        Ok(())
    }
}
