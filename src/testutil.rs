//! Helpers shared by the tests.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{HeaderMap, Request, StatusCode};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tower::ServiceExt;

use crate::config::Config;
use crate::http::Limits;
use crate::mail::Mailer;
use crate::store::{Booked, Taken};
use crate::web::{App, Shared};

/// Settings from pairs, as if they were environment variables.
pub fn try_config(pairs: &[(&str, &str)]) -> Result<Config, String> {
    let m: HashMap<&str, &str> = pairs.iter().copied().collect();
    Config::from_lookup(&|k| m.get(k).map(|v| (*v).to_owned()))
}

pub fn config(pairs: &[(&str, &str)]) -> Config {
    match try_config(pairs) {
        Ok(c) => c,
        Err(e) => panic!("{e}"),
    }
}

/// A booked call on 2026-11-30 at 15:00 UTC, with nothing optional set.
pub fn booked() -> Booked {
    Booked {
        start: 1_796_050_800,
        email: "a@b.co".into(),
        name: "Ada".into(),
        token: "0123456789abcdef0123456789abcdef".into(),
        ..Booked::default()
    }
}

/// Two people a link can name, as the hosts file holds them. Only the first has a photo and an address.
pub const SAMPLE_HOSTS: &str = r#"[
  {"key": "alex", "name": "Alex Example", "title": "Growth lead",
   "intro": "Happy to talk it through.", "photo": "alex.jpg", "email": "alex@example.com"},
  {"key": "sam", "name": "Sam Sample"}
]"#;

/// Where `sample_hosts` put things, as the values of `HOSTS_FILE` and `PHOTOS_DIR`.
pub struct Sample {
    pub hosts: String,
    pub photos: String,
}

/// Writes `SAMPLE_HOSTS` and a folder with `alex.jpg` in it, inside `dir`.
pub fn sample_hosts(dir: &TempDir) -> Sample {
    let photos = dir.path().join("photos");
    std::fs::create_dir_all(&photos).unwrap();
    std::fs::write(photos.join("alex.jpg"), b"alex-photo-bytes").unwrap();
    let hosts = dir.path().join("hosts.json");
    std::fs::write(&hosts, SAMPLE_HOSTS).unwrap();
    Sample {
        hosts: hosts.to_str().unwrap().to_owned(),
        photos: photos.to_str().unwrap().to_owned(),
    }
}

/// A folder of its own for one test, removed when the test ends.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new(name: &str) -> Self {
        static N: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "openslot-{name}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    /// Where the bookings file goes.
    pub fn file(&self) -> PathBuf {
        self.0.join("bookings.json")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).ok();
    }
}

/// A server open every day from nine to five, London time, keeping its bookings in `dir`. With
/// `smtp_port` it sends mail to a server on this machine, from booking@example.com to owner@example.com.
pub fn app(
    dir: &TempDir,
    extra: &[(&str, &str)],
    smtp_port: Option<u16>,
    limits: Limits,
) -> Shared {
    let file = dir.file();
    let port = smtp_port.unwrap_or_default().to_string();
    let mut pairs = vec![
        ("BOOK_HOURS", "mon-sun 09:00-17:00"),
        ("BOOK_NOTICE_HOURS", "0"),
        ("BOOK_FILE", file.to_str().unwrap()),
        ("TIMEZONE", "Europe/London"),
    ];
    if smtp_port.is_some() {
        pairs.extend_from_slice(&[
            ("SMTP_HOST", "127.0.0.1"),
            ("SMTP_PORT", &port),
            ("MAIL_FROM", "booking@example.com"),
            ("MAIL_TO", "owner@example.com"),
        ]);
    }
    pairs.extend_from_slice(extra);
    let cfg = config(&pairs);
    let mailer = cfg.smtp.as_ref().map(|s| Mailer::new(s, &cfg).unwrap());
    let store = Taken::load(file).unwrap();
    let caldav = cfg
        .caldav
        .as_ref()
        .map(|c| crate::caldav::CalDav::from_config(c).unwrap());
    App::new(cfg, mailer, None, caldav, store, limits).unwrap()
}

pub fn peer(ip: &str) -> SocketAddr {
    SocketAddr::new(ip.parse().unwrap(), 4000)
}

/// One request to the router as if it came from `from`. Returns the status, headers and body text.
pub async fn send_raw(
    router: &Router,
    method: &str,
    uri: &str,
    from: &str,
    headers: &[(&str, &str)],
    body: Body,
) -> (StatusCode, HeaderMap, String) {
    let mut req = Request::builder().method(method).uri(uri);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let mut req = req.body(body).unwrap();
    req.extensions_mut().insert(ConnectInfo(peer(from)));
    let res = router.clone().oneshot(req).await.unwrap();
    let (status, headers) = (res.status(), res.headers().clone());
    let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        headers,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

/// A JSON request; the answer's body is parsed (`Null` if it is not JSON).
pub async fn send(
    router: &Router,
    method: &str,
    uri: &str,
    from: &str,
    headers: &[(&str, &str)],
    body: Value,
) -> (StatusCode, HeaderMap, Value) {
    let mut all = vec![("content-type", "application/json")];
    all.extend_from_slice(headers);
    let body = if body.is_null() {
        Body::empty()
    } else {
        Body::from(body.to_string())
    };
    let (status, headers, text) = send_raw(router, method, uri, from, &all, body).await;
    (
        status,
        headers,
        serde_json::from_str(&text).unwrap_or_default(),
    )
}

/// Every start the server offers, in order.
pub async fn open_starts(router: &Router) -> Vec<String> {
    let (_, _, slots) = send(router, "GET", "/api/slots", "203.0.113.1", &[], Value::Null).await;
    slots["days"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|d| d["slots"].as_array().unwrap())
        .map(|s| s["start"].as_str().unwrap().to_owned())
        .collect()
}

/// A mail server for tests: it accepts every message, after `delay`, and keeps what it was sent.
pub struct FakeSmtp {
    pub port: u16,
    /// The full text of each message, in the order they arrived.
    pub mail: Arc<Mutex<Vec<String>>>,
}

impl FakeSmtp {
    pub async fn start(delay: Duration) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let mail = Arc::new(Mutex::new(Vec::new()));
        let kept = mail.clone();
        tokio::spawn(async move {
            while let Ok((sock, _)) = listener.accept().await {
                tokio::spawn(Self::talk(sock, delay, kept.clone()));
            }
        });
        Self { port, mail }
    }

    async fn talk(sock: tokio::net::TcpStream, delay: Duration, kept: Arc<Mutex<Vec<String>>>) {
        let (read, mut write) = sock.into_split();
        let mut lines = BufReader::new(read).lines();
        let mut say = async |text: &str| write.write_all(text.as_bytes()).await.is_ok();
        if !say("220 test ESMTP\r\n").await {
            return;
        }
        let mut message: Option<String> = None;
        while let Ok(Some(line)) = lines.next_line().await {
            let answer = match &mut message {
                Some(text) if line == "." => {
                    tokio::time::sleep(delay).await;
                    kept.lock().unwrap().push(std::mem::take(text));
                    message = None;
                    "250 kept\r\n"
                }
                Some(text) => {
                    text.push_str(&line);
                    text.push('\n');
                    continue;
                }
                None if line.to_ascii_uppercase().starts_with("EHLO") => {
                    kept.lock().unwrap().push(line.clone());
                    "250 test\r\n"
                }
                None if line.eq_ignore_ascii_case("DATA") => {
                    message = Some(String::new());
                    "354 go on\r\n"
                }
                None if line.eq_ignore_ascii_case("QUIT") => {
                    say("221 bye\r\n").await;
                    return;
                }
                None => "250 ok\r\n",
            };
            if !say(answer).await {
                return;
            }
        }
    }

    /// The messages received so far (without the greetings).
    pub fn messages(&self) -> Vec<String> {
        self.mail
            .lock()
            .unwrap()
            .iter()
            .filter(|m| !m.to_ascii_uppercase().starts_with("EHLO"))
            .cloned()
            .collect()
    }

    /// The names clients gave when they said hello.
    pub fn hellos(&self) -> Vec<String> {
        self.mail
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m.to_ascii_uppercase().starts_with("EHLO"))
            .cloned()
            .collect()
    }

    /// Waits until `n` messages have arrived, or panics after five seconds.
    pub async fn wait_for(&self, n: usize) -> Vec<String> {
        for _ in 0..500 {
            let got = self.messages();
            if got.len() >= n {
                return got;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("only {} of {n} messages arrived", self.messages().len());
    }
}
