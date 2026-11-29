//! The HTTP side: the built-in page, the JSON API, response headers, and the background tasks.
//!
//! Never logged: names, emails, phone numbers, notes, cancel tokens, SMTP or Google credentials.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use axum::Extension;
use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use chrono::Utc;
use hyper_util::rt::{TokioIo, TokioTimer};
use lettre::message::{Mailbox, MultiPart};
use lettre::{Address, Message};
use serde_json::json;
use tokio::net::TcpListener;
use tokio::sync::Semaphore;
use tower::ServiceExt;
use tower_http::timeout::TimeoutLayer;

use crate::booking::{self, Booking, Voice};
use crate::config::Config;
use crate::gcal::{self, Google};
use crate::ics::{self, Sender};
use crate::limiter::Limiter;
use crate::mail::{self, Mailer};
use crate::store::{self, Booked, Taken};

const MAX_BODY: usize = 16 * 1024;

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
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            header_read: Duration::from_secs(10),
            body_read: Duration::from_secs(10),
            request: Duration::from_secs(90),
            in_flight: 128,
            connections: 512,
        }
    }
}

/// Stands for "everyone" in the site-wide booking ceiling.
const SITE: IpAddr = IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED);
/// Booking attempts (including ones that find the slot gone) per address per hour.
const BOOKINGS_PER_HOUR: usize = 6;
/// Slot list reads per address per minute: far more than a person, far less than a scraper.
const SLOT_READS_PER_MINUTE: usize = 60;
/// Cancel link opens and confirmations per address per ten minutes.
const CANCELS_PER_TEN_MINUTES: usize = 20;

const INDEX_HTML: &str = include_str!("../assets/index.html");
const APP_JS: &str = include_str!("../assets/app.js");
const APP_CSS: &str = include_str!("../assets/app.css");

pub struct App {
    pub cfg: Config,
    pub mailer: Option<Mailer>,
    pub google: Option<Google>,
    taken: Mutex<Taken>,
    /// Held while one booking is made, so two visitors can't take the same slot. The file lock above is
    /// only ever held for a moment and never across an `await`.
    book_lock: tokio::sync::Mutex<()>,
    book_limiter: Limiter,
    slots_limiter: Limiter,
    cancel_limiter: Limiter,
    /// New bookings per hour across all visitors (`MAX_BOOKINGS_PER_HOUR`).
    site_limiter: Limiter,
    pub limits: Limits,
    css: String,
    headers: Vec<(HeaderName, HeaderValue)>,
}

pub type Shared = Arc<App>;

/// The response headers every reply carries (unless the handler set its own).
pub fn security_headers(cfg: &Config) -> Result<Vec<(HeaderName, HeaderValue)>, String> {
    let value = |v: String| {
        HeaderValue::from_str(&v).map_err(|_| "a response header value is not valid".to_owned())
    };
    let mut h = vec![
        (header::X_CONTENT_TYPE_OPTIONS, value("nosniff".into())?),
        (
            header::REFERRER_POLICY,
            value("strict-origin-when-cross-origin".into())?,
        ),
        (header::CONTENT_SECURITY_POLICY, value(cfg.csp())?),
        (
            HeaderName::from_static("permissions-policy"),
            value("camera=(), microphone=(), geolocation=()".into())?,
        ),
        (header::CACHE_CONTROL, value("no-cache".into())?),
    ];
    if let Some(xfo) = cfg.x_frame_options() {
        h.push((header::X_FRAME_OPTIONS, value(xfo.into())?));
    }
    if cfg.public_url.starts_with("https://") {
        h.push((
            header::STRICT_TRANSPORT_SECURITY,
            value("max-age=31536000".into())?,
        ));
    }
    Ok(h)
}

/// Black or white text for a button of this colour.
fn ink_for(accent: &str) -> &'static str {
    let c = |i: usize| u32::from_str_radix(accent.get(i..i + 2).unwrap_or("00"), 16).unwrap_or(0);
    let luma = (299 * c(1) + 587 * c(3) + 114 * c(5)) / 1000;
    if luma > 160 { "#111827" } else { "#ffffff" }
}

impl App {
    pub fn new(
        cfg: Config,
        mailer: Option<Mailer>,
        google: Option<Google>,
        taken: Taken,
        limits: Limits,
    ) -> Result<Shared, String> {
        let headers = security_headers(&cfg)?;
        let css = format!(
            ":root{{--accent:{};--accent-ink:{}}}\n{APP_CSS}",
            cfg.accent,
            ink_for(&cfg.accent)
        );
        let site_max = cfg.max_bookings_per_hour;
        Ok(Arc::new(App {
            site_limiter: Limiter::new(site_max.max(1), Duration::from_secs(3600)),
            limits,
            cfg,
            mailer,
            google,
            taken: Mutex::new(taken),
            book_lock: tokio::sync::Mutex::new(()),
            book_limiter: Limiter::new(BOOKINGS_PER_HOUR, Duration::from_secs(3600)),
            slots_limiter: Limiter::new(SLOT_READS_PER_MINUTE, Duration::from_secs(60)),
            cancel_limiter: Limiter::new(CANCELS_PER_TEN_MINUTES, Duration::from_secs(600)),
            css,
            headers,
        }))
    }

    fn taken(&self) -> MutexGuard<'_, Taken> {
        self.taken.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The owner's busy spans over the offered window, when Google is on.
    async fn busy(&self, now: chrono::DateTime<Utc>) -> Vec<(i64, i64)> {
        match &self.google {
            Some(g) => {
                g.busy_cached(
                    now,
                    now + chrono::Duration::days(self.cfg.schedule.days_ahead + 2),
                )
                .await
            }
            None => Vec::new(),
        }
    }

    /// Slot lists, limiters and reminders run in the background.
    pub fn spawn_background(self: &Arc<Self>) {
        let app = self.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(60));
            let mut n = 0u32;
            loop {
                tick.tick().await;
                background_tick(&app).await;
                n += 1;
                if n.is_multiple_of(10) {
                    app.book_limiter.prune();
                    app.slots_limiter.prune();
                    app.cancel_limiter.prune();
                }
            }
        });
    }
}

/// The once-a-minute chores: forget calls more than a week past (and rewrite the file), send reminders.
pub async fn background_tick(app: &App) {
    app.taken().prune(Utc::now().timestamp());
    send_due_reminders(app).await;
}

pub fn router(app: Shared) -> Router {
    Router::new()
        .route(
            "/",
            get(|| async { asset("text/html; charset=utf-8", INDEX_HTML.to_owned()) }),
        )
        .route(
            "/app.js",
            get(|| async { asset("text/javascript; charset=utf-8", APP_JS.to_owned()) }),
        )
        .route(
            "/app.css",
            get(|State(app): State<Shared>| async move {
                asset("text/css; charset=utf-8", app.css.clone())
            }),
        )
        .route("/favicon.ico", get(|| async { StatusCode::NO_CONTENT }))
        .route("/api/config", get(config_handler))
        .route("/api/slots", get(slots_handler))
        .route("/api/book", post(book_handler))
        .route("/api/cancel", post(cancel_handler))
        .route("/healthz", get(|| async { "ok" }))
        .layer(middleware::from_fn_with_state(app.clone(), finish))
        .layer(tower::limit::ConcurrencyLimitLayer::new(
            app.limits.in_flight,
        ))
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            app.limits.request,
        ))
        .with_state(app)
}

/// Serves `app` on `listener` until `shutdown` completes. Unlike `axum::serve` this sets a header read
/// timeout (slow-header clients are dropped), caps open connections, and speaks HTTP/1.1 only.
pub async fn serve(listener: TcpListener, app: Shared, shutdown: impl Future<Output = ()>) {
    let limits = app.limits;
    let router = router(app);
    let permits = Arc::new(Semaphore::new(limits.connections));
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
            if let Err(e) = conn.await {
                tracing::debug!(error = %e, "connection ended");
            }
        });
    }
}

fn asset(content_type: &'static str, body: String) -> Response {
    (
        [(header::CONTENT_TYPE, HeaderValue::from_static(content_type))],
        body,
    )
        .into_response()
}

/// Adds the security headers and, for listed origins, the CORS headers; answers their preflights.
async fn finish(State(app): State<Shared>, req: Request, next: Next) -> Response {
    let is_api = req.uri().path().starts_with("/api/");
    let origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .map(|o| o.trim_end_matches('/').to_ascii_lowercase());
    let allowed = origin
        .filter(|o| req.uri().path().starts_with("/api/") && app.cfg.cors.iter().any(|c| c == o));
    let mut res = if allowed.is_some() && req.method() == Method::OPTIONS {
        StatusCode::NO_CONTENT.into_response()
    } else {
        next.run(req).await
    };
    if is_api {
        // answers about who is booked when must never be kept by a cache
        res.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    }
    if let Some(origin) = allowed.and_then(|o| HeaderValue::from_str(&o).ok()) {
        let h = res.headers_mut();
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
        res.headers_mut()
            .entry(name)
            .or_insert_with(|| value.clone());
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

fn reply(status: StatusCode, msg: &str) -> Response {
    (
        status,
        Json(json!({ "ok": status.is_success(), "message": msg })),
    )
        .into_response()
}

fn no_store(mut res: Response) -> Response {
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    res
}

async fn config_handler(State(app): State<Shared>) -> Response {
    let c = &app.cfg;
    no_store(
        Json(json!({
            "business": c.business,
            "host": c.host_label(),
            "event": c.event,
            "minutes": c.minutes,
            "tz": c.tz.name(),
            "modes": c.modes.names(),
            "accent": c.accent,
            "logo": c.logo_url,
            "credit": !c.hide_credit,
            "email": app.mailer.is_some(),
        }))
        .into_response(),
    )
}

async fn slots_handler(
    State(app): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Response {
    if !app.slots_limiter.allow(client_ip(&app.cfg, &headers, peer)) {
        return reply(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many requests. Please wait a moment.",
        );
    }
    let now = Utc::now();
    let busy = app.busy(now).await;
    let starts = app.taken().starts();
    let days = app.cfg.schedule.open_days(now, &starts, &busy);
    no_store(
        Json(json!({ "tz": app.cfg.tz.name(), "minutes": app.cfg.minutes, "days": days }))
            .into_response(),
    )
}

/// The invitation or plain text for one booking mail. When Google holds the event it has already sent its
/// own invite, so ours is plain and nobody gets two.
fn booking_parts(
    app: &App,
    m: &Mailer,
    b: &Booking,
    uid: &str,
    text: String,
    for_owner: bool,
) -> MultiPart {
    if b.invited {
        return mail::plain(text);
    }
    let (owner, sender) = (m.to.email.to_string(), m.from.email.to_string());
    let ics = if for_owner {
        b.ics(&app.cfg, uid, &sender, &owner, true)
    } else {
        b.ics(&app.cfg, uid, &owner, &b.email, false)
    };
    mail::invitation(text, ics, "REQUEST")
}

/// Reads a request body, but only for so long and only up to `MAX_BODY` bytes. The error is the status
/// and the words to answer with.
async fn read_body(
    app: &App,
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
    match tokio::time::timeout(app.limits.body_read, axum::body::to_bytes(body, MAX_BODY)).await {
        Ok(Ok(bytes)) => Ok(bytes),
        Ok(Err(e)) if e.to_string().contains("length limit") => Err(too_large),
        Ok(Err(_)) => Err((StatusCode::BAD_REQUEST, "The request could not be read.")),
        Err(_) => Err((
            StatusCode::REQUEST_TIMEOUT,
            "The request took too long to arrive.",
        )),
    }
}

async fn book_handler(
    State(app): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let cfg = &app.cfg;
    let body = match read_body(&app, &headers, body).await {
        Ok(b) => b,
        Err((status, msg)) => return reply(status, msg),
    };
    let Ok(req) = serde_json::from_slice::<booking::Request>(&body) else {
        tracing::info!(outcome = "bad_json", "book");
        return reply(StatusCode::BAD_REQUEST, "The form could not be read.");
    };
    if req.is_bot() {
        tracing::info!(outcome = "honeypot", "book");
        return reply(StatusCode::OK, "Booked.");
    }
    let mut b = match req.validate(cfg) {
        Ok(b) => b,
        Err(field) => {
            tracing::info!(outcome = "invalid", field, "book");
            return reply(
                StatusCode::BAD_REQUEST,
                &format!("Please check the {field} field."),
            );
        }
    };
    if !app.book_limiter.allow(client_ip(cfg, &headers, peer)) {
        tracing::info!(outcome = "rate_limited", "book");
        return reply(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many bookings. Please try again later.",
        );
    }
    let Ok(visitor) = b.email.parse::<Address>() else {
        return reply(StatusCode::BAD_REQUEST, "Please check the email field.");
    };
    if !b.phone_call && !cfg.meet_url.is_empty() {
        b.meet = cfg.meet_url.clone();
    }
    let gone = || {
        reply(
            StatusCode::CONFLICT,
            "That time isn't available any more. Please pick another.",
        )
    };
    let now = Utc::now();
    let busy = app.busy(now).await;
    let starts = app.taken().starts();
    if cfg.schedule.find(now, b.start, &starts, &busy).is_none() {
        tracing::info!(outcome = "not_offered", "book");
        return gone();
    }

    // One booking is decided at a time, but only the deciding is done under the lock: the slot is
    // reserved (written to the file) before the lock is released, and the Google and SMTP calls that
    // follow happen outside it, so a slow mail server cannot stall other visitors.
    let one_at_a_time = app.book_lock.lock().await;
    // Look again now that no one else can be deciding: the slot may have just gone, and Google is asked
    // afresh about this one slot.
    let busy_now = match &app.google {
        Some(g) => g
            .busy_fresh(b.start, b.start + chrono::Duration::minutes(cfg.minutes))
            .await
            .unwrap_or_else(|e| {
                tracing::error!(error = %e, outcome = "google_busy_failed", "book");
                Vec::new()
            }),
        None => Vec::new(),
    };
    let (starts, repeat) = {
        let taken = app.taken();
        (
            taken.starts(),
            taken.has_upcoming(&b.email, now.timestamp()),
        )
    };
    if cfg
        .schedule
        .find(now, b.start, &starts, &busy_now)
        .is_none()
    {
        tracing::info!(outcome = "taken", "book");
        return gone();
    }
    if repeat {
        tracing::info!(outcome = "already_booked", "book");
        return reply(
            StatusCode::CONFLICT,
            "You already have a call booked. Use the link in its confirmation email to change it.",
        );
    }
    if cfg.max_bookings_per_hour > 0 && !app.site_limiter.has_room(SITE) {
        tracing::warn!(outcome = "site_ceiling", "book");
        return reply(
            StatusCode::TOO_MANY_REQUESTS,
            "Booking is very busy right now. Please try again later.",
        );
    }

    let Ok(token) = store::new_token() else {
        tracing::error!(outcome = "no_random", "book");
        return reply(
            StatusCode::SERVICE_UNAVAILABLE,
            "The booking could not be made.",
        );
    };
    let start = b.start.timestamp();
    let cancel_url = cfg.cancel_url(&token);
    let uid = format!(
        "{}-{}@{}",
        start,
        now.timestamp_nanos_opt().unwrap_or_default(),
        cfg.domain
    );
    let voice = Voice { cfg };

    // Reserve the slot. With no email and no Google there is nowhere to send the phone number or note,
    // so the file keeps them.
    let keep = app.mailer.is_none() && app.google.is_none();
    let booked = Booked {
        start,
        email: b.email.clone(),
        name: b.name.clone(),
        token: token.clone(),
        event: String::new(),
        // only an emailed invitation needs its id kept, to withdraw it on cancel
        uid: if app.mailer.is_none() {
            String::new()
        } else {
            uid.clone()
        },
        zone: b.zone.name().to_owned(),
        // booked inside the reminder window (or reminders are off): nothing to remind
        reminded: app.mailer.is_none()
            || cfg.reminder_hours == 0
            || start - now.timestamp() <= cfg.reminder_hours * 3600,
        phone_call: b.phone_call,
        meet: b.meet.clone(),
        phone: if keep { b.phone.clone() } else { String::new() },
        note: if keep { b.note.clone() } else { String::new() },
    };
    if let Err(e) = app.taken().add(booked, now.timestamp()) {
        // The slot stays taken in memory until the next restart.
        tracing::error!(error = %e, outcome = "persist_failed", "book");
    }
    app.site_limiter.record(SITE);
    drop(one_at_a_time);

    // Google first, so both emails can say what happened. If it fails the booking still goes ahead on
    // the emailed invite (and the standing link, if one is set).
    let mut event = String::new();
    if let Some(google) = &app.google {
        let description = b.event_description(cfg, &cancel_url);
        let new = gcal::NewEvent {
            start: b.start,
            minutes: cfg.minutes,
            attendee: &b.email,
            summary: &voice.summary(),
            description: &description,
            location: if b.phone_call { "Phone call" } else { "" },
            tz: cfg.tz.name(),
            meet: !b.phone_call,
            request_id: &token,
        };
        match google.create(&new).await {
            Ok(made) => {
                event = made.id;
                b.invited = true;
                if !b.phone_call {
                    b.meet = made.meet; // a fresh link, or none: never the standing one on a Google invite
                }
                let (id, link, phone) = (event.clone(), b.meet.clone(), b.phone_call);
                app.taken().update(&token, |r| {
                    r.event = id;
                    r.uid.clear();
                    if !phone {
                        r.meet = link;
                    }
                });
            }
            Err(e) => tracing::error!(error = %e, outcome = "google_failed", "book"),
        }
    }
    let b = b;

    // Undoes the reservation (and any Google event) when the booking cannot be completed.
    let undo = async |event: String| {
        app.taken().cancel(&token, 0);
        if let (Some(g), false) = (&app.google, event.is_empty())
            && let Err(e) = g.delete(&event).await
        {
            tracing::error!(error = %e, outcome = "google_failed", "book");
        }
    };

    if let Some(m) = &app.mailer {
        let owner_msg = Message::builder()
            .from(m.from.clone())
            .to(m.to.clone())
            .reply_to(Mailbox::new(Some(b.name.clone()), visitor.clone()))
            .subject(b.owner_subject(cfg))
            .multipart(booking_parts(
                &app,
                m,
                &b,
                &uid,
                b.owner_body(cfg, &cancel_url),
                true,
            ));
        let Ok(owner_msg) = owner_msg else {
            tracing::error!(outcome = "build_failed", "book");
            undo(event).await;
            return reply(
                StatusCode::SERVICE_UNAVAILABLE,
                "The booking could not be made.",
            );
        };
        if let Err(class) = m.send(owner_msg).await {
            tracing::error!(error = %class, outcome = "smtp_failed", "book");
            // With the event on the owner's calendar and the visitor invited, the call is booked anyway.
            if !b.invited {
                undo(event).await;
                return reply(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "The booking could not be made.",
                );
            }
        }
    } else if app.google.is_none() {
        tracing::warn!(
            outcome = "no_email",
            "booking saved, but no email is configured so nobody was told"
        );
    }

    // The visitor's copy carries only fixed text and the time, so the form can't be used to mail
    // arbitrary words to a stranger.
    if let Some(m) = &app.mailer {
        let msg = Message::builder()
            .from(Mailbox::new(
                Some(cfg.business.clone()),
                m.from.email.clone(),
            ))
            .to(Mailbox::new(None, visitor))
            .reply_to(Mailbox::new(
                Some(cfg.host_label().to_owned()),
                m.to.email.clone(),
            ))
            .subject(b.visitor_subject(cfg))
            .multipart(booking_parts(
                &app,
                m,
                &b,
                &uid,
                b.visitor_body(cfg, &cancel_url),
                false,
            ));
        match msg {
            Ok(msg) => match m.send(msg).await {
                Ok(()) => tracing::info!(outcome = "booked", "book"),
                Err(class) => {
                    tracing::warn!(error = %class, outcome = "booked_no_confirmation", "book");
                }
            },
            Err(_) => tracing::warn!(outcome = "booked_no_confirmation", "book"),
        }
    } else {
        tracing::info!(outcome = "booked_no_email", "book");
    }
    // `how` is fixed text: it never includes the link, which goes only to the address they gave.
    let host = cfg.host_label();
    let how = if b.phone_call {
        format!("{host} will call you at the number you gave.")
    } else if b.invited {
        "Google Calendar is sending you an invite with your video link.".to_owned()
    } else if app.mailer.is_some() && !b.meet.is_empty() {
        "Your invite has the video link.".to_owned()
    } else if app.mailer.is_some() {
        format!("{host} will email you the video link before the call.")
    } else {
        format!("{host} will send you a video link before the call.")
    };
    Json(json!({ "ok": true, "message": "Booked.", "when": booking::when(b.start, b.zone), "how": how, "email": app.mailer.is_some() })).into_response()
}

#[derive(serde::Deserialize, Default)]
#[serde(default)]
struct CancelRequest {
    token: String,
    /// false: only say which call the link is for. true: cancel it.
    confirm: bool,
}

/// The link in the emails opens the page, which asks here what the call is and then confirms, so a mail
/// scanner that merely opens the link cancels nothing.
async fn cancel_handler(
    State(app): State<Shared>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    body: Body,
) -> Response {
    let cfg = &app.cfg;
    let body = match read_body(&app, &headers, body).await {
        Ok(b) => b,
        Err((status, msg)) => return reply(status, msg),
    };
    let Ok(req) = serde_json::from_slice::<CancelRequest>(&body) else {
        return reply(StatusCode::BAD_REQUEST, "The request could not be read.");
    };
    if !app.cancel_limiter.allow(client_ip(cfg, &headers, peer)) {
        return reply(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many requests. Please wait a moment.",
        );
    }
    let now = Utc::now().timestamp();
    let gone = "This link doesn't match an upcoming call. It may already be cancelled.";
    let at = |b: &Booked| {
        booking::when(
            chrono::DateTime::from_timestamp(b.start, 0).unwrap_or_default(),
            booking::zone_or(&b.zone, cfg.tz),
        )
    };
    if !req.confirm {
        let taken = app.taken();
        return match taken.by_token(&req.token, now) {
            Some(b) => Json(json!({ "ok": true, "when": at(b) })).into_response(),
            None => reply(StatusCode::NOT_FOUND, gone),
        };
    }
    let cancelled = app.taken().cancel(&req.token, now);
    let Some(b) = cancelled else {
        tracing::info!(outcome = "unknown", "cancel");
        return reply(StatusCode::NOT_FOUND, gone);
    };
    tracing::info!(outcome = "cancelled", "cancel");
    if let (Some(google), false) = (&app.google, b.event.is_empty())
        && let Err(e) = google.delete(&b.event).await
    {
        tracing::error!(error = %e, outcome = "google_failed", "cancel");
    }
    let when = at(&b);
    if let Some(m) = &app.mailer {
        let voice = Voice { cfg };
        let (prodid, org) = voice.sender();
        let who = Sender {
            prodid: &prodid,
            organizer_name: &org,
        };
        let summary = voice.summary();
        let (sender, organizer) = (m.from.email.to_string(), m.to.email.to_string());
        // With an emailed invitation out there, the cancellation withdraws it from both calendars.
        let withdraw = |text: String, organizer: &str, attendee: &str| {
            if b.uid.is_empty() {
                mail::plain(text)
            } else {
                mail::invitation(
                    text,
                    ics::cancel(
                        &who,
                        &b.uid,
                        b.start,
                        cfg.minutes,
                        &summary,
                        organizer,
                        attendee,
                    ),
                    "CANCEL",
                )
            }
        };
        let visitor = b.email.parse::<Address>().ok();
        let mut owner = Message::builder()
            .from(m.from.clone())
            .to(m.to.clone())
            .subject(booking::cancel_owner_subject(cfg, &b));
        if let Some(v) = &visitor {
            owner = owner.reply_to(Mailbox::new(None, v.clone()));
        }
        if let Ok(msg) = owner.multipart(withdraw(
            booking::cancel_owner_body(cfg, &b),
            &sender,
            &organizer,
        )) && let Err(e) = m.send(msg).await
        {
            tracing::warn!(error = %e, outcome = "owner_not_told", "cancel");
        }
        if let Some(v) = visitor {
            let msg = Message::builder()
                .from(Mailbox::new(
                    Some(cfg.business.clone()),
                    m.from.email.clone(),
                ))
                .to(Mailbox::new(None, v))
                .reply_to(Mailbox::new(
                    Some(cfg.host_label().to_owned()),
                    m.to.email.clone(),
                ))
                .subject(booking::cancel_visitor_subject(cfg, &b))
                .multipart(withdraw(
                    booking::cancel_visitor_body(cfg, &b),
                    &organizer,
                    &b.email,
                ));
            if let Ok(msg) = msg
                && let Err(e) = m.send(msg).await
            {
                tracing::warn!(error = %e, outcome = "visitor_not_told", "cancel");
            }
        }
    }
    Json(json!({ "ok": true, "message": "Cancelled.", "when": when })).into_response()
}

/// One reminder per booking, `REMINDER_HOURS` before the call. The flag is saved before sending, so a
/// restart (or a failed send) never produces a second one.
async fn send_due_reminders(app: &App) {
    let (Some(m), cfg) = (&app.mailer, &app.cfg) else {
        return;
    };
    let due = app
        .taken()
        .due_reminders(Utc::now().timestamp(), cfg.reminder_hours);
    for b in due {
        // cancelled since the list was made: nothing to remind
        if !app.taken().set_reminded(&b.token, true) {
            continue;
        }
        let Ok(to) = b.email.parse::<Address>() else {
            continue;
        };
        let msg = Message::builder()
            .from(Mailbox::new(
                Some(cfg.business.clone()),
                m.from.email.clone(),
            ))
            .to(Mailbox::new(None, to))
            .reply_to(Mailbox::new(
                Some(cfg.host_label().to_owned()),
                m.to.email.clone(),
            ))
            .subject(booking::reminder_subject(cfg, &b))
            .multipart(mail::plain(booking::reminder_body(
                cfg,
                &b,
                &cfg.cancel_url(&b.token),
            )));
        match msg {
            Ok(msg) => match m.send(msg).await {
                Ok(()) => tracing::info!(outcome = "sent", "reminder"),
                Err(e) => tracing::warn!(error = %e, outcome = "smtp_failed", "reminder"),
            },
            Err(_) => tracing::warn!(outcome = "build_failed", "reminder"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use std::collections::HashMap;
    use tower::ServiceExt;

    fn config(pairs: &[(&str, &str)]) -> Config {
        let m: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        match Config::from_lookup(&|k| m.get(k).cloned()) {
            Ok(c) => c,
            Err(e) => panic!("{e}"),
        }
    }

    fn peer(ip: &str) -> SocketAddr {
        SocketAddr::new(ip.parse().unwrap(), 4000)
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
    fn button_text_stays_readable_on_any_accent() {
        assert_eq!(ink_for("#2563eb"), "#ffffff");
        assert_eq!(ink_for("#ffd60a"), "#111827");
        assert_eq!(ink_for("#000000"), "#ffffff");
    }

    async fn call(
        app: &Router,
        method: &str,
        uri: &str,
        ip: &str,
        body: serde_json::Value,
        origin: Option<&str>,
    ) -> (StatusCode, HeaderMap, serde_json::Value) {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json");
        if let Some(o) = origin {
            req = req.header("origin", o);
        }
        let mut req = req.body(Body::from(body.to_string())).unwrap();
        req.extensions_mut().insert(ConnectInfo(peer(ip)));
        let res = app.clone().oneshot(req).await.unwrap();
        let (status, headers) = (res.status(), res.headers().clone());
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap();
        (
            status,
            headers,
            serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null),
        )
    }

    /// Every offered start, in order.
    fn flat(slots: &serde_json::Value) -> Vec<String> {
        slots["days"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|d| {
                d["slots"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|s| s["start"].as_str().unwrap().to_owned())
            })
            .collect()
    }

    fn test_app(extra: &[(&str, &str)]) -> (Router, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "openslot-web-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("bookings.json");
        let mut pairs = vec![
            ("BOOK_HOURS", "mon-sun 09:00-17:00"),
            ("BOOK_NOTICE_HOURS", "0"),
            ("BOOK_FILE", file.to_str().unwrap()),
            ("TIMEZONE", "Europe/London"),
        ];
        pairs.extend_from_slice(extra);
        let cfg = config(&pairs);
        let taken = Taken::load(file).unwrap();
        (
            router(App::new(cfg, None, None, taken, Limits::default()).unwrap()),
            dir,
        )
    }

    #[tokio::test]
    async fn the_whole_flow_without_email() {
        let (app, dir) = test_app(&[]);
        let ip = "203.0.113.20";
        let (st, _, cfg) = call(
            &app,
            "GET",
            "/api/config",
            ip,
            serde_json::Value::Null,
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(
            (
                cfg["email"].clone(),
                cfg["tz"].clone(),
                cfg["minutes"].clone()
            ),
            (json!(false), json!("Europe/London"), json!(30))
        );
        let (_, _, slots) =
            call(&app, "GET", "/api/slots", ip, serde_json::Value::Null, None).await;
        let all = flat(&slots);
        let (first, second) = (all[0].clone(), all[1].clone());
        let book = |start: &str, email: &str| json!({"start": start, "name": "Ada", "email": email, "mode": "phone", "phone": "5550100199", "note": "hello", "zone": "Asia/Tokyo"});
        // book
        let (st, _, r) = call(
            &app,
            "POST",
            "/api/book",
            ip,
            book(&first, "ada@example.com"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK, "{r}");
        assert_eq!(r["email"], json!(false));
        assert!(r["when"].as_str().unwrap().contains("JST"));
        // the same slot again is a conflict; so is a time that was never offered; so is a second call by the same address
        let (st, _, _) = call(
            &app,
            "POST",
            "/api/book",
            ip,
            book(&first, "bob@example.com"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT);
        let (st, _, _) = call(
            &app,
            "POST",
            "/api/book",
            ip,
            book("2030-01-01T03:07:00Z", "bob@example.com"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT);
        let (st, _, _) = call(
            &app,
            "POST",
            "/api/book",
            ip,
            book(&second, "ada@example.com"),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::CONFLICT);
        // the slot is gone from the list
        let (_, _, slots) =
            call(&app, "GET", "/api/slots", ip, serde_json::Value::Null, None).await;
        assert!(!slots.to_string().contains(&first));
        // a bad field names itself; a honeypot looks like success and books nothing
        let (st, _, r) = call(
            &app,
            "POST",
            "/api/book",
            "203.0.113.21",
            json!({"start": second, "name": "", "email": "x@y.co", "mode": "video"}),
            None,
        )
        .await;
        assert_eq!(
            (st, r["message"].as_str().unwrap()),
            (StatusCode::BAD_REQUEST, "Please check the name field.")
        );
        let mut bot = book(&second, "bot@example.com");
        bot["website"] = json!("http://spam.example");
        let (st, _, _) = call(&app, "POST", "/api/book", "203.0.113.22", bot, None).await;
        assert_eq!(st, StatusCode::OK);
        let (_, _, slots) =
            call(&app, "GET", "/api/slots", ip, serde_json::Value::Null, None).await;
        assert!(
            slots.to_string().contains(&second),
            "the honeypot booked nothing"
        );
        // with no email and no Google, the file keeps the phone number and note for the owner
        let saved = std::fs::read_to_string(dir.join("bookings.json")).unwrap();
        assert!(
            saved.contains("5550100199")
                && saved.contains("\"note\":\"hello\"")
                && saved.contains("Asia/Tokyo")
        );
        let token = serde_json::from_str::<serde_json::Value>(&saved).unwrap()[0]["token"]
            .as_str()
            .unwrap()
            .to_owned();
        // cancel: the preview changes nothing, a wrong token finds nothing, the confirmation frees the slot
        let (st, _, r) = call(
            &app,
            "POST",
            "/api/cancel",
            ip,
            json!({"token": token}),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        assert!(r["when"].as_str().unwrap().contains("JST"));
        let (_, _, slots) =
            call(&app, "GET", "/api/slots", ip, serde_json::Value::Null, None).await;
        assert!(!slots.to_string().contains(&first));
        let (st, _, _) = call(
            &app,
            "POST",
            "/api/cancel",
            ip,
            json!({"token": "0".repeat(32), "confirm": true}),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        let (st, _, r) = call(
            &app,
            "POST",
            "/api/cancel",
            ip,
            json!({"token": token, "confirm": true}),
            None,
        )
        .await;
        assert_eq!(
            (st, r["message"].as_str().unwrap()),
            (StatusCode::OK, "Cancelled.")
        );
        let (_, _, slots) =
            call(&app, "GET", "/api/slots", ip, serde_json::Value::Null, None).await;
        assert!(slots.to_string().contains(&first));
        let (st, _, _) = call(
            &app,
            "POST",
            "/api/cancel",
            ip,
            json!({"token": token, "confirm": true}),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn booking_is_rate_limited_and_the_body_is_capped() {
        let (app, dir) = test_app(&[]);
        let (_, _, slots) = call(
            &app,
            "GET",
            "/api/slots",
            "203.0.113.30",
            serde_json::Value::Null,
            None,
        )
        .await;
        let start = flat(&slots)[0].clone();
        let body =
            json!({"start": start, "name": "A", "email": "a@b.co", "mode": "video", "zone": "UTC"});
        let mut codes = Vec::new();
        for i in 0..BOOKINGS_PER_HOUR + 1 {
            let mut b = body.clone();
            b["email"] = json!(format!("p{i}@b.co"));
            codes.push(
                call(&app, "POST", "/api/book", "203.0.113.31", b, None)
                    .await
                    .0
                    .as_u16(),
            );
        }
        assert_eq!(codes[0], 200);
        assert!(
            codes[1..BOOKINGS_PER_HOUR].iter().all(|c| *c == 409),
            "{codes:?}"
        );
        assert_eq!(*codes.last().unwrap(), 429, "{codes:?}");
        // another address is not affected
        let (st, _, _) = call(
            &app,
            "POST",
            "/api/book",
            "203.0.113.32",
            json!({"start": "x", "name": "A", "email": "a@b.co"}),
            None,
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        // slot reads and cancel attempts are limited too
        let mut last = StatusCode::OK;
        for _ in 0..SLOT_READS_PER_MINUTE + 1 {
            last = call(
                &app,
                "GET",
                "/api/slots",
                "203.0.113.33",
                serde_json::Value::Null,
                None,
            )
            .await
            .0;
        }
        assert_eq!(last, StatusCode::TOO_MANY_REQUESTS);
        for _ in 0..CANCELS_PER_TEN_MINUTES + 1 {
            last = call(
                &app,
                "POST",
                "/api/cancel",
                "203.0.113.34",
                json!({"token": "x"}),
                None,
            )
            .await
            .0;
        }
        assert_eq!(last, StatusCode::TOO_MANY_REQUESTS);
        // an oversize body is refused before it is read
        let big =
            json!({"start": start, "name": "A", "email": "a@b.co", "note": "x".repeat(MAX_BODY)});
        let (st, _, _) = call(&app, "POST", "/api/book", "203.0.113.35", big, None).await;
        assert_eq!(st, StatusCode::PAYLOAD_TOO_LARGE);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn page_files_headers_and_cors() {
        let (app, dir) = test_app(&[
            ("ACCENT_COLOR", "#ff0066"),
            ("CORS_ORIGINS", "https://site.example"),
        ]);
        let get = |uri: &str, origin: Option<&str>| {
            let mut req = Request::builder().uri(uri);
            if let Some(o) = origin {
                req = req.header("origin", o);
            }
            let mut req = req.body(Body::empty()).unwrap();
            req.extensions_mut()
                .insert(ConnectInfo(peer("203.0.113.40")));
            let app = app.clone();
            async move {
                let res = app.oneshot(req).await.unwrap();
                let (s, h) = (res.status(), res.headers().clone());
                (
                    s,
                    h,
                    String::from_utf8(
                        axum::body::to_bytes(res.into_body(), 1 << 20)
                            .await
                            .unwrap()
                            .to_vec(),
                    )
                    .unwrap(),
                )
            }
        };
        let (st, h, html) = get("/", None).await;
        assert_eq!(st, StatusCode::OK);
        assert!(
            html.contains("/app.js") && html.contains("/app.css") && !html.contains("<script>")
        );
        assert!(
            h["content-security-policy"]
                .to_str()
                .unwrap()
                .contains("script-src 'self';")
        );
        assert_eq!(h["x-frame-options"], "DENY");
        let (_, h, css) = get("/app.css", None).await;
        assert!(
            css.starts_with(":root{--accent:#ff0066;--accent-ink:#ffffff}"),
            "{}",
            &css[..60]
        );
        assert_eq!(h["content-type"], "text/css; charset=utf-8");
        let (_, _, js) = get("/app.js", None).await;
        assert!(js.contains("/api/slots"));
        // cross-origin reads work only for the listed site
        let (_, h, _) = get("/api/config", Some("https://site.example")).await;
        assert_eq!(h["access-control-allow-origin"], "https://site.example");
        let (_, h, _) = get("/api/config", Some("https://evil.example")).await;
        assert!(h.get("access-control-allow-origin").is_none());
        let (_, h, _) = get("/", Some("https://site.example")).await;
        assert!(
            h.get("access-control-allow-origin").is_none(),
            "only the API is opened"
        );
        let mut pre = Request::builder()
            .method("OPTIONS")
            .uri("/api/book")
            .header("origin", "https://site.example")
            .header("access-control-request-method", "POST")
            .body(Body::empty())
            .unwrap();
        pre.extensions_mut()
            .insert(ConnectInfo(peer("203.0.113.40")));
        let res = app.clone().oneshot(pre).await.unwrap();
        assert_eq!(res.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            res.headers()["access-control-allow-origin"],
            "https://site.example"
        );
        let (st, _, body) = get("/healthz", None).await;
        assert_eq!((st, body.as_str()), (StatusCode::OK, "ok"));
        std::fs::remove_dir_all(dir).ok();
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use axum::http::Request;
    use std::collections::HashMap;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn config(pairs: &[(&str, &str)]) -> Config {
        let m: HashMap<String, String> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        match Config::from_lookup(&|k| m.get(k).cloned()) {
            Ok(c) => c,
            Err(e) => panic!("{e}"),
        }
    }

    fn ip(s: &str) -> IpAddr {
        s.parse().unwrap()
    }

    fn peer(s: &str) -> SocketAddr {
        SocketAddr::new(ip(s), 4000)
    }

    fn build(extra: &[(&str, &str)], limits: Limits) -> (Shared, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "openslot-hard-{}-{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("bookings.json");
        let mut pairs = vec![
            ("BOOK_HOURS", "mon-sun 09:00-17:00"),
            ("BOOK_NOTICE_HOURS", "0"),
            ("BOOK_FILE", file.to_str().unwrap()),
            ("TIMEZONE", "Europe/London"),
        ];
        pairs.extend_from_slice(extra);
        let app = App::new(
            config(&pairs),
            None,
            None,
            Taken::load(file).unwrap(),
            limits,
        )
        .unwrap();
        (app, dir)
    }

    async fn send(
        router: &Router,
        method: &str,
        uri: &str,
        from: &str,
        headers: &[(&str, &str)],
        body: serde_json::Value,
    ) -> (StatusCode, HeaderMap, serde_json::Value) {
        let mut req = Request::builder()
            .method(method)
            .uri(uri)
            .header("content-type", "application/json");
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let mut req = req.body(Body::from(body.to_string())).unwrap();
        req.extensions_mut().insert(ConnectInfo(peer(from)));
        let res = router.clone().oneshot(req).await.unwrap();
        let (status, headers) = (res.status(), res.headers().clone());
        let bytes = axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap();
        (
            status,
            headers,
            serde_json::from_slice(&bytes).unwrap_or_default(),
        )
    }

    async fn starts(router: &Router) -> Vec<String> {
        let (_, _, s) = send(
            router,
            "GET",
            "/api/slots",
            "203.0.113.1",
            &[],
            serde_json::Value::Null,
        )
        .await;
        s["days"]
            .as_array()
            .unwrap()
            .iter()
            .flat_map(|d| {
                d["slots"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|s| s["start"].as_str().unwrap().to_owned())
            })
            .collect()
    }

    fn visit(start: &str, email: &str) -> serde_json::Value {
        json!({"start": start, "name": "A", "email": email, "mode": "video", "zone": "UTC"})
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
    async fn a_forged_header_from_a_stranger_does_not_buy_a_fresh_bucket() {
        let (app, dir) = build(
            &[("TRUSTED_PROXY_HEADER", "x-forwarded-for")],
            Limits::default(),
        );
        let router = router(app);
        let start = starts(&router).await[0].clone();
        let mut codes = Vec::new();
        for i in 0..8 {
            let forged = format!("198.51.100.{}", i + 10);
            let (st, ..) = send(
                &router,
                "POST",
                "/api/book",
                "203.0.113.77",
                &[("x-forwarded-for", &forged)],
                visit(&start, &format!("f{i}@example.com")),
            )
            .await;
            codes.push(st.as_u16());
        }
        assert_eq!(codes[0], 200);
        assert!(codes[6..].iter().all(|c| *c == 429), "{codes:?}");
        // the same requests arriving through a real proxy on the private network are counted per forwarded address
        let (st, ..) = send(
            &router,
            "POST",
            "/api/book",
            "10.0.0.2",
            &[("x-forwarded-for", "198.51.100.200")],
            visit(&start, "p@example.com"),
        )
        .await;
        assert_eq!(
            st,
            StatusCode::CONFLICT,
            "a different client, so not rate limited (the slot is taken)"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn the_site_wide_ceiling_stops_new_bookings_for_everyone() {
        let (app, dir) = build(&[("MAX_BOOKINGS_PER_HOUR", "2")], Limits::default());
        let router = router(app);
        let all = starts(&router).await;
        let mut codes = Vec::new();
        for (i, start) in all.iter().enumerate().take(4) {
            // a different address and a different person each time: only the ceiling can stop this
            let from = format!("203.0.113.{}", 100 + i);
            let (st, _, body) = send(
                &router,
                "POST",
                "/api/book",
                &from,
                &[],
                visit(start, &format!("p{i}@example.com")),
            )
            .await;
            codes.push(st.as_u16());
            if st == StatusCode::TOO_MANY_REQUESTS {
                assert_eq!(
                    body["message"],
                    "Booking is very busy right now. Please try again later."
                );
            }
        }
        assert_eq!(codes, [200, 200, 429, 429]);
        // cancelling does not hand the hour back: it is a ceiling on new bookings
        std::fs::remove_dir_all(dir).ok();
        // and 0 turns it off
        let (app, dir) = build(&[("MAX_BOOKINGS_PER_HOUR", "0")], Limits::default());
        let router = crate::web::router(app);
        let all = starts(&router).await;
        for (i, start) in all.iter().enumerate().take(5) {
            let from = format!("203.0.113.{}", 120 + i);
            let (st, ..) = send(
                &router,
                "POST",
                "/api/book",
                &from,
                &[],
                visit(start, &format!("q{i}@example.com")),
            )
            .await;
            assert_eq!(st, StatusCode::OK);
        }
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn the_same_inbox_cannot_hold_many_calls_and_quoted_addresses_are_refused() {
        let (app, dir) = build(&[], Limits::default());
        let router = router(app);
        let all = starts(&router).await;
        let (st, ..) = send(
            &router,
            "POST",
            "/api/book",
            "203.0.113.50",
            &[],
            visit(&all[0], "victim+1@gmail.com"),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        for (i, same) in [
            "v.ictim@gmail.com",
            "victim+2@gmail.com",
            "VICTIM@googlemail.com",
            "vic.tim+x@googlemail.com",
        ]
        .iter()
        .enumerate()
        {
            let from = format!("203.0.113.{}", 51 + i);
            let (st, _, body) = send(
                &router,
                "POST",
                "/api/book",
                &from,
                &[],
                visit(&all[i + 1], same),
            )
            .await;
            assert_eq!(st, StatusCode::CONFLICT, "{same}");
            assert!(
                body["message"]
                    .as_str()
                    .unwrap()
                    .starts_with("You already have a call booked"),
                "{same}"
            );
        }
        let (st, ..) = send(
            &router,
            "POST",
            "/api/book",
            "203.0.113.60",
            &[],
            visit(&all[6], "\"victim\"@example.com"),
        )
        .await;
        assert_eq!(st, StatusCode::BAD_REQUEST);
        let (st, ..) = send(
            &router,
            "POST",
            "/api/book",
            "203.0.113.61",
            &[],
            visit(&all[6], "someone.else@gmail.com"),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn two_visitors_racing_for_one_slot_get_one_booking() {
        for _ in 0..5 {
            let (app, dir) = build(&[], Limits::default());
            let router = router(app);
            let start = starts(&router).await[0].clone();
            let (a, b) = tokio::join!(
                send(
                    &router,
                    "POST",
                    "/api/book",
                    "203.0.113.70",
                    &[],
                    visit(&start, "a@example.com")
                ),
                send(
                    &router,
                    "POST",
                    "/api/book",
                    "203.0.113.71",
                    &[],
                    visit(&start, "b@example.com")
                ),
            );
            let mut codes = [a.0.as_u16(), b.0.as_u16()];
            codes.sort_unstable();
            assert_eq!(codes, [200, 409]);
            let saved = std::fs::read_to_string(dir.join("bookings.json")).unwrap();
            assert_eq!(saved.matches("\"start\"").count(), 1);
            std::fs::remove_dir_all(dir).ok();
        }
    }

    #[tokio::test]
    async fn every_api_answer_is_marked_no_store_and_the_page_is_not() {
        let (app, dir) = build(&[], Limits::default());
        let router = router(app);
        for (method, uri, body) in [
            ("GET", "/api/config", serde_json::Value::Null),
            ("GET", "/api/slots", serde_json::Value::Null),
            ("POST", "/api/book", json!({"start": "x"})),
            ("POST", "/api/cancel", json!({"token": "x"})),
            ("POST", "/api/cancel", json!("not an object")),
            ("GET", "/api/nothing-here", serde_json::Value::Null),
        ] {
            let (_, h, _) = send(&router, method, uri, "203.0.113.80", &[], body).await;
            assert_eq!(h["cache-control"], "no-store", "{method} {uri}");
        }
        let (_, h, _) = send(
            &router,
            "GET",
            "/",
            "203.0.113.80",
            &[],
            serde_json::Value::Null,
        )
        .await;
        assert_eq!(h["cache-control"], "no-cache");
        std::fs::remove_dir_all(dir).ok();
    }

    #[tokio::test]
    async fn the_background_tick_forgets_old_calls() {
        let (app, dir) = build(&[], Limits::default());
        let now = Utc::now().timestamp();
        let old = Booked {
            start: now - 8 * 86_400,
            ..crate::store::tests_support::booked()
        };
        app.taken().add(old, now - 9 * 86_400).unwrap();
        assert_eq!(app.taken().starts().len(), 1);
        background_tick(&app).await;
        assert!(app.taken().starts().is_empty());
        assert_eq!(
            std::fs::read_to_string(dir.join("bookings.json")).unwrap(),
            "[]"
        );
        std::fs::remove_dir_all(dir).ok();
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
        let (app, dir) = build(&[], limits);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(serve(listener, app, std::future::pending()));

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
        std::fs::remove_dir_all(dir).ok();
    }
}
