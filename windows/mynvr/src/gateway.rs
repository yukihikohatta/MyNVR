//! HTTP gateway, the replacement for nginx in the container image.
//!
//! It serves the web UI, checks requests with MyNVR's /auth endpoint, proxies
//! the API, the websockets and go2rtc, serves media files and serves
//! recordings as HLS. The locations, the headers and the caching follow the
//! nginx config in docker/main/rootfs/usr/local/nginx, including the
//! unauthenticated internal port and the authenticated, optionally TLS,
//! external port.

use std::collections::{HashMap, VecDeque};
use std::convert::Infallible;
use std::io::{self, SeekFrom};
use std::net::SocketAddr;
use std::path::Path;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context as TaskContext, Poll};
use std::time::{Duration, Instant, SystemTime};

use bytes::Bytes;
use flate2::Compression;
use flate2::write::GzEncoder;
use futures_util::{SinkExt, StreamExt, TryStreamExt, stream};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Empty, Full, Limited, StreamBody};
use hyper::body::{Body as HttpBody, Frame, Incoming, SizeHint};
use hyper::header::{self, HeaderMap, HeaderName, HeaderValue};
use hyper::{Method, Request, Response, StatusCode, Uri};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::{TokioExecutor, TokioIo};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use regex::Regex;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::net::TcpListener;
use tokio::sync::{OwnedMutexGuard, broadcast};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Role};
use tokio_tungstenite::tungstenite::{self, Message};

use crate::files::{open_shared, safe_join};
use crate::paths::paths;
use crate::settings::{GatewaySettings, Listener, read_gateway_settings};
use crate::tls::{self, CertResolver};
use crate::vod::{MappingFetcher, VodError, VodServer};

type BoxError = Box<dyn std::error::Error + Send + Sync>;
pub type Body = BoxBody<Bytes, BoxError>;

const API_UPSTREAM: &str = "http://127.0.0.1:5001";
const WS_UPSTREAM: &str = "http://127.0.0.1:5002";
const JSMPEG_UPSTREAM: &str = "http://127.0.0.1:8082";
const GO2RTC_UPSTREAM: &str = "http://127.0.0.1:1984";

const MAX_BODY_SIZE: usize = 20 * 1024 * 1024;
const FILE_CHUNK_SIZE: usize = 256 * 1024;
const CERT_CHECK_SECONDS: u64 = 60;
/// web UI files after the BASE_PATH substitutions
const WEB_CACHE_BYTES: usize = 128 * 1024 * 1024;
const AUTH_TIMEOUT: Duration = Duration::from_secs(240);
const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(360);
const SHUTDOWN_SECONDS: u64 = 5;

/// The statuses nginx applies add_header and expires to
const SUCCESS_STATUSES: [u16; 10] = [200, 201, 204, 206, 301, 302, 303, 304, 307, 308];

const HOP_BY_HOP_HEADERS: [&str; 10] = [
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailer",
    "trailers",
    "transfer-encoding",
    "upgrade",
];

/// Headers copied to the auth request, from proxy_trusted_headers.conf
const TRUSTED_PROXY_HEADERS: [&str; 18] = [
    "X-Proxy-Secret",
    "Remote-User",
    "Remote-Groups",
    "Remote-Email",
    "Remote-Name",
    "X-Forwarded-User",
    "X-Forwarded-Groups",
    "X-Forwarded-Email",
    "X-Forwarded-Preferred-Username",
    "X-Auth-Request-User",
    "X-Auth-Request-Groups",
    "X-Auth-Request-Email",
    "X-Auth-Request-Preferred-Username",
    "X-authentik-username",
    "X-authentik-groups",
    "X-authentik-email",
    "X-authentik-name",
    "X-authentik-uid",
];
/// Headers from the auth response passed to the upstream, from
/// auth_request.conf
const AUTH_RESULT_HEADERS: [&str; 5] = [
    "Remote-User",
    "Remote-Role",
    "Remote-Groups",
    "Remote-Email",
    "Remote-Name",
];

const SERVER_PREFIXES: [&str; 14] = [
    "/vod/",
    "/stream/",
    "/clips/",
    "/cache/",
    "/recordings/",
    "/exports/",
    "/ws",
    "/live/jsmpeg/",
    "/live/mse/api/ws",
    "/live/webrtc/api/ws",
    "/live/webrtc/webrtc.html",
    "/api/go2rtc/webrtc",
    "/api/",
    "/",
];
const API_PREFIXES: [&str; 6] = [
    "/api/vod/",
    "/api/login",
    "/api/logout",
    "/api/auth/first_time_login",
    "/api/stats",
    "/api/version",
];
const WEB_PREFIXES: [&str; 3] = ["/assets/", "/fonts/", "/locales/"];

fn mime_type(path: &str) -> &'static str {
    match extension(path).as_str() {
        ".css" => "text/css",
        ".gif" => "image/gif",
        ".htm" | ".html" => "text/html",
        ".ico" => "image/x-icon",
        ".jpeg" | ".jpg" => "image/jpeg",
        ".js" | ".mjs" => "application/javascript",
        ".json" => "application/json",
        ".m3u8" => "application/vnd.apple.mpegurl",
        ".mp4" => "video/mp4",
        ".otf" => "font/otf",
        ".png" => "image/png",
        ".svg" => "image/svg+xml",
        ".ttf" => "font/ttf",
        ".txt" => "text/plain",
        ".wasm" => "application/wasm",
        ".webm" => "video/webm",
        ".webmanifest" => "application/manifest+json",
        ".webp" => "image/webp",
        ".woff" => "font/woff",
        ".woff2" => "font/woff2",
        ".xml" => "text/xml",
        _ => DEFAULT_TYPE,
    }
}

const DEFAULT_TYPE: &str = "application/octet-stream";

/// The types blocks of the media locations
fn clips_type(path: &str) -> &'static str {
    match extension(path).as_str() {
        ".mp4" => "video/mp4",
        ".jpg" | ".jpeg" => "image/jpeg",
        ".png" => "image/png",
        ".webp" => "image/webp",
        _ => DEFAULT_TYPE,
    }
}

fn recording_type(path: &str) -> &'static str {
    if extension(path) == ".mp4" {
        "video/mp4"
    } else {
        DEFAULT_TYPE
    }
}

/// sub_filter_types of the web UI location, text/html is always included
fn is_filtered_type(content_type: &str) -> bool {
    matches!(
        content_type,
        "text/html" | "text/css" | "application/javascript"
    )
}

/// gzip_types of the server block, text/html is always included
fn is_gzip_type(content_type: &str) -> bool {
    matches!(content_type, "text/html" | "application/vnd.apple.mpegurl")
}

fn extension(path: &str) -> String {
    let name = path.rsplit('/').next().unwrap_or(path);

    match name.rfind('.') {
        Some(0) | None => String::new(),
        Some(i) => name[i..].to_ascii_lowercase(),
    }
}

/// What urllib.parse.quote leaves as it is, with "/" as safe.
const QUOTE_SET: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'_')
    .remove(b'.')
    .remove(b'-')
    .remove(b'~')
    .remove(b'/');

pub fn quote(text: &str) -> String {
    utf8_percent_encode(text, QUOTE_SET).to_string()
}

pub fn longest_prefix<'a>(path: &str, prefixes: &[&'a str]) -> Option<&'a str> {
    prefixes
        .iter()
        .filter(|p| path.starts_with(**p))
        .max_by_key(|p| p.len())
        .copied()
}

/// Decode and normalize a request path like nginx does.
///
/// None when the path is invalid or ".." goes above the root.
pub fn normalize_uri(raw_path: &str) -> Option<String> {
    if !raw_path.starts_with('/') {
        return None;
    }

    let path = percent_decode_str(raw_path).decode_utf8_lossy();

    if path.contains('\0') {
        return None;
    }

    let parts: Vec<&str> = path.split('/').collect();
    let mut segments: Vec<&str> = Vec::new();

    for part in &parts {
        match *part {
            "" | "." => {}
            ".." => {
                segments.pop()?;
            }
            other => segments.push(other),
        }
    }

    let mut normalized = format!("/{}", segments.join("/"));

    if !segments.is_empty() && matches!(*parts.last().unwrap(), "" | "." | "..") {
        normalized.push('/');
    }

    Some(normalized)
}

pub fn http_date(time: SystemTime) -> String {
    httpdate::fmt_http_date(time)
}

fn reason(status: u16) -> &'static str {
    StatusCode::from_u16(status)
        .ok()
        .and_then(|s| s.canonical_reason())
        .unwrap_or("Error")
}

fn full(body: impl Into<Bytes>) -> Body {
    Full::new(body.into()).map_err(|e| match e {}).boxed()
}

fn empty() -> Body {
    Empty::new().map_err(|e| match e {}).boxed()
}

fn error_body(status: u16) -> String {
    format!(
        "<html>\r\n<head><title>{status} {r}</title></head>\r\n<body>\r\n\
         <center><h1>{status} {r}</h1></center>\r\n<hr><center>mynvr</center>\r\n\
         </body>\r\n</html>\r\n",
        r = reason(status)
    )
}

pub fn error_page(status: u16) -> Response<Body> {
    let body = error_body(status);
    let mut response = Response::new(full(body));
    *response.status_mut() =
        StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static("text/html"));
    response
}

fn accepts_gzip(headers: &HeaderMap) -> bool {
    let value = headers
        .get(header::ACCEPT_ENCODING)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");

    for coding in value.split(',') {
        let (name, params) = coding.trim().split_once(';').unwrap_or((coding.trim(), ""));

        if name.trim().eq_ignore_ascii_case("gzip") {
            let q = params.replace(' ', "").to_ascii_lowercase();
            return !matches!(q.as_str(), "q=0" | "q=0.0" | "q=0.00");
        }
    }

    false
}

/// proxy_redirect http:// $scheme://
fn location_header(value: &str, scheme: &str) -> String {
    match value.strip_prefix("http://") {
        Some(rest) => format!("{scheme}://{rest}"),
        None => value.to_string(),
    }
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> &'a str {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
}

fn header_all(headers: &HeaderMap, name: &str) -> Vec<String> {
    headers
        .get_all(name)
        .iter()
        .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned())
        .collect()
}

fn strip_port(host: &str) -> String {
    if host.starts_with('[') {
        return match host.find(']') {
            Some(i) => host[..=i].to_string(),
            None => host.to_string(),
        };
    }

    if host.matches(':').count() == 1 {
        host.rsplit_once(':').map_or(host, |(h, _)| h).to_string()
    } else {
        host.to_string()
    }
}

fn format_host(host: &str) -> String {
    if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    }
}

/// Parse a single byte range, returning (start, end), or None if it is not
/// satisfiable. Several ranges are answered with the whole file, which RFC
/// 9110 allows.
pub fn parse_range(value: &str, size: u64) -> Option<(u64, u64)> {
    let (unit, ranges) = value.split_once('=').unwrap_or((value, ""));

    if !unit.trim().eq_ignore_ascii_case("bytes") || ranges.contains(',') {
        return Some((0, size));
    }

    let (first, last) = ranges.trim().split_once('-').unwrap_or((ranges.trim(), ""));

    if first.is_empty() {
        let Ok(suffix) = last.parse::<i64>() else {
            return Some((0, size));
        };

        if suffix <= 0 {
            return None;
        }

        return Some((size.saturating_sub(suffix as u64), size));
    }

    let Ok(start) = first.parse::<u64>() else {
        return Some((0, size));
    };
    let end = if last.is_empty() {
        size
    } else {
        match last.parse::<u64>() {
            Ok(last) => last + 1,
            Err(_) => return Some((0, size)),
        }
    };

    if start >= size || end <= start {
        return None;
    }

    Some((start, end.min(size)))
}

fn html_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#x27;")
}

/// Write an error in the format of the nginx error log the web UI parses.
fn log_error(message: &str, request: Option<&RequestInfo>) {
    let details = request.map_or(String::new(), |r| {
        format!(
            ", client: {}, server: , request: \"{} {} {}\", host: \"{}\"",
            r.remote, r.method, r.raw_target, r.version, r.host
        )
    });
    println!(
        "{} [error] {}#0: {message}{details}",
        chrono::Local::now().format("%Y/%m/%d %H:%M:%S"),
        std::process::id()
    );
}

fn log_info(message: &str) {
    println!("[INFO] {message}");
}

/// What the access log needs to know about a request.
#[derive(Clone)]
struct RequestInfo {
    remote: String,
    method: Method,
    raw_target: String,
    version: &'static str,
    host: String,
    referer: String,
    user_agent: String,
    forwarded_for: String,
    started: Instant,
}

/// What nginx would have in variables for a request.
#[derive(Clone)]
struct Context {
    listener: Listener,
    scheme: &'static str,
    server_port: u16,
    /// $request_uri, after the base path
    raw_uri: String,
    /// $uri, decoded and normalized
    path: String,
    /// $args
    query: String,
    /// $http_x_ingress_path
    ingress: String,
    from_base_path: bool,
    access_log: bool,
    upstream_time: Option<Duration>,
    info: RequestInfo,
}

#[derive(Clone, Default)]
struct AuthResult {
    headers: Vec<(&'static str, String)>,
    set_cookies: Vec<HeaderValue>,
    location: Option<HeaderValue>,
}

impl AuthResult {
    fn header(&self, name: &str) -> &str {
        self.headers
            .iter()
            .find(|(n, _)| *n == name)
            .map_or("", |(_, v)| v.as_str())
    }

    fn scope(&self) -> String {
        format!(
            "{}|{}|{}",
            self.header("Remote-Role"),
            self.header("Remote-Groups"),
            self.header("Remote-User")
        )
    }

    /// add_header Set-Cookie and Location from auth_request.conf
    fn apply(&self, response: &mut Response<Body>) {
        if !SUCCESS_STATUSES.contains(&response.status().as_u16()) {
            return;
        }

        for cookie in &self.set_cookies {
            response
                .headers_mut()
                .append(header::SET_COOKIE, cookie.clone());
        }

        if let Some(location) = &self.location {
            response
                .headers_mut()
                .append(header::LOCATION, location.clone());
        }
    }
}

#[derive(Clone)]
struct CachedResponse {
    status: StatusCode,
    headers: Vec<(HeaderName, HeaderValue)>,
    body: Bytes,
    expires: Instant,
    last_used: Instant,
}

/// The proxy cache of the /api/ location: JSON responses for 5 seconds.
struct ApiCache {
    entries: Mutex<(HashMap<String, CachedResponse>, VecDeque<String>, usize)>,
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl ApiCache {
    const VALID_SECONDS: u64 = 5;
    const INACTIVE_SECONDS: u64 = 60;
    const MAX_BYTES: usize = 10 * 1024 * 1024;
    const MAX_ENTRY_BYTES: usize = 1024 * 1024;
    const LOCK_TIMEOUT: Duration = Duration::from_secs(5);

    fn new() -> Self {
        Self {
            entries: Mutex::new((HashMap::new(), VecDeque::new(), 0)),
            locks: Mutex::new(HashMap::new()),
        }
    }

    fn get(&self, key: &str) -> Option<CachedResponse> {
        let now = Instant::now();
        let mut guard = self.entries.lock().unwrap();
        Self::evict(&mut guard, now);
        let (entries, order, _) = &mut *guard;
        let entry = entries.get_mut(key)?;
        entry.last_used = now;
        order.retain(|k| k != key);
        order.push_back(key.to_string());
        Some(entry.clone())
    }

    fn lock(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.locks.lock().unwrap();

        if locks.len() > 1024 {
            locks.retain(|_, lock| lock.try_lock().is_err());
        }

        locks.entry(key.to_string()).or_default().clone()
    }

    fn put(&self, key: String, entry: CachedResponse) {
        let mut guard = self.entries.lock().unwrap();
        let (entries, order, size) = &mut *guard;

        if let Some(old) = entries.remove(&key) {
            *size -= old.body.len();
            order.retain(|k| *k != key);
        }

        *size += entry.body.len();
        order.push_back(key.clone());
        entries.insert(key, entry);
        Self::evict(&mut guard, Instant::now());
    }

    fn evict(guard: &mut (HashMap<String, CachedResponse>, VecDeque<String>, usize), now: Instant) {
        let (entries, order, size) = guard;

        while let Some(key) = order.front() {
            let Some(entry) = entries.get(key) else {
                order.pop_front();
                continue;
            };

            if *size <= Self::MAX_BYTES
                && now.duration_since(entry.last_used) < Duration::from_secs(Self::INACTIVE_SECONDS)
            {
                break;
            }

            *size -= entry.body.len();
            entries.remove(key);
            order.pop_front();
        }
    }

    /// How long nginx would cache a response, 0 when it would not.
    fn ttl(status: StatusCode, headers: &HeaderMap) -> u64 {
        if status != StatusCode::OK {
            return 0;
        }

        // map $sent_http_content_type $should_not_cache, map strings match
        // without case
        if !header_str(headers, "content-type").eq_ignore_ascii_case("application/json") {
            return 0;
        }

        if headers.contains_key(header::SET_COOKIE) {
            return 0;
        }

        if header_str(headers, "vary").trim() == "*" {
            return 0;
        }

        let cache_control = header_str(headers, "cache-control").to_ascii_lowercase();

        if ["no-cache", "no-store", "private"]
            .iter()
            .any(|d| cache_control.contains(d))
        {
            return 0;
        }

        if let Some(captures) = Regex::new(r"max-age=(\d+)")
            .unwrap()
            .captures(&cache_control)
        {
            return captures[1].parse().unwrap_or(0);
        }

        Self::VALID_SECONDS
    }
}

/// A response body that counts what was sent and writes the access log
/// line once the response is done, like nginx does.
struct LoggedBody {
    inner: Body,
    sent: u64,
    status: u16,
    info: Option<RequestInfo>,
    upstream_time: Option<Duration>,
}

impl HttpBody for LoggedBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, BoxError>>> {
        let poll = Pin::new(&mut self.inner).poll_frame(cx);

        if let Poll::Ready(Some(Ok(frame))) = &poll
            && let Some(data) = frame.data_ref()
        {
            self.sent += data.len() as u64;
        }

        poll
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

impl Drop for LoggedBody {
    fn drop(&mut self) {
        let Some(info) = self.info.take() else {
            return;
        };
        let value = |text: &str| {
            if text.is_empty() {
                "-".to_string()
            } else {
                text.to_string()
            }
        };
        let upstream = self
            .upstream_time
            .map_or("-".to_string(), |t| format!("{:.3}", t.as_secs_f64()));
        println!(
            "{} - - [{}] \"{} {} {}\" {} {} \"{}\" \"{}\" \"{}\" request_time=\"{:.3}\" upstream_response_time=\"{upstream}\"",
            value(&info.remote),
            chrono::Local::now().format("%d/%b/%Y:%H:%M:%S %z"),
            info.method,
            info.raw_target,
            info.version,
            self.status,
            self.sent,
            value(&info.referer),
            value(&info.user_agent),
            value(&info.forwarded_for),
            info.started.elapsed().as_secs_f64(),
        );
    }
}

fn with_access_log(response: Response<Body>, ctx: &Context) -> Response<Body> {
    let status = response.status().as_u16();
    let (parts, inner) = response.into_parts();
    let body = LoggedBody {
        inner,
        sent: 0,
        status,
        info: ctx.access_log.then(|| ctx.info.clone()),
        upstream_time: ctx.upstream_time,
    };
    Response::from_parts(parts, body.boxed())
}

/// Web UI files after the sub_filter substitutions, by file, modification
/// time, size, ingress path and kind.
type WebCacheKey = (String, SystemTime, u64, String, bool);

pub struct Gateway {
    settings: GatewaySettings,
    client: Client<HttpConnector, Body>,
    vod: VodServer,
    api_cache: ApiCache,
    web_cache: Mutex<(HashMap<WebCacheKey, Bytes>, VecDeque<WebCacheKey>, usize)>,
    media_root: String,
    shutdown: broadcast::Sender<()>,
    connections: AtomicUsize,
    image_location: Regex,
    webmanifest_location: Regex,
    safe_ingress_path: Regex,
}

fn new_client() -> Client<HttpConnector, Body> {
    let mut connector = HttpConnector::new();
    connector.set_connect_timeout(Some(UPSTREAM_TIMEOUT));
    connector.set_nodelay(true);
    Client::builder(TokioExecutor::new())
        .pool_idle_timeout(Duration::from_secs(60))
        .build(connector)
}

impl Gateway {
    fn new(settings: GatewaySettings) -> Arc<Self> {
        let client = new_client();
        let fetch_client = client.clone();
        let fetch: MappingFetcher =
            Arc::new(move |api_path: String, headers: Vec<(String, String)>| {
                let client = fetch_client.clone();
                Box::pin(async move { fetch_mapping(&client, &api_path, headers).await })
            });
        let (shutdown, _) = broadcast::channel(1);

        Arc::new(Self {
            settings,
            client,
            vod: VodServer::new(fetch),
            api_cache: ApiCache::new(),
            web_cache: Mutex::new((HashMap::new(), VecDeque::new(), 0)),
            media_root: serde_json::to_string(&format!("{}/", paths().media_dir)).unwrap(),
            shutdown,
            connections: AtomicUsize::new(0),
            image_location: Regex::new(r"(?i)/api/.*\.(jpg|jpeg|png|webp|gif)$").unwrap(),
            webmanifest_location: Regex::new(r"^/.*-([A-Za-z0-9]+)\.webmanifest$").unwrap(),
            safe_ingress_path: Regex::new(r"^[A-Za-z0-9/_.~%-]*$").unwrap(),
        })
    }

    // request handling

    async fn handle(
        self: Arc<Self>,
        request: Request<Incoming>,
        listener: Listener,
        remote: SocketAddr,
    ) -> Response<Body> {
        let raw_target = request
            .uri()
            .path_and_query()
            .map_or("/".to_string(), |p| p.as_str().to_string());
        let headers = request.headers();
        let info = RequestInfo {
            remote: remote.ip().to_string(),
            method: request.method().clone(),
            raw_target: raw_target.clone(),
            version: match request.version() {
                hyper::Version::HTTP_10 => "HTTP/1.0",
                _ => "HTTP/1.1",
            },
            host: header_str(headers, "host").to_string(),
            referer: header_str(headers, "referer").to_string(),
            user_agent: header_str(headers, "user-agent").to_string(),
            forwarded_for: header_all(headers, "x-forwarded-for").join(", "),
            started: Instant::now(),
        };
        let (raw_path, query) = raw_target.split_once('?').unwrap_or((&raw_target, ""));
        let mut ingress = header_str(headers, "x-ingress-path").to_string();

        if !self.safe_ingress_path.is_match(&ingress) {
            ingress.clear();
        }

        let Some(path) = normalize_uri(raw_path) else {
            let ctx = self.context(
                &listener,
                info,
                raw_target.clone(),
                String::new(),
                String::new(),
                String::new(),
            );
            return with_access_log(error_page(400), &ctx);
        };

        let mut ctx = self.context(
            &listener,
            info,
            raw_target.clone(),
            path.clone(),
            query.to_string(),
            ingress.trim_end_matches('/').to_string(),
        );
        let base = self.settings.base_path.clone();

        if !base.is_empty() {
            if path == base {
                let mut response = Response::new(empty());
                *response.status_mut() = StatusCode::FOUND;
                set_header(&mut response, "location", &format!("{base}/"));
                self.add_hsts(&ctx, &mut response);
                return with_access_log(response, &ctx);
            }

            if let Some(rest) = path.strip_prefix(&format!("{base}/")) {
                // nginx passes these to its external port without the base path
                ctx.path = format!("/{rest}");
                ctx.raw_uri = match raw_target.strip_prefix(&base) {
                    Some(rest) if rest.starts_with('/') => rest.to_string(),
                    _ => format!(
                        "{}{}",
                        quote(&ctx.path),
                        if query.is_empty() {
                            String::new()
                        } else {
                            format!("?{query}")
                        }
                    ),
                };
                ctx.ingress = base.clone();
                ctx.from_base_path = true;
                ctx.server_port = self.settings.external_port;
            }
        }

        let response = match self.route(request, &mut ctx).await {
            Ok(response) => response,
            Err(e) => {
                if e.status >= 500 {
                    log_error(&e.message, Some(&ctx.info));
                }

                error_page(e.status)
            }
        };
        let mut response = response;
        response
            .headers_mut()
            .insert(header::SERVER, HeaderValue::from_static("mynvr"));
        with_access_log(response, &ctx)
    }

    fn context(
        &self,
        listener: &Listener,
        info: RequestInfo,
        raw_uri: String,
        path: String,
        query: String,
        ingress: String,
    ) -> Context {
        Context {
            listener: listener.clone(),
            scheme: if listener.tls { "https" } else { "http" },
            server_port: listener.port,
            raw_uri,
            path,
            query,
            ingress,
            from_base_path: false,
            access_log: true,
            upstream_time: None,
            info,
        }
    }

    async fn route(
        self: &Arc<Self>,
        request: Request<Incoming>,
        ctx: &mut Context,
    ) -> Result<Response<Body>, VodError> {
        let path = ctx.path.clone();

        // internal locations
        if path.starts_with("/auth") || path.starts_with("/cache/") {
            return Ok(error_page(404));
        }

        if self.settings.tls_enabled
            && let Some(rest) = path.strip_prefix("/.well-known/acme-challenge/")
        {
            let file = safe_join(&self.settings.acme_dir, rest);
            let mut response = self.serve_static(&request, file, &|_| "text/plain").await;
            self.add_hsts(ctx, &mut response);
            return Ok(response);
        }

        let prefix = longest_prefix(&path, &SERVER_PREFIXES);
        let is_image = self.image_location.is_match(&path);

        if prefix == Some("/") {
            let web_prefix = longest_prefix(&path, &WEB_PREFIXES);

            if self.webmanifest_location.is_match(&path) {
                return Ok(self.serve_web(&request, ctx, "webmanifest").await);
            }

            if !is_image {
                return Ok(self
                    .serve_web(&request, ctx, web_prefix.unwrap_or("/"))
                    .await);
            }
        }

        if is_image {
            // rewrite ^/api/(.*)$ /$1 break
            let upstream_path = path
                .strip_prefix("/api")
                .filter(|p| p.starts_with('/'))
                .unwrap_or(&path)
                .to_string();
            return Ok(self
                .proxy_api(request, ctx, &upstream_path, false, false, true)
                .await);
        }

        Ok(match prefix {
            Some("/api/") => self.api_location(request, ctx).await,
            Some(p @ ("/clips/" | "/recordings/" | "/exports/")) => {
                self.media_location(request, ctx, p).await
            }
            Some("/vod/") => return self.vod_location(request, ctx).await,
            Some("/stream/") => match self.authenticate(&request, ctx, false).await {
                Err(response) => response,
                Ok(_) => error_page(404),
            },
            Some("/ws") => {
                let upstream_path = format!("/{}", path["/ws".len()..].trim_start_matches('/'));
                self.proxy_service(request, ctx, WS_UPSTREAM, &upstream_path, None, false)
                    .await
            }
            Some(p @ "/live/jsmpeg/") => {
                let upstream_path = format!("/{}", &path[p.len()..]);
                self.proxy_service(request, ctx, JSMPEG_UPSTREAM, &upstream_path, None, false)
                    .await
            }
            Some(p @ ("/live/mse/api/ws" | "/live/webrtc/api/ws")) => {
                let upstream_path = format!("/api/ws{}", &path[p.len()..]);
                self.proxy_service(
                    request,
                    ctx,
                    GO2RTC_UPSTREAM,
                    &upstream_path,
                    Some(&[Method::GET, Method::HEAD]),
                    true,
                )
                .await
            }
            Some(p @ "/live/webrtc/webrtc.html") => {
                let upstream_path = format!("/webrtc.html{}", &path[p.len()..]);
                self.proxy_service(
                    request,
                    ctx,
                    GO2RTC_UPSTREAM,
                    &upstream_path,
                    Some(&[Method::GET, Method::HEAD]),
                    false,
                )
                .await
            }
            Some(p @ "/api/go2rtc/webrtc") => {
                let upstream_path = format!("/api/webrtc{}", &path[p.len()..]);
                self.proxy_service(
                    request,
                    ctx,
                    GO2RTC_UPSTREAM,
                    &upstream_path,
                    Some(&[Method::POST]),
                    true,
                )
                .await
            }
            _ => error_page(404),
        })
    }

    fn add_hsts(&self, ctx: &Context, response: &mut Response<Body>) {
        // add_header Strict-Transport-Security "max-age=63072000" always;
        // nginx only sends it from the locations that do not set headers of
        // their own
        if ctx.listener.tls {
            set_header(response, "strict-transport-security", "max-age=63072000");
        }
    }

    // authentication

    /// The auth_request subrequest to MyNVR's /auth endpoint.
    async fn authenticate<B>(
        &self,
        request: &Request<B>,
        ctx: &Context,
        go2rtc_stream: bool,
    ) -> Result<AuthResult, Response<Body>> {
        let mut builder = Request::get(format!("{API_UPSTREAM}/auth"))
            .header("X-Original-Method", request.method().as_str())
            .header("X-Original-URL", &ctx.raw_uri)
            .header("X-Server-Port", ctx.server_port.to_string())
            .header("X-CSRF-TOKEN", "1")
            .header("Host", "127.0.0.1:5001");

        if go2rtc_stream {
            builder = builder.header("X-Go2rtc-Stream-Proxy", "1");
        }

        for name in ["Authorization", "Cookie"]
            .into_iter()
            .chain(TRUSTED_PROXY_HEADERS)
        {
            let values = header_all(request.headers(), name);

            if !values.is_empty() {
                let joiner = if name == "Cookie" { "; " } else { ", " };
                builder = builder.header(name, values.join(joiner));
            }
        }

        let auth_request = match builder.body(empty()) {
            Ok(r) => r,
            Err(e) => {
                log_error(&format!("auth request failed: {e}"), Some(&ctx.info));
                return Err(error_page(500));
            }
        };
        let response = tokio::time::timeout(AUTH_TIMEOUT, async {
            let response = self.client.request(auth_request).await?;
            let (parts, body) = response.into_parts();
            body.collect().await?;
            Ok::<_, BoxError>(parts)
        })
        .await;

        let parts = match response {
            Ok(Ok(parts)) => parts,
            Ok(Err(e)) => {
                log_error(
                    &format!("auth request failed: {e} while sending to client"),
                    Some(&ctx.info),
                );
                return Err(error_page(500));
            }
            Err(_) => {
                log_error(
                    "auth request timed out while sending to client",
                    Some(&ctx.info),
                );
                return Err(error_page(500));
            }
        };
        let status = parts.status.as_u16();

        if (200..300).contains(&status) {
            return Ok(AuthResult {
                headers: AUTH_RESULT_HEADERS
                    .iter()
                    .map(|h| (*h, header_str(&parts.headers, h).to_string()))
                    .collect(),
                set_cookies: parts
                    .headers
                    .get_all(header::SET_COOKIE)
                    .iter()
                    .cloned()
                    .collect(),
                location: parts.headers.get(header::LOCATION).cloned(),
            });
        }

        if status == 401 || status == 403 {
            return Err(error_page(status));
        }

        log_error(
            &format!("auth request unexpected status: {status} while sending to client"),
            Some(&ctx.info),
        );
        Err(error_page(500))
    }

    // proxying

    /// Client headers with the changes of proxy.conf and auth_request.conf.
    fn upstream_headers(
        &self,
        headers: &HeaderMap,
        ctx: &Context,
        auth: Option<&AuthResult>,
        websocket: bool,
    ) -> Vec<(String, String)> {
        let connection: Vec<String> = header_str(headers, "connection")
            .split(',')
            .map(|t| t.trim().to_ascii_lowercase())
            .collect();
        let mut result: Vec<(String, String)> = Vec::new();

        for (name, value) in headers {
            let lower = name.as_str();

            if HOP_BY_HOP_HEADERS.contains(&lower)
                || connection.iter().any(|c| c == lower)
                || lower == "host"
            {
                continue;
            }

            if websocket && lower.starts_with("sec-websocket-") {
                continue;
            }

            if auth.is_some()
                && AUTH_RESULT_HEADERS
                    .iter()
                    .any(|h| h.eq_ignore_ascii_case(lower))
            {
                continue;
            }

            result.push((
                name.as_str().to_string(),
                String::from_utf8_lossy(value.as_bytes()).into_owned(),
            ));
        }

        let mut set = |name: &str, value: String| {
            result.retain(|(n, _)| !n.eq_ignore_ascii_case(name));
            result.push((name.to_string(), value));
        };

        let host = header_str(headers, "host").to_string();
        let remote = ctx.info.remote.clone();
        let stripped = strip_port(&host).to_ascii_lowercase();
        set(
            "Host",
            if stripped.is_empty() {
                "localhost".into()
            } else {
                stripped
            },
        );
        set("X-Original-URL", ctx.raw_uri.clone());
        set("X-Forwarded-Proto", ctx.scheme.to_string());

        if host.is_empty() {
            result.retain(|(n, _)| !n.eq_ignore_ascii_case("x-forwarded-host"));
        } else {
            set("X-Forwarded-Host", host.clone());
        }

        let mut set = |name: &str, value: String| {
            result.retain(|(n, _)| !n.eq_ignore_ascii_case(name));
            result.push((name.to_string(), value));
        };
        set("X-Forwarded-URI", ctx.raw_uri.clone());
        set("X-Forwarded-Ssl", "on".into());
        let forwarded_for = header_all(headers, "x-forwarded-for").join(", ");
        set(
            "X-Forwarded-For",
            if forwarded_for.is_empty() {
                remote.clone()
            } else {
                format!("{forwarded_for}, {remote}")
            },
        );
        set("X-Real-IP", remote);

        if ctx.from_base_path {
            set("X-Ingress-Path", ctx.ingress.clone());
        }

        if let Some(auth) = auth {
            for (name, value) in &auth.headers {
                if !value.is_empty() {
                    set(name, value.clone());
                }
            }
        }

        result
    }

    #[allow(clippy::too_many_arguments)]
    async fn proxy_http(
        self: &Arc<Self>,
        request: Request<Incoming>,
        ctx: &mut Context,
        url: &str,
        auth: Option<&AuthResult>,
        add_headers: &[(&str, &str)],
        cache: Option<(String, Option<OwnedMutexGuard<()>>)>,
        cache_status: Option<&str>,
    ) -> Response<Body> {
        let (parts, body) = request.into_parts();

        if parts
            .headers
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<usize>().ok())
            .is_some_and(|l| l > MAX_BODY_SIZE)
        {
            return error_page(413);
        }

        let headers = self.upstream_headers(&parts.headers, ctx, auth, false);
        let mut builder = Request::builder().method(parts.method.clone()).uri(url);

        for (name, value) in &headers {
            builder = builder.header(name.as_str(), value.as_str());
        }

        let has_body = parts.method != Method::GET && parts.method != Method::HEAD
            || parts.headers.contains_key(header::CONTENT_LENGTH)
            || parts.headers.contains_key(header::TRANSFER_ENCODING);
        let upstream_body = if has_body {
            Limited::new(body, MAX_BODY_SIZE).boxed()
        } else {
            empty()
        };
        let upstream_request = match builder.body(upstream_body) {
            Ok(r) => r,
            Err(e) => {
                log_error(
                    &format!("upstream request failed: {e}, upstream: \"{url}\""),
                    Some(&ctx.info),
                );
                return error_page(502);
            }
        };
        let started = Instant::now();
        let upstream =
            match tokio::time::timeout(UPSTREAM_TIMEOUT, self.client.request(upstream_request))
                .await
            {
                Ok(Ok(response)) => response,
                Ok(Err(e)) => {
                    let too_large = std::error::Error::source(&e)
                        .is_some_and(|s| s.to_string().contains("length limit exceeded"));

                    if too_large {
                        return error_page(413);
                    }

                    log_error(
                        &format!("upstream request failed: {e:?}, upstream: \"{url}\""),
                        Some(&ctx.info),
                    );
                    return error_page(502);
                }
                Err(_) => {
                    log_error(
                        &format!("upstream timed out, upstream: \"{url}\""),
                        Some(&ctx.info),
                    );
                    return error_page(504);
                }
            };
        ctx.upstream_time = Some(started.elapsed());
        let (upstream_parts, upstream_body) = upstream.into_parts();
        let response_headers: Vec<(HeaderName, HeaderValue)> = upstream_parts
            .headers
            .iter()
            .filter(|(name, _)| {
                let n = name.as_str();
                !HOP_BY_HOP_HEADERS.contains(&n)
                    && !matches!(n, "date" | "server" | "content-length")
            })
            .map(|(name, value)| {
                let value = if matches!(name.as_str(), "location" | "refresh") {
                    value
                        .to_str()
                        .ok()
                        .and_then(|v| HeaderValue::from_str(&location_header(v, ctx.scheme)).ok())
                        .unwrap_or_else(|| value.clone())
                } else {
                    value.clone()
                };
                (name.clone(), value)
            })
            .collect();
        let content_length = upstream_parts
            .headers
            .get(header::CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok());
        let mut upstream_body: Body = upstream_body.map_err(|e| Box::new(e) as BoxError).boxed();
        let mut prefix = Bytes::new();

        if let Some((key, guard)) = cache {
            let ttl = ApiCache::ttl(upstream_parts.status, &upstream_parts.headers);

            if ttl > 0 && content_length.is_none_or(|l| l as usize <= ApiCache::MAX_ENTRY_BYTES) {
                let (content, complete, rest) =
                    read_limited(upstream_body, ApiCache::MAX_ENTRY_BYTES).await;

                if complete {
                    let now = Instant::now();
                    self.api_cache.put(
                        key,
                        CachedResponse {
                            status: StatusCode::OK,
                            headers: response_headers.clone(),
                            body: content.clone(),
                            expires: now + Duration::from_secs(ttl),
                            last_used: now,
                        },
                    );
                    drop(guard);
                    return replay(
                        &CachedResponse {
                            status: StatusCode::OK,
                            headers: response_headers,
                            body: content,
                            expires: now,
                            last_used: now,
                        },
                        auth,
                        add_headers,
                        cache_status,
                    );
                }

                prefix = content;
                upstream_body = rest;
            }

            drop(guard);
        }

        let body: Body = if prefix.is_empty() {
            upstream_body
        } else {
            let first = stream::once(async move { Ok::<_, BoxError>(Frame::data(prefix)) });
            BodyExt::boxed(StreamBody::new(
                first.chain(upstream_body.into_data_stream().map_ok(Frame::data)),
            ))
        };
        let mut response = Response::new(body);
        *response.status_mut() = upstream_parts.status;

        for (name, value) in response_headers {
            response.headers_mut().append(name, value);
        }

        finish_headers(&mut response, auth, add_headers, cache_status);

        if let Some(length) = content_length
            && parts.method != Method::HEAD
        {
            response
                .headers_mut()
                .insert(header::CONTENT_LENGTH, HeaderValue::from(length));
        }

        response
    }

    async fn proxy_websocket(
        self: &Arc<Self>,
        mut request: Request<Incoming>,
        ctx: &mut Context,
        url: &str,
        auth: Option<&AuthResult>,
    ) -> Response<Body> {
        let Some(client_key) = request.headers().get("sec-websocket-key").cloned() else {
            return error_page(400);
        };
        let headers = self.upstream_headers(request.headers(), ctx, auth, true);
        let protocols = header_str(request.headers(), "sec-websocket-protocol").to_string();
        let ws_url = url.replacen("http://", "ws://", 1);
        let authority = ws_url
            .trim_start_matches("ws://")
            .split('/')
            .next()
            .unwrap_or("127.0.0.1")
            .to_string();
        let mut builder = Request::get(&ws_url)
            .header(
                "Sec-WebSocket-Key",
                tungstenite::handshake::client::generate_key(),
            )
            .header("Sec-WebSocket-Version", "13")
            .header("Connection", "Upgrade")
            .header("Upgrade", "websocket");

        for (name, value) in &headers {
            if name.eq_ignore_ascii_case("host") {
                continue;
            }

            builder = builder.header(name.as_str(), value.as_str());
        }

        builder = builder.header("Host", authority);

        if !protocols.trim().is_empty() {
            builder = builder.header("Sec-WebSocket-Protocol", protocols.trim());
        }

        let Ok(upstream_request) = builder.body(()) else {
            return error_page(400);
        };
        let config = tungstenite::protocol::WebSocketConfig {
            max_message_size: None,
            max_frame_size: None,
            ..Default::default()
        };
        let started = Instant::now();
        let (upstream, upstream_response) = match tokio::time::timeout(
            UPSTREAM_TIMEOUT,
            tokio_tungstenite::connect_async_with_config(upstream_request, Some(config), true),
        )
        .await
        {
            Ok(Ok(connected)) => connected,
            Ok(Err(tungstenite::Error::Http(response))) => {
                let status = response.status().as_u16();
                log_error(
                    &format!("upstream websocket handshake failed: {status}, upstream: \"{url}\""),
                    Some(&ctx.info),
                );
                return error_page(if (400..600).contains(&status) {
                    status
                } else {
                    502
                });
            }
            Ok(Err(e)) => {
                log_error(
                    &format!("upstream websocket failed: {e}, upstream: \"{url}\""),
                    Some(&ctx.info),
                );
                return error_page(502);
            }
            Err(_) => {
                log_error(
                    &format!("upstream websocket timed out, upstream: \"{url}\""),
                    Some(&ctx.info),
                );
                return error_page(504);
            }
        };
        ctx.upstream_time = Some(started.elapsed());
        let mut response = Response::new(empty());
        *response.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
        set_header(&mut response, "connection", "Upgrade");
        set_header(&mut response, "upgrade", "websocket");
        set_header(
            &mut response,
            "sec-websocket-accept",
            &derive_accept_key(client_key.as_bytes()),
        );

        if let Some(protocol) = upstream_response.headers().get("sec-websocket-protocol") {
            response
                .headers_mut()
                .insert("sec-websocket-protocol", protocol.clone());
        }

        if let Some(auth) = auth {
            auth.apply(&mut response);
        }

        let mut shutdown = self.shutdown.subscribe();
        let upgrade = hyper::upgrade::on(&mut request);

        tokio::spawn(async move {
            let Ok(upgraded) = upgrade.await else {
                return;
            };
            let client = WebSocketStream::from_raw_socket(
                TokioIo::new(upgraded),
                Role::Server,
                Some(config),
            )
            .await;
            let (mut client_tx, mut client_rx) = client.split();
            let (mut upstream_tx, mut upstream_rx) = upstream.split();
            let mut client_close: Option<CloseFrame> = None;
            let mut upstream_close: Option<CloseFrame> = None;

            loop {
                tokio::select! {
                    message = client_rx.next() => match message {
                        Some(Ok(Message::Close(frame))) => { client_close = frame; break; }
                        Some(Ok(message)) => {
                            if upstream_tx.send(message).await.is_err() { break; }
                        }
                        _ => break,
                    },
                    message = upstream_rx.next() => match message {
                        Some(Ok(Message::Close(frame))) => { upstream_close = frame; break; }
                        Some(Ok(message)) => {
                            if client_tx.send(message).await.is_err() { break; }
                        }
                        _ => break,
                    },
                    _ = shutdown.recv() => {
                        // tell the client the server is going away, open
                        // websockets would otherwise hold up the shutdown
                        client_close = Some(CloseFrame {
                            code: CloseCode::Away,
                            reason: "Server shutdown".into(),
                        });
                        let _ = client_tx.send(Message::Close(client_close.clone())).await;
                        break;
                    }
                }
            }

            // each end is closed with the code the other end closed with,
            // never with 1006, which must not be sent
            let normal = || CloseFrame {
                code: CloseCode::Normal,
                reason: "".into(),
            };
            let to_upstream = client_close.clone().unwrap_or_else(normal);
            let to_client = upstream_close.unwrap_or_else(|| client_close.unwrap_or_else(normal));
            let _ = tokio::time::timeout(Duration::from_secs(10), async {
                let _ = upstream_tx.send(Message::Close(Some(to_upstream))).await;
                let _ = client_tx.send(Message::Close(Some(to_client))).await;
                let _ = upstream_tx.close().await;
                let _ = client_tx.close().await;
            })
            .await;
        });

        response
    }

    /// The websocket and go2rtc locations.
    async fn proxy_service(
        self: &Arc<Self>,
        request: Request<Incoming>,
        ctx: &mut Context,
        upstream: &str,
        upstream_path: &str,
        methods: Option<&[Method]>,
        go2rtc_stream: bool,
    ) -> Response<Body> {
        if methods.is_some_and(|m| !m.contains(request.method())) {
            // limit_except
            return error_page(403);
        }

        let auth = match self.authenticate(&request, ctx, go2rtc_stream).await {
            Ok(auth) => auth,
            Err(response) => return response,
        };
        let url = format!(
            "{upstream}{}{}",
            quote(upstream_path),
            if ctx.query.is_empty() {
                String::new()
            } else {
                format!("?{}", ctx.query)
            }
        );

        if request.method() == Method::GET
            && header_str(request.headers(), "upgrade").eq_ignore_ascii_case("websocket")
        {
            return self.proxy_websocket(request, ctx, &url, Some(&auth)).await;
        }

        self.proxy_http(request, ctx, &url, Some(&auth), &[], None, None)
            .await
    }

    async fn api_location(
        self: &Arc<Self>,
        request: Request<Incoming>,
        ctx: &mut Context,
    ) -> Response<Body> {
        let path = ctx.path.clone();
        let nested = longest_prefix(&path, &API_PREFIXES);
        let without_api = path["/api".len()..].to_string();

        match nested {
            Some("/api/vod/") => {
                let auth = match self.authenticate(&request, ctx, false).await {
                    Ok(auth) => auth,
                    Err(response) => return response,
                };
                let url = format!(
                    "{API_UPSTREAM}{}{}",
                    quote(&without_api),
                    if ctx.query.is_empty() {
                        String::new()
                    } else {
                        format!("?{}", ctx.query)
                    }
                );
                self.proxy_http(request, ctx, &url, Some(&auth), &[], None, None)
                    .await
            }
            Some(p @ ("/api/login" | "/api/logout" | "/api/auth/first_time_login")) => {
                if p == "/api/auth/first_time_login"
                    && request.method() != Method::GET
                    && request.method() != Method::HEAD
                {
                    return error_page(403);
                }

                // auth_request off, rewrite ^/api(/.*)$ $1 break
                self.proxy_api(request, ctx, &without_api, true, true, false)
                    .await
            }
            Some("/api/stats" | "/api/version") => {
                ctx.access_log = false;
                self.proxy_api(request, ctx, &without_api, false, true, true)
                    .await
            }
            // proxy_pass http://frigate_api/;
            _ => {
                self.proxy_api(request, ctx, &without_api, true, true, true)
                    .await
            }
        }
    }

    async fn proxy_api(
        self: &Arc<Self>,
        request: Request<Incoming>,
        ctx: &mut Context,
        upstream_path: &str,
        no_store: bool,
        cache: bool,
        authenticate: bool,
    ) -> Response<Body> {
        let auth = if authenticate {
            match self.authenticate(&request, ctx, false).await {
                Ok(auth) => Some(auth),
                Err(response) => return response,
            }
        } else {
            None
        };
        let url = format!(
            "{API_UPSTREAM}{}{}",
            quote(upstream_path),
            if ctx.query.is_empty() {
                String::new()
            } else {
                format!("?{}", ctx.query)
            }
        );
        let add_headers: &[(&str, &str)] = if no_store {
            &[("cache-control", "no-store")]
        } else {
            &[]
        };

        if !cache || request.method() != Method::GET {
            return self
                .proxy_http(request, ctx, &url, auth.as_ref(), add_headers, None, None)
                .await;
        }

        // proxy_cache_bypass and proxy_no_cache $cookie_session
        if has_session_cookie(request.headers()) {
            return self
                .proxy_http(request, ctx, &url, auth.as_ref(), add_headers, None, None)
                .await;
        }

        let scope = auth.as_ref().map_or("||".to_string(), AuthResult::scope);
        let key = format!("{}frigate_api{}|{scope}", ctx.scheme, ctx.raw_uri);

        if !matches!(header_str(request.headers(), "x-cache-bypass"), "" | "0") {
            // proxy_cache_bypass: not answered from the cache, but stored
            return self
                .proxy_http(
                    request,
                    ctx,
                    &url,
                    auth.as_ref(),
                    add_headers,
                    Some((key, None)),
                    Some("BYPASS"),
                )
                .await;
        }

        let entry = self.api_cache.get(&key);

        if let Some(entry) = &entry
            && entry.expires > Instant::now()
        {
            return replay(entry, auth.as_ref(), add_headers, Some("HIT"));
        }

        let lock = self.api_cache.lock(&key);

        if let Some(entry) = &entry
            && lock.try_lock().is_err()
        {
            // proxy_cache_use_stale updating
            return replay(entry, auth.as_ref(), add_headers, Some("UPDATING"));
        }

        // proxy_cache_lock, then nginx goes to the upstream without caching
        let Ok(guard) = tokio::time::timeout(ApiCache::LOCK_TIMEOUT, lock.lock_owned()).await
        else {
            return self
                .proxy_http(request, ctx, &url, auth.as_ref(), add_headers, None, None)
                .await;
        };

        if let Some(fresh) = self.api_cache.get(&key)
            && fresh.expires > Instant::now()
        {
            return replay(&fresh, auth.as_ref(), add_headers, Some("HIT"));
        }

        let status = if entry.is_some() { "EXPIRED" } else { "MISS" };
        self.proxy_http(
            request,
            ctx,
            &url,
            auth.as_ref(),
            add_headers,
            Some((key, Some(guard))),
            Some(status),
        )
        .await
    }

    // recordings

    async fn vod_location(
        self: &Arc<Self>,
        request: Request<Incoming>,
        ctx: &mut Context,
    ) -> Result<Response<Body>, VodError> {
        let auth = match self.authenticate(&request, ctx, false).await {
            Ok(auth) => auth,
            Err(response) => return Ok(response),
        };

        if request.method() != Method::GET && request.method() != Method::HEAD {
            return Ok(error_page(405));
        }

        // the mapping is requested like nginx's subrequest to /api/vod/
        let headers: Vec<(String, String)> = self
            .upstream_headers(request.headers(), ctx, Some(&auth), false)
            .into_iter()
            .filter(|(n, _)| !n.eq_ignore_ascii_case("content-length"))
            .collect();
        let started = Instant::now();
        let (content_type, body) = self
            .vod
            .handle(
                &ctx.path["/vod/".len()..],
                &ctx.query,
                headers,
                &auth.scope(),
            )
            .await?;
        ctx.upstream_time = Some(started.elapsed());
        let mut response = bytes_response(
            request.headers(),
            request.method(),
            body.into(),
            content_type,
        );
        set_header(&mut response, "cache-control", "no-store");
        auth.apply(&mut response);
        Ok(response)
    }

    // files

    async fn media_location(
        self: &Arc<Self>,
        request: Request<Incoming>,
        ctx: &mut Context,
        prefix: &str,
    ) -> Response<Body> {
        let auth = match self.authenticate(&request, ctx, false).await {
            Ok(auth) => auth,
            Err(response) => return response,
        };

        if request.method() != Method::GET && request.method() != Method::HEAD {
            return error_page(405);
        }

        let clips = prefix == "/clips/";
        let content_type: &(dyn Fn(&str) -> &'static str + Sync) =
            if clips { &clips_type } else { &recording_type };
        let file_path = safe_join(&paths().media_dir, &ctx.path);
        let is_dir = file_path.as_deref().is_some_and(|p| Path::new(p).is_dir());

        let mut response = if is_dir {
            if !ctx.path.ends_with('/') {
                let mut response = Response::new(empty());
                *response.status_mut() = StatusCode::MOVED_PERMANENTLY;
                let location = format!(
                    "{}/{}",
                    quote(&ctx.path),
                    if ctx.query.is_empty() {
                        String::new()
                    } else {
                        format!("?{}", ctx.query)
                    }
                );
                set_header(&mut response, "location", &location);
                return response;
            }

            let dir = file_path.unwrap_or_default();
            let uri = ctx.path.clone();
            tokio::task::spawn_blocking(move || autoindex(&dir, &uri, clips))
                .await
                .unwrap_or_else(|_| error_page(500))
        } else {
            self.serve_static(&request, file_path, content_type).await
        };

        if clips && SUCCESS_STATUSES.contains(&response.status().as_u16()) {
            // expires 7d; add_header Cache-Control "public"
            let expires = http_date(SystemTime::now() + Duration::from_secs(7 * 86400));
            append_header(&mut response, "expires", &expires);
            append_header(&mut response, "cache-control", "max-age=604800");
            append_header(&mut response, "cache-control", "public");
        }

        auth.apply(&mut response);
        response
    }

    /// Serve a file with conditional and range requests, like nginx.
    async fn serve_static<B>(
        &self,
        request: &Request<B>,
        file_path: Option<String>,
        content_type: &(dyn Fn(&str) -> &'static str + Sync),
    ) -> Response<Body> {
        if request.method() != Method::GET && request.method() != Method::HEAD {
            return error_page(405);
        }

        let Some(file_path) = file_path else {
            return error_page(404);
        };
        let open_path = file_path.clone();
        let opened = tokio::task::spawn_blocking(move || {
            let file = open_shared(&open_path)?;
            let metadata = file.metadata()?;
            Ok::<_, io::Error>((file, metadata))
        })
        .await;

        let (file, metadata) = match opened {
            Ok(Ok(opened)) => opened,
            // nginx answers 403 for a directory without an index too
            Ok(Err(e)) if e.kind() == io::ErrorKind::PermissionDenied => return error_page(403),
            _ => return error_page(404),
        };

        if !metadata.is_file() {
            return error_page(404);
        }

        let size = metadata.len();
        let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let mtime = modified
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let last_modified = http_date(SystemTime::UNIX_EPOCH + Duration::from_secs(mtime));
        let etag = format!("\"{mtime:x}-{size:x}\"");
        let headers = request.headers();

        let not_modified = match headers
            .get(header::IF_NONE_MATCH)
            .and_then(|v| v.to_str().ok())
        {
            Some(value) => value
                .split(',')
                .map(|t| t.trim().trim_start_matches("W/"))
                .any(|t| t == "*" || t == etag),
            None => header_str(headers, "if-modified-since") == last_modified,
        };

        if not_modified {
            let mut response = Response::new(empty());
            *response.status_mut() = StatusCode::NOT_MODIFIED;
            set_header(&mut response, "last-modified", &last_modified);
            set_header(&mut response, "etag", &etag);
            return response;
        }

        let (mut start, mut end, mut status) = (0, size, StatusCode::OK);
        let range = header_str(headers, "range");
        let if_range = headers.get(header::IF_RANGE).and_then(|v| v.to_str().ok());
        let mut content_range = None;

        if !range.is_empty() && if_range.is_none_or(|v| v == etag || v == last_modified) {
            match parse_range(range, size) {
                None => {
                    let mut response = error_page(416);
                    set_header(&mut response, "content-range", &format!("bytes */{size}"));
                    return response;
                }
                Some(parsed) if parsed != (0, size) => {
                    (start, end) = parsed;
                    status = StatusCode::PARTIAL_CONTENT;
                    content_range = Some(format!("bytes {start}-{}/{size}", end - 1));
                }
                Some(_) => {}
            }
        }

        let length = end - start;
        let body = if request.method() == Method::HEAD || length == 0 {
            empty()
        } else {
            file_body(tokio::fs::File::from_std(file), start, length)
        };
        let mut response = Response::new(body);
        *response.status_mut() = status;
        set_header(&mut response, "content-type", content_type(&file_path));
        set_header(&mut response, "last-modified", &last_modified);
        set_header(&mut response, "etag", &etag);
        set_header(&mut response, "accept-ranges", "bytes");
        response
            .headers_mut()
            .insert(header::CONTENT_LENGTH, HeaderValue::from(length));

        if let Some(range) = content_range {
            set_header(&mut response, "content-range", &range);
        }

        response
    }

    // web UI

    /// try_files $uri $uri.html $uri/ /index.html
    fn web_file(&self, path: &str, location: &'static str) -> (String, &'static str) {
        let web_dir = &self.settings.web_dir;
        let index = format!("{web_dir}/index.html");
        let Some(candidate) = safe_join(web_dir, path) else {
            return (index, "/");
        };

        if Path::new(&candidate).is_file() {
            return (candidate, location);
        }

        let html = format!("{candidate}.html");

        if Path::new(&html).is_file() {
            return (html, location);
        }

        let dir_index = format!("{candidate}/index.html");

        if Path::new(&candidate).is_dir() && Path::new(&dir_index).is_file() {
            return (dir_index, "/");
        }

        (index, "/")
    }

    async fn serve_web(
        self: &Arc<Self>,
        request: &Request<Incoming>,
        ctx: &mut Context,
        location: &'static str,
    ) -> Response<Body> {
        let (file_path, location) = self.web_file(&ctx.path, location);
        let content_type = mime_type(&file_path);
        let headers: Vec<(&str, String)> = match location {
            "/assets/" | "/fonts/" | "webmanifest" => {
                // expires 1y; add_header Cache-Control "public"
                ctx.access_log = false;
                vec![
                    (
                        "expires",
                        http_date(SystemTime::now() + Duration::from_secs(365 * 86400)),
                    ),
                    ("cache-control", "max-age=31536000".into()),
                    ("cache-control", "public".into()),
                ]
            }
            "/locales/" => {
                ctx.access_log = false;
                vec![("cache-control", "public".into())]
            }
            _ => vec![("cache-control", "no-store".into())],
        };

        let mut response = if location == "webmanifest" || is_filtered_type(content_type) {
            if request.method() != Method::GET && request.method() != Method::HEAD {
                return error_page(405);
            }

            let gateway = self.clone();
            let ingress = ctx.ingress.clone();
            let manifest = location == "webmanifest";
            let path = file_path.clone();

            match tokio::task::spawn_blocking(move || {
                gateway.filtered_web_file(&path, &ingress, manifest)
            })
            .await
            {
                Ok(Ok(body)) => {
                    bytes_response(request.headers(), request.method(), body, content_type)
                }
                _ => return error_page(404),
            }
        } else {
            self.serve_static(request, Some(file_path), &move |_| content_type)
                .await
        };

        if SUCCESS_STATUSES.contains(&response.status().as_u16()) {
            for (name, value) in headers {
                append_header(&mut response, name, &value);
            }
        }

        response
    }

    /// The sub_filter substitutions of the web UI location.
    fn filtered_web_file(
        &self,
        file_path: &str,
        ingress: &str,
        manifest: bool,
    ) -> io::Result<Bytes> {
        let metadata = std::fs::metadata(file_path)?;
        let key: WebCacheKey = (
            file_path.to_string(),
            metadata.modified()?,
            metadata.len(),
            ingress.to_string(),
            manifest,
        );

        if let Some(cached) = self.web_cache.lock().unwrap().0.get(&key) {
            return Ok(cached.clone());
        }

        let mut text = String::from_utf8_lossy(&std::fs::read(file_path)?).into_owned();
        let replacements: Vec<(String, String)> = if manifest {
            vec![
                (
                    "\"start_url\": \"/BASE_PATH/\"".into(),
                    format!("\"start_url\" : \"{ingress}/\""),
                ),
                (
                    "\"src\": \"/BASE_PATH/".into(),
                    format!("\"src\": \"{ingress}/"),
                ),
            ]
        } else {
            vec![
                ("href=\"/BASE_PATH/".into(), format!("href=\"{ingress}/")),
                ("url(/BASE_PATH/".into(), format!("url({ingress}/")),
                ("\"/BASE_PATH/dist/".into(), format!("\"{ingress}/dist/")),
                ("\"/BASE_PATH/js/".into(), format!("\"{ingress}/js/")),
                (
                    "\"/BASE_PATH/assets/".into(),
                    format!("\"{ingress}/assets/"),
                ),
                (
                    "\"/BASE_PATH/locales/".into(),
                    format!("\"{ingress}/locales/"),
                ),
                (
                    "\"/BASE_PATH/monacoeditorwork/".into(),
                    format!("\"{ingress}/assets/"),
                ),
                (
                    "return\"/BASE_PATH/\"".into(),
                    "return window.baseUrl".into(),
                ),
                (
                    "<body>".into(),
                    format!(
                        "<body><script>window.baseUrl=\"{ingress}/\";window.frigateMediaRoot={};</script>",
                        self.media_root
                    ),
                ),
            ]
        };

        for (old, new) in replacements {
            text = text.replace(&old, &new);
        }

        let body = Bytes::from(text);
        let mut cache = self.web_cache.lock().unwrap();
        let (entries, order, size) = &mut *cache;

        if let std::collections::hash_map::Entry::Vacant(vacant) = entries.entry(key.clone()) {
            *size += body.len();
            order.push_back(key);
            vacant.insert(body.clone());
        }

        while *size > WEB_CACHE_BYTES {
            let Some(oldest) = order.pop_front() else {
                break;
            };

            if let Some(evicted) = entries.remove(&oldest) {
                *size -= evicted.len();
            }
        }

        Ok(body)
    }
}

fn has_session_cookie(headers: &HeaderMap) -> bool {
    header_all(headers, "cookie").iter().any(|cookies| {
        cookies.split(';').any(|cookie| {
            cookie
                .trim()
                .split_once('=')
                .is_some_and(|(name, value)| name.trim() == "session" && !value.is_empty())
        })
    })
}

fn set_header(response: &mut Response<Body>, name: &'static str, value: &str) {
    if let Ok(value) = HeaderValue::from_str(value) {
        response.headers_mut().insert(name, value);
    }
}

fn append_header(response: &mut Response<Body>, name: &str, value: &str) {
    if let (Ok(name), Ok(value)) = (
        HeaderName::from_bytes(name.as_bytes()),
        HeaderValue::from_str(value),
    ) {
        response.headers_mut().append(name, value);
    }
}

fn finish_headers(
    response: &mut Response<Body>,
    auth: Option<&AuthResult>,
    add_headers: &[(&str, &str)],
    cache_status: Option<&str>,
) {
    if SUCCESS_STATUSES.contains(&response.status().as_u16()) {
        for (name, value) in add_headers {
            append_header(response, name, value);
        }

        if let Some(status) = cache_status {
            set_header(response, "x-cache-status", status);
        }
    }

    if let Some(auth) = auth {
        auth.apply(response);
    }
}

fn replay(
    entry: &CachedResponse,
    auth: Option<&AuthResult>,
    add_headers: &[(&str, &str)],
    cache_status: Option<&str>,
) -> Response<Body> {
    let mut response = Response::new(full(entry.body.clone()));
    *response.status_mut() = entry.status;

    for (name, value) in &entry.headers {
        if name == header::CONTENT_TYPE {
            response.headers_mut().insert(name.clone(), value.clone());
        } else {
            response.headers_mut().append(name.clone(), value.clone());
        }
    }

    response
        .headers_mut()
        .insert(header::CONTENT_LENGTH, HeaderValue::from(entry.body.len()));
    finish_headers(&mut response, auth, add_headers, cache_status);
    response
}

fn bytes_response(
    headers: &HeaderMap,
    method: &Method,
    body: Bytes,
    content_type: &str,
) -> Response<Body> {
    let mut body = body;
    let mut gzipped = false;

    if is_gzip_type(content_type) && body.len() >= 20 && accepts_gzip(headers) {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::new(6));

        if std::io::Write::write_all(&mut encoder, &body).is_ok()
            && let Ok(compressed) = encoder.finish()
        {
            body = compressed.into();
            gzipped = true;
        }
    }

    let length = body.len();
    let mut response = Response::new(if *method == Method::HEAD {
        empty()
    } else {
        full(body)
    });
    set_header(&mut response, "content-type", content_type);
    response
        .headers_mut()
        .insert(header::CONTENT_LENGTH, HeaderValue::from(length));

    if is_gzip_type(content_type) {
        set_header(&mut response, "vary", "Accept-Encoding");

        if gzipped {
            set_header(&mut response, "content-encoding", "gzip");
        }
    }

    response
}

/// A body that reads a byte range of a file. A file that got shorter ends
/// the body with an error, which closes the connection, so the client knows
/// the response is incomplete.
fn file_body(file: tokio::fs::File, start: u64, length: u64) -> Body {
    let state = (file, start, length, false);
    let chunks = stream::unfold(state, |(mut file, start, remaining, seeked)| async move {
        if remaining == 0 {
            return None;
        }

        if !seeked && let Err(e) = file.seek(SeekFrom::Start(start)).await {
            return Some((Err(Box::new(e) as BoxError), (file, start, 0, true)));
        }

        let mut buffer = vec![0u8; remaining.min(FILE_CHUNK_SIZE as u64) as usize];

        match file.read(&mut buffer).await {
            Ok(0) => Some((
                Err(Box::new(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the file got shorter",
                )) as BoxError),
                (file, start, 0, true),
            )),
            Ok(n) => {
                buffer.truncate(n);
                Some((
                    Ok(Frame::data(Bytes::from(buffer))),
                    (file, start, remaining - n as u64, true),
                ))
            }
            Err(e) => Some((Err(Box::new(e) as BoxError), (file, start, 0, true))),
        }
    });
    BodyExt::boxed(StreamBody::new(chunks))
}

/// Read a body up to limit bytes, returning what was read, whether that is
/// the whole body, and the body that is left.
async fn read_limited(mut body: Body, limit: usize) -> (Bytes, bool, Body) {
    let mut collected = Vec::new();

    while let Some(frame) = body.frame().await {
        match frame {
            Ok(frame) => {
                if let Some(data) = frame.data_ref() {
                    collected.extend_from_slice(data);

                    if collected.len() > limit {
                        return (collected.into(), false, body);
                    }
                }
            }
            Err(_) => return (collected.into(), false, empty()),
        }
    }

    (collected.into(), true, empty())
}

async fn fetch_mapping(
    client: &Client<HttpConnector, Body>,
    api_path: &str,
    headers: Vec<(String, String)>,
) -> (u16, Bytes) {
    let mut builder = Request::get(format!("{API_UPSTREAM}{api_path}"));

    for (name, value) in &headers {
        builder = builder.header(name.as_str(), value.as_str());
    }

    let Ok(request) = builder.body(empty()) else {
        return (502, Bytes::new());
    };

    match client.request(request).await {
        Ok(response) => {
            let status = response.status().as_u16();
            let body = response
                .into_body()
                .map_err(|e| Box::new(e) as BoxError)
                .boxed();
            let (content, _, _) = read_limited(body, 1024 * 1024).await;
            (status, content)
        }
        Err(_) => (502, Bytes::new()),
    }
}

/// Directory listings like nginx autoindex, in HTML or JSON.
fn autoindex(dir_path: &str, uri: &str, as_html: bool) -> Response<Body> {
    let Ok(read) = std::fs::read_dir(dir_path) else {
        return error_page(404);
    };
    let mut entries: Vec<(bool, String, SystemTime, u64)> = read
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();

            if name.starts_with('.') {
                return None;
            }

            let metadata = entry.metadata().ok()?;
            Some((
                metadata.is_dir(),
                name,
                metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH),
                metadata.len(),
            ))
        })
        .collect();
    // directories first, then by name
    entries.sort_by(|a, b| (!a.0, &a.1).cmp(&(!b.0, &b.1)));

    if !as_html {
        let lines: Vec<String> = entries
            .iter()
            .map(|(is_dir, name, mtime, size)| {
                let mut item = format!(
                    "{{ \"name\":{}, \"type\":\"{}\", \"mtime\":\"{}\"",
                    serde_json::to_string(name).unwrap(),
                    if *is_dir { "directory" } else { "file" },
                    http_date(*mtime)
                );

                if !is_dir {
                    item += &format!(", \"size\":{size}");
                }

                item + " }"
            })
            .collect();
        let body = format!(
            "[\n{}{}]\n",
            lines.join(",\n"),
            if lines.is_empty() { "" } else { "\n" }
        );
        let mut response = Response::new(full(body));
        set_header(&mut response, "content-type", "application/json");
        return response;
    }

    let title = html_escape(uri);
    let mut rows = vec!["<a href=\"../\">../</a>".to_string()];

    for (is_dir, name, mtime, size) in &entries {
        let display = format!("{name}{}", if *is_dir { "/" } else { "" });
        let href = format!("{}{}", quote(name), if *is_dir { "/" } else { "" });
        let shown: String = if display.chars().count() <= 50 {
            display.clone()
        } else {
            display.chars().take(47).collect::<String>() + "..>"
        };
        let padding = " ".repeat(51usize.saturating_sub(shown.chars().count()));
        let modified = chrono::DateTime::<chrono::Utc>::from(*mtime).format("%d-%b-%Y %H:%M");
        let size_text = if *is_dir {
            "-".to_string()
        } else {
            size.to_string()
        };
        rows.push(format!(
            "<a href=\"{}\">{}</a>{padding}{modified} {size_text:>19}",
            html_escape(&href),
            html_escape(&shown)
        ));
    }

    let body = format!(
        "<html>\r\n<head><title>Index of {title}</title></head>\r\n<body>\r\n\
         <h1>Index of {title}</h1><hr><pre>{}\r\n</pre><hr></body>\r\n</html>\r\n",
        rows.join("\r\n")
    );
    let mut response = Response::new(full(body));
    set_header(&mut response, "content-type", "text/html");
    response
}

fn listen_socket(host: &str, port: u16) -> io::Result<std::net::TcpListener> {
    use socket2::{Domain, Socket, Type};
    use std::os::windows::io::AsRawSocket;
    use windows_sys::Win32::Networking::WinSock::{SO_EXCLUSIVEADDRUSE, SOL_SOCKET, setsockopt};

    let address: SocketAddr = format!("{}:{port}", format_host(host))
        .parse()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, format!("{host}: {e}")))?;
    let socket = Socket::new(Domain::for_address(address), Type::STREAM, None)?;
    let enable: i32 = 1;

    // no other process can bind the port while the gateway has it
    unsafe {
        setsockopt(
            socket.as_raw_socket() as usize,
            SOL_SOCKET,
            SO_EXCLUSIVEADDRUSE,
            &enable as *const i32 as *const u8,
            4,
        )
    };

    if address.is_ipv6() {
        socket.set_only_v6(true)?;
    }

    socket.bind(&address.into())?;
    socket.listen(1024)?;
    socket.set_nonblocking(true)?;
    Ok(socket.into())
}

async fn accept_loop(
    gateway: Arc<Gateway>,
    listener: TcpListener,
    settings: Listener,
    tls: Option<tokio_rustls::TlsAcceptor>,
) {
    let mut shutdown = gateway.shutdown.subscribe();

    loop {
        let (stream, remote) = tokio::select! {
            accepted = listener.accept() => match accepted {
                Ok(accepted) => accepted,
                Err(_) => continue,
            },
            _ = shutdown.recv() => return,
        };
        let _ = stream.set_nodelay(true);
        let gateway = gateway.clone();
        let settings = settings.clone();
        let tls = tls.clone();
        gateway.connections.fetch_add(1, Ordering::SeqCst);

        tokio::spawn(async move {
            let service_gateway = gateway.clone();
            let service = hyper::service::service_fn(move |request| {
                let gateway = service_gateway.clone();
                let settings = settings.clone();
                async move { Ok::<_, Infallible>(gateway.handle(request, settings, remote).await) }
            });
            let builder = hyper::server::conn::http1::Builder::new();

            match tls {
                Some(acceptor) => {
                    if let Ok(stream) = acceptor.accept(stream).await {
                        let _ = builder
                            .serve_connection(TokioIo::new(stream), service)
                            .with_upgrades()
                            .await;
                    }
                }
                None => {
                    let _ = builder
                        .serve_connection(TokioIo::new(stream), service)
                        .with_upgrades()
                        .await;
                }
            }

            gateway.connections.fetch_sub(1, Ordering::SeqCst);
        });
    }
}

#[allow(deprecated)]
async fn serve(stop_on_stdin_eof: bool) -> i32 {
    let _ = rustls::crypto::ring::default_provider().install_default();
    let settings = read_gateway_settings();
    let mut acceptor = None;
    let mut resolver = None;

    if settings.tls_enabled {
        match tls::ensure_certificate(&settings.cert_dir) {
            Ok(true) => log_info(&format!(
                "No TLS certificate found. Generated a self signed certificate in {}",
                settings.cert_dir
            )),
            Ok(false) => {}
            Err(e) => log_error(&format!("unable to create a TLS certificate: {e}"), None),
        }

        let _ = std::fs::create_dir_all(&settings.acme_dir);

        match CertResolver::load(&settings.cert_dir)
            .and_then(|r| Ok((tls::server_config(r.clone())?, r)))
        {
            Ok((config, loaded)) => {
                acceptor = Some(tokio_rustls::TlsAcceptor::from(Arc::new(config)));
                resolver = Some(loaded);
            }
            Err(e) => {
                log_error(&format!("unable to load the TLS certificate: {e}"), None);
                return 1;
            }
        }
    }

    log_info("Starting gateway...");
    let gateway = Gateway::new(settings.clone());
    let (stop_tx, mut stop_rx) = tokio::sync::mpsc::unbounded_channel::<()>();

    {
        let stop = stop_tx.clone();
        *CTRL_STOP.lock().unwrap() = Some(stop);
        unsafe {
            windows_sys::Win32::System::Console::SetConsoleCtrlHandler(Some(on_console_ctrl), 1);
        }
    }

    if stop_on_stdin_eof {
        let stop = stop_tx.clone();
        crate::launcher::call_when_stdin_closes(move || {
            let _ = stop.send(());
        });
    }

    let mut tasks = Vec::new();

    for listener in &settings.listeners {
        for host in &listener.hosts {
            let socket = match listen_socket(host, listener.port).and_then(TcpListener::from_std) {
                Ok(socket) => socket,
                Err(e) => {
                    log_error(
                        &format!(
                            "unable to start the gateway: bind to {}:{} failed: {e}",
                            format_host(host),
                            listener.port
                        ),
                        None,
                    );
                    return 1;
                }
            };
            let tls = if listener.tls { acceptor.clone() } else { None };
            tasks.push(tokio::spawn(accept_loop(
                gateway.clone(),
                socket,
                listener.clone(),
                tls,
            )));
        }

        let scheme = if listener.tls { "https" } else { "http" };
        let addresses: Vec<String> = listener
            .hosts
            .iter()
            .map(|h| format!("{scheme}://{}:{}", format_host(h), listener.port))
            .collect();
        log_info(&format!(
            "Listening on {}{}",
            addresses.join(", "),
            if listener.internal {
                " (internal, no authentication)"
            } else {
                ""
            }
        ));
    }

    if let Some(resolver) = resolver {
        let cert_dir = settings.cert_dir.clone();
        tokio::spawn(async move {
            // reload the certificate when it changes, like the certsync service
            let mut mtime = tls::certificate_mtime(&cert_dir);

            loop {
                tokio::time::sleep(Duration::from_secs(CERT_CHECK_SECONDS)).await;
                let current = tls::certificate_mtime(&cert_dir);

                if current == mtime {
                    continue;
                }

                match resolver.reload(&cert_dir) {
                    Ok(()) => {
                        mtime = current;
                        log_info("Reloaded the TLS certificate");
                    }
                    Err(e) => log_error(&format!("unable to load the TLS certificate: {e}"), None),
                }
            }
        });
    }

    stop_rx.recv().await;
    log_info("Stopping gateway...");
    let _ = gateway.shutdown.send(());
    let deadline = Instant::now() + Duration::from_secs(SHUTDOWN_SECONDS);

    while gateway.connections.load(Ordering::SeqCst) > 0 && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    0
}

static CTRL_STOP: Mutex<Option<tokio::sync::mpsc::UnboundedSender<()>>> = Mutex::new(None);

unsafe extern "system" fn on_console_ctrl(_: u32) -> i32 {
    if let Ok(guard) = CTRL_STOP.lock()
        && let Some(stop) = guard.as_ref()
    {
        let _ = stop.send(());
    }

    1
}

pub fn main(stop_on_stdin_eof: bool) -> i32 {
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            log_error(&format!("unable to start the gateway: {e}"), None);
            return 1;
        }
    };
    let code = runtime.block_on(serve(stop_on_stdin_eof));
    runtime.shutdown_timeout(Duration::from_secs(1));
    code
}

/// Parse a URI the way the tests and the VOD fetcher build them.
pub fn parse_uri(text: &str) -> Option<Uri> {
    text.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_paths_like_nginx() {
        assert_eq!(normalize_uri("/a/./b/../c").as_deref(), Some("/a/c"));
        assert_eq!(normalize_uri("/a/b/").as_deref(), Some("/a/b/"));
        assert_eq!(normalize_uri("/a/b/..").as_deref(), Some("/a/"));
        assert_eq!(normalize_uri("/%61pi/x%20y").as_deref(), Some("/api/x y"));
        assert_eq!(normalize_uri("/"), Some("/".into()));
        assert_eq!(normalize_uri("/.."), None);
        assert_eq!(normalize_uri("/a/%00"), None);
        assert_eq!(normalize_uri("a"), None);
    }

    #[test]
    fn picks_the_longest_prefix() {
        assert_eq!(
            longest_prefix("/api/vod/x", &API_PREFIXES),
            Some("/api/vod/")
        );
        assert_eq!(
            longest_prefix("/live/mse/api/ws?src=x", &SERVER_PREFIXES),
            Some("/live/mse/api/ws")
        );
        assert_eq!(longest_prefix("/index.html", &SERVER_PREFIXES), Some("/"));
        assert_eq!(longest_prefix("/ws", &SERVER_PREFIXES), Some("/ws"));
    }

    #[test]
    fn parses_ranges() {
        assert_eq!(parse_range("bytes=0-99", 1000), Some((0, 100)));
        assert_eq!(parse_range("bytes=900-", 1000), Some((900, 1000)));
        assert_eq!(parse_range("bytes=-100", 1000), Some((900, 1000)));
        assert_eq!(parse_range("bytes=500-5000", 1000), Some((500, 1000)));
        assert_eq!(parse_range("bytes=1000-", 1000), None);
        assert_eq!(parse_range("bytes=-0", 1000), None);
        assert_eq!(parse_range("bytes=0-1,5-6", 1000), Some((0, 1000)));
        assert_eq!(parse_range("items=0-1", 1000), Some((0, 1000)));
        assert_eq!(parse_range("bytes=x-1", 1000), Some((0, 1000)));
    }

    #[test]
    fn quotes_like_python() {
        assert_eq!(quote("/a b/ü~_.-"), "/a%20b/%C3%BC~_.-");
        assert_eq!(quote("/x?y#z"), "/x%3Fy%23z");
    }

    #[test]
    fn gzip_negotiation() {
        let mut headers = HeaderMap::new();
        assert!(!accepts_gzip(&headers));
        headers.insert("accept-encoding", HeaderValue::from_static("br, gzip"));
        assert!(accepts_gzip(&headers));
        headers.insert("accept-encoding", HeaderValue::from_static("gzip;q=0"));
        assert!(!accepts_gzip(&headers));
    }

    #[test]
    fn host_helpers() {
        assert_eq!(strip_port("example.com:8971"), "example.com");
        assert_eq!(strip_port("[::1]:8971"), "[::1]");
        assert_eq!(strip_port("::1"), "::1");
        assert_eq!(format_host("::"), "[::]");
        assert_eq!(location_header("http://x/y", "https"), "https://x/y");
    }

    #[test]
    fn api_cache_ttl() {
        let mut headers = HeaderMap::new();
        headers.insert("content-type", HeaderValue::from_static("application/json"));
        assert_eq!(ApiCache::ttl(StatusCode::OK, &headers), 5);
        headers.insert("cache-control", HeaderValue::from_static("max-age=30"));
        assert_eq!(ApiCache::ttl(StatusCode::OK, &headers), 30);
        headers.insert("cache-control", HeaderValue::from_static("no-store"));
        assert_eq!(ApiCache::ttl(StatusCode::OK, &headers), 0);
        assert_eq!(ApiCache::ttl(StatusCode::NOT_FOUND, &HeaderMap::new()), 0);
    }

    #[test]
    fn session_cookie() {
        let mut headers = HeaderMap::new();
        headers.insert("cookie", HeaderValue::from_static("a=1; session=xyz"));
        assert!(has_session_cookie(&headers));
        headers.insert("cookie", HeaderValue::from_static("frigate_token=1"));
        assert!(!has_session_cookie(&headers));
    }

    #[test]
    fn mime_types() {
        assert_eq!(mime_type("/x/index.HTML"), "text/html");
        assert_eq!(
            mime_type("/x/site.webmanifest"),
            "application/manifest+json"
        );
        assert_eq!(mime_type("/x/.hidden"), DEFAULT_TYPE);
        assert_eq!(clips_type("a.webp"), "image/webp");
        assert_eq!(recording_type("a.jpg"), DEFAULT_TYPE);
    }
}
