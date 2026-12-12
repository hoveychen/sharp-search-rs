//! Fetch a web page and convert it to Markdown.
//!
//! Only public IPs are reached: the host and every redirect target are resolved and checked, and
//! the HTTP client is pinned to the checked IP (its resolver answers only with that IP). A page
//! with scripts but no text is treated as a JavaScript bot check: the `challenge` binary runs its
//! scripts offline, in a separate process without permissions, and the fetch follows the
//! navigation they trigger.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::StreamExt;
use futures_util::future::BoxFuture;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio::time::Instant;
use wreq::dns::{Addrs, Name, Resolve, Resolving};
use wreq::header::{HeaderMap, HeaderValue};
use wreq::{Client, Method};

use crate::address;
use crate::markdown::{links, page_text};
use crate::text::{chars, urljoin, urlsplit};

pub const MAX_BYTES: usize = 2 << 20;
pub const MAX_REDIRECTS: usize = 5;
/// Seconds for a whole fetch, not for each request.
pub const TIMEOUT: Duration = Duration::from_secs(30);
const ROUNDS: usize = 2;
/// A page with scripts, less text and fewer links than this may be a bot check that answers like
/// a page. Short pages and JavaScript apps look the same.
const SPARSE: usize = 1000;
const SPARSE_LINKS: usize = 10;
pub const CHALLENGE_SECONDS: u64 = 10;
/// RLIMIT_DATA for the challenge binary, in KiB. It reserves about 370 MB at start, so this leaves
/// it about 400 MB.
pub const CHALLENGE_KB: u64 = 768 << 10;
/// macOS rejects RLIMIT_DATA and Windows has no rlimits, so there the challenge binary is killed
/// once its memory footprint (on Windows, its private bytes) passes this many bytes. A typical bot
/// check peaks at about 100 MB.
pub const CHALLENGE_FOOTPRINT: u64 = 400 << 20;
const FOOTPRINT_POLL: Duration = Duration::from_millis(50);

// MARK: Fallbacks
//
// Workarounds for sites that block a fetch, found by trial against tests/bots.py. With fallbacks
// off (--no-fallbacks) none of this applies.

/// 202 and 405 are AWS WAF's challenge and CAPTCHA.
const REFUSALS: &[u16] = &[202, 401, 403, 405, 429];
/// Anubis and Akamai, which answer 200.
const BOT_CHECKS: &[&[u8]] = &[b"id=\"anubis_version\"", b"id=\"sec-if-cpt-container\""];
/// The link previews of Slack and iMessage.
pub const AGENTS: &[&str] = &[
    "Slackbot-LinkExpanding 1.0 (+https://api.slack.com/robots)",
    "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_11_1) AppleWebKit/601.2.4 (KHTML, like Gecko) Version/9.0.1 Safari/601.2.4 facebookexternalhit/1.1 Facebot Twitterbot/1.0",
];

/// The browser whose TLS and HTTP/2 fingerprint and headers the first attempt presents. Safari 26
/// has the same TLS (JA3, JA4) and HTTP/2 (Akamai) fingerprint as the original project's curl_cffi
/// "safari" target; BROWSER_HEADERS then makes the request headers match it too.
pub const BROWSER: wreq_util::Profile = wreq_util::Profile::Safari26;
/// Header values that differ between wreq's Safari 26 and curl_cffi's Safari 27. They replace the
/// profile's values in place, so the header order is unchanged.
const BROWSER_HEADERS: &[(&str, &str)] = &[
    ("user-agent", "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 (KHTML, like Gecko) Version/27.0 Safari/605.1.15"),
    ("sec-fetch-site", "same-origin"),
    ("accept-encoding", "gzip, deflate, br, zstd"),
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Page {
    pub url: String,
    pub title: String,
    pub text: String,
}

/// An error message for the agent, when a page can't be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unreadable {
    pub message: String,
    /// The site answered with a bot check. Another user agent may get through.
    pub blocked: bool,
}

impl Unreadable {
    fn new(message: impl Into<String>) -> Self {
        Unreadable { message: message.into(), blocked: false }
    }
    fn blocked(message: impl Into<String>) -> Self {
        Unreadable { message: message.into(), blocked: true }
    }
}

impl std::fmt::Display for Unreadable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Unreadable {}

pub type Lookup = Arc<dyn Fn(String, u16) -> BoxFuture<'static, std::io::Result<Vec<IpAddr>>> + Send + Sync>;
pub type Solver = Arc<dyn Fn(String, String) -> BoxFuture<'static, Option<Value>> + Send + Sync>;
pub type Policy = Arc<dyn Fn(IpAddr) -> bool + Send + Sync>;

/// How pages are fetched. The fields are public so that tests can change them.
#[derive(Clone)]
pub struct Fetcher {
    pub fallbacks: bool,
    pub timeout: Duration,
    pub agents: Vec<String>,
    /// Which IPs may be reached.
    pub public: Policy,
    /// The DNS lookup.
    pub lookup: Lookup,
    /// Runs a page's scripts: (url, html) to the navigation they trigger.
    pub solver: Solver,
}

impl Default for Fetcher {
    fn default() -> Self {
        Fetcher {
            fallbacks: true,
            timeout: TIMEOUT,
            agents: AGENTS.iter().map(|a| a.to_string()).collect(),
            public: Arc::new(address::public),
            lookup: Arc::new(|host, port| Box::pin(system_lookup(host, port))),
            solver: solver(challenge_path(), CHALLENGE_SECONDS),
        }
    }
}

async fn system_lookup(host: String, port: u16) -> std::io::Result<Vec<IpAddr>> {
    Ok(tokio::net::lookup_host((host.as_str(), port)).await?.map(|a| a.ip()).collect())
}

/// The challenge binary: $SHARP_SEARCH_CHALLENGE, or `challenge` (`challenge.exe` on Windows) next
/// to this executable.
pub fn challenge_path() -> PathBuf {
    if let Some(path) = std::env::var_os("SHARP_SEARCH_CHALLENGE") {
        return path.into();
    }
    let name = format!("challenge{}", std::env::consts::EXE_SUFFIX);
    let exe = std::env::current_exe().unwrap_or_default();
    exe.parent().map(|d| d.join(&name)).unwrap_or_else(|| name.into())
}

pub fn solver(path: PathBuf, seconds: u64) -> Solver {
    Arc::new(move |url, html| Box::pin(run_scripts(path.clone(), seconds, url, html)))
}

/// Returns the navigation that the page's scripts trigger, {} if none, or None if the run fails.
pub async fn run_scripts(path: PathBuf, seconds: u64, url: String, html: String) -> Option<Value> {
    let mut child = challenge_command(&path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    let input = serde_json::to_vec(&json!({"url": url, "html": html})).ok()?;
    let mut stdin = child.stdin.take()?;
    let writer = tokio::spawn(async move {
        let _ = stdin.write_all(&input).await;
    });
    let over_memory = memory_watch(child.id());
    // Dropping the child (on timeout or over memory) kills it.
    let run = async {
        tokio::select! {
            output = child.wait_with_output() => output.ok(),
            _ = over_memory => None,
        }
    };
    let output = tokio::time::timeout(Duration::from_secs(seconds), run).await.ok()??;
    let _ = writer.await;
    if !output.status.success() {
        return None;
    }
    let step: Value = serde_json::from_slice(&output.stdout).ok()?;
    step.is_object().then_some(step)
}

/// The challenge binary under a memory limit. On Linux the shell sets RLIMIT_DATA and becomes the
/// binary, so that the timeout kills the right process.
#[cfg(all(unix, not(target_os = "macos")))]
fn challenge_command(path: &std::path::Path) -> tokio::process::Command {
    let mut command = tokio::process::Command::new("/bin/sh");
    command.arg("-c").arg(format!("ulimit -d {CHALLENGE_KB} && exec \"$0\"")).arg(path);
    command
}

/// macOS has no working RLIMIT_DATA and Windows has no rlimits; memory_watch enforces the limit
/// instead.
#[cfg(any(target_os = "macos", windows))]
fn challenge_command(path: &std::path::Path) -> tokio::process::Command {
    tokio::process::Command::new(path)
}

/// Completes once the process's memory footprint passes CHALLENGE_FOOTPRINT; never on Linux, where
/// RLIMIT_DATA applies, or once the process is gone.
async fn memory_watch(pid: Option<u32>) {
    #[cfg(any(target_os = "macos", windows))]
    if let Some(pid) = pid {
        loop {
            tokio::time::sleep(FOOTPRINT_POLL).await;
            match footprint(pid) {
                Some(bytes) if bytes > CHALLENGE_FOOTPRINT => return,
                Some(_) => {}
                None => break,
            }
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = (pid, FOOTPRINT_POLL);
    std::future::pending::<()>().await
}

/// The physical footprint of a process in bytes (what Activity Monitor shows as Memory).
#[cfg(target_os = "macos")]
fn footprint(pid: u32) -> Option<u64> {
    let mut info = std::mem::MaybeUninit::<libc::rusage_info_v2>::zeroed();
    // SAFETY: proc_pid_rusage fills a rusage_info_v2 for RUSAGE_INFO_V2.
    let status = unsafe { libc::proc_pid_rusage(pid as libc::c_int, libc::RUSAGE_INFO_V2, info.as_mut_ptr().cast()) };
    (status == 0).then(|| unsafe { info.assume_init() }.ri_phys_footprint)
}

/// The private bytes of a process (what Task Manager shows as Commit size).
#[cfg(windows)]
fn footprint(pid: u32) -> Option<u64> {
    #[repr(C)]
    #[derive(Default)]
    struct ProcessMemoryCounters {
        cb: u32,
        page_fault_count: u32,
        peak_working_set_size: usize,
        working_set_size: usize,
        quota_peak_paged_pool_usage: usize,
        quota_paged_pool_usage: usize,
        quota_peak_non_paged_pool_usage: usize,
        quota_non_paged_pool_usage: usize,
        pagefile_usage: usize,
        peak_pagefile_usage: usize,
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
        fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
        fn GetExitCodeProcess(handle: *mut std::ffi::c_void, code: *mut u32) -> i32;
        fn K32GetProcessMemoryInfo(handle: *mut std::ffi::c_void, counters: *mut ProcessMemoryCounters, size: u32) -> i32;
    }
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    const STILL_ACTIVE: u32 = 259;
    // SAFETY: plain Win32 calls on a handle that is closed before returning.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return None;
        }
        let mut code = 0;
        let mut counters = ProcessMemoryCounters { cb: size_of::<ProcessMemoryCounters>() as u32, ..Default::default() };
        let alive = GetExitCodeProcess(handle, &mut code) != 0 && code == STILL_ACTIVE;
        let ok = alive && K32GetProcessMemoryInfo(handle, &mut counters, counters.cb) != 0;
        CloseHandle(handle);
        ok.then_some(counters.pagefile_usage as u64)
    }
}

/// Answers the client's DNS lookups with the IP that `pin` checked, and nothing else.
struct Pinned(Arc<Mutex<HashMap<String, SocketAddr>>>);

impl Resolve for Pinned {
    fn resolve(&self, name: Name) -> Resolving {
        let found = self.0.lock().unwrap().get(name.as_str()).copied();
        Box::pin(async move {
            match found {
                Some(address) => Ok(Box::new(std::iter::once(address)) as Addrs),
                None => Err(format!("{name} was not checked").into()),
            }
        })
    }
}

/// A client with its cookies, like a curl session.
struct Session {
    client: Client,
    jar: Arc<wreq::cookie::Jar>,
    pins: Arc<Mutex<HashMap<String, SocketAddr>>>,
}

impl Session {
    /// With no agent, the client presents itself as the browser in BROWSER.
    fn new(agent: Option<&str>) -> Result<Session, Unreadable> {
        let jar = Arc::new(wreq::cookie::Jar::default());
        let pins = Arc::new(Mutex::new(HashMap::new()));
        let mut builder = Client::builder()
            .dns_resolver(Pinned(pins.clone()))
            .no_proxy()
            .redirect(wreq::redirect::Policy::none())
            .cookie_provider(jar.clone())
            .gzip(true)
            .brotli(true)
            .zstd(true)
            .deflate(true);
        builder = match agent {
            None => {
                let mut headers = HeaderMap::new();
                for (name, value) in BROWSER_HEADERS {
                    headers.insert(*name, HeaderValue::from_static(value));
                }
                builder.emulation(BROWSER).default_headers(headers)
            }
            Some(agent) => {
                let mut headers = HeaderMap::new();
                headers.insert("accept", HeaderValue::from_static("*/*"));
                builder.user_agent(agent).default_headers(headers)
            }
        };
        let client = builder.build().map_err(|e| Unreadable::new(format!("could not load the page: {}", cause(&e))))?;
        Ok(Session { client, jar, pins })
    }
}

/// The innermost error message, like curl's.
fn cause(error: &(dyn std::error::Error + 'static)) -> String {
    let mut inner = error;
    while let Some(source) = inner.source() {
        inner = source;
    }
    inner.to_string()
}

/// Checks the address and pins the session's next request to a checked IP, so that the client
/// never does its own DNS lookup.
async fn pin(fetcher: &Fetcher, session: &Session, address: &str) -> Result<url::Url, Unreadable> {
    let not_http = || Unreadable::new(format!("not an http(s) URL: {address}"));
    let parts = urlsplit(address);
    let Some(hostname) = parts.hostname.clone() else { return Err(not_http()) };
    if !["http", "https"].contains(&parts.scheme.as_str()) {
        return Err(not_http());
    }
    let Ok(port) = parts.port else { return Err(not_http()) };
    let port = port.unwrap_or(if parts.scheme == "https" { 443 } else { 80 });
    let url = url::Url::parse(address).map_err(|_| not_http())?;
    let ip = match url.host() {
        Some(url::Host::Ipv4(ip)) => IpAddr::V4(ip),
        Some(url::Host::Ipv6(ip)) => IpAddr::V6(ip),
        Some(url::Host::Domain(domain)) => {
            let found = (fetcher.lookup)(domain.to_string(), port).await.unwrap_or_default();
            // Containers often have no IPv6 route.
            let Some(ip) = found.iter().find(|ip| ip.is_ipv4()).or(found.first()).copied() else {
                return Err(Unreadable::new(format!("could not resolve {hostname}")));
            };
            ip
        }
        None => return Err(not_http()),
    };
    if !(fetcher.public)(ip) {
        return Err(Unreadable::new(format!("{hostname} is not a public address")));
    }
    let host = url.host_str().unwrap_or_default().to_string();
    session.pins.lock().unwrap().insert(host, SocketAddr::new(ip, port));
    Ok(url)
}

struct Loaded {
    url: String,
    kind: String,
    charset: Option<&'static encoding_rs::Encoding>,
    body: Vec<u8>,
}

fn remaining(deadline: Instant) -> Result<Duration, Unreadable> {
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() { Err(timed_out()) } else { Ok(left) }
}

fn timed_out() -> Unreadable {
    Unreadable::new("could not load the page: the operation timed out")
}

fn check_blocked(fetcher: &Fetcher, status: u16, body: &[u8]) -> Result<(), Unreadable> {
    if fetcher.fallbacks && REFUSALS.contains(&status) {
        return Err(Unreadable::blocked(format!("could not load the page: HTTP {status}")));
    }
    if fetcher.fallbacks && BOT_CHECKS.iter().any(|mark| body.windows(mark.len()).any(|w| w == *mark)) {
        return Err(Unreadable::blocked("could not load the page: blocked by a bot check"));
    }
    Ok(())
}

type Request = (Method, String, Option<String>, Option<String>);

/// Redirects are followed here, not by the client, so that each target is checked.
async fn load(fetcher: &Fetcher, session: &Session, deadline: Instant, request: Request) -> Result<Loaded, Unreadable> {
    let (mut method, mut address, mut data, mut kind_sent) = request;
    let mut hops = 0;
    let response = loop {
        if hops > MAX_REDIRECTS {
            return Err(Unreadable::new("could not load the page: too many redirects"));
        }
        hops += 1;
        let url = pin(fetcher, session, &address).await?;
        let mut builder = session.client.request(method.clone(), url.as_str());
        if let Some(kind) = &kind_sent {
            builder = builder.header("content-type", kind.as_str());
        }
        if let Some(body) = &data {
            builder = builder.body(body.clone());
        }
        let response = match tokio::time::timeout(remaining(deadline)?, builder.send()).await {
            Err(_) => return Err(timed_out()),
            Ok(Err(error)) => return Err(Unreadable::new(format!("could not load the page: {}", cause(&error)))),
            Ok(Ok(response)) => response,
        };
        let status = response.status().as_u16();
        let location = response.headers().get("location").and_then(|l| l.to_str().ok()).map(str::to_string);
        match location {
            Some(location) if [301, 302, 303, 307, 308].contains(&status) && !location.is_empty() => {
                address = urljoin(&address, &location).ok_or_else(|| Unreadable::new(format!("not an http(s) URL: {location}")))?;
                if status == 303 || (method == Method::POST && (status == 301 || status == 302)) {
                    (method, data, kind_sent) = (Method::GET, None, None);
                }
            }
            _ => break response,
        }
    };
    let status = response.status().as_u16();
    check_blocked(fetcher, status, b"")?;
    if status >= 400 {
        return Err(Unreadable::new(format!("could not load the page: HTTP {status}")));
    }
    let content_type = response.headers().get("content-type").and_then(|v| v.to_str().ok()).unwrap_or("text/html").to_string();
    let kind = content_type.split(';').next().unwrap_or("").trim().to_lowercase();
    if !(kind.starts_with("text/") || kind.ends_with("json") || kind.ends_with("xml") || kind.ends_with("javascript")) {
        return Err(Unreadable::new(format!("not a text page: {kind}")));
    }
    let mut body = Vec::new();
    let mut stream = response.bytes_stream();
    while body.len() < MAX_BYTES {
        match tokio::time::timeout(remaining(deadline)?, stream.next()).await {
            Err(_) => return Err(timed_out()),
            Ok(None) => break,
            Ok(Some(Err(error))) => return Err(Unreadable::new(format!("could not load the page: {}", cause(&error)))),
            Ok(Some(Ok(chunk))) => body.extend_from_slice(&chunk),
        }
    }
    check_blocked(fetcher, status, &body)?;
    let charset = charset_of(Some(&content_type), &body);
    Ok(Loaded { url: address, kind, charset, body })
}

/// The charset the page declares in its content type, else UTF-8 if the body is valid UTF-8.
/// None leaves the detection to `decode`.
pub fn charset_of(content_type: Option<&str>, body: &[u8]) -> Option<&'static encoding_rs::Encoding> {
    if let Some(named) = content_type.and_then(charset_param) {
        if let Some(encoding) = encoding_rs::Encoding::for_label(named.as_bytes()) {
            return Some(encoding);
        }
    }
    // Truncating at MAX_BYTES may have split the last character.
    match std::str::from_utf8(body) {
        Ok(_) => Some(encoding_rs::UTF_8),
        Err(error) if error.error_len().is_none() => Some(encoding_rs::UTF_8),
        Err(_) => None,
    }
}

fn charset_param(content_type: &str) -> Option<String> {
    content_type.split(';').skip(1).find_map(|param| {
        let (name, value) = param.split_once('=')?;
        (name.trim().eq_ignore_ascii_case("charset")).then(|| value.trim().trim_matches(['"', '\'']).to_string())
    })
}

/// The page as text. Without a charset, one declared in a <meta> tag, else Windows-1252, as HTML
/// parsers assume.
pub fn decode(body: &[u8], charset: Option<&'static encoding_rs::Encoding>) -> String {
    let encoding = charset.or_else(|| meta_charset(body)).unwrap_or(encoding_rs::WINDOWS_1252);
    encoding.decode(body).0.into_owned()
}

fn meta_charset(body: &[u8]) -> Option<&'static encoding_rs::Encoding> {
    let head = String::from_utf8_lossy(&body[..body.len().min(4096)]).to_lowercase();
    let at = head.find("charset=")? + "charset=".len();
    let label: String = head[at..].trim_start_matches(['"', '\'']).chars().take_while(|c| c.is_ascii_alphanumeric() || "-_:.".contains(*c)).collect();
    encoding_rs::Encoding::for_label(label.as_bytes())
}

async fn challenge(fetcher: &Fetcher, session: &Session, address: &str, html: String) -> Option<Request> {
    let step = (fetcher.solver)(address.to_string(), html).await?;
    let url = step.get("url")?.as_str()?.to_string();
    let method = step.get("method")?.as_str()?;
    let (site, target) = (urlsplit(address), urlsplit(&url));
    if !["http", "https"].contains(&target.scheme.as_str()) || target.netloc != site.netloc {
        return None;
    }
    let site_url = url::Url::parse(address).ok()?;
    for pair in step.get("cookie").and_then(Value::as_str).unwrap_or("").split(';') {
        let (name, value) = pair.trim().split_once('=').unwrap_or((pair.trim(), ""));
        if !name.is_empty() {
            session.jar.add(format!("{name}={value}; Path=/"), site_url.as_str());
        }
    }
    let method = Method::from_bytes(method.as_bytes()).ok()?;
    let body = step.get("body").and_then(Value::as_str).map(str::to_string);
    let kind = step.get("type").and_then(Value::as_str).filter(|t| !t.is_empty()).map(str::to_string);
    Some((method, url, body, kind))
}

/// Returns the page, and whether it may be a bot check that answers like a page.
async fn fetch_in(fetcher: &Fetcher, session: &Session, address: &str, deadline: Instant) -> Result<(Page, bool), Unreadable> {
    let mut request: Request = (Method::GET, address.to_string(), None, None);
    let mut shown: Option<String> = None;
    let mut round = 0;
    let (loaded, title, text, scripted) = loop {
        let loaded = load(fetcher, session, deadline, request.clone()).await?;
        let html_page = loaded.kind == "text/html" || loaded.kind == "application/xhtml+xml";
        if !html_page || loaded.body.iter().all(u8::is_ascii_whitespace) {
            let charset = loaded.charset.unwrap_or(encoding_rs::UTF_8);
            let text = charset.decode(&loaded.body).0.into_owned();
            return Ok((Page { url: shown.unwrap_or(loaded.url), title: String::new(), text }, false));
        }
        let html = decode(&loaded.body, loaded.charset);
        let (title, text) = page_text(&html, &loaded.url);
        let scripted = loaded.body.windows(7).any(|w| w.eq_ignore_ascii_case(b"<script"));
        if !text.is_empty() || round == ROUNDS || !scripted {
            break (loaded, title, text, scripted);
        }
        round += 1;
        match challenge(fetcher, session, &loaded.url, html).await {
            None => break (loaded, title, text, scripted),
            Some(next) => {
                // Report the requested URL, not the bot check's.
                shown = shown.or(Some(loaded.url.clone()));
                request = next;
            }
        }
    };
    let sparse = scripted && chars(&text) < SPARSE && links(&decode(&loaded.body, loaded.charset)) < SPARSE_LINKS;
    Ok((Page { url: shown.unwrap_or(loaded.url), title, text }, sparse))
}

impl Fetcher {
    /// Fetches `address` as Markdown.
    pub async fn fetch(&self, address: &str) -> Result<Page, Unreadable> {
        let deadline = Instant::now() + self.timeout;
        let mut page = None;
        let mut refusal = None;
        match fetch_in(self, &Session::new(None)?, address, deadline).await {
            Ok((found, sparse)) => {
                if !(self.fallbacks && sparse) {
                    return Ok(found);
                }
                page = Some(found);
            }
            Err(error) if error.blocked => refusal = Some(error),
            Err(error) => return Err(error),
        }
        for agent in &self.agents {
            let Ok(session) = Session::new(Some(agent)) else { continue };
            let Ok((other, _)) = fetch_in(self, &session, address, deadline).await else { continue };
            // Some sites answer the agents they don't serve with an empty page.
            if chars(&other.text) > page.as_ref().map(|p| chars(&p.text)).unwrap_or(0) {
                return Ok(other);
            }
        }
        match page {
            Some(page) => Ok(page),
            None => Err(refusal.unwrap()),
        }
    }
}
