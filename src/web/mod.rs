//! The web page: the lights, their links, and the few things that need a
//! person (add, edit, remove, blink, reconnect, update, reset). It never drives a
//! light; that is what DMX is for.
//!
//! A small HTTP/1.1 server (`hyper`) on its own port, `[web]` in the config.
//! The page's files are built into the binary. It reads [`Status`] and asks
//! [`Actions`]; it has no other way into the bridge, and nothing that goes wrong
//! in here may touch the lights: a port that is taken is retried, a connection
//! that misbehaves is dropped, and the bridge carries on either way.
//!
//! **Who may use it.** By default anyone on the network, as with Art-Net
//! itself. With `password` set, nothing but the empty page is served without it
//! ([`auth`]). A web page on the internet must not be able to use a visitor's
//! browser to reach the bridge, password or not, so:
//! - every request that does something needs a header ([`MARK`]) that a browser
//!   will not send to another site without asking it first, and this server
//!   never says yes;
//! - without a password, only a `Host` that cannot be a name on the public
//!   internet is answered ([`host_is_local`]), which stops a site from pointing
//!   its own name at the bridge's address.

pub mod auth;

use std::convert::Infallible;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use futures::future::BoxFuture;
use futures::{Stream, StreamExt};
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full, Limited, StreamBody};
use hyper::body::{Bytes, Frame, Incoming};
use hyper::header::{self, HeaderValue};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinSet;
use tracing::{debug, error, info, warn};

use crate::config::{self, LightEdit};
use crate::firmware;
use crate::models::Shape;
use crate::profile::Profile;
use crate::status::Status;
use auth::{Auth, Login};

/// The header every POST must carry (any value).
const MARK: &str = "x-neewer-bridge";
/// The most a request body may hold; the page's own are under 300 bytes.
const MAX_BODY: usize = 16 * 1024;
/// The most the line in front of an uploaded file may hold.
const MAX_UPLOAD_HEAD: usize = 2 * 1024;
/// Files taken in at once: they are held in memory.
const MAX_UPLOADS: usize = 2;
/// How long a client may take to send a request's head, or its body.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a client may leave what it is sent unread.
const UNREAD_LIMIT: Duration = Duration::from_secs(if cfg!(test) { 1 } else { 20 });
/// Connections served at once, and how many of those may be live feeds.
const MAX_CONNECTIONS: usize = 128;
const MAX_FEEDS: usize = 32;
/// How often a live feed looks for something new, and how often it says it is
/// still there. The page calls the bridge lost after 10 s of silence.
const FEED_EVERY: Duration = Duration::from_millis(250);
/// How old a status may be when it is told. A little less than [`FEED_EVERY`], so
/// every look of a feed gets a new one.
const TOLD_FOR: Duration = Duration::from_millis(200);
const BEAT_EVERY: Duration = Duration::from_secs(3);
/// How soon to try a port again that could not be had.
const BIND_RETRY: Duration = Duration::from_secs(30);

/// Why the bridge will not do what the page asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The request itself makes no sense.
    Invalid(String),
    /// There is no such light.
    Unknown(String),
    /// Not now: something else is going on.
    Busy(String),
    /// It was tried and did not work.
    Failed(String),
}

impl Refusal {
    fn answer(self) -> Reply {
        let (code, why) = match self {
            Refusal::Invalid(w) => (StatusCode::UNPROCESSABLE_ENTITY, w),
            Refusal::Unknown(w) => (StatusCode::NOT_FOUND, w),
            Refusal::Busy(w) => (StatusCode::CONFLICT, w),
            Refusal::Failed(w) => (StatusCode::INTERNAL_SERVER_ERROR, w),
        };
        refuse(code, &why)
    }
}

pub type Done<T = ()> = std::result::Result<T, Refusal>;

/// A light in range that is not in the config.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Nearby {
    pub mac: String,
    /// What it advertises.
    pub ble_name: String,
    /// The catalog's name for it, which it is offered under.
    pub model: Option<String>,
    pub shape: Shape,
    pub signal: Option<i16>,
    /// The profile it would get if nothing else says otherwise.
    pub profile: &'static str,
    pub color: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NewLight {
    pub mac: String,
    #[serde(default)]
    pub name: String,
    pub universe: u16,
    pub address: u16,
    pub profile: String,
}

/// The line in front of an uploaded file: JSON, then a line feed, then the file.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UploadHead {
    mac: String,
    file: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    start: bool,
}

/// Firmware for a light, as uploaded.
#[derive(Clone, PartialEq, Eq)]
pub struct Upload {
    pub mac: String,
    /// What the file is called: that says which model and version it is.
    pub file: String,
    /// The version somebody typed in, or nothing.
    pub version: String,
    pub bytes: Vec<u8>,
    /// Send it to the light, rather than only look at it.
    pub start: bool,
}

/// What can be said about an uploaded file that a light may get.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Checked {
    /// The version, if it says so in its name or somebody typed it in.
    pub version: Option<String>,
    /// The version the light runs, if it says so.
    pub runs: Option<String>,
    pub size: usize,
    /// This very light's name stands in it. Otherwise nobody can tell.
    pub sure: bool,
    /// About how long sending it takes.
    pub minutes: usize,
}

/// What to change about a light; what is left out stays as it is.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EditLight {
    mac: String,
    name: Option<String>,
    universe: Option<u16>,
    address: Option<u16>,
    profile: Option<String>,
}

/// What the page can ask of the bridge.
pub trait Actions: Send + Sync + 'static {
    /// Blink a configured light.
    fn blink<'a>(&'a self, mac: &'a str) -> BoxFuture<'a, Done>;
    /// Drop a configured light's link and connect again, or stop waiting and
    /// try now.
    fn reconnect<'a>(&'a self, mac: &'a str) -> BoxFuture<'a, Done>;
    /// Lights in range that are not configured. Asking keeps the bridge looking
    /// for a while.
    fn nearby(&self) -> BoxFuture<'_, Done<Vec<Nearby>>>;
    /// Blink one of those.
    fn blink_nearby<'a>(&'a self, mac: &'a str) -> BoxFuture<'a, Done>;
    fn add(&self, light: NewLight) -> BoxFuture<'_, Done>;
    fn edit<'a>(&'a self, mac: &'a str, edit: LightEdit) -> BoxFuture<'a, Done>;
    fn remove<'a>(&'a self, mac: &'a str) -> BoxFuture<'a, Done>;
    /// Look at firmware for a configured light and, if asked to, send it. Answers
    /// when the light has begun to take it; the [`Status`] has the rest.
    fn update(&self, upload: Upload) -> BoxFuture<'_, Done<Checked>>;
    /// Read the config again and start over with it.
    fn restart(&self) -> BoxFuture<'_, Done>;
    /// Whether this system lets the bridge reset its Bluetooth at all.
    fn can_reset(&self) -> bool;
    /// Power-cycle the Bluetooth adapter.
    fn reset_bluetooth(&self) -> BoxFuture<'_, Done>;
}

/// Everything a request needs.
pub struct App {
    status: Arc<Status>,
    actions: Arc<dyn Actions>,
    auth: Auth,
    feeds: Arc<Semaphore>,
    uploads: Arc<Semaphore>,
    /// The last status told, and when. Shared by everyone who asks: making one
    /// costs enough for a flood of questions to hold up the lights.
    told: Mutex<Option<(Instant, Arc<Told>)>>,
}

/// The status as two JSON texts: everything but the log, and the log. Apart, so
/// a changing color does not send the whole log again four times a second.
struct Told {
    status: String,
    log: String,
}

impl App {
    pub fn new(status: Arc<Status>, actions: Arc<dyn Actions>) -> Arc<Self> {
        Arc::new(Self {
            status,
            actions,
            auth: Auth::default(),
            feeds: Arc::new(Semaphore::new(MAX_FEEDS)),
            uploads: Arc::new(Semaphore::new(MAX_UPLOADS)),
            told: Mutex::default(),
        })
    }
}

/// Serve the page as `settings` says, for as long as it is not dropped: follows
/// every change to them, and keeps trying for a port it cannot have yet.
pub async fn serve(app: Arc<App>, mut settings: watch::Receiver<config::Web>) {
    let mut complained = false;
    loop {
        let cfg = settings.borrow_and_update().clone();
        app.auth.set_password(&cfg.password);
        if !cfg.enabled {
            info!("the web page is off ([web] enabled = false)");
            if settings.changed().await.is_err() {
                return;
            }
            continue;
        }
        let bound = match config::parse_ip(&cfg.bind_ip) {
            Ok(ip) => TcpListener::bind(SocketAddr::new(ip, cfg.port)).await,
            Err(e) => Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, e)),
        };
        match bound {
            Ok(listener) => {
                complained = false;
                info!(
                    password = !cfg.password.is_empty(),
                    "the web page is at {}",
                    listener.local_addr().map(address_to_open).unwrap_or_default()
                );
                if !accept(&app, listener, &mut settings, &cfg).await {
                    return;
                }
            }
            Err(e) => {
                // The lights do not need the page: say so once and keep trying.
                if !complained {
                    complained = true;
                    error!(
                        bind_ip = %cfg.bind_ip, port = cfg.port, error = %e, retry_secs = BIND_RETRY.as_secs(),
                        "cannot serve the web page — is something else on that port? ([web] port). \
                         The lights are not affected; trying again"
                    );
                }
                tokio::select! {
                    _ = tokio::time::sleep(BIND_RETRY) => {}
                    changed = settings.changed() => {
                        if changed.is_err() {
                            return;
                        }
                        complained = false;
                    }
                }
            }
        }
    }
}

/// Take connections until the page has to move or go (`true`), or nobody is
/// left to say so (`false`). A new password alone does not interrupt anyone
/// who knows it.
async fn accept(
    app: &Arc<App>,
    listener: TcpListener,
    settings: &mut watch::Receiver<config::Web>,
    serving: &config::Web,
) -> bool {
    let room = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    // Dropped, and every connection with it, on the way out.
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            changed = settings.changed() => {
                if changed.is_err() {
                    return false;
                }
                let now = settings.borrow_and_update().clone();
                app.auth.set_password(&now.password);
                if (now.enabled, &now.bind_ip, now.port) != (serving.enabled, &serving.bind_ip, serving.port) {
                    return true;
                }
            }
            Some(_) = connections.join_next() => {}
            taken = listener.accept() => match taken {
                Ok((stream, from)) => {
                    let Ok(permit) = room.clone().try_acquire_owned() else {
                        debug!(%from, "too many connections to the web page; turned one away");
                        continue;
                    };
                    let app = app.clone();
                    connections.spawn(async move {
                        let _ = stream.set_nodelay(true);
                        connection(app, stream, from.ip(), permit).await;
                    });
                }
                Err(e) => {
                    // Out of file descriptors, most likely: give it a moment
                    // rather than spin.
                    warn!(error = %e, "could not take a connection to the web page");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            },
        }
    }
}

/// A connection whose other end has to read what it is sent: one that takes
/// nothing for [`UNREAD_LIMIT`] is given up, or a few of them would hold every
/// place there is.
struct Patient {
    stream: TcpStream,
    /// Runs while a write is stuck.
    until: Option<Pin<Box<tokio::time::Sleep>>>,
}

impl Patient {
    fn watched<T>(&mut self, cx: &mut Context<'_>, wrote: Poll<std::io::Result<T>>) -> Poll<std::io::Result<T>> {
        if wrote.is_ready() {
            self.until = None;
            return wrote;
        }
        let until = self.until.get_or_insert_with(|| Box::pin(tokio::time::sleep(UNREAD_LIMIT)));
        until.as_mut().poll(cx).map(|()| Err(std::io::ErrorKind::TimedOut.into()))
    }
}

impl AsyncRead for Patient {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for Patient {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<std::io::Result<usize>> {
        let wrote = Pin::new(&mut self.stream).poll_write(cx, buf);
        self.watched(cx, wrote)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }
    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        let wrote = Pin::new(&mut self.stream).poll_write_vectored(cx, bufs);
        self.watched(cx, wrote)
    }
}

async fn connection(app: Arc<App>, stream: TcpStream, from: IpAddr, _permit: OwnedSemaphorePermit) {
    let service = service_fn(move |req| {
        let app = app.clone();
        async move { Ok::<_, Infallible>(finish(respond(&app, req, from).await)) }
    });
    let served = hyper::server::conn::http1::Builder::new()
        .timer(TokioTimer::new())
        .header_read_timeout(REQUEST_TIMEOUT)
        .max_buf_size(32 * 1024)
        .serve_connection(TokioIo::new(Patient { stream, until: None }), service)
        .await;
    if let Err(e) = served {
        // A browser that went away, nearly always.
        debug!(error = %e, "a connection to the web page ended early");
    }
}

/// Where to point a browser for a page listening on `at`.
fn address_to_open(at: SocketAddr) -> String {
    let ip = if at.ip().is_unspecified() { lan_ip().unwrap_or(at.ip()) } else { at.ip() };
    format!("http://{}", SocketAddr::new(ip, at.port()))
}

/// This machine's address on the network, if it has one. Connecting a UDP
/// socket sends nothing; it only makes the system pick the way out.
fn lan_ip() -> Option<IpAddr> {
    let s = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    s.local_addr().ok().map(|a| a.ip()).filter(|ip| !ip.is_unspecified())
}

type Body = BoxBody<Bytes, Infallible>;
type Reply = Response<Body>;

fn reply(code: StatusCode, kind: &'static str, body: impl Into<Bytes>) -> Reply {
    let mut r = Response::new(Full::new(body.into()).boxed());
    *r.status_mut() = code;
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static(kind));
    r
}

fn json(value: &impl Serialize) -> Reply {
    match serde_json::to_vec(value) {
        Ok(body) => reply(StatusCode::OK, "application/json", body),
        Err(e) => refuse(StatusCode::INTERNAL_SERVER_ERROR, &e.to_string()),
    }
}

fn refuse(code: StatusCode, why: &str) -> Reply {
    reply(code, "application/json", serde_json::json!({ "error": why }).to_string())
}

fn done(result: Done) -> Reply {
    match result {
        Ok(()) => json(&serde_json::json!({})),
        Err(e) => e.answer(),
    }
}

/// What every answer carries.
fn finish(mut r: Reply) -> Reply {
    let h = r.headers_mut();
    for (name, value) in [
        (
            "content-security-policy",
            "default-src 'none'; script-src 'self'; style-src 'self'; font-src 'self'; img-src 'self' data:; \
             connect-src 'self'; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
        ),
        ("x-content-type-options", "nosniff"),
        ("x-frame-options", "DENY"),
        ("referrer-policy", "no-referrer"),
    ] {
        h.insert(name, HeaderValue::from_static(value));
    }
    h.entry(header::CACHE_CONTROL).or_insert(HeaderValue::from_static("no-store"));
    r
}

/// One of the page's files, built into the binary.
struct Asset {
    path: &'static str,
    kind: &'static str,
    body: &'static [u8],
}

macro_rules! asset {
    ($path:literal, $kind:literal, $file:literal) => {
        Asset { path: $path, kind: $kind, body: include_bytes!(concat!("../../web/", $file)) }
    };
}

const ASSETS: &[Asset] = &[
    asset!("/", "text/html; charset=utf-8", "index.html"),
    asset!("/app.js", "text/javascript; charset=utf-8", "app.js"),
    asset!("/app.css", "text/css; charset=utf-8", "app.css"),
    asset!("/icon.svg", "image/svg+xml", "icon.svg"),
    asset!("/fonts/archivo-500.woff2", "font/woff2", "fonts/archivo-500.woff2"),
    asset!("/fonts/archivo-700.woff2", "font/woff2", "fonts/archivo-700.woff2"),
    asset!("/fonts/archivo-800.woff2", "font/woff2", "fonts/archivo-800.woff2"),
    asset!("/fonts/dm-mono-500.woff2", "font/woff2", "fonts/dm-mono-500.woff2"),
    asset!("/fonts/licenses.txt", "text/plain; charset=utf-8", "fonts/licenses.txt"),
];

impl Asset {
    /// Changes when the file does, so a browser never keeps an old page after
    /// an upgrade and never fetches an unchanged one twice.
    fn tag(&self) -> String {
        use std::hash::{Hash, Hasher};
        let mut h = std::hash::DefaultHasher::new();
        self.body.hash(&mut h);
        format!("\"{:016x}\"", h.finish())
    }

    fn answer(&self, req: &Request<Incoming>) -> Reply {
        let tag = self.tag();
        let known = req
            .headers()
            .get(header::IF_NONE_MATCH)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.split(',').any(|t| t.trim().trim_start_matches("W/") == tag));
        let mut r = if known {
            let mut r = Response::new(Full::new(Bytes::new()).boxed());
            *r.status_mut() = StatusCode::NOT_MODIFIED;
            r
        } else {
            reply(StatusCode::OK, self.kind, Bytes::from_static(self.body))
        };
        let h = r.headers_mut();
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        if let Ok(tag) = HeaderValue::from_str(&tag) {
            h.insert(header::ETAG, tag);
        }
        r
    }
}

/// Whether `host` (a `Host` header) can only mean this network: an address, or
/// a name no public site can have. Pure.
fn host_is_local(host: &str) -> bool {
    let name = match host.strip_prefix('[') {
        // [::1]:8092
        Some(rest) => return rest.split(']').next().is_some_and(|ip| ip.parse::<IpAddr>().is_ok()),
        None => host.rsplit_once(':').map_or(host, |(name, _port)| name),
    };
    let name = name.trim_end_matches('.').to_ascii_lowercase();
    if name.is_empty() {
        return false;
    }
    name.parse::<IpAddr>().is_ok()
        || !name.contains('.')
        || [".local", ".lan", ".home", ".internal", ".localdomain", ".home.arpa", ".localhost"]
            .iter()
            .any(|end| name.ends_with(end))
}

async fn respond(app: &Arc<App>, req: Request<Incoming>, from: IpAddr) -> Reply {
    let path = req.uri().path().to_string();
    let reading = matches!(*req.method(), Method::GET | Method::HEAD);
    if !path.starts_with("/api/") {
        return match ASSETS.iter().find(|a| a.path == path) {
            Some(a) if reading => a.answer(&req),
            Some(_) => refuse(StatusCode::METHOD_NOT_ALLOWED, "only GET works here"),
            None => refuse(StatusCode::NOT_FOUND, "there is nothing here"),
        };
    }
    let host = req.headers().get(header::HOST).and_then(|h| h.to_str().ok()).unwrap_or_default();
    if !app.auth.required() && !host_is_local(host) {
        return refuse(
            StatusCode::FORBIDDEN,
            "open the page by its IP address, or set a [web] password to use this name",
        );
    }
    let cookie = req.headers().get(header::COOKIE).and_then(|c| c.to_str().ok()).unwrap_or_default().to_string();
    let allowed = app.auth.allows(&cookie);
    if reading {
        return match path.as_str() {
            _ if !allowed => refuse(StatusCode::UNAUTHORIZED, "password needed"),
            "/api/status" => reply(StatusCode::OK, "application/json", whole_status(app)),
            "/api/events" => feed(app, cookie),
            "/api/meta" => json(&meta(app)),
            _ => refuse(StatusCode::NOT_FOUND, "there is nothing here"),
        };
    }
    if req.method() != Method::POST {
        return refuse(StatusCode::METHOD_NOT_ALLOWED, "only GET and POST work here");
    }
    if !req.headers().contains_key(MARK) {
        return refuse(StatusCode::FORBIDDEN, "this did not come from the bridge's own page");
    }
    if path != "/api/login" && !allowed {
        return refuse(StatusCode::UNAUTHORIZED, "password needed");
    }
    let upload = path == "/api/firmware";
    // Kept until the answer is out, and the file with it.
    let _room = match upload.then(|| app.uploads.clone().try_acquire_owned()).transpose() {
        Ok(room) => room,
        Err(_) => return refuse(StatusCode::CONFLICT, "somebody else is uploading a file right now"),
    };
    let most = if upload { MAX_UPLOAD_HEAD + firmware::MAX_SIZE } else { MAX_BODY };
    let body = match tokio::time::timeout(REQUEST_TIMEOUT, Limited::new(req.into_body(), most).collect()).await {
        Ok(Ok(body)) => body.to_bytes(),
        Ok(Err(_)) if upload => return refuse(StatusCode::PAYLOAD_TOO_LARGE, "that file is too big for firmware"),
        Ok(Err(_)) => return refuse(StatusCode::PAYLOAD_TOO_LARGE, "the request could not be read"),
        Err(_) => return refuse(StatusCode::REQUEST_TIMEOUT, "the request took too long to arrive"),
    };
    // In a task of its own: a browser that goes away in the middle must not
    // stop a light halfway through a blink, or a config change before it counts.
    let app = app.clone();
    match tokio::spawn(async move { act(&app, &path, &body, &cookie, from).await }).await {
        Ok(answer) => answer,
        Err(e) => {
            error!(error = %e, "a request from the web page failed");
            refuse(StatusCode::INTERNAL_SERVER_ERROR, "that went wrong; the bridge's log has the details")
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Which {
    mac: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Password {
    password: String,
}

fn parsed<'a, T: Deserialize<'a>>(body: &'a [u8]) -> std::result::Result<T, Reply> {
    serde_json::from_slice(body).map_err(|e| refuse(StatusCode::BAD_REQUEST, &format!("bad request: {e}")))
}

/// Take an uploaded file apart from the line in front of it.
fn uploaded(body: &[u8]) -> std::result::Result<Upload, Reply> {
    let bad = |why: &str| refuse(StatusCode::BAD_REQUEST, &format!("bad request: {why}"));
    let end = body.iter().take(MAX_UPLOAD_HEAD).position(|&b| b == b'\n').ok_or_else(|| bad("no file in it"))?;
    let head: UploadHead = parsed(&body[..end])?;
    Ok(Upload { mac: head.mac, file: head.file, version: head.version, bytes: body[end + 1..].to_vec(), start: head.start })
}

async fn act(app: &Arc<App>, path: &str, body: &[u8], cookie: &str, from: IpAddr) -> Reply {
    macro_rules! take {
        ($t:ty) => {
            match parsed::<$t>(body) {
                Ok(v) => v,
                Err(r) => return r,
            }
        };
    }
    let a = &app.actions;
    match path {
        "/api/login" => match app.auth.log_in(&take!(Password).password, from).await {
            Login::Welcome(cookie) => {
                let mut r = json(&serde_json::json!({}));
                if let Some(c) = cookie.and_then(|c| HeaderValue::from_str(&c).ok()) {
                    r.headers_mut().insert(header::SET_COOKIE, c);
                }
                r
            }
            Login::Wrong => refuse(StatusCode::UNAUTHORIZED, "wrong password"),
            Login::TooFast => refuse(StatusCode::TOO_MANY_REQUESTS, "try again in a moment"),
        },
        "/api/logout" => {
            app.auth.log_out(cookie);
            done(Ok(()))
        }
        "/api/blink" => done(a.blink(&take!(Which).mac).await),
        "/api/reconnect" => done(a.reconnect(&take!(Which).mac).await),
        "/api/nearby" => match a.nearby().await {
            Ok(found) => json(&found),
            Err(e) => e.answer(),
        },
        "/api/blink-nearby" => done(a.blink_nearby(&take!(Which).mac).await),
        "/api/add" => done(a.add(take!(NewLight)).await),
        "/api/edit" => {
            let l = take!(EditLight);
            let edit = LightEdit { name: l.name, universe: l.universe, address: l.address, profile: l.profile };
            done(a.edit(&l.mac, edit).await)
        }
        "/api/firmware" => match uploaded(body) {
            Ok(up) => match a.update(up).await {
                Ok(checked) => json(&checked),
                Err(e) => e.answer(),
            },
            Err(r) => r,
        },
        "/api/remove" => done(a.remove(&take!(Which).mac).await),
        "/api/restart" => done(a.restart().await),
        "/api/reset-bluetooth" => done(a.reset_bluetooth().await),
        _ => refuse(StatusCode::NOT_FOUND, "there is nothing here"),
    }
}

/// What the page needs to know once.
fn meta(app: &App) -> serde_json::Value {
    let profiles: Vec<_> = config::KNOWN_PROFILES
        .iter()
        .filter_map(|p| Profile::parse(p))
        .map(|p| serde_json::json!({ "id": p.as_str(), "channels": p.channel_count() }))
        .collect();
    serde_json::json!({ "profiles": profiles, "password": app.auth.required(), "reset": app.actions.can_reset() })
}

fn status_now(app: &App) -> Arc<Told> {
    let mut held = app.told.lock().unwrap_or_else(|p| p.into_inner());
    let now = Instant::now();
    if let Some((at, told)) = &*held {
        if now.saturating_duration_since(*at) < TOLD_FOR {
            return told.clone();
        }
    }
    let mut s = app.status.snapshot(now, SystemTime::now());
    let log = std::mem::take(&mut s.log);
    let told = Arc::new(Told {
        status: serde_json::to_string(&s).unwrap_or_default(),
        log: serde_json::to_string(&log).unwrap_or_default(),
    });
    *held = Some((now, told.clone()));
    told
}

/// Both in one.
fn whole_status(app: &App) -> String {
    let told = status_now(app);
    match told.status.strip_suffix('}') {
        Some(start) => format!("{start},\"log\":{}}}", told.log),
        None => told.status.clone(),
    }
}

/// The live feed (server-sent events): `status` and `log` when they change, and
/// `beat` with the bridge's clock to show it is alive.
fn feed(app: &Arc<App>, cookie: String) -> Reply {
    let Ok(permit) = app.feeds.clone().try_acquire_owned() else {
        return refuse(StatusCode::SERVICE_UNAVAILABLE, "too many pages are open");
    };
    let watching = app.status.watch_closely();
    let frames = feed_texts(app.clone(), cookie, (permit, watching))
        .map(|text| Ok::<_, Infallible>(Frame::data(Bytes::from(text))));
    let mut r = Response::new(BodyExt::boxed(StreamBody::new(frames)));
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
    // For a proxy in front of the bridge that would otherwise hold it back.
    r.headers_mut().insert("x-accel-buffering", HeaderValue::from_static("no"));
    r
}

struct Feed {
    app: Arc<App>,
    cookie: String,
    /// What it was sent last.
    told: Option<Arc<Told>>,
    beat: Option<Instant>,
    tick: tokio::time::Interval,
    _held: (OwnedSemaphorePermit, crate::status::Watching),
}

fn feed_texts(
    app: Arc<App>,
    cookie: String,
    held: (OwnedSemaphorePermit, crate::status::Watching),
) -> impl Stream<Item = String> + Send + Sync {
    let mut tick = tokio::time::interval(FEED_EVERY);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let feed =
        Feed { app, cookie, told: None, beat: None, tick, _held: held };
    futures::stream::unfold(feed, |mut f| async move {
        loop {
            f.tick.tick().await;
            // The password was changed, or this browser logged out.
            if !f.app.auth.allows(&f.cookie) {
                return None;
            }
            let mut out = String::new();
            let now = Instant::now();
            if f.beat.is_none_or(|t| now.saturating_duration_since(t) >= BEAT_EVERY) {
                f.beat = Some(now);
                let clock = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
                out.push_str(&format!("event: beat\ndata: {clock}\n\n"));
            }
            let told = status_now(&f.app);
            if f.told.as_ref().is_none_or(|last| last.status != told.status) {
                out.push_str(&format!("event: status\ndata: {}\n\n", told.status));
            }
            if f.told.as_ref().is_none_or(|last| last.log != told.log) {
                out.push_str(&format!("event: log\ndata: {}\n\n", told.log));
            }
            f.told = Some(told);
            if !out.is_empty() {
                return Some((out, f));
            }
        }
    })
}

#[cfg(test)]
mod tests;
