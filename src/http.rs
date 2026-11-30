//! The plumbing under the handlers: accepting connections, time and size limits, the headers every
//! answer carries, who the client is, and stopping cleanly.

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use hyper_util::rt::{TokioIo, TokioTimer};
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;
use tower::ServiceExt;

use crate::config::Config;
use crate::web::{self, Shared};

pub const MAX_BODY: usize = 16 * 1024;

/// Time and size bounds on connections and requests, so a slow or greedy client cannot hold the server.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// A client must finish sending the request line and headers within this long.
    pub header_read: Duration,
    /// A client must finish sending a request body within this long.
    pub body_read: Duration,
    /// No request may take longer than this in all, including mail and Google calls.
    pub request: Duration,
    /// Requests handled at once; further ones wait.
    pub in_flight: usize,
    /// Open connections; further ones wait to be accepted.
    pub connections: usize,
    /// When told to stop, how long to let requests and the emails they started finish.
    pub drain: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            header_read: Duration::from_secs(10),
            body_read: Duration::from_secs(10),
            request: Duration::from_secs(90),
            in_flight: 128,
            connections: 512,
            drain: Duration::from_secs(25),
        }
    }
}

/// Work that must run to its end once started, whatever happens to the request that started it: a
/// booking that has taken its slot still has people to tell.
pub struct Jobs(Arc<Semaphore>);

impl Jobs {
    /// More than could ever run at once.
    const ALL: u32 = 1 << 24;

    pub fn new() -> Self {
        Self(Arc::new(Semaphore::new(Self::ALL as usize)))
    }

    /// Runs `work` on its own task. Dropping the handle does not stop it.
    pub fn spawn<T: Send + 'static>(
        &self,
        work: impl Future<Output = T> + Send + 'static,
    ) -> JoinHandle<T> {
        let running = self.0.clone().try_acquire_owned();
        tokio::spawn(async move {
            let _running = running;
            work.await
        })
    }

    /// Completes once nothing spawned here is still running.
    pub async fn idle(&self) {
        let _ = self.0.acquire_many(Self::ALL).await;
    }
}

/// The response headers every reply carries (unless the handler set its own).
pub fn security_headers(cfg: &Config) -> Result<Vec<(HeaderName, HeaderValue)>, String> {
    let value = |v: &str| {
        HeaderValue::from_str(v).map_err(|_| "a response header value is not valid".to_owned())
    };
    let mut h = vec![
        (header::X_CONTENT_TYPE_OPTIONS, value("nosniff")?),
        (
            header::REFERRER_POLICY,
            value("strict-origin-when-cross-origin")?,
        ),
        (header::CONTENT_SECURITY_POLICY, value(&cfg.csp())?),
        (
            HeaderName::from_static("permissions-policy"),
            value("camera=(), microphone=(), geolocation=()")?,
        ),
        (header::CACHE_CONTROL, value("no-cache")?),
    ];
    if let Some(xfo) = cfg.x_frame_options() {
        h.push((header::X_FRAME_OPTIONS, value(xfo)?));
    }
    if cfg.public_url.starts_with("https://") {
        h.push((
            header::STRICT_TRANSPORT_SECURITY,
            value("max-age=31536000")?,
        ));
    }
    Ok(h)
}

/// Serves `app` on `listener` until `shutdown` completes, then lets what is in progress finish (for at
/// most `Limits::drain`). Unlike `axum::serve` this sets a header read timeout (slow-header clients are
/// dropped), caps open connections, and speaks HTTP/1.1 only.
pub async fn serve(listener: TcpListener, app: Shared, shutdown: impl Future<Output = ()>) {
    let limits = app.limits;
    let router = web::router(app.clone());
    let permits = Arc::new(Semaphore::new(limits.connections));
    let (closing, _) = tokio::sync::watch::channel(false);
    tokio::pin!(shutdown);
    loop {
        let permit = tokio::select! {
            p = permits.clone().acquire_owned() => match p { Ok(p) => p, Err(_) => break },
            () = &mut shutdown => break,
        };
        let (sock, addr) = tokio::select! {
            r = listener.accept() => match r {
                Ok(x) => x,
                Err(e) => {
                    tracing::warn!(error = %e, "accept failed");
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                }
            },
            () = &mut shutdown => break,
        };
        let svc = router.clone().layer(Extension(ConnectInfo(addr)));
        let mut closed = closing.subscribe();
        tokio::spawn(async move {
            let _permit = permit;
            let hyper_svc =
                hyper::service::service_fn(move |req: hyper::Request<hyper::body::Incoming>| {
                    svc.clone().oneshot(req)
                });
            let conn = hyper::server::conn::http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(limits.header_read)
                .serve_connection(TokioIo::new(sock), hyper_svc);
            tokio::pin!(conn);
            let ended = tokio::select! {
                r = conn.as_mut() => r,
                // Stopping: answer the request in progress, if any, then close.
                _ = closed.changed() => {
                    conn.as_mut().graceful_shutdown();
                    conn.await
                }
            };
            if let Err(e) = ended {
                tracing::debug!(error = %e, "connection ended");
            }
        });
    }
    // No new connections from here. Requests in progress are answered, and a booking that has taken its
    // slot sends its emails, before the process ends.
    drop(listener);
    let _ = closing.send(true);
    let all = u32::try_from(limits.connections).unwrap_or(u32::MAX);
    let finished = tokio::time::timeout(limits.drain, async {
        let _ = permits.acquire_many(all).await;
        app.jobs.idle().await;
    })
    .await;
    if finished.is_err() {
        tracing::warn!("stopped with work still in progress");
    }
}

/// The outermost layer. Bounds the whole request in time, adds the security headers and, for listed
/// origins, the CORS headers; answers their preflights.
pub async fn finish(State(app): State<Shared>, req: Request, next: Next) -> Response {
    let is_api = req.uri().path().starts_with("/api/");
    let allowed = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(|o| o.trim_end_matches('/').to_ascii_lowercase())
        .filter(|o| is_api && app.cfg.cors.iter().any(|c| c == o));
    let mut res = if allowed.is_some() && req.method() == Method::OPTIONS {
        StatusCode::NO_CONTENT.into_response()
    } else {
        match tokio::time::timeout(app.limits.request, next.run(req)).await {
            Ok(res) => res,
            Err(_) => reply(StatusCode::REQUEST_TIMEOUT, "The request took too long."),
        }
    };
    let h = res.headers_mut();
    if is_api {
        // answers about who is booked when must never be kept by a cache
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    if let Some(origin) = allowed.and_then(|o| HeaderValue::from_str(&o).ok()) {
        h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        h.insert(header::VARY, HeaderValue::from_static("Origin"));
        h.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET, POST, OPTIONS"),
        );
        h.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static("content-type"),
        );
        h.insert(
            header::ACCESS_CONTROL_MAX_AGE,
            HeaderValue::from_static("600"),
        );
    }
    for (name, value) in &app.headers {
        h.entry(name).or_insert_with(|| value.clone());
    }
    res
}

/// Whether `peer` may be believed about who the client is: it is on this machine or this private network
/// (where a reverse proxy normally sits), or inside `TRUSTED_PROXIES`.
pub fn is_trusted_peer(cfg: &Config, peer: IpAddr) -> bool {
    let peer = peer.to_canonical();
    let private = match peer {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local(),
    };
    private || cfg.trusted_proxies.iter().any(|c| c.contains(peer))
}

/// The client address. A forwarded header is believed only when `TRUSTED_PROXY_HEADER` names it AND the
/// socket peer is a trusted proxy (see `is_trusted_peer`); then the last entry is used, the one the
/// nearest proxy added. Otherwise it is the socket peer, whatever the header says.
pub fn client_ip(cfg: &Config, headers: &HeaderMap, peer: SocketAddr) -> IpAddr {
    let peer = peer.ip().to_canonical();
    if let Some(name) = &cfg.trusted_header
        && is_trusted_peer(cfg, peer)
        && let Some(ip) = headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.rsplit(',').next())
            .and_then(|v| v.trim().parse::<IpAddr>().ok())
    {
        return ip;
    }
    peer
}

/// A JSON answer: `{"ok": .., "message": ..}`.
pub fn reply(status: StatusCode, msg: &str) -> Response {
    (
        status,
        Json(json!({ "ok": status.is_success(), "message": msg })),
    )
        .into_response()
}

/// Reads a request body, but only for so long and only up to `MAX_BODY` bytes. The error is the status
/// and the words to answer with.
pub async fn read_body(
    patience: Duration,
    headers: &HeaderMap,
    body: Body,
) -> Result<Bytes, (StatusCode, &'static str)> {
    let declared = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<usize>().ok());
    let too_large = (StatusCode::PAYLOAD_TOO_LARGE, "The request is too large.");
    if declared.is_some_and(|n| n > MAX_BODY) {
        return Err(too_large);
    }
    match tokio::time::timeout(patience, axum::body::to_bytes(body, MAX_BODY)).await {
        Ok(Ok(bytes)) => Ok(bytes),
        Ok(Err(e)) if e.to_string().contains("length limit") => Err(too_large),
        Ok(Err(_)) => Err((StatusCode::BAD_REQUEST, "The request could not be read.")),
        Err(_) => Err((
            StatusCode::REQUEST_TIMEOUT,
            "The request took too long to arrive.",
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{FakeSmtp, TempDir, app, config, open_starts, peer, send};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    #[test]
    fn response_headers_follow_the_embedding_setting() {
        let find = |h: &[(HeaderName, HeaderValue)], n: &HeaderName| {
            h.iter()
                .find(|(k, _)| k == n)
                .map(|(_, v)| v.to_str().unwrap().to_owned())
        };
        let h = security_headers(&config(&[])).unwrap();
        assert_eq!(find(&h, &header::X_FRAME_OPTIONS).as_deref(), Some("DENY"));
        assert!(
            find(&h, &header::CONTENT_SECURITY_POLICY)
                .unwrap()
                .contains("frame-ancestors 'none'")
        );
        assert!(
            find(&h, &header::STRICT_TRANSPORT_SECURITY).is_none(),
            "no HSTS over plain http"
        );
        assert_eq!(
            find(&h, &header::X_CONTENT_TYPE_OPTIONS).as_deref(),
            Some("nosniff")
        );
        let h = security_headers(&config(&[
            ("FRAME_ANCESTORS", "https://www.example.com"),
            ("PUBLIC_URL", "https://book.example.com"),
        ]))
        .unwrap();
        assert!(find(&h, &header::X_FRAME_OPTIONS).is_none());
        assert!(
            find(&h, &header::CONTENT_SECURITY_POLICY)
                .unwrap()
                .ends_with("frame-ancestors https://www.example.com")
        );
        assert!(find(&h, &header::STRICT_TRANSPORT_SECURITY).is_some());
    }

    #[test]
    fn a_forwarded_header_is_believed_only_from_a_trusted_peer() {
        let mut h = HeaderMap::new();
        h.insert("x-real-ip", "198.51.100.9".parse().unwrap());
        h.insert("x-forwarded-for", "1.1.1.1, 198.51.100.10".parse().unwrap());
        // not configured: never, even from the machine itself
        let off = config(&[]);
        assert_eq!(client_ip(&off, &h, peer("127.0.0.1")), ip("127.0.0.1"));
        let real = config(&[("TRUSTED_PROXY_HEADER", "X-Real-IP")]);
        // loopback, RFC 1918, link-local and unique-local peers are proxies
        for proxy in [
            "127.0.0.1",
            "10.1.2.3",
            "172.17.0.1",
            "192.168.1.5",
            "169.254.1.1",
            "::1",
            "fd00::1",
            "fe80::1",
            "::ffff:10.0.0.1",
        ] {
            assert_eq!(
                client_ip(&real, &h, peer(proxy)),
                ip("198.51.100.9"),
                "{proxy}"
            );
        }
        // a stranger on the internet is not: whatever it claims, its own address is used
        for stranger in ["203.0.113.5", "8.8.8.8", "2001:db8::1", "172.32.0.1"] {
            assert_eq!(
                client_ip(&real, &h, peer(stranger)),
                ip(stranger),
                "{stranger}"
            );
        }
        // the list of extra proxies opens it for those networks only
        let listed = config(&[
            ("TRUSTED_PROXY_HEADER", "x-real-ip"),
            ("TRUSTED_PROXIES", "203.0.113.0/24 2001:db8::/32"),
        ]);
        assert_eq!(
            client_ip(&listed, &h, peer("203.0.113.5")),
            ip("198.51.100.9")
        );
        assert_eq!(
            client_ip(&listed, &h, peer("2001:db8::7")),
            ip("198.51.100.9")
        );
        assert_eq!(
            client_ip(&listed, &h, peer("203.0.114.5")),
            ip("203.0.114.5")
        );
        // a list header: the entry the nearest proxy added, not the one the client could have forged
        let xff = config(&[("TRUSTED_PROXY_HEADER", "x-forwarded-for")]);
        assert_eq!(client_ip(&xff, &h, peer("10.0.0.2")), ip("198.51.100.10"));
        // absent or unreadable: the socket peer
        let mut bad = HeaderMap::new();
        bad.insert("x-real-ip", "not an ip".parse().unwrap());
        assert_eq!(client_ip(&real, &bad, peer("10.0.0.2")), ip("10.0.0.2"));
        assert_eq!(
            client_ip(&real, &HeaderMap::new(), peer("10.0.0.2")),
            ip("10.0.0.2")
        );
    }

    #[tokio::test]
    async fn every_api_answer_is_marked_no_store_and_the_page_is_not() {
        let dir = TempDir::new("nostore");
        let router = web::router(app(&dir, &[], None, Limits::default()));
        let null = serde_json::Value::Null;
        for (method, uri, body) in [
            ("GET", "/api/config", null.clone()),
            ("GET", "/api/slots", null.clone()),
            ("POST", "/api/book", json!({"start": "x"})),
            ("POST", "/api/cancel", json!({"token": "x"})),
            ("POST", "/api/cancel", json!("not an object")),
            ("GET", "/api/nothing-here", null.clone()),
        ] {
            let (_, h, _) = send(&router, method, uri, "203.0.113.80", &[], body).await;
            assert_eq!(h["cache-control"], "no-store", "{method} {uri}");
        }
        let (_, h, _) = send(&router, "GET", "/", "203.0.113.80", &[], null).await;
        assert_eq!(h["cache-control"], "no-cache");
    }

    #[tokio::test]
    async fn a_request_that_takes_too_long_is_answered_with_the_usual_headers() {
        let dir = TempDir::new("timeout");
        let smtp = FakeSmtp::start(Duration::from_millis(400)).await;
        let limits = Limits {
            request: Duration::from_millis(100),
            ..Limits::default()
        };
        let app = app(&dir, &[], Some(smtp.port), limits);
        let router = web::router(app.clone());
        let start = open_starts(&router).await[0].clone();
        let (status, h, body) = send(
            &router,
            "POST",
            "/api/book",
            "203.0.113.81",
            &[],
            json!({"start": start, "name": "A", "email": "a@example.com", "mode": "video"}),
        )
        .await;
        assert_eq!(status, StatusCode::REQUEST_TIMEOUT);
        assert_eq!(body["ok"], json!(false));
        assert_eq!(h["x-content-type-options"], "nosniff");
        assert_eq!(h["cache-control"], "no-store");
        // the booking was not abandoned with the request: both emails still go out
        assert_eq!(smtp.wait_for(2).await.len(), 2);
        app.jobs.idle().await;
    }

    /// Reads from `sock` until it is closed or `secs` pass; returns what arrived and whether it closed.
    async fn drain(sock: &mut tokio::net::TcpStream, secs: u64) -> (String, bool) {
        let mut got = Vec::new();
        let mut buf = [0u8; 1024];
        let end = tokio::time::Instant::now() + Duration::from_secs(secs);
        loop {
            match tokio::time::timeout_at(end, sock.read(&mut buf)).await {
                Ok(Ok(0)) | Ok(Err(_)) => {
                    return (String::from_utf8_lossy(&got).into_owned(), true);
                }
                Ok(Ok(n)) => got.extend_from_slice(&buf[..n]),
                Err(_) => return (String::from_utf8_lossy(&got).into_owned(), false),
            }
        }
    }

    #[tokio::test]
    async fn slow_clients_are_cut_off() {
        let limits = Limits {
            header_read: Duration::from_millis(300),
            body_read: Duration::from_millis(300),
            ..Limits::default()
        };
        let dir = TempDir::new("slow");
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(serve(
            listener,
            app(&dir, &[], None, limits),
            std::future::pending(),
        ));

        // a normal request is fine
        let mut ok = tokio::net::TcpStream::connect(addr).await.unwrap();
        ok.write_all(b"GET /healthz HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let (text, _) = drain(&mut ok, 3).await;
        assert!(text.starts_with("HTTP/1.1 200"), "{text}");

        // headers that never finish: the server hangs up (the test waits at most 3 s, the limit is 0.3 s)
        let mut slow = tokio::net::TcpStream::connect(addr).await.unwrap();
        slow.write_all(b"POST /api/book HTTP/1.1\r\nHost: x\r\n")
            .await
            .unwrap();
        let (_, closed) = drain(&mut slow, 3).await;
        assert!(
            closed,
            "a client that never finishes its headers was left connected"
        );

        // headers sent, body promised but never sent: answered 408
        let mut stall = tokio::net::TcpStream::connect(addr).await.unwrap();
        stall
            .write_all(b"POST /api/book HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: 50\r\n\r\n{\"sta")
            .await
            .unwrap();
        let (text, _) = drain(&mut stall, 3).await;
        assert!(text.starts_with("HTTP/1.1 408"), "{text}");

        // a declared oversize body is refused without reading it
        let mut big = tokio::net::TcpStream::connect(addr).await.unwrap();
        big.write_all(b"POST /api/book HTTP/1.1\r\nHost: x\r\nContent-Length: 99999\r\n\r\n")
            .await
            .unwrap();
        let (text, _) = drain(&mut big, 3).await;
        assert!(text.starts_with("HTTP/1.1 413"), "{text}");
    }

    #[tokio::test]
    async fn stopping_waits_for_the_request_in_progress_and_its_emails() {
        let dir = TempDir::new("stop");
        let smtp = FakeSmtp::start(Duration::from_millis(600)).await;
        let app = app(&dir, &[], Some(smtp.port), Limits::default());
        let start = open_starts(&web::router(app.clone())).await[0].clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(serve(listener, app, async {
            let _ = stopped.await;
        }));

        // an idle connection, and one in the middle of a booking
        let mut idle = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut busy = tokio::net::TcpStream::connect(addr).await.unwrap();
        let body = json!({"start": start, "name": "A", "email": "a@example.com", "mode": "video"})
            .to_string();
        busy.write_all(
            format!(
                "POST /api/book HTTP/1.1\r\nHost: x\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        tokio::time::sleep(Duration::from_millis(250)).await;
        stop.send(()).unwrap();

        // the booking is answered in full, the idle connection is closed, and then the server ends
        let (text, closed) = drain(&mut busy, 5).await;
        assert!(text.starts_with("HTTP/1.1 200") && closed, "{text}");
        assert!(text.contains("Booked."), "{text}");
        let (text, closed) = drain(&mut idle, 5).await;
        assert!(text.is_empty() && closed, "{text}");
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("the server stops once the work is done")
            .unwrap();
        assert_eq!(smtp.messages().len(), 2, "both emails went out first");
        assert!(tokio::net::TcpStream::connect(addr).await.is_err());
    }
}
