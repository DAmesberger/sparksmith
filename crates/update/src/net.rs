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

/// Decode percent-encoded bytes in a single URL path segment (case-insensitive)
/// so encoded traversal tricks like `%2e%2e`, `%2f`, or `%5c` cannot slip past
/// literal segment checks.
fn decode_percent_segment(segment: &str) -> String {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let (Some(&hi), Some(&lo)) = (bytes.get(i + 1), bytes.get(i + 2))
            && let (Some(h), Some(l)) = (hex_nibble(hi), hex_nibble(lo))
        {
            out.push((h << 4) | l);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// True when `path` contains no `.` or `..` segments (raw or percent-encoded)
/// and no backslashes or NUL bytes.
fn has_safe_path_segments(path: &str) -> bool {
    if path.contains('\\') {
        return false;
    }
    path.split('/').all(|segment| {
        let decoded = decode_percent_segment(segment);
        decoded != ".." && decoded != "." && !decoded.contains(['/', '\\', '\0'])
    })
}

/// `url` is a release asset link directly under [`crate::DOWNLOAD_PREFIX`],
/// with no `..`/`.` path traversal, percent-encoded dot/slash tricks,
/// backslashes, query/fragment injection, or authority spoofing.
pub(crate) fn is_allowed_download_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix(crate::DOWNLOAD_PREFIX) else {
        return false;
    };
    if rest.is_empty()
        || rest.contains(['\\', '?', '#'])
        || rest
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return false;
    }
    let Ok(uri) = url.parse::<ureq::http::Uri>() else {
        return false;
    };
    if uri.scheme_str() != Some("https")
        || uri.authority().map(|a| a.as_str()) != Some("github.com")
        || !has_safe_path_segments(uri.path())
    {
        return false;
    }
    let mut segment_count = 0usize;
    for segment in rest.split('/') {
        if segment.is_empty() {
            return false;
        }
        segment_count += 1;
    }
    segment_count >= 2
}

/// A request goes only to this project's releases: the list, or one of its
/// assets.
fn may_ask(url: &str) -> bool {
    url == crate::RELEASES_API || is_allowed_download_url(url)
}

/// The URI is HTTPS on one of GitHub's allowed hosts, with no userinfo and
/// only the default HTTPS port.
fn answered_by_github(uri: &ureq::http::Uri) -> bool {
    uri.scheme_str() == Some("https")
        && uri.authority().is_some_and(|a| {
            !a.as_str().contains('@')
                && a.port_u16().is_none_or(|p| p == 443)
                && HOSTS.contains(&a.host())
        })
}

fn is_redirect(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

/// Resolve a `Location` header against `base` and validate that the next hop
/// stays on HTTPS + an allowed GitHub host with safe path segments.
fn resolve_redirect_target(
    base: &ureq::http::Uri,
    location: &str,
) -> Result<ureq::http::Uri, FetchError> {
    if location.is_empty()
        || location
            .bytes()
            .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err(FetchError::Failed("invalid redirect Location header".into()));
    }
    let resolved = if location.starts_with("//") {
        format!("https:{location}")
    } else if location.starts_with('/') {
        let authority = base
            .authority()
            .ok_or_else(|| FetchError::Failed("redirect base had no host".into()))?;
        format!("https://{}{location}", authority.as_str())
    } else if location.contains("://") {
        location.to_owned()
    } else {
        return Err(FetchError::Failed(format!(
            "unsupported relative redirect {location}"
        )));
    };
    let next = resolved
        .parse::<ureq::http::Uri>()
        .map_err(|e| FetchError::Failed(format!("invalid redirect target {resolved}: {e}")))?;
    if !answered_by_github(&next) {
        return Err(FetchError::Failed(format!(
            "redirect to {next} is not GitHub"
        )));
    }
    if !has_safe_path_segments(next.path()) {
        return Err(FetchError::Failed(format!(
            "redirect target {next} has an unsafe path"
        )));
    }
    Ok(next)
}

/// Follow up to [`MAX_REDIRECTS`] hops manually, validating every intermediate
/// `Location` hop BEFORE contacting it so disallowed hosts are never dialed.
fn follow_redirects_with<T>(
    initial_url: &str,
    mut send: impl FnMut(&str) -> Result<(u16, Option<String>, ureq::http::Uri, T), FetchError>,
) -> Result<(u16, ureq::http::Uri, T), FetchError> {
    let mut current_uri = initial_url
        .parse::<ureq::http::Uri>()
        .map_err(|e| FetchError::Failed(format!("invalid URL {initial_url}: {e}")))?;
    if !answered_by_github(&current_uri) {
        return Err(FetchError::Failed(format!(
            "the answer target {current_uri} is not GitHub"
        )));
    }
    for hop in 0..=MAX_REDIRECTS {
        let url_str = current_uri.to_string();
        let (status, location, response_uri, payload) = send(&url_str)?;
        if !answered_by_github(&response_uri) {
            return Err(FetchError::Failed(format!(
                "the answer came from {response_uri}, not GitHub"
            )));
        }
        if !is_redirect(status) {
            return Ok((status, response_uri, payload));
        }
        if hop == MAX_REDIRECTS {
            return Err(FetchError::Failed(
                "GitHub redirected too many times".into(),
            ));
        }
        let loc = location
            .ok_or_else(|| FetchError::Failed("redirect had no Location header".into()))?;
        current_uri = resolve_redirect_target(&response_uri, &loc)?;
    }
    Err(FetchError::Failed(
        "GitHub redirected too many times".into(),
    ))
}

fn call_github(
    agent: &ureq::Agent,
    initial_url: &str,
    api_headers: bool,
    connect_err_prefix: &str,
) -> Result<ureq::http::Response<ureq::Body>, FetchError> {
    let (_, _, response) = follow_redirects_with(initial_url, |hop_url| {
        let mut req = agent.get(hop_url);
        if api_headers && hop_url.starts_with("https://api.github.com/") {
            req = req
                .header("accept", "application/vnd.github+json")
                .header("x-github-api-version", "2022-11-28");
        }
        let response = req
            .call()
            .map_err(|e| FetchError::Failed(format!("{connect_err_prefix}: {e}")))?;
        let status = response.status().as_u16();
        let location = match response.headers().get("location") {
            Some(val) => Some(
                val.to_str()
                    .map(str::to_owned)
                    .map_err(|_| FetchError::Failed("redirect Location was not valid ASCII".into()))?,
            ),
            None => None,
        };
        let uri = response.get_uri().clone();
        Ok((status, location, uri, response))
    })?;
    Ok(response)
}

/// The real network: GitHub over HTTPS (rustls, the bundled roots), with
/// the anonymous headers. Redirects are disabled in `ureq` so every hop is
/// validated against [`HOSTS`] before it is contacted.
pub fn github() -> (Get, Download) {
    let agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .timeout_connect(Some(SILENCE))
        .timeout_resolve(Some(SILENCE))
        .timeout_per_read(Some(SILENCE))
        .timeout_per_write(Some(SILENCE))
        .user_agent(crate::USER_AGENT)
        .https_only(true)
        .max_redirects(0)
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
    let mut response = call_github(agent, url, true, "GitHub could not be reached")?;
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
    if !is_allowed_download_url(url) {
        return Err(FetchError::Failed(format!(
            "{url} is not a link of this project's releases"
        )));
    }
    let mut response = call_github(agent, url, false, "the download could not start")?;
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

    #[test]
    fn path_traversal_and_malformed_download_urls_are_refused()
    -> Result<(), Box<dyn std::error::Error>> {
        let bad_urls = [
            format!(
                "{}../../../other/repo/releases/download/v1/x.tar.xz",
                crate::DOWNLOAD_PREFIX
            ),
            format!("{}v1/../v0/x.tar.xz", crate::DOWNLOAD_PREFIX),
            format!("{}v1/%2e%2e/evil/x.tar.xz", crate::DOWNLOAD_PREFIX),
            format!("{}v1/.%2E/evil/x.tar.xz", crate::DOWNLOAD_PREFIX),
            format!("{}v1/./x.tar.xz", crate::DOWNLOAD_PREFIX),
            format!("{}v1/a%2fb.tar.xz", crate::DOWNLOAD_PREFIX),
            format!("{}v1\\x.tar.xz", crate::DOWNLOAD_PREFIX),
            format!("{}v1/x.tar.xz?redirect=evil", crate::DOWNLOAD_PREFIX),
            format!("{}v1/x.tar.xz#frag", crate::DOWNLOAD_PREFIX),
            format!("{}only-one-segment", crate::DOWNLOAD_PREFIX),
            format!("{}v1//x.tar.xz", crate::DOWNLOAD_PREFIX),
        ];
        let dir = tempfile::tempdir()?;
        let (get, download) = github();
        for url in &bad_urls {
            assert!(!is_allowed_download_url(url), "accepted bad url: {url}");
            assert!(!may_ask(url), "may_ask accepted bad url: {url}");
            assert!(
                get(url, 1024).is_err(),
                "get must reject bad url without dialing: {url}"
            );
            assert!(
                download(url, &dir.path().join("x"), &|_, _| true).is_err(),
                "download must reject bad url without dialing: {url}"
            );
        }
        // Authority spoofing (userinfo / custom port) is refused by answered_by_github.
        assert!(!answered_by_github(&"https://user@github.com/x".parse()?));
        assert!(!answered_by_github(&"https://github.com:8443/x".parse()?));
        Ok(())
    }

    #[test]
    fn intermediate_redirect_hops_are_validated_before_contact()
    -> Result<(), Box<dyn std::error::Error>> {
        let start = format!("{}v1/app.tar.xz", crate::DOWNLOAD_PREFIX);

        // 1. Valid GitHub -> objects.githubusercontent.com redirect succeeds.
        let mut seen = Vec::new();
        let (status, final_uri, body) = follow_redirects_with(&start, |url| {
            seen.push(url.to_owned());
            let uri = url
                .parse::<ureq::http::Uri>()
                .map_err(|e| FetchError::Failed(e.to_string()))?;
            if url == start {
                Ok((
                    302,
                    Some("https://objects.githubusercontent.com/bucket/app.tar.xz?token=ok".into()),
                    uri,
                    "hop1",
                ))
            } else {
                Ok((200, None, uri, "ok"))
            }
        })?;
        assert_eq!(status, 200);
        assert_eq!(body, "ok");
        assert_eq!(final_uri.host(), Some("objects.githubusercontent.com"));
        assert_eq!(seen.len(), 2);

        // 2. Intermediate hop to an evil host (even if that host would redirect back
        // to GitHub!) is refused BEFORE evil.example is ever contacted.
        let mut contacted = Vec::new();
        let err = follow_redirects_with(&start, |url| {
            contacted.push(url.to_owned());
            let uri = url
                .parse::<ureq::http::Uri>()
                .map_err(|e| FetchError::Failed(e.to_string()))?;
            Ok((
                302,
                Some("https://evil.example/bounce".into()),
                uri,
                (),
            ))
        })
        .err()
        .ok_or("expected disallowed intermediate hop to fail")?;
        assert!(err.to_string().contains("not GitHub"), "{err}");
        assert_eq!(contacted, vec![start.clone()], "evil hop must never be contacted");

        // 3. Plain HTTP redirect, protocol-relative evil host, and `..` redirect all fail.
        for bad_loc in [
            "http://objects.githubusercontent.com/bucket/app.tar.xz",
            "//evil.example/app.tar.xz",
            "https://github.com/DAmesberger/sparksmith/releases/download/../../evil/x",
            "https://user@objects.githubusercontent.com/x",
            "https://objects.githubusercontent.com:8443/x",
        ] {
            let mut hops = Vec::new();
            let res = follow_redirects_with(&start, |url| {
                hops.push(url.to_owned());
                let uri = url
                    .parse::<ureq::http::Uri>()
                    .map_err(|e| FetchError::Failed(e.to_string()))?;
                Ok((302, Some(bad_loc.into()), uri, ()))
            });
            assert!(res.is_err(), "bad redirect {bad_loc} must fail");
            assert_eq!(
                hops,
                vec![start.clone()],
                "bad redirect {bad_loc} must never be contacted"
            );
        }

        // 4. Exceeding MAX_REDIRECTS fails cleanly.
        let res = follow_redirects_with(&start, |url| {
            let uri = url
                .parse::<ureq::http::Uri>()
                .map_err(|e| FetchError::Failed(e.to_string()))?;
            Ok((
                302,
                Some("https://release-assets.githubusercontent.com/loop".into()),
                uri,
                (),
            ))
        });
        assert!(
            res.is_err_and(|e| e.to_string().contains("too many times")),
            "redirect loop must hit MAX_REDIRECTS"
        );
        Ok(())
    }
}
