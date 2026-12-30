//! The page's server, talked to over real sockets the way a browser would, with
//! a stand-in for the bridge behind it.

use super::*;
use std::sync::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::config::{LightCfg, Web};
use crate::desired::{Desired, Wanted};
use crate::recovery::Problem;
use crate::status::{LightWord, Phase, Tone};

const A: &str = "AA:BB:CC:DD:EE:01";

/// Remembers what it was asked, and answers with `says`.
#[derive(Default)]
struct Fake {
    asked: Mutex<Vec<String>>,
    says: Mutex<Option<Refusal>>,
}

impl Fake {
    fn did(&self, what: String) -> BoxFuture<'_, Done> {
        self.asked.lock().unwrap().push(what);
        let answer = self.says.lock().unwrap().clone();
        Box::pin(async move { answer.map_or(Ok(()), Err) })
    }
    fn asked(&self) -> Vec<String> {
        std::mem::take(&mut self.asked.lock().unwrap())
    }
}

impl Actions for Fake {
    fn blink<'a>(&'a self, mac: &'a str) -> BoxFuture<'a, Done> {
        self.did(format!("blink {mac}"))
    }
    fn reconnect<'a>(&'a self, mac: &'a str) -> BoxFuture<'a, Done> {
        self.did(format!("reconnect {mac}"))
    }
    fn nearby(&self) -> BoxFuture<'_, Done<Vec<Nearby>>> {
        self.asked.lock().unwrap().push("nearby".into());
        Box::pin(async {
            Ok(vec![Nearby {
                mac: "11:22:33:44:55:66".into(),
                ble_name: "NEEWER-SL90 Pro".into(),
                model: Some("SL90 Pro".into()),
                shape: Shape::PocketPanel,
                signal: Some(-61),
                profile: "advanced",
                color: true,
            }])
        })
    }
    fn blink_nearby<'a>(&'a self, mac: &'a str) -> BoxFuture<'a, Done> {
        self.did(format!("blink nearby {mac}"))
    }
    fn add(&self, l: NewLight) -> BoxFuture<'_, Done> {
        self.did(format!("add {} {:?} {} {} {}", l.mac, l.name, l.universe, l.address, l.profile))
    }
    fn edit<'a>(&'a self, mac: &'a str, e: LightEdit) -> BoxFuture<'a, Done> {
        self.did(format!("edit {mac} {:?} {:?} {:?} {:?}", e.name, e.universe, e.address, e.profile))
    }
    fn remove<'a>(&'a self, mac: &'a str) -> BoxFuture<'a, Done> {
        self.did(format!("remove {mac}"))
    }
    fn update(&self, up: Upload) -> BoxFuture<'_, Done<Checked>> {
        let says = self.says.lock().unwrap().clone();
        self.asked.lock().unwrap().push(format!(
            "update {} {:?} {:?} {} bytes from {:?} start {}",
            up.mac, up.file, up.version, up.bytes.len(), up.bytes.first(), up.start
        ));
        let checked = Checked { version: Some("0.1.4".into()), runs: None, size: up.bytes.len(), sure: true, minutes: 3 };
        Box::pin(async move { says.map_or(Ok(checked), Err) })
    }
    fn restart(&self) -> BoxFuture<'_, Done> {
        self.did("restart".into())
    }
    fn can_reset(&self) -> bool {
        true
    }
    fn reset_bluetooth(&self) -> BoxFuture<'_, Done> {
        self.did("reset bluetooth".into())
    }
}

struct Served {
    at: SocketAddr,
    status: Arc<Status>,
    fake: Arc<Fake>,
    settings: watch::Sender<Web>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Served {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// A port nothing is on. (It could be taken before we get to it; the chance is
/// the same for every test that does this.)
async fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").await.unwrap().local_addr().unwrap().port()
}

async fn served(password: &str) -> Served {
    let port = free_port().await;
    let status = Arc::new(Status::default());
    let now = Instant::now();
    let light = LightCfg {
        mac: A.into(),
        name: Some("<b>Desk</b>".into()),
        driver: "auto".into(),
        profile: "rgb".into(),
        universe: 0,
        address: 1,
        power_on_connect: true,
        cct_min: 25,
        cct_max: 100,
        cmd_type: 2,
    };
    status.set_lights(&[(light, "<b>Desk</b>".into())], now);
    status.set_phase(Phase::Running, now);
    let fake = Arc::new(Fake::default());
    let (settings, rx) =
        watch::channel(Web { bind_ip: "127.0.0.1".into(), port, password: password.into(), ..Web::default() });
    let app = App::new(status.clone(), fake.clone());
    let task = tokio::spawn(serve(app, rx));
    let at = SocketAddr::from(([127, 0, 0, 1], port));
    wait_for(at).await;
    Served { at, status, fake, settings, task }
}

async fn wait_for(at: SocketAddr) {
    for _ in 0..200 {
        if TcpStream::connect(at).await.is_ok() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("nothing is listening on {at}");
}

struct Answer {
    code: u16,
    head: String,
    body: String,
}

impl Answer {
    fn header(&self, name: &str) -> Option<&str> {
        self.head.lines().filter_map(|l| l.split_once(": ")).find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v)
    }
}

/// Send `head` (lines without the blank one) and `body`, and read to the end.
async fn raw(at: SocketAddr, head: &str, body: &[u8]) -> Answer {
    let mut s = TcpStream::connect(at).await.unwrap();
    let mut text = head.replace('\n', "\r\n").into_bytes();
    text.extend_from_slice(b"\r\nConnection: close\r\n\r\n");
    text.extend_from_slice(body);
    // The server may answer, and hang up, before it has read it all.
    let _ = s.write_all(&text).await;
    let mut got = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(15), s.read_to_end(&mut got)).await.expect("no end to the answer");
    let got = String::from_utf8_lossy(&got).into_owned();
    let (head, body) = got.split_once("\r\n\r\n").unwrap_or((&got, ""));
    Answer {
        code: head.split(' ').nth(1).and_then(|c| c.parse().ok()).unwrap_or(0),
        head: head.to_string(),
        body: body.to_string(),
    }
}

async fn get(at: SocketAddr, path: &str, more: &str) -> Answer {
    raw(at, &format!("GET {path} HTTP/1.1\nHost: {at}{more}"), b"").await
}

async fn post(at: SocketAddr, path: &str, body: &str, more: &str) -> Answer {
    let head = format!("POST {path} HTTP/1.1\nHost: {at}\nX-Neewer-Bridge: 1\nContent-Length: {}{more}", body.len());
    raw(at, &head, body.as_bytes()).await
}

#[tokio::test]
async fn the_page_and_its_files_are_served_once_each() {
    let s = served("").await;
    for a in ASSETS {
        let r = get(s.at, a.path, "").await;
        assert_eq!((r.code, r.header("content-type")), (200, Some(a.kind)), "{}", a.path);
        assert_eq!(r.header("content-length").unwrap(), a.body.len().to_string());
        assert!(r.header("content-security-policy").unwrap().contains("default-src 'none'"));
        assert_eq!(r.header("x-content-type-options"), Some("nosniff"));
        // Asked again with the tag it gave: nothing to send.
        let tag = r.header("etag").unwrap();
        let again = get(s.at, a.path, &format!("\nIf-None-Match: W/{tag}")).await;
        assert_eq!((again.code, again.body.len()), (304, 0));
        assert_eq!(get(s.at, a.path, "\nIf-None-Match: \"old\"").await.code, 200);
    }
    let head = raw(s.at, &format!("HEAD / HTTP/1.1\nHost: {}", s.at), b"").await;
    assert_eq!((head.code, head.body.len()), (200, 0));
    for (path, code) in [("/nothing", 404), ("/../Cargo.toml", 404), ("/api/nothing", 404), ("/%2e%2e/x", 404)] {
        assert_eq!(get(s.at, path, "").await.code, code, "{path}");
    }
    assert_eq!(raw(s.at, &format!("DELETE / HTTP/1.1\nHost: {}", s.at), b"").await.code, 405);
    assert_eq!(raw(s.at, &format!("DELETE /api/status HTTP/1.1\nHost: {}", s.at), b"").await.code, 405);
}

#[tokio::test]
async fn firmware_comes_as_a_file_behind_one_line_about_it() {
    let s = served("").await;
    let send = |body: Vec<u8>| async move {
        let head = format!("POST /api/firmware HTTP/1.1\nHost: {}\nX-Neewer-Bridge: 1\nContent-Length: {}", s.at, body.len());
        raw(s.at, &head, &body).await
    };
    let line = format!(r#"{{"mac":"{A}","file":"TL21C_V0.1.4.bin","version":"0.1.4","start":true}}"#);
    // Every byte arrives, line feeds too, and the most a light can have fits.
    for size in [0, 5000, firmware::MAX_SIZE] {
        let mut body = format!("{line}\n").into_bytes();
        body.extend((0..size).map(|i| (i + 10) as u8));
        let r = send(body).await;
        let first = (size > 0).then_some(10u8);
        assert_eq!(s.fake.asked(), [format!("update {A} \"TL21C_V0.1.4.bin\" \"0.1.4\" {size} bytes from {first:?} start true")]);
        assert_eq!((r.code, r.body), (200, format!(r#"{{"version":"0.1.4","runs":null,"size":{size},"sure":true,"minutes":3}}"#)));
    }
    // Only looked at, unless told to start.
    send(format!("{{\"mac\":\"{A}\",\"file\":\"x.bin\"}}\nabc").into_bytes()).await;
    assert_eq!(s.fake.asked(), [format!("update {A} \"x.bin\" \"\" 3 bytes from Some(97) start false")]);

    for body in [&b"no line in it"[..], b"", b"\n", b"{}\nabc", b"{\"mac\":\"x\",\"file\":\"y\",\"more\":1}\nabc"] {
        assert_eq!(send(body.to_vec()).await.code, 400, "{:?}", String::from_utf8_lossy(body));
    }
    let long = [line.as_bytes(), &vec![b' '; MAX_UPLOAD_HEAD], b"\nabc"].concat();
    assert_eq!(send(long).await.code, 400);
    let big = send(vec![b' '; MAX_UPLOAD_HEAD + firmware::MAX_SIZE + 1]).await;
    assert_eq!((big.code, big.body), (413, r#"{"error":"that file is too big for firmware"}"#.into()));
    assert_eq!(s.fake.asked(), [""; 0]);

    // A refusal comes back in words, and nothing else may be that long.
    *s.fake.says.lock().unwrap() = Some(Refusal::Invalid("that file is for the TL60".into()));
    let no = send(format!("{line}\nabc").into_bytes()).await;
    assert_eq!((no.code, no.body), (422, r#"{"error":"that file is for the TL60"}"#.into()));
    let long = format!(r#"{{"mac":"{A}{}"}}"#, " ".repeat(200_000));
    assert_eq!(post(s.at, "/api/blink", &long, "").await.code, 413);
    // Not from another site, and not without the password.
    let bare = format!("POST /api/firmware HTTP/1.1\nHost: {}\nContent-Length: {}", s.at, line.len());
    assert_eq!(raw(s.at, &bare, line.as_bytes()).await.code, 403);
    let locked = served("sesame").await;
    let head = format!("POST /api/firmware HTTP/1.1\nHost: {}\nX-Neewer-Bridge: 1\nContent-Length: {}", locked.at, line.len());
    assert_eq!(raw(locked.at, &head, line.as_bytes()).await.code, 401);
}

#[test]
fn the_page_can_draw_and_name_everything_the_bridge_can_say() {
    let js = include_str!("../../web/app.js");
    let has = |what: &str, word: String| {
        let word = word.trim_matches('"').to_string();
        assert!(js.contains(&format!("\n  {word}: ")), "app.js has no {what} for {word:?}");
    };
    for m in &crate::models::Catalog::builtin().models {
        has("drawing", serde_json::to_string(&m.shape()).unwrap());
    }
    has("drawing", serde_json::to_string(&Shape::Unknown).unwrap());
    for w in [
        LightWord::Connected,
        LightWord::Dropping,
        LightWord::Connecting,
        LightWord::NotHeard,
        LightWord::Stuck,
        LightWord::NoBluetooth,
        LightWord::Updating,
    ] {
        has("word", serde_json::to_string(&w).unwrap());
    }
    for w in ["starting", "running", "restarting", "failed", "no_adapter", "working", "stalled", "stuck"] {
        has("word", w.into());
    }
    // The page's own rule about what comes from outside.
    assert_eq!(js.matches("innerHTML").count(), 1, "text from a light must never become HTML");
}

#[tokio::test]
async fn the_status_is_json_the_page_understands() {
    let s = served("").await;
    s.status.event(Tone::Warn, "Desk", "x", "\"quoted\"\nline", Instant::now());
    let r = get(s.at, "/api/status", "").await;
    assert_eq!((r.code, r.header("content-type"), r.header("cache-control")), (200, Some("application/json"), Some("no-store")));
    let v: serde_json::Value = serde_json::from_str(&r.body).unwrap();
    assert_eq!(v["lights"][0]["name"], "<b>Desk</b>");
    assert_eq!(v["lights"][0]["word"], "connecting");
    assert_eq!(v["lights"][0]["strip"].as_array().unwrap().len(), 96);
    assert_eq!(v["phase"], "running");
    assert_eq!(v["log"][0]["text"], "\"quoted\"\nline");
    let meta: serde_json::Value = serde_json::from_str(&get(s.at, "/api/meta", "").await.body).unwrap();
    assert!(meta["profiles"].as_array().unwrap().contains(&serde_json::json!({ "id": "rgb", "channels": 3 })));
    assert_eq!((&meta["password"], &meta["reset"]), (&false.into(), &true.into()));
}

#[tokio::test]
async fn requests_reach_the_bridge_as_they_were_meant() {
    let s = served("").await;
    let which = format!("{{\"mac\":\"{A}\"}}");
    let light = format!("{{\"mac\":\"{A}\",\"name\":\"Key \\u00e9\",\"universe\":1,\"address\":16,\"profile\":\"rgb\"}}");
    for (path, body, asked) in [
        ("blink", which.as_str(), format!("blink {A}")),
        ("reconnect", &which, format!("reconnect {A}")),
        ("blink-nearby", &which, format!("blink nearby {A}")),
        ("remove", &which, format!("remove {A}")),
        ("add", &light, format!("add {A} \"Key é\" 1 16 rgb")),
        ("edit", &light, format!("edit {A} Some(\"Key é\") Some(1) Some(16) Some(\"rgb\")")),
        ("edit", &format!(r#"{{"mac":"{A}","address":7}}"#), format!("edit {A} None None Some(7) None")),
        ("restart", "{}", "restart".into()),
        ("reset-bluetooth", "", "reset bluetooth".into()),
        ("nearby", "{}", "nearby".into()),
    ] {
        let r = post(s.at, &format!("/api/{path}"), body, "").await;
        assert_eq!((r.code, s.fake.asked()), (200, vec![asked]), "{path}: {}", r.body);
    }
    // What the bridge will not do comes back with its reason.
    for (refusal, code) in [
        (Refusal::Invalid("no".into()), 422),
        (Refusal::Unknown("no".into()), 404),
        (Refusal::Busy("no".into()), 409),
        (Refusal::Failed("no".into()), 500),
    ] {
        *s.fake.says.lock().unwrap() = Some(refusal);
        let r = post(s.at, "/api/restart", "{}", "").await;
        assert_eq!((r.code, r.body.as_str()), (code, "{\"error\":\"no\"}"));
    }
}

#[tokio::test]
async fn nonsense_is_turned_away_before_it_reaches_the_bridge() {
    let s = served("").await;
    for (path, body) in [
        ("/api/blink", ""),
        ("/api/blink", "{}"),
        ("/api/blink", "{\"mac\":5}"),
        ("/api/blink", "{\"mac\":\"x\",\"more\":1}"),
        ("/api/add", "{\"mac\":\"x\",\"universe\":-1,\"address\":1,\"profile\":\"rgb\"}"),
        ("/api/add", "{\"mac\":\"x\",\"universe\":0,\"address\":70000,\"profile\":\"rgb\"}"),
        ("/api/login", "sesame"),
    ] {
        assert_eq!(post(s.at, path, body, "").await.code, 400, "{path} {body}");
    }
    assert_eq!(post(s.at, "/api/blink", &format!("{{\"mac\":\"{}\"}}", "x".repeat(20_000)), "").await.code, 413);
    // Not even HTTP, and a head that never ends.
    let _ = raw(s.at, "\u{1}\u{2}nonsense", b"").await;
    assert_ne!(get(s.at, &format!("/{}", "x".repeat(100_000)), "").await.code, 200);
    assert!(s.fake.asked().is_empty());
    assert_eq!(get(s.at, "/api/status", "").await.code, 200, "still serving");
}

#[tokio::test]
async fn another_site_cannot_use_a_visitors_browser() {
    let s = served("").await;
    let body = format!("{{\"mac\":\"{A}\"}}");
    // A form or a plain fetch from elsewhere cannot add the header.
    let r = raw(
        s.at,
        &format!("POST /api/remove HTTP/1.1\nHost: {}\nOrigin: http://evil.example\nContent-Length: {}", s.at, body.len()),
        body.as_bytes(),
    )
    .await;
    assert_eq!(r.code, 403);
    // With the header a browser asks first, and is not told yes.
    let r = raw(
        s.at,
        &format!(
            "OPTIONS /api/remove HTTP/1.1\nHost: {}\nOrigin: http://evil.example\nAccess-Control-Request-Method: POST\n\
             Access-Control-Request-Headers: x-neewer-bridge",
            s.at
        ),
        b"",
    )
    .await;
    assert_eq!(r.code, 405);
    assert!(r.header("access-control-allow-origin").is_none() && r.header("access-control-allow-headers").is_none());
    // A public name pointed at this address gets nothing, read or write.
    for (method, path) in [("GET", "/api/status"), ("GET", "/api/events"), ("POST", "/api/restart")] {
        let r = raw(s.at, &format!("{method} {path} HTTP/1.1\nHost: evil.example:8092\nX-Neewer-Bridge: 1\nContent-Length: 0"), b"").await;
        assert_eq!(r.code, 403, "{method} {path}");
    }
    assert!(s.fake.asked().is_empty());
}

#[test]
fn only_names_of_this_network_pass_for_local() {
    for ok in [
        "192.168.0.20", "192.168.0.20:8092", "10.0.0.1:80", "[::1]:8092", "[fe80::1]", "localhost", "localhost:8092",
        "openhab:8092", "OpenHAB", "pi.local:8092", "pi.local.", "nas.lan", "x.home.arpa", "a.b.internal",
    ] {
        assert!(host_is_local(ok), "{ok}");
    }
    for no in ["", ":8092", "evil.example", "evil.example:8092", "local.evil.example", "192.168.0.20.evil.example", "lan.", "x.localx", "[evil]:1", "1.2.3"] {
        // A single label, dot or not, cannot be a site.
        assert_eq!(host_is_local(no), no == "lan.", "{no}");
    }
}

#[tokio::test]
async fn a_password_keeps_everything_but_the_empty_page() {
    let s = served("sesame").await;
    assert_eq!(get(s.at, "/", "").await.code, 200);
    for path in ["/api/status", "/api/events", "/api/meta"] {
        let r = get(s.at, path, "").await;
        assert_eq!(r.code, 401, "{path}");
        assert!(!r.body.contains("Desk"));
    }
    assert_eq!(post(s.at, "/api/restart", "{}", "").await.code, 401);
    assert_eq!(post(s.at, "/api/login", "{\"password\":\"guess\"}", "").await.code, 401);
    let r = post(s.at, "/api/login", "{\"password\":\"sesame\"}", "").await;
    assert_eq!(r.code, 200);
    let cookie = r.header("set-cookie").unwrap();
    assert!(cookie.contains("HttpOnly") && cookie.contains("SameSite=Strict"), "{cookie}");
    let mine = format!("\nCookie: {}", cookie.split(';').next().unwrap());
    assert_eq!(get(s.at, "/api/status", &mine).await.code, 200);
    // With a password a name of one's own is fine, behind a proxy say.
    let r = raw(s.at, &format!("GET /api/status HTTP/1.1\nHost: lights.example.org{mine}"), b"").await;
    assert_eq!(r.code, 200);
    assert_eq!(post(s.at, "/api/restart", "{}", &mine).await.code, 200);
    assert_eq!(s.fake.asked(), ["restart"]);
    assert_eq!(post(s.at, "/api/logout", "{}", &mine).await.code, 200);
    assert_eq!(get(s.at, "/api/status", &mine).await.code, 401);
}

/// Read from a feed until `enough` says so, or 3 seconds have passed.
async fn read_feed(s: &mut TcpStream, enough: impl Fn(&str) -> bool) -> String {
    let mut got = String::new();
    let mut buf = [0u8; 8192];
    let until = tokio::time::Instant::now() + Duration::from_secs(3);
    while !enough(&got) {
        match tokio::time::timeout_at(until, s.read(&mut buf)).await {
            Ok(Ok(n)) if n > 0 => got.push_str(&String::from_utf8_lossy(&buf[..n])),
            _ => break,
        }
    }
    got
}

async fn open_feed(at: SocketAddr, more: &str) -> TcpStream {
    let mut c = TcpStream::connect(at).await.unwrap();
    c.write_all(format!("GET /api/events HTTP/1.1\r\nHost: {at}\r\n{more}\r\n").as_bytes()).await.unwrap();
    c
}

#[tokio::test]
async fn the_feed_tells_what_changes_and_that_it_is_alive() {
    let s = served("").await;
    let mut c = open_feed(s.at, "").await;
    let first = read_feed(&mut c, |t| t.contains("event: log")).await;
    for part in ["text/event-stream", "event: beat\ndata: ", "event: status\ndata: {", "event: log\ndata: ["] {
        assert!(first.contains(part), "no {part:?} in {first}");
    }
    // A light connects: both say so.
    s.status.connected(A, Some(-50), Instant::now());
    let next = read_feed(&mut c, |t| t.contains("event: log")).await;
    assert!(next.contains("\"word\":\"connected\"") && next.contains("\"signal\":-50"), "{next}");
    // A new reading: only the status does.
    s.status.signal(A, -55, Instant::now());
    let next = read_feed(&mut c, |t| t.contains("-55")).await;
    assert!(next.contains("event: status") && !next.contains("event: log"), "{next}");
    // Nothing new: silence, up to the next beat.
    let quiet = read_feed(&mut c, |t| t.contains("event: beat")).await;
    assert!(quiet.contains("event: beat") && !quiet.contains("event: log"), "{quiet}");
}

#[tokio::test]
async fn a_new_password_ends_the_feeds_of_the_old_one() {
    let s = served("").await;
    let mut c = open_feed(s.at, "Connection: close\r\n").await;
    assert!(read_feed(&mut c, |t| t.contains("event: log")).await.contains("Desk"));
    s.settings.send_modify(|w| w.password = "sesame".into());
    let mut rest = Vec::new();
    tokio::time::timeout(Duration::from_secs(3), c.read_to_end(&mut rest)).await.expect("the feed goes on").unwrap();
    assert_eq!(get(s.at, "/api/status", "").await.code, 401);
}

#[tokio::test]
async fn there_is_an_end_to_how_many_feeds_and_connections_it_takes() {
    let s = served("").await;
    let mut feeds = Vec::new();
    for _ in 0..MAX_FEEDS {
        let mut c = open_feed(s.at, "").await;
        read_feed(&mut c, |t| t.contains("event: log")).await;
        feeds.push(c);
    }
    assert_eq!(get(s.at, "/api/events", "").await.code, 503);
    // The rest of the page still works, and a feed that goes makes room.
    assert_eq!(get(s.at, "/api/status", "").await.code, 200);
    feeds.pop();
    let mut back = false;
    for _ in 0..100 {
        let mut c = open_feed(s.at, "").await;
        if read_feed(&mut c, |t| t.contains("event: log") || t.contains("503")).await.contains("event: log") {
            back = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(back, "a closed feed is never given back");
    drop(feeds);
    // Connections that say nothing fill it up; the next is turned away at once.
    let mut idle = Vec::new();
    for _ in 0..MAX_CONNECTIONS + 8 {
        idle.push(TcpStream::connect(s.at).await.unwrap());
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    let mut last = idle.pop().unwrap();
    let mut buf = [0u8; 1];
    let end = tokio::time::timeout(Duration::from_secs(2), last.read(&mut buf)).await.expect("neither served nor refused");
    assert!(matches!(end, Ok(0) | Err(_)));
    drop(idle);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(get(s.at, "/api/status", "").await.code, 200);
}

#[tokio::test]
async fn it_moves_turns_off_and_waits_for_a_port_as_told() {
    let s = served("").await;
    // Somewhere else.
    let taken = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = free_port().await;
    s.settings.send_modify(|w| w.port = port);
    let there = SocketAddr::from(([127, 0, 0, 1], port));
    wait_for(there).await;
    assert_eq!(get(there, "/api/status", "").await.code, 200);
    assert!(TcpStream::connect(s.at).await.is_err(), "still on the old port");
    // A port someone has: it goes away, and is back as soon as it is given one it can have.
    s.settings.send_modify(|w| w.port = taken.local_addr().unwrap().port());
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(TcpStream::connect(there).await.is_err());
    assert!(!s.task.is_finished());
    s.settings.send_modify(|w| w.port = port);
    wait_for(there).await;
    // Off, and on.
    s.settings.send_modify(|w| w.enabled = false);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(TcpStream::connect(there).await.is_err());
    s.settings.send_modify(|w| w.enabled = true);
    wait_for(there).await;
}

#[tokio::test]
async fn the_whole_status_is_made_once_for_all_who_ask() {
    let s = served("").await;
    s.status.event(Tone::Plain, "bridge", "test", "a \"quoted\" line", Instant::now());
    let first = get(s.at, "/api/status", "").await.body;
    let told: serde_json::Value = serde_json::from_str(&first).unwrap();
    assert_eq!((told["phase"].as_str(), told["log"][0]["text"].as_str()), (Some("running"), Some("a \"quoted\" line")));
    // Asked again at once: the same one, though things have moved on.
    s.status.event(Tone::Plain, "bridge", "other", "another", Instant::now());
    assert_eq!(get(s.at, "/api/status", "").await.body, first);
    tokio::time::sleep(TOLD_FOR + Duration::from_millis(50)).await;
    let told: serde_json::Value = serde_json::from_str(&get(s.at, "/api/status", "").await.body).unwrap();
    assert_eq!(told["log"].as_array().map(Vec::len), Some(2));
}

#[tokio::test(flavor = "multi_thread")]
async fn those_who_never_read_do_not_keep_others_out() {
    let s = served("").await;
    let mut deaf = Vec::new();
    for _ in 0..MAX_CONNECTIONS + 10 {
        let mut c = TcpStream::connect(s.at).await.unwrap();
        // Enough of it to fill every buffer on the way.
        let ask = format!("GET /app.js HTTP/1.1\r\nHost: {}\r\n\r\n", s.at).repeat(300);
        let _ = tokio::time::timeout(Duration::from_millis(20), c.write_all(ask.as_bytes())).await;
        deaf.push(c);
    }
    let from = Instant::now();
    loop {
        // Turned away while every place is taken.
        let mut c = TcpStream::connect(s.at).await.unwrap();
        let _ = c.write_all(format!("GET /api/meta HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n", s.at).as_bytes()).await;
        let mut got = Vec::new();
        let _ = tokio::time::timeout(Duration::from_secs(5), c.read_to_end(&mut got)).await;
        if got.starts_with(b"HTTP/1.1 200") {
            break;
        }
        assert!(from.elapsed() < Duration::from_secs(11), "still locked out");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    drop(deaf);
}

/// Not a test: the page with a pretend bridge behind it, for looking at it and
/// for driving it with a browser. `NB_DEMO=<port>[,<password>]`, runs until killed.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn demo() {
    use crate::protocol::{LightState, Mode};
    let Ok(how) = std::env::var("NB_DEMO") else { return };
    let (port, password) = how.split_once(',').unwrap_or((&how, ""));
    let resets = crate::recovery::SharedHistory::default();
    let status = Arc::new(Status::new(Instant::now() - Duration::from_secs(23 * 3600), resets.clone()));
    let demo = Arc::new(Demo::new(status.clone(), resets));
    demo.live();
    let (settings, rx) = watch::channel(Web {
        bind_ip: "127.0.0.1".into(),
        port: port.parse().unwrap(),
        password: password.into(),
        ..Web::default()
    });
    let server = tokio::spawn(serve(App::new(status.clone(), demo.clone()), rx));
    // A slow fade, so there is something to see.
    let mut hue = 0;
    loop {
        tokio::time::sleep(Duration::from_millis(200)).await;
        hue = (hue + 1) % 360;
        let st = LightState { power: true, mode: Mode::Hsi, hue, sat: 90, brightness: 60, ..Default::default() };
        demo.fade.from_packet(st);
        status.sent("C0:FF:EE:00:00:02", st);
        status.artnet([127, 0, 0, 1].into(), Instant::now());
        if server.is_finished() {
            return;
        }
        let _ = &settings;
    }
}

/// The pretend bridge of [`demo`]: a config in memory, and lights that do as told.
struct Demo {
    status: Arc<Status>,
    lights: Mutex<Vec<LightCfg>>,
    resets: crate::recovery::SharedHistory,
    fade: Arc<Desired>,
    still: Vec<Arc<Desired>>,
}

impl Demo {
    fn new(status: Arc<Status>, resets: crate::recovery::SharedHistory) -> Self {
        use crate::protocol::{LightState, Mode};
        let light = |mac: &str, name: &str, address| LightCfg {
            mac: mac.into(),
            name: Some(name.into()),
            driver: "auto".into(),
            profile: "rgb".into(),
            universe: 0,
            address,
            power_on_connect: true,
            cct_min: 25,
            cct_max: 100,
            cmd_type: 2,
        };
        let on = |hue, brightness| {
            let desired = Desired::starting_at(Wanted::baseline(&light("C0:FF:EE:00:00:01", "", 1)));
            desired.from_packet(LightState { power: true, mode: Mode::Hsi, hue, sat: 85, brightness, ..Default::default() });
            desired
        };
        Self {
            status,
            resets,
            lights: Mutex::new(vec![
                light("C0:FF:EE:00:00:01", "TL120C", 1),
                light("C0:FF:EE:00:00:02", "TL120C 2", 6),
                light("C0:FF:EE:00:00:03", "TL21C", 11),
                light("C0:FF:EE:00:00:04", "TL60", 21),
                light("C0:FF:EE:00:00:05", "TL97C", 26),
            ]),
            fade: on(0, 60),
            still: vec![on(27, 80), on(325, 59), on(0, 0), on(21, 16)],
        }
    }

    fn apply(&self, now: Instant) {
        let lights: Vec<_> = self.lights.lock().unwrap().iter().map(|l| (l.clone(), l.name.clone().unwrap_or_default())).collect();
        self.status.set_lights(&lights, now);
        for (i, (l, _)) in lights.iter().enumerate() {
            let desired = if i == 1 { &self.fade } else { &self.still[(if i == 0 { 0 } else { i - 1 }) % 4] };
            self.status.dmx(&l.mac, &[40, 18, 6]);
            self.status.set_desired(&l.mac, desired.clone());
        }
    }

    /// A day with some trouble in it.
    fn live(&self) {
        let s = &self.status;
        let t0 = Instant::now() - Duration::from_secs(23 * 3600);
        let at = |m: u64| t0 + Duration::from_secs(m * 60);
        self.apply(t0);
        s.set_adapter("hci0", "AV53C1");
        s.set_phase(Phase::Running, t0);
        for (i, name) in ["NW-20240047&00000000", "NW-20240047&00000000", "NEEWER-TL21C", "NW-20240061&00000000"].iter().enumerate() {
            s.found(&format!("C0:FF:EE:00:00:0{}", i + 1), name, t0);
        }
        let steady = ["C0:FF:EE:00:00:01", "C0:FF:EE:00:00:02", "C0:FF:EE:00:00:04"];
        for (i, m) in steady.iter().enumerate() {
            s.connected(m, Some(-50 - 5 * i as i16), at(1));
        }
        for m in (0..23 * 60).step_by(5) {
            if [200, 610, 900, 1210].contains(&m) {
                self.resets.pretend(at(m), Problem::LightUnreachable, "TL21C");
                s.tick(at(m));
                for l in steady {
                    s.dropped(l, at(m));
                    s.connected(l, Some(-52), at(m + 2));
                }
            }
            if m % 35 == 0 || (700..1000).contains(&m) {
                s.connected("C0:FF:EE:00:00:03", Some(-68 - (m % 30) as i16), at(m));
                s.dropped("C0:FF:EE:00:00:03", at(m) + Duration::from_secs(40 + m % 90));
            }
            for l in steady {
                s.signal(l, -48 - (m % 9) as i16, at(m + 3));
            }
            s.tick(at(m + 4));
        }
        s.connected("C0:FF:EE:00:00:03", Some(-70), Instant::now());
        s.firmware("C0:FF:EE:00:00:01", (2, 0, 5), t0);
        s.firmware("C0:FF:EE:00:00:03", (0, 1, 3), t0);
        s.external_power("C0:FF:EE:00:00:01");
        s.battery("C0:FF:EE:00:00:04", 82);
        s.temperature("C0:FF:EE:00:00:04", 31);
        for (l, desired) in ["C0:FF:EE:00:00:01", "C0:FF:EE:00:00:03", "C0:FF:EE:00:00:04"].iter().zip(&self.still) {
            s.sent(l, desired.current());
        }
    }

    /// What a config change does: everything goes, and comes back.
    fn again(&self) {
        let up: Vec<String> = self.lights.lock().unwrap().iter().map(|l| l.mac.clone()).filter(|m| self.status.is_connected(m)).collect();
        self.status.set_phase(Phase::Restarting, Instant::now());
        self.apply(Instant::now());
        let status = self.status.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(700)).await;
            status.set_phase(Phase::Running, Instant::now());
            for m in up {
                tokio::time::sleep(Duration::from_millis(300)).await;
                status.connected(&m, Some(-55), Instant::now());
            }
        });
    }
}

impl Actions for Demo {
    fn blink<'a>(&'a self, mac: &'a str) -> BoxFuture<'a, Done> {
        Box::pin(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if self.status.is_connected(mac) { Ok(()) } else { Err(Refusal::Busy("it is not connected".into())) }
        })
    }
    fn reconnect<'a>(&'a self, mac: &'a str) -> BoxFuture<'a, Done> {
        Box::pin(async move {
            self.status.hung_up(mac, Instant::now());
            tokio::time::sleep(Duration::from_secs(1)).await;
            self.status.connected(mac, Some(-60), Instant::now());
            Ok(())
        })
    }
    fn nearby(&self) -> BoxFuture<'_, Done<Vec<Nearby>>> {
        let known: Vec<String> = self.lights.lock().unwrap().iter().map(|l| l.mac.clone()).collect();
        Box::pin(async move {
            let new = |mac: &str, ble: &str, model: Option<&str>, shape, signal| Nearby {
                mac: mac.into(),
                ble_name: ble.into(),
                model: model.map(Into::into),
                shape,
                signal: Some(signal),
                profile: "advanced",
                color: true,
            };
            Ok(vec![
                new("D4:22:9C:10:7E:A3", "NEEWER-SL90 Pro", Some("SL90 Pro"), Shape::PocketPanel, -61),
                new("E1:0B:55:C2:3F:08", "NEEWER-CB60 RGB", Some("CB60 RGB"), Shape::Head, -78),
                new("C0:00:00:00:00:01", "NW-<img src=x onerror=alert(1)>", None, Shape::Unknown, -90),
            ]
            .into_iter()
            .filter(|n| !known.contains(&n.mac))
            .collect())
        })
    }
    fn blink_nearby<'a>(&'a self, _: &'a str) -> BoxFuture<'a, Done> {
        Box::pin(async { Err(Refusal::Failed("no answer from it".into())) })
    }
    fn add(&self, l: NewLight) -> BoxFuture<'_, Done> {
        let mut lights = self.lights.lock().unwrap();
        let new = LightCfg { mac: l.mac, name: Some(l.name), universe: l.universe, address: l.address, profile: l.profile, ..lights[0].clone() };
        lights.push(new);
        drop(lights);
        self.again();
        Box::pin(async { Ok(()) })
    }
    fn edit<'a>(&'a self, mac: &'a str, e: LightEdit) -> BoxFuture<'a, Done> {
        if let Some(l) = self.lights.lock().unwrap().iter_mut().find(|l| l.mac == mac) {
            l.name = e.name.or(l.name.take());
            l.universe = e.universe.unwrap_or(l.universe);
            l.address = e.address.unwrap_or(l.address);
            l.profile = e.profile.unwrap_or(l.profile.clone());
        }
        self.again();
        Box::pin(async { Ok(()) })
    }
    fn remove<'a>(&'a self, mac: &'a str) -> BoxFuture<'a, Done> {
        self.lights.lock().unwrap().retain(|l| l.mac != mac);
        self.again();
        Box::pin(async { Ok(()) })
    }
    fn update(&self, up: Upload) -> BoxFuture<'_, Done<Checked>> {
        use crate::firmware::Progress;
        Box::pin(async move {
            let (mac, file, start) = (up.mac.clone(), up.file.clone(), up.start);
            let (checked, image) = crate::control::look_over(&self.status, up)?;
            if !start {
                return Ok(checked);
            }
            let s = self.status.clone();
            tokio::spawn(async move {
                let [a, b, c] = image.version();
                s.update_begins(&mac, &file, (a, b, c), image.size(), Instant::now());
                for i in 1..=100 {
                    tokio::time::sleep(Duration::from_millis(120)).await;
                    s.update_progress(&mac, Progress { sent: image.size() * i / 100, size: image.size(), resends: 0 });
                    // A file with "bad" in its name breaks off, for the look of it.
                    if i == 40 && file.contains("bad") {
                        s.update_ends(&mac, Err("the light stopped answering"), Instant::now());
                        return;
                    }
                }
                s.update_ends(&mac, Ok(()), Instant::now());
                s.hung_up(&mac, Instant::now());
                tokio::time::sleep(Duration::from_secs(6)).await;
                s.connected(&mac, Some(-60), Instant::now());
                s.firmware(&mac, (a, b, c), Instant::now());
            });
            Ok(checked)
        })
    }
    fn restart(&self) -> BoxFuture<'_, Done> {
        self.again();
        Box::pin(async { Ok(()) })
    }
    fn can_reset(&self) -> bool {
        true
    }
    fn reset_bluetooth(&self) -> BoxFuture<'_, Done> {
        Box::pin(async {
            self.resets.pretend(Instant::now(), Problem::Requested, "the web page");
            tokio::time::sleep(Duration::from_secs(1)).await;
            Ok(())
        })
    }
}
